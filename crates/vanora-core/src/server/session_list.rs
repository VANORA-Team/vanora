//! A host-level WebSocket that tells a connected device when its session list
//! changes, and which sessions are not idle.
//!
//! A device lists sessions over HTTP, and a list response reports the list
//! revision it was read at. A revision frame names no session: the device
//! lists again when the revision differs from the one its last listing
//! reported. The first frame reports the revision the socket opened at, so a
//! change made while the device was listing, or while it had no socket, is not
//! lost.
//!
//! A listing reads every session file, so runs do not change the revision.
//! They have a frame of their own, which names all sessions that are not idle.

use std::time::Duration;

use axum::{
    Extension,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures_util::{Sink, SinkExt, StreamExt};
use tokio::{
    sync::watch,
    time::{Instant, MissedTickBehavior, interval_at, sleep_until, timeout},
};

use crate::protocol::{SESSION_LIST_SUBPROTOCOL, SessionListEvent};
use crate::server::{
    ServerState,
    access::{AuthenticatedPrincipal, authenticate_host, host_access_active},
    pairing::remote::{SocketAccess, revoked},
    remote::{WEBSOCKET_IDLE_TIMEOUT, WEBSOCKET_PING_AFTER},
};

/// Devices send nothing but control frames on this socket.
const MAX_MESSAGE_BYTES: usize = 4 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a paired device's pairing is checked, as session sockets do.
const ACCESS_RECHECK: Duration = Duration::from_secs(1);

/// `GET /v2/sessions/events`, for the owner and paired devices. A session
/// grant covers one session and has no session list to follow.
pub(crate) async fn websocket(
    State(state): State<ServerState>,
    headers: HeaderMap,
    access: Option<Extension<SocketAccess>>,
    websocket: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let principal = authenticate_host(&headers, &state)?;
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    let protocols = headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !protocols
        .split(',')
        .map(str::trim)
        .any(|value| value == SESSION_LIST_SUBPROTOCOL)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let revisions = state.sessions.store.watch_list();
    let activity = state.sessions.supervisor.watch_activity();
    Ok(websocket
        .protocols([SESSION_LIST_SUBPROTOCOL])
        .max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            tokio::select! {
                biased;
                () = revoked(access) => {}
                () = connection(socket, state, principal, revisions, activity) => {}
            }
        }))
}

async fn connection(
    socket: WebSocket,
    state: ServerState,
    principal: AuthenticatedPrincipal,
    mut revisions: watch::Receiver<u64>,
    mut activity: watch::Receiver<()>,
) {
    let (mut sender, mut receiver) = socket.split();
    let mut access_check = interval_at(Instant::now() + ACCESS_RECHECK, ACCESS_RECHECK);
    access_check.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_frame = Instant::now();
    let mut ping_sent = false;
    let mut send_revision = true;
    let mut send_activity = true;
    let mut active = None;
    loop {
        // Several changes that land before a frame goes out share it.
        if send_revision {
            send_revision = false;
            let revision = *revisions.borrow_and_update();
            if !host_access_active(&state.grants, &principal) {
                break;
            }
            let event = SessionListEvent::SessionsChanged {
                revision: revision.to_string(),
            };
            if !send(&mut sender, &event).await {
                return;
            }
        }
        if send_activity {
            send_activity = false;
            activity.borrow_and_update();
            let mut sessions = state.sessions.supervisor.active_sessions();
            if !sessions.is_empty() {
                // The device does not list these either.
                let Ok(hidden) = state.host_tasks.hidden_session_ids(&principal).await else {
                    break;
                };
                sessions.retain(|session| !hidden.contains(&session.session_id));
            }
            if active.as_ref() != Some(&sessions) {
                if !host_access_active(&state.grants, &principal) {
                    break;
                }
                let event = SessionListEvent::SessionsActive {
                    sessions: sessions.clone(),
                };
                if !send(&mut sender, &event).await {
                    return;
                }
                active = Some(sessions);
            }
        }
        tokio::select! {
            changed = revisions.changed() => {
                if changed.is_err() {
                    break;
                }
                send_revision = true;
            }
            changed = activity.changed() => {
                if changed.is_err() {
                    break;
                }
                send_activity = true;
            }
            message = receiver.next() => {
                let Some(Ok(message)) = message else {
                    return;
                };
                last_frame = Instant::now();
                ping_sent = false;
                match message {
                    Message::Close(_) => break,
                    // The socket queued the pong when it read the ping.
                    Message::Ping(_) => {
                        if !matches!(timeout(WRITE_TIMEOUT, sender.flush()).await, Ok(Ok(()))) {
                            return;
                        }
                    }
                    Message::Text(_) | Message::Binary(_) | Message::Pong(_) => {}
                }
            }
            _ = access_check.tick() => {
                if !host_access_active(&state.grants, &principal) {
                    break;
                }
            }
            // The same keepalive as a session socket: probe a quiet device and
            // drop one that stopped answering.
            () = sleep_until(last_frame + WEBSOCKET_IDLE_TIMEOUT) => return,
            () = sleep_until(last_frame + WEBSOCKET_PING_AFTER), if !ping_sent => {
                ping_sent = true;
                if !matches!(
                    timeout(WRITE_TIMEOUT, sender.send(Message::Ping(Default::default()))).await,
                    Ok(Ok(()))
                ) {
                    return;
                }
            }
        }
    }
    let _ = timeout(WRITE_TIMEOUT, sender.send(Message::Close(None))).await;
}

/// Whether the device got `event` in time.
async fn send(sender: &mut (impl Sink<Message> + Unpin), event: &SessionListEvent) -> bool {
    let Ok(text) = serde_json::to_string(event) else {
        return false;
    };
    matches!(
        timeout(WRITE_TIMEOUT, sender.send(Message::Text(text.into()))).await,
        Ok(Ok(()))
    )
}
