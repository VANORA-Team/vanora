//! Reconnecting transport for a remote session.
//!
//! The coordinator owns a session socket, keeps its event cursor, and
//! reconnects with bounded exponential backoff until the server rejects access
//! or reports that the session no longer exists. Its update channel is bounded;
//! if the App stops draining updates, the socket reader backpressures instead
//! of dropping records. Commands are never automatically replayed. On resync,
//! the coordinator emits `RequestOutcomeUnknown` for sent commands without a
//! response and fetches a snapshot of session state, entries, active output,
//! and the last recorded outcomes at one cursor. It delivers the snapshot
//! before replaying later events. The server persists bounded request-ID
//! fingerprints and outcomes. Its response replay cache lives in the worker.
//! Callers can reuse a stable `requestId` for an explicit retry. After an unknown
//! outcome, inspect history before issuing a new operation ID. Reuse a persisted
//! cursor alongside the matching local session state.

use std::{
    collections::HashMap,
    future::Future,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use crate::protocol::{
    GetEntriesResult, GetMessagesResult, GetTreeResult, MAX_RPC_REQUEST_ID_BYTES,
    MAX_WEBSOCKET_MESSAGE_BYTES, RpcCommand, RpcInputRecord, RpcOutputRecord, RpcRequestEnvelope,
    RpcRequestType, RpcResponse, RpcSessionState, SessionActiveBash, SessionActiveCompaction,
    SessionActiveRun, SessionBashSummary, SessionCompactionSummary, SessionRecentHistory,
    SessionRunSummary, SessionSnapshotResponse, commands::RPC_ISOLATED_PROMPT_RECORD_TYPE,
    serialized_json_size,
};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep_until, timeout_at},
};

use crate::remote::{
    ProtocolVersionMismatchError, RemotePeer, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionConnection, RemoteSessionFrame, RemoteSessionReader, RemoteSessionWriter,
    history::validate_history_page_limit, serialized_record_size,
};

const COMMAND_CHANNEL_CAPACITY: usize = 64;
const UPDATE_CHANNEL_CAPACITY: usize = 128;
const MAX_OUTSTANDING_REQUESTS: usize = 256;
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(250);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5);
const WEBSOCKET_PING_AFTER: Duration = Duration::from_secs(15);
const WEBSOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const SNAPSHOT_ID_PREFIX: &str = "vanora-client-internal-snapshot";
// A serde_json tree uses the native stack when cloned, formatted or dropped.
const MAX_NESTED_SNAPSHOT_DEPTH: usize = 128;

static NEXT_SNAPSHOT_ID: AtomicU64 = AtomicU64::new(1);

