//! The WebSocket that carries one attached session.

#![allow(clippy::result_large_err)]

use std::{sync::Arc, time::Duration};

use axum::{
    extract::Path, extract::Query, extract::State, http::HeaderMap, http::StatusCode, http::header,
    response::Response,
};
use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    time::Instant,
};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use crate::protocol::connection::SubscriptionOptions;
use crate::protocol::{MAX_WEBSOCKET_MESSAGE_BYTES, MAX_WEBSOCKET_WRITE_BUFFER_BYTES};
use crate::remote::fragments::text_messages;
use crate::runtime::SessionId;
use crate::server::access::AuthenticatedPrincipal;
use crate::server::host_tasks::HostTasks;
use crate::server::http::attach_http_session;
use crate::server::pairing::remote::{SocketAccess, revoked};
use crate::server::participants::resolve_connection_author;
use crate::server::websocket::{ServerSocket, SocketUpgrade};
use crate::server::{ServerState, SessionHttpError, authenticate};
use crate::service::connection::{
    Attachment, ConnectionQueueMetrics, InputFlow, TaskSessions, output_queue,
};

pub(super) const WEBSOCKET_SUBPROTOCOL: &str = crate::protocol::remote::CORE_WEBSOCKET_SUBPROTOCOL;
pub(crate) const WEBSOCKET_PING_AFTER: Duration = Duration::from_secs(15);
pub(crate) const WEBSOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a revoked client's socket may take to receive its close frame.
pub(super) const CLOSE_GRACE: Duration = Duration::from_secs(1);
/// Pings and flushes waiting for the socket writer.
pub(super) const SOCKET_CONTROL_CAPACITY: usize = 4;

impl TaskSessions for HostTasks {
    fn owns(&self, session: SessionId) -> BoxFuture<'_, bool> {
        Box::pin(async move { !matches!(self.for_session(session).await, Ok(None)) })
    }
}

/// What the socket writer sends besides session records.
#[derive(Debug)]
pub(crate) enum SocketControl {
    Ping,
    /// Send the pong the socket queued when it read a ping.
    Flush,
}

pub(crate) async fn session_websocket(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    Query(options): Query<SubscriptionOptions>,
    headers: HeaderMap,
    access: Option<axum::Extension<SocketAccess>>,
    websocket: SocketUpgrade,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate_upgrade(&headers, &state)?;
    let attachment = open_attachment(&state, principal, &raw_session_id, options).await?;
    let metrics = Arc::clone(&state.ws_queues);
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES))
        .max_write_buffer_size(MAX_WEBSOCKET_WRITE_BUFFER_BYTES);
    Ok(websocket.on_upgrade(config, move |socket, last_arrival| {
        websocket_connection(socket, last_arrival, attachment, access, metrics)
    }))
}

/// Authenticate a native client that asks for a `vanora.v4` socket. Browsers
/// send an origin and are refused.
pub(super) fn authenticate_upgrade(
    headers: &HeaderMap,
    state: &ServerState,
) -> Result<Arc<AuthenticatedPrincipal>, StatusCode> {
    let principal = authenticate(headers, state)?;
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    let requested_protocols = headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !requested_protocols
        .split(',')
        .map(str::trim)
        .any(|protocol| protocol == WEBSOCKET_SUBPROTOCOL)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(Arc::new(principal))
}

/// Open the session an authenticated client asks for, with the options its
/// access allows.
pub(super) async fn open_attachment(
    state: &ServerState,
    principal: Arc<AuthenticatedPrincipal>,
    raw_session_id: &str,
    mut options: SubscriptionOptions,
) -> Result<Attachment, SessionHttpError> {
    let author = resolve_connection_author(&principal, options.participant_name.as_deref())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let revocations = state.grant_revocations.subscribe();
    let session = attach_http_session(state, &principal, raw_session_id).await?;
    let host_session = !matches!(&*principal, AuthenticatedPrincipal::Grant { .. });
    let task = if !host_session || options.host_coordination {
        state.host_tasks.for_session(session.session_id()).await?
    } else {
        None
    };
    if task.is_some() && !host_session {
        return Err(StatusCode::FORBIDDEN.into());
    }
    options.host_coordination &= host_session && task.is_none();
    Ok(Attachment {
        session,
        sessions: state.sessions.clone(),
        task_sessions: Arc::new(state.host_tasks.clone()),
        grants: Arc::clone(&state.grants),
        principal,
        author,
        revocations,
        options,
    })
}

