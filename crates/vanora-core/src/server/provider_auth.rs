//! A private, host-authorized transport for the Core's interactive provider login.

use std::{sync::Arc, time::Duration};

use crate::protocol::provider_auth::{
    MAX_PROVIDER_AUTH_MESSAGE_BYTES, PROVIDER_AUTH_SUBPROTOCOL, ProviderAuthEvent,
    ProviderAuthRequest,
};
use crate::runtime::{
    CancellationToken, LoginAuthType, LoginInteraction, LoginNotice, LoginOptions, LoginOutcome,
    LoginPrompt, login_device_id, login_provider_name, login_providers, perform_login,
    remove_provider_credential,
};
use anyhow::{Result, bail};
use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, interval, sleep_until, timeout},
};

use crate::server::{
    ServerState,
    access::{AuthenticatedPrincipal, authenticate_host, host_access_active},
    grants::SessionGrantStore,
    remote::{WEBSOCKET_IDLE_TIMEOUT, WEBSOCKET_PING_AFTER},
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn websocket(
    State(state): State<ServerState>,
    headers: HeaderMap,
    access: Option<axum::Extension<super::pairing::remote::SocketAccess>>,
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
        .any(|value| value == PROVIDER_AUTH_SUBPROTOCOL)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(websocket
        .protocols([PROVIDER_AUTH_SUBPROTOCOL])
        .max_message_size(MAX_PROVIDER_AUTH_MESSAGE_BYTES)
        .max_frame_size(MAX_PROVIDER_AUTH_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            tokio::select! {
                biased;
                _ = super::pairing::remote::revoked(access) => {}
                _ = connection(socket, state, principal) => {}
            }
        }))
}

async fn connection(mut socket: WebSocket, state: ServerState, principal: AuthenticatedPrincipal) {
    let Ok(Ok(Some(request))) = timeout(REQUEST_TIMEOUT, receive(&mut socket)).await else {
        return;
    };
    if !host_access_active(&state.grants, &principal) {
        return;
    }

    let event = match request {
        ProviderAuthRequest::List => match login_providers(None) {
            Ok(providers) => ProviderAuthEvent::Providers { providers },
            Err(_) => failed("Could not read the Core host's provider credentials."),
        },
        ProviderAuthRequest::Logout { provider } => {
            if login_provider_name(&provider).is_none() {
                failed("Unknown provider.")
            } else if let Ok(_permit) = Arc::clone(&state.provider_auth).try_acquire_owned() {
                match timeout(REQUEST_TIMEOUT, remove_provider_credential(&provider)).await {
                    Ok(Ok(removed)) => ProviderAuthEvent::LoggedOut { removed },
                    _ => failed("Could not remove the Core host's stored credential."),
                }
            } else {
                failed("Another provider authentication operation is running on this Core.")
            }
        }
        ProviderAuthRequest::Login {
            provider,
            auth_type,
        } => {
            if login_provider_name(&provider).is_none() {
                failed("Unknown provider.")
            } else if let Ok(_permit) = Arc::clone(&state.provider_auth).try_acquire_owned() {
                match timeout(
                    LOGIN_TIMEOUT,
                    login(&mut socket, &state.grants, &principal, &provider, auth_type),
                )
                .await
                {
                    Ok(Ok(Some(outcome))) => ProviderAuthEvent::LoggedIn { outcome },
                    Ok(Ok(None)) => return,
                    Ok(Err(_)) => failed(
                        "Provider sign-in failed on the Core host. Try again or run /login on the host.",
                    ),
                    Err(_) => failed("Provider sign-in timed out."),
                }
            } else {
                failed("Another provider authentication operation is running on this Core.")
            }
        }
        ProviderAuthRequest::Answer { .. } => {
            failed("Start a provider authentication operation first.")
        }
    };
    if host_access_active(&state.grants, &principal) {
        let _ = send(&mut socket, event).await;
    }
    let _ = timeout(WRITE_TIMEOUT, socket.send(Message::Close(None))).await;
}

enum Interaction {
    Prompt(LoginPrompt, oneshot::Sender<String>),
    Notice(LoginNotice),
}

/// Cancels an active login flow whenever the handler returns early, drops on
/// disconnect, or is cancelled by the login timeout.
struct CancelOnDrop {
    token: CancellationToken,
    armed: bool,
}

impl CancelOnDrop {
    fn new(token: CancellationToken) -> Self {
        Self { token, armed: true }
    }