/// Owns one reconnecting remote session stream.
///
/// Create it with [`Self::spawn`] or [`Self::spawn_recent`], then continuously
/// drain [`Self::next_update`]. Bounded command and update channels apply
/// backpressure when the App is slow. The server's cursor journal can request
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
        peer: RemotePeer,
        session_id: impl Into<String>,
        after_cursor: Option<u64>,
    ) -> Result<Self> {
        Self::spawn_with_snapshot(peer, session_id.into(), after_cursor, None)
    }

    /// Start the actor with a recent active-branch page in each fresh snapshot.
    ///
    /// Pass `after_cursor` only with the matching local session state. A server
    /// with the recent snapshot endpoint is required for initial load and
    /// resync. Use [`RemotePeer::session_history_before`] to page back
    /// from [`RemoteSessionSnapshot::recent_history`].
    pub fn spawn_recent(
        peer: RemotePeer,
        session_id: impl Into<String>,
        after_cursor: Option<u64>,
        limit: usize,
    ) -> Result<Self> {
        validate_history_page_limit(limit)?;
        Self::spawn_with_snapshot(peer, session_id.into(), after_cursor, Some(limit))
    }

    fn spawn_with_snapshot(
        peer: RemotePeer,
        session_id: String,
        after_cursor: Option<u64>,
        recent_history_limit: Option<usize>,
    ) -> Result<Self> {
        if session_id.is_empty() {
            bail!("Vanora session ID must not be empty");
        }
        let runtime = tokio::runtime::Handle::try_current()
            .context("start a Vanora session coordinator inside a Tokio runtime")?;
        let (command_tx, command_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (update_tx, update_rx) = mpsc::channel(UPDATE_CHANNEL_CAPACITY);
        runtime.spawn(run_actor(
            peer,
            session_id,
            after_cursor,
            recent_history_limit,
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
    /// Use the HTTP session creation or fork API and a new coordinator to
    /// switch sessions.
    pub async fn send_record(&self, record: RpcInputRecord) -> Result<()> {
        if matches!(&record, RpcInputRecord::Command(command) if switches_session(command)) {
            bail!(
                "this coordinator is bound to one session; create or fork a session over HTTP and open a new coordinator"
            );
        }
        let size = serialized_record_size(&record)?;
        if size > MAX_WEBSOCKET_MESSAGE_BYTES {
            bail!(
                "Vanora WebSocket record is {size} bytes; limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes"
            );
        }
        send_command(&self.commands, |response| ActorCommand::SendRecord {
            record,
            response,
        })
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
    /// The returned future owns its sender so callers can drain updates while it waits.
    pub fn send_request<I: Into<String>>(
        &self,
        request_id: I,
        command: RpcCommand,
    ) -> impl Future<Output = Result<()>> + use<I> {
        self.send_envelope(RpcRequestEnvelope::new(request_id, command))
    }

    /// Send a pre-built envelope once, with the same outstanding request
    /// tracking as [`Self::send_request`]. The future owns its sender.
    pub(crate) fn send_envelope(
        &self,
        envelope: RpcRequestEnvelope,
    ) -> impl Future<Output = Result<()>> + use<> {
        let commands = self.commands.clone();
        async move {
            validate_request(&envelope.request_id, &envelope.command)?;
            if envelope.request_type == RpcRequestType::IsolatedPrompt
                && !matches!(envelope.command, RpcCommand::Prompt { .. })
            {
                bail!("an isolated prompt envelope accepts only a prompt command");
            }
            let size = serialized_json_size(&envelope)?;
            if size > MAX_WEBSOCKET_MESSAGE_BYTES {
                bail!(
                    "Vanora WebSocket request is {size} bytes; limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes"
                );
            }
            send_command(&commands, |response| ActorCommand::SendEnvelope {
                envelope,
                response,
            })
            .await
        }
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
}

async fn send_command(
    commands: &mpsc::Sender<ActorCommand>,
    make: impl FnOnce(oneshot::Sender<std::result::Result<(), String>>) -> ActorCommand,
) -> Result<()> {
    let (response, receiver) = oneshot::channel();
    commands
        .send(make(response))
        .await
        .context("Vanora session coordinator has stopped")?;
    receiver
        .await
        .context("Vanora session coordinator dropped a command result")?
        .map_err(anyhow::Error::msg)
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
    /// Fresh session state and activity, delivered before events that follow
    /// its cursor. The fallback for older servers reads state, messages, and
    /// the entry tree over WebSocket.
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

/// Recovered server-side state, active-branch contents, and live activity.
#[derive(Clone, Debug)]
pub struct RemoteSessionSnapshot {
    pub session_id: String,
    pub cursor: Option<u64>,
    pub state: RpcSessionState,
    /// Active-branch messages. In recent mode this contains the messages from
    /// the current page, and `state.message_count` counts the full active branch.
    pub messages: GetMessagesResult,
    /// Nested entries and the active leaf. Recent and deep snapshots have an
    /// empty nested list and carry their entries in [`Self::flat_entries`].
    pub tree: GetTreeResult,
    /// The recent active-branch page or the complete append-ordered entries
    /// of a full HTTP snapshot with more than 128 entries along one branch.
    pub flat_entries: Option<GetEntriesResult>,
    /// Present in recent mode. Use its `older_before` cursor to load ancestors.
    pub recent_history: Option<SessionRecentHistory>,
    /// Replace displayed prompt activity with this state before applying later events.
    pub active_run: Option<SessionActiveRun>,
    /// Most recent terminal prompt run recorded at the snapshot cursor.
    pub last_run: Option<SessionRunSummary>,
    /// Replace displayed direct Bash activity before applying later events.
    pub active_bash: Option<SessionActiveBash>,
    /// Most recent direct Bash result recorded at the snapshot cursor.
    pub last_bash: Option<SessionBashSummary>,
    /// Replace displayed compaction activity before applying later events.
    pub active_compaction: Option<SessionActiveCompaction>,
    /// Most recent settled compaction attempt recorded at the snapshot cursor.
    pub last_compaction: Option<SessionCompactionSummary>,
}

enum ActorCommand {
    SendRecord {
        record: RpcInputRecord,
        response: oneshot::Sender<std::result::Result<(), String>>,
    },
    SendEnvelope {
        envelope: RpcRequestEnvelope,
        response: oneshot::Sender<std::result::Result<(), String>>,
    },
    Close {
        response: oneshot::Sender<std::result::Result<(), String>>,
    },
}

struct OutstandingRequest {
    request_id: Option<String>,
    command: RpcCommand,
    isolated: bool,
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
    Resync { stable: bool },
}

struct OpenSession {
    connection: RemoteSessionConnection,
    resume_after: Option<u64>,
    snapshot: Option<RemoteSessionSnapshot>,
}

enum SessionOpenError {
    Snapshot(anyhow::Error),
    WebSocket(anyhow::Error),
}

async fn open_session(
    peer: &RemotePeer,
    session_id: &str,
    cursor: Option<u64>,
    recent_history_limit: Option<usize>,
) -> Result<OpenSession, SessionOpenError> {
    let snapshot = if cursor.is_none() {
        let response = match recent_history_limit {
            Some(limit) => peer.session_snapshot_recent(session_id, limit).await,
            None => peer.session_snapshot(session_id).await,
        };
        match response {
            Ok(snapshot) => {
                Some(project_snapshot(session_id, snapshot).map_err(SessionOpenError::Snapshot)?)
            }
            Err(error)
                if recent_history_limit.is_none()
                    && error
                        .downcast_ref::<RemoteServerHttpError>()
                        .is_some_and(|http| http.status() == 404 && http.code().is_none()) =>
            {
                // A v4 server predating the snapshot route can still be used
                // with the three legacy WebSocket reads.
                None
            }
            Err(error) => return Err(SessionOpenError::Snapshot(error)),
        }
    } else {
        None
    };
    let resume_after = cursor.or_else(|| snapshot.as_ref().and_then(|value| value.cursor));
    let connection = peer
        .connect_session_after(session_id, resume_after)
        .await
        .map_err(SessionOpenError::WebSocket)?;
    Ok(OpenSession {
        connection,
        resume_after,
        snapshot,
    })
}

pub(crate) fn is_conversation_entry(entry: &Value) -> bool {
    match entry.get("kind").and_then(Value::as_str) {
        Some("message" | "compaction" | "branch_summary") => true,
        Some("custom_message") => {
            entry
                .get("data")
                .and_then(|data| data.get("customType"))
                .and_then(Value::as_str)
                == Some("runtime_notification")
        }
        _ => false,
    }
}

fn project_snapshot(
    session_id: &str,
    response: SessionSnapshotResponse,
) -> Result<RemoteSessionSnapshot> {
    let (messages, tree, flat_entries) = if response.recent_history.is_some() {
        let messages = response
            .entries
            .entries
            .iter()
            .filter(|entry| is_conversation_entry(entry))
            .map(|entry| entry["data"].clone())
            .collect();
        let tree = GetTreeResult {
            tree: Vec::new(),
            leaf_id: response.entries.leaf_id.clone(),
        };
        let older_before = response
            .recent_history
            .as_ref()
            .and_then(|history| history.older_before.clone());
        (
            GetMessagesResult {
                messages,
                older_before,
            },
            tree,
            Some(response.entries),
        )
    } else {
        project_full_history(response.entries, response.state.message_count)?
    };
    Ok(RemoteSessionSnapshot {
        session_id: session_id.to_owned(),
        cursor: Some(response.cursor),
        state: response.state,
        messages,
        tree,
        flat_entries,
        recent_history: response.recent_history,
        active_run: response.active_run,
        last_run: response.last_run,
        active_bash: response.active_bash,
        last_bash: response.last_bash,
        active_compaction: response.active_compaction,
        last_compaction: response.last_compaction,
    })
}

fn project_full_history(
    GetEntriesResult { entries, leaf_id }: GetEntriesResult,
    message_count: usize,
) -> Result<(GetMessagesResult, GetTreeResult, Option<GetEntriesResult>)> {
    let mut indices = HashMap::<&str, (usize, usize)>::with_capacity(entries.len());
    let mut parents = Vec::with_capacity(entries.len());
    let mut can_nest = true;
    for (index, entry) in entries.iter().enumerate() {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .context("session snapshot entry has no ID")?;
        let parent = match entry.get("parent_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(parent)) => {
                Some(*indices.get(parent.as_str()).with_context(|| {
                    format!("session snapshot entry {id} has an unknown or out of order parent")
                })?)
            }
            Some(_) => bail!("session snapshot entry {id} has an invalid parent ID"),
        };
        let depth = parent.map_or(1, |(_, depth)| depth + 1);
        can_nest &= depth <= MAX_NESTED_SNAPSHOT_DEPTH;
        if indices.insert(id, (index, depth)).is_some() {
            bail!("session snapshot contains duplicate entry ID {id}");
        }
        if entry.get("kind").and_then(Value::as_str).is_none() || entry.get("data").is_none() {
            bail!("session snapshot entry {id} is missing its kind or data");
        }
        parents.push(parent.map(|(index, _)| index));
    }

    let mut current = match leaf_id.as_deref() {
        Some(id) => Some(
            indices
                .get(id)
                .context("session snapshot leaf is missing")?
                .0,
        ),
        None => None,
    };
    let mut messages = Vec::new();
    while let Some(index) = current {
        let entry = &entries[index];
        if is_conversation_entry(entry) {
            messages.push(entry["data"].clone());
        }
        current = parents[index];
    }
    if message_count != messages.len() {
        bail!("session snapshot message count does not match its active branch");
    }
    messages.reverse();

    let (tree, flat_entries) = if can_nest {
        // Parent entries precede their children. Build nodes from the bottom up
        // and move each subtree into its parent without serializing it again.
        let mut children = vec![Vec::new(); entries.len()];
        let mut tree = Vec::new();
        for (index, entry) in entries.into_iter().enumerate().rev() {
            let mut subtree = std::mem::take(&mut children[index]);
            subtree.reverse();
            let node = Value::Object(Map::from_iter([
                ("entry".to_owned(), entry),
                ("children".to_owned(), Value::Array(subtree)),
            ]));
            match parents[index] {
                Some(parent) => children[parent].push(node),
                None => tree.push(node),
            }
        }
        tree.reverse();
        (tree, None)
    } else {
        (
            Vec::new(),
            Some(GetEntriesResult {
                entries,
                leaf_id: leaf_id.clone(),
            }),
        )
    };

    Ok((
        GetMessagesResult {
            messages,
            older_before: None,
        },
        GetTreeResult { tree, leaf_id },
        flat_entries,
    ))
}

async fn run_actor(
    peer: RemotePeer,
    session_id: String,
    mut cursor: Option<u64>,
    recent_history_limit: Option<usize>,
    mut commands: mpsc::Receiver<ActorCommand>,
    updates: mpsc::Sender<RemoteSessionUpdate>,
) {
    let mut outstanding = HashMap::<(String, String), OutstandingRequest>::new();
    let mut attempt = 0_u32;
    let mut retry_delay = INITIAL_RECONNECT_DELAY;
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

        let continuity = if cursor.is_some() {
            RemoteSessionContinuity::SameWorker
        } else if connected_once {
            RemoteSessionContinuity::Recovered
        } else {
            RemoteSessionContinuity::Initial
        };
        let connect = open_session(&peer, &session_id, cursor, recent_history_limit);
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

        let OpenSession {
            connection,
            resume_after,
            snapshot,
        } = match connection {
            Ok(opened) => opened,
            Err(failure) => {
                let (error, snapshot_failed) = match failure {
                    SessionOpenError::Snapshot(error) => (error, true),
                    SessionOpenError::WebSocket(error) => (error, false),
                };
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
                if error
                    .downcast_ref::<ProtocolVersionMismatchError>()
                    .is_some()
                {
                    emit(
                        &updates,
                        RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Rejected {
                            error: RemoteServerHttpError::protocol_version_mismatch(),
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
                let error = format!("{error:#}");
                if (snapshot_failed
                    && !emit(
                        &updates,
                        RemoteSessionUpdate::SnapshotFailed {
                            error: error.clone(),
                        },
                    )
                    .await)
                    || !emit_disconnected(&updates, &error, retry_in).await
                    || !wait_retry_or_close(&mut commands, retry_in).await
                {
                    return;
                }
                retry_delay = next_retry_delay(retry_delay);
                continue;
            }
        };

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
        if let Some(snapshot) = snapshot {
            if !emit(&updates, RemoteSessionUpdate::Snapshot(Box::new(snapshot))).await {
                return;
            }
            cursor = resume_after;
        }
        connected_once = true;

        let (mut writer, mut reader) = connection.into_parts();
        let mut legacy_snapshot = None;
        if resume_after.is_none()
            && let Err(error) = start_legacy_snapshot(&mut writer, &mut legacy_snapshot).await
        {
            if !emit(
                &updates,
                RemoteSessionUpdate::SnapshotFailed {
                    error: error.clone(),
                },
            )
            .await
                || !emit_disconnected(&updates, &error, retry_delay).await
                || !wait_retry_or_close(&mut commands, retry_delay).await
            {
                return;
            }
            retry_delay = next_retry_delay(retry_delay);
            continue;
        }

        let (error, stable) = match run_connected(ConnectedRun {
            session_id: &session_id,
            cursor: &mut cursor,
            writer: &mut writer,
            reader: &mut reader,
            commands: &mut commands,
            updates: &updates,
            outstanding: &mut outstanding,
            legacy_snapshot: &mut legacy_snapshot,
            continuity,
        })
        .await
        {
            ActorExit::Closed => {
                let _ = writer.close().await;
                return;
            }
            ActorExit::Stopped => return,
            ActorExit::Disconnected { error, stable } => (Some(error), stable),
            ActorExit::Resync { stable } => {
                let previous_cursor = cursor.take();
                if !emit(&updates, RemoteSessionUpdate::PendingInteractionsReset).await
                    || !emit(
                        &updates,
                        RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Resyncing {
                            cursor: previous_cursor,
                        }),
                    )
                    .await
                {
                    return;
                }
                (None, stable)
            }
        };
        drop((writer, reader));
        if legacy_snapshot.is_some() {
            cursor = None;
        }
        if !report_outstanding_unknown(&mut outstanding, &updates).await {
            return;
        }
        retry_delay = if stable {
            INITIAL_RECONNECT_DELAY
        } else {
            next_retry_delay(retry_delay)
        };
        if let Some(error) = error
            && !emit_disconnected(&updates, &error, retry_delay).await
        {
            return;
        }
        if !wait_retry_or_close(&mut commands, retry_delay).await {
            return;
        }
    }
}

struct ConnectedRun<'a> {
    session_id: &'a str,
    cursor: &'a mut Option<u64>,
    writer: &'a mut RemoteSessionWriter,
    reader: &'a mut RemoteSessionReader,
    commands: &'a mut mpsc::Receiver<ActorCommand>,
    updates: &'a mpsc::Sender<RemoteSessionUpdate>,
    outstanding: &'a mut HashMap<(String, String), OutstandingRequest>,
    legacy_snapshot: &'a mut Option<SnapshotAssembly>,
    continuity: RemoteSessionContinuity,
}

async fn run_connected(context: ConnectedRun<'_>) -> ActorExit {
    let ConnectedRun {
        session_id,
        cursor,
        writer,
        reader,
        commands,
        updates,
        outstanding,
        legacy_snapshot,
        continuity,
    } = context;
    let mut stream_ready = false;
    let mut stream_control_seen = false;
    let mut history_refresh_pending = false;
    let mut last_received = Instant::now();
    let idle_timer = sleep_until(last_received + WEBSOCKET_PING_AFTER);
    tokio::pin!(idle_timer);

    loop {
        let idle_deadline = last_received + WEBSOCKET_IDLE_TIMEOUT;
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else {
                    return ActorExit::Closed;
                };
                let started = Instant::now();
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
                                return ActorExit::Disconnected { error, stable: stream_ready };
                            }
                        }
                    }
                    ActorCommand::SendEnvelope { envelope, response } => {
                        if response.is_closed() {
                            continue;
                        }
                        if !stream_ready {
                            let _ = response.send(Err("remote session is not ready; request was not queued".to_owned()));
                            continue;
                        }
                        if let Err(error) = track_envelope(outstanding, &envelope) {
                            let _ = response.send(Err(error));
                            continue;
                        }
                        match writer.send_envelope(envelope).await {
                            Ok(()) => {
                                let _ = response.send(Ok(()));
                            }
                            Err(error) => {
                                let error = format!("send idempotent remote RPC request: {error:#}");
                                let _ = response.send(Err(error.clone()));
                                return ActorExit::Disconnected { error, stable: stream_ready };
                            }
                        }
                    }
                }
                // Nothing was read during the write, which may take long over
                // a slow connection, so that time is no silence of the Core.
                let written = started.elapsed();
                last_received += written;
                let next_probe = idle_timer.deadline() + written;
                idle_timer.as_mut().reset(next_probe);
            }
            frame = reader.receive_frame() => {
                let frame = match frame {
                    Ok(Some(frame)) => frame,
                    Ok(None) => return ActorExit::Disconnected {
                        error: "remote session WebSocket closed".to_owned(),
                        stable: stream_ready,
                    },
                    Err(error) => return ActorExit::Disconnected {
                        error: format!("read remote session WebSocket: {error:#}"),
                        stable: stream_ready,
                    },
                };
                last_received = Instant::now();
                idle_timer.as_mut().reset(last_received + WEBSOCKET_PING_AFTER);
                let RemoteSessionFrame::Record(record) = frame else {
                    continue;
                };
                let record = *record;
                let event_cursor = match &record {
                    RpcOutputRecord::SessionEvent(event) if event.session_id != session_id => {
                        return ActorExit::Disconnected {
                            error: "Vanora server returned an event for a different session".to_owned(),
                            stable: false,
                        };
                    }
                    RpcOutputRecord::SessionEvent(event) => Some(event.cursor),
                    _ => None,
                };
                let (explicit_resync, stream_control) = record_control(&record);
                if explicit_resync {
                    return ActorExit::Resync { stable: stream_ready };
                }
                if let Some(current) = event_cursor {
                    if let Some(previous) = *cursor {
                        // Ready follows the retained replay. A different
                        // cursor there means that continuity was never proven.
                        if (stream_control && current != previous)
                            || (!stream_control && current > previous.saturating_add(1))
                        {
                            return ActorExit::Resync { stable: stream_ready };
                        }
                        if !stream_control && current <= previous {
                            continue;
                        }
                    }
                    *cursor = Some(current);
                }
                stream_control_seen |= stream_control;
                history_refresh_pending |= record_event_type(&record)
                    == Some(crate::protocol::EVENT_SESSION_HISTORY_CHANGED);

                match record {
                    RpcOutputRecord::Response(response)
                        if is_internal_snapshot_id(response.id.as_deref()) =>
                    {
                        match legacy_snapshot_response(response, legacy_snapshot, session_id) {
                            SnapshotResponse::Ignored | SnapshotResponse::Partial => {}
                            SnapshotResponse::Failed(error) => {
                                *cursor = None;
                                if !emit(updates, RemoteSessionUpdate::SnapshotFailed { error: error.clone() }).await {
                                    return ActorExit::Closed;
                                }
                                return ActorExit::Disconnected { error, stable: false };
                            }
                            SnapshotResponse::Complete(value) => {
                                if !emit(updates, RemoteSessionUpdate::Snapshot(value)).await {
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
                // Deliver the receipt of a navigation or checkpoint restore even
                // if its history event reached the socket first. Other
                // observers can refresh immediately.
                if history_refresh_pending
                    && !outstanding.keys().any(|(command, _)| {
                        matches!(command.as_str(),
                            crate::protocol::COMMAND_NAVIGATE_TREE
                                | crate::protocol::COMMAND_CHECKPOINT)
                    })
                {
                    return ActorExit::Resync { stable: stream_ready };
                }
                if !stream_ready && stream_control_seen && legacy_snapshot.is_none() {
                    stream_ready = true;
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
            }
            () = &mut idle_timer => {
                if Instant::now() >= idle_deadline {
                    return ActorExit::Disconnected {
                        error: "remote session WebSocket heartbeat timed out".to_owned(),
                        stable: stream_ready,
                    };
                }
                if let Err(error) = write_before_idle_deadline(idle_deadline, writer.send_ping()).await {
                    return ActorExit::Disconnected {
                        error: format!("send remote session WebSocket ping: {error:#}"),
                        stable: stream_ready,
                    };
                }
                idle_timer.as_mut().reset(idle_deadline);
            }
        }
    }
}

async fn write_before_idle_deadline(
    deadline: Instant,
    write: impl Future<Output = Result<()>>,
) -> Result<()> {
    timeout_at(deadline, write)
        .await
        .context("remote session WebSocket heartbeat timed out")?
}

fn record_event_type(record: &RpcOutputRecord) -> Option<&str> {
    match record {
        RpcOutputRecord::SessionEvent(envelope) => envelope
            .event
            .get("type")
            .and_then(serde_json::Value::as_str),
        RpcOutputRecord::Event(event) => event.get("type").and_then(serde_json::Value::as_str),
        _ => None,
    }
}

fn record_control(record: &RpcOutputRecord) -> (bool, bool) {
    let event_type = record_event_type(record);
    (
        event_type == Some("server_resync_required"),
        event_type == Some("server_event_stream_ready"),
    )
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
    track_outstanding(outstanding, id, command, None, false)
}

fn track_envelope(
    outstanding: &mut HashMap<(String, String), OutstandingRequest>,
    envelope: &RpcRequestEnvelope,
) -> std::result::Result<(), String> {
    let request_id = envelope.request_id.as_str();
    let command = &envelope.command;
    let isolated = envelope.request_type == RpcRequestType::IsolatedPrompt;
    let id = command.id().expect("request validation requires an ID");
    if let Some((key, existing)) = outstanding
        .iter()
        .find(|(_, existing)| existing.request_id.as_deref() == Some(request_id))
    {
        if existing.isolated != isolated
            || command_request_payload(&existing.command)? != command_request_payload(command)?
        {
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
    track_outstanding(
        outstanding,
        id,
        command,
        Some(request_id.to_owned()),
        isolated,
    )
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
    isolated: bool,
) -> std::result::Result<(), String> {
    let key = (command.command_name().to_owned(), id.to_owned());
    if let Some(existing) = outstanding.get(&key) {
        return if existing.command == *command
            && existing.request_id == request_id
            && existing.isolated == isolated
        {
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
            isolated,
        },
    );
    Ok(())
}

fn clear_outstanding(
    outstanding: &mut HashMap<(String, String), OutstandingRequest>,
    response: &RpcResponse,
) {
    let Some(id) = response.id.as_deref() else {
        return;
    };
    if outstanding
        .remove(&(response.command.clone(), id.to_owned()))
        .is_some()
    {
        return;
    }
    // A peer that predates the isolated-prompt envelope rejects it as an
    // unknown record type, answering with the envelope type as `command` and
    // the outer id. That rejection settles the prompt itself, so clear only a
    // matching outstanding prompt with the same id.
    if !response.success && response.command == RPC_ISOLATED_PROMPT_RECORD_TYPE {
        let key = (crate::protocol::COMMAND_PROMPT.to_owned(), id.to_owned());
        if outstanding
            .get(&key)
            .is_some_and(|request| request.isolated)
        {
            outstanding.remove(&key);
        }
    }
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

async fn start_legacy_snapshot(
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
            limit: None,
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

fn legacy_snapshot_response(
    response: RpcResponse,
    assembly: &mut Option<SnapshotAssembly>,
    session_id: &str,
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
        cursor: None,
        state: progress.state.expect("complete snapshot has state"),
        messages: progress.messages.expect("complete snapshot has messages"),
        tree: progress.tree.expect("complete snapshot has tree"),
        flat_entries: None,
        recent_history: None,
        active_run: None,
        last_run: None,
        active_bash: None,
        last_bash: None,
        active_compaction: None,
        last_compaction: None,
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
    if switches_session(command) {
        bail!("new_session, fork, and clone do not support request ID envelopes");
    }
    Ok(())
}

fn switches_session(command: &RpcCommand) -> bool {
    matches!(
        command,
        RpcCommand::NewSession { .. } | RpcCommand::Fork { .. } | RpcCommand::Clone { .. }
    )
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
        ActorCommand::SendEnvelope { response, .. } => {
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
    matches!(error.status(), 401 | 403 | 426)
        || matches!(
            error.code(),
            Some(
                RemoteServerHttpErrorCode::SessionNotFound
                    | RemoteServerHttpErrorCode::SessionArchived
                    | RemoteServerHttpErrorCode::ProtocolVersionMismatch
            )
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_peer_rejection_clears_only_an_isolated_prompt() {
        let prompt = RpcCommand::Prompt {
            id: Some("prompt-1".to_owned()),
            message: "hello".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        };
        let ordinary = RpcRequestEnvelope::new("request-1", prompt.clone());
        let isolated = RpcRequestEnvelope::isolated_prompt("request-1", prompt);
        let unsupported = RpcResponse::failure(
            Some("prompt-1".to_owned()),
            RPC_ISOLATED_PROMPT_RECORD_TYPE,
            "unknown command",
        );
        let mut outstanding = HashMap::new();
        track_envelope(&mut outstanding, &ordinary).unwrap();
        clear_outstanding(&mut outstanding, &unsupported);
        assert_eq!(outstanding.len(), 1, "an ordinary prompt stays pending");

        outstanding.clear();
        track_envelope(&mut outstanding, &isolated).unwrap();
        clear_outstanding(&mut outstanding, &unsupported);
        assert!(
            outstanding.is_empty(),
            "the rejected isolated prompt is cleared"
        );
    }
}