/// Resolves once nothing arrived from the client for [`WEBSOCKET_IDLE_TIMEOUT`],
/// and sends pings before that. `activity` has the time of the last whole
/// frame. While a long one arrives only `last_arrival` moves on. That keeps the
/// socket open too, and the pings go on, because a client also gives up on a
/// Core that stays silent.
pub(crate) async fn wait_for_websocket_idle(
    mut activity: watch::Receiver<Instant>,
    last_arrival: watch::Receiver<Instant>,
    control: &mpsc::Sender<SocketControl>,
) {
    let mut last_frame = *activity.borrow_and_update();
    let mut next_ping = last_frame + WEBSOCKET_PING_AFTER;
    loop {
        let last_heard = last_frame.max(*last_arrival.borrow());
        if last_heard.elapsed() >= WEBSOCKET_IDLE_TIMEOUT {
            return;
        }
        tokio::select! {
            biased;
            changed = activity.changed() => {
                if changed.is_err() {
                    return;
                }
                last_frame = *activity.borrow_and_update();
                next_ping = last_frame + WEBSOCKET_PING_AFTER;
            }
            () = tokio::time::sleep_until(last_heard + WEBSOCKET_IDLE_TIMEOUT) => {}
            sent = async {
                tokio::time::sleep_until(next_ping).await;
                control.send(SocketControl::Ping).await
            } => {
                if sent.is_err() {
                    return;
                }
                next_ping = Instant::now() + WEBSOCKET_PING_AFTER;
            }
        }
    }
}