    fn cancel(&mut self) {
        self.armed = false;
        self.token.cancel();
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

fn format_notice_event(
    mut notice: LoginNotice,
    pending: &mut Option<(u64, oneshot::Sender<String>)>,
) -> ProviderAuthEvent {
    if let LoginNotice::AuthUrl { instructions, .. } = &mut notice {
        *instructions = Some(
            "Open the URL in your browser. Paste the final callback URL or authorization code when prompted."
                .to_owned(),
        );
    }
    if matches!(notice, LoginNotice::ClearPrompt) {
        *pending = None;
    }
    ProviderAuthEvent::Notice { notice }
}

async fn flush_trailing_notices(
    socket: &mut WebSocket,
    incoming: &mut mpsc::Receiver<Interaction>,
    grants: &SessionGrantStore,
    principal: &AuthenticatedPrincipal,
    pending: &mut Option<(u64, oneshot::Sender<String>)>,
) {
    if !host_access_active(grants, principal) {
        return;
    }
    while let Ok(event) = incoming.try_recv() {
        if let Interaction::Notice(notice) = event {
            let event = format_notice_event(notice, pending);
            if send(socket, event).await.is_err() {
                break;
            }
        }
    }
}

async fn login(
    socket: &mut WebSocket,
    grants: &SessionGrantStore,
    principal: &AuthenticatedPrincipal,
    provider: &str,
    auth_type: LoginAuthType,
) -> Result<Option<LoginOutcome>> {
    let cancel = CancellationToken::new();
    let mut cancel_guard = CancelOnDrop::new(cancel.clone());
    let (events, mut incoming) = mpsc::channel(32);
    let prompt_events = events.clone();
    let interaction = LoginInteraction::new(
        cancel,
        move |prompt| {
            let events = prompt_events.clone();
            async move {
                let (reply, answer) = oneshot::channel();
                events.send(Interaction::Prompt(prompt, reply)).await?;
                Ok(answer.await?)
            }
        },
        move |notice| {
            let _ = events.try_send(Interaction::Notice(notice));
        },
    );
    let options = LoginOptions {
        device_id: (provider == "openai" && auth_type == LoginAuthType::OAuth)
            .then(login_device_id)
            .transpose()?,
        callback_host: Some("127.0.0.1".to_owned()),
        ..LoginOptions::default()
    };
    let flow = perform_login(provider, auth_type, &interaction, &options);
    tokio::pin!(flow);
    let mut recheck = interval(Duration::from_secs(1));
    let mut next_id = 1;
    let mut pending: Option<(u64, oneshot::Sender<String>)> = None;
    let mut last_frame = Instant::now();
    let mut ping_sent = false;
    loop {
        tokio::select! {
            biased;
            _ = recheck.tick() => {
                if !host_access_active(grants, principal) {
                    cancel_guard.cancel();
                    return Ok(None);
                }
            }
            message = socket.recv() => {
                last_frame = Instant::now();
                ping_sent = false;
                match read(message) {
                    Ok(Frame::Request(ProviderAuthRequest::Answer { id, value })) => {
                        if !host_access_active(grants, principal) {
                            cancel_guard.cancel();
                            return Ok(None);
                        }
                        if pending.as_ref().is_some_and(|(prompt_id, _)| *prompt_id == id)
                            && let Some((_, sender)) = pending.take()
                        {
                            let _ = sender.send(value);
                        }
                    }
                    Ok(Frame::Alive) => {}
                    Ok(Frame::Closed) => {
                        cancel_guard.cancel();
                        return Ok(None);
                    }
                    Ok(Frame::Request(_)) => {
                        cancel_guard.cancel();
                        bail!("unexpected provider authentication request");
                    }
                    Err(error) => {
                        cancel_guard.cancel();
                        return Err(error);
                    }
                }
            }
            outcome = &mut flow => {
                cancel_guard.disarm();
                flush_trailing_notices(socket, &mut incoming, grants, principal, &mut pending).await;
                return outcome.map(Some);
            }
            Some(event) = incoming.recv() => {
                let event = match event {
                    Interaction::Prompt(prompt, reply) => {
                        let id = next_id;
                        next_id += 1;
                        pending = Some((id, reply));
                        ProviderAuthEvent::Prompt { id, prompt }
                    }
                    Interaction::Notice(notice) => format_notice_event(notice, &mut pending),
                };
                if let Err(error) = send(socket, event).await {
                    cancel_guard.cancel();
                    return Err(error);
                }
            }
            // No other login can start on this Core meanwhile, so the same
            // keepalive as on a session socket ends one whose client is gone.
            () = sleep_until(last_frame + WEBSOCKET_IDLE_TIMEOUT) => {
                cancel_guard.cancel();
                return Ok(None);
            }
            () = sleep_until(last_frame + WEBSOCKET_PING_AFTER), if !ping_sent => {
                ping_sent = true;
                let ping = socket.send(Message::Ping(Default::default()));
                if !matches!(timeout(WRITE_TIMEOUT, ping).await, Ok(Ok(()))) {
                    cancel_guard.cancel();
                    return Ok(None);
                }
            }
        }
    }
}

enum Frame {
    Request(ProviderAuthRequest),
    /// A ping or a pong, which only shows that the client is there.
    Alive,
    Closed,
}

fn read(message: Option<Result<Message, axum::Error>>) -> Result<Frame> {
    match message {
        Some(Ok(Message::Text(text))) => serde_json::from_str(text.as_str())
            .map(Frame::Request)
            .map_err(|_| anyhow::anyhow!("invalid provider authentication request")),
        Some(Ok(Message::Ping(_) | Message::Pong(_))) => Ok(Frame::Alive),
        Some(Ok(Message::Close(_))) | None => Ok(Frame::Closed),
        _ => bail!("provider authentication connection failed"),
    }
}

async fn receive(socket: &mut WebSocket) -> Result<Option<ProviderAuthRequest>> {
    loop {
        match read(socket.recv().await)? {
            Frame::Request(request) => return Ok(Some(request)),
            Frame::Alive => {}
            Frame::Closed => return Ok(None),
        }
    }
}

async fn send(socket: &mut WebSocket, event: ProviderAuthEvent) -> Result<()> {
    let text = serde_json::to_string(&event)?;
    timeout(WRITE_TIMEOUT, socket.send(Message::Text(text.into())))
        .await?
        .map_err(|_| anyhow::anyhow!("provider authentication connection closed"))
}

fn failed(error: &str) -> ProviderAuthEvent {
    ProviderAuthEvent::Failed {
        error: error.to_owned(),
    }
}