async fn websocket_connection(
    socket: ServerSocket,
    last_arrival: watch::Receiver<Instant>,
    attachment: Attachment,
    access: Option<axum::Extension<SocketAccess>>,
    metrics: Arc<ConnectionQueueMetrics>,
) {
    let _open = metrics.open_connection();
    let (outbound, mut output) = output_queue(Arc::new(Notify::new()), metrics);
    let (input, mut guard) = attachment.start(outbound);
    let (mut sender, mut receiver) = socket.split();
    let (control, mut controls) = mpsc::channel(SOCKET_CONTROL_CAPACITY);
    let (close, mut closing) = oneshot::channel::<()>();
    let mut writer = tokio::spawn(async move {
        // What is left of the record on its way. A long one has many parts, and
        // pings, pongs and a close pass between them.
        let mut parts = Vec::new().into_iter();
        loop {
            let message = tokio::select! {
                biased;
                // Nothing queued follows a revocation.
                _ = &mut closing => {
                    let _ = sender.send(Message::Close(None)).await;
                    return;
                }
                control = controls.recv() => match control {
                    Some(SocketControl::Ping) => Message::Ping(Default::default()),
                    Some(SocketControl::Flush) => {
                        if sender.flush().await.is_err() {
                            return;
                        }
                        continue;
                    }
                    None => return,
                },
                part = async {
                    if parts.as_slice().is_empty() {
                        parts = text_messages(output.next().await?).into_iter();
                    }
                    parts.next()
                } => match part {
                    Some(part) => part,
                    None => return,
                },
            };
            if sender.send(message).await.is_err() {
                return;
            }
        }
    });

    let (received_frame, frame_activity) = watch::channel(Instant::now());
    let read_socket = async {
        loop {
            let message = tokio::select! {
                message = receiver.next() => message,
                _ = &mut writer => return false,
            };
            let Some(Ok(message)) = message else {
                return false;
            };
            received_frame.send_replace(Instant::now());
            let flow =
                match message {
                    Message::Text(text) => input.receive(text.as_str()).await,
                    Message::Binary(_) => input
                        .refuse(
                            "binary WebSocket messages are not accepted; send a JSON text record",
                        )
                        .await,
                    Message::Ping(_) => {
                        if control.send(SocketControl::Flush).await.is_err() {
                            return false;
                        }
                        InputFlow::Continue
                    }
                    Message::Pong(_) | Message::Frame(_) => InputFlow::Continue,
                    Message::Close(_) => return false,
                };
            match flow {
                InputFlow::Continue => {}
                InputFlow::Closed => return false,
                InputFlow::Revoked => return true,
            }
        }
    };
    let ended_by_core = tokio::select! {
        biased;
        () = revoked(access) => true,
        _ = guard.ended() => true,
        revoked = read_socket => revoked,
        // This deadline also cancels reads stalled on an output or command queue.
        () = wait_for_websocket_idle(frame_activity, last_arrival, &control) => false,
    };

    drop(guard);
    if ended_by_core {
        let _ = close.send(());
        let _ = tokio::time::timeout(CLOSE_GRACE, &mut writer).await;
    }
    writer.abort();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord};
    use crate::server::SessionService;
    use serde_json::json;

    #[test]
    fn host_dispatch_requires_the_matching_frontend_capability() {
        let legacy: SubscriptionOptions =
            serde_json::from_value(json!({"hostCoordination": true})).unwrap();
        assert!(!legacy.host_coordination);
        let current: SubscriptionOptions =
            serde_json::from_value(json!({"hostDispatchV1": true})).unwrap();
        assert!(current.host_coordination);
    }

    #[tokio::test]
    async fn paired_device_websocket_rejects_export_html_while_owner_succeeds() {
        use crate::runtime::{SessionMetadata, SessionStore, ThinkingSelection};
        use axum::{Router, routing::get};

        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let store = SessionStore::project(workspace);
        let session_id = store
            .create(SessionMetadata::new(json!({
                "provider": "openai",
                "model": "gpt-4o-mini",
            })))
            .unwrap()
            .id;
        store
            .append(
                session_id,
                "message",
                json!({"type": "user", "payload": "export test"}),
            )
            .unwrap();
        let sessions = SessionService::new(
            store,
            crate::server::sessions::test_config::test_config(
                workspace,
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let grants_path = workspace.join("grants.sqlite");
        let state =
            crate::server::http::lan_state_for_test(sessions.clone(), &grants_path).unwrap();
        let paired = crate::server::pairing::pair_device_for_test(&state.grants).unwrap();
        let owner_token = state.owner_token.to_string();

        let app = Router::new()
            .route(
                "/v2/health",
                get(|| async {
                    axum::Json(json!({
                        "status": "ok",
                        "protocolVersion": crate::protocol::PROTOCOL_VERSION,
                    }))
                }),
            )
            .route("/v2/sessions/{session_id}/ws", get(session_websocket))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let session_text = session_id.to_string();
        let paired_peer = crate::remote::RemotePeer::new(&url, &paired.bearer_token).unwrap();
        let (mut paired_writer, mut paired_reader) = paired_peer
            .connect_session(&session_text)
            .await
            .unwrap()
            .into_parts();
        let paired_out = workspace.join("paired.html");
        paired_writer
            .send_record(RpcInputRecord::Command(RpcCommand::ExportHtml {
                id: Some("paired-export".to_owned()),
                output_path: Some(paired_out.to_string_lossy().into_owned()),
            }))
            .await
            .unwrap();
        let paired_reply = loop {
            if let Some(RpcOutputRecord::Response(reply)) =
                paired_reader.receive_record().await.unwrap()
                && reply.id.as_deref() == Some("paired-export")
            {
                break reply;
            }
        };
        assert!(!paired_reply.success, "{paired_reply:?}");
        assert!(
            paired_reply
                .error
                .as_deref()
                .is_some_and(|err| err.contains("permission denied")),
            "{paired_reply:?}"
        );
        assert!(!paired_out.exists());
        paired_writer.close().await.unwrap();

        let owner_peer = crate::remote::RemotePeer::new(&url, &owner_token).unwrap();
        let (mut owner_writer, mut owner_reader) = owner_peer
            .connect_session(&session_text)
            .await
            .unwrap()
            .into_parts();
        let owner_out = workspace.join("owner.html");
        owner_writer
            .send_record(RpcInputRecord::Command(RpcCommand::ExportHtml {
                id: Some("owner-export".to_owned()),
                output_path: Some(owner_out.to_string_lossy().into_owned()),
            }))
            .await
            .unwrap();
        let owner_reply = loop {
            if let Some(RpcOutputRecord::Response(reply)) =
                owner_reader.receive_record().await.unwrap()
                && reply.id.as_deref() == Some("owner-export")
            {
                break reply;
            }
        };
        assert!(owner_reply.success, "{owner_reply:?}");
        assert!(owner_out.exists());
        owner_writer.close().await.unwrap();

        server.abort();
        let _ = server.await;
        sessions.shutdown_workers().await.unwrap();
    }
}
