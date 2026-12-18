//! Relay WebSocket routing for opaque Core TLS streams.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use data_encoding::HEXLOWER;
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use ring::{
    digest::{SHA256, digest},
    signature::{Ed25519KeyPair, KeyPair as _},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
    time::{interval, sleep, timeout},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{
        Error as WebSocketError, Message,
        client::IntoClientRequest,
        http::{
            HeaderMap, HeaderName, HeaderValue, Request, StatusCode,
            header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL},
        },
        protocol::{WebSocketConfig, frame::coding::CloseCode},
    },
};

use super::{RelayAccountToken, RelaySettings, peers::DeviceMetadata};
use crate::remote::{build_websocket_tls_config, lan_discovery::fill_random};

const SUBPROTOCOL: &str = "vanora.relay.v1";
const TLS_CHUNK: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RESUME: &str = "x-vanora-device-resume";
type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type DeviceAllowlist = Arc<dyn Fn(&str) -> bool + Send + Sync>;

type TunnelKey = (SocketAddr, SocketAddr);
static TUNNELS: LazyLock<Mutex<HashMap<TunnelKey, Arc<Notify>>>> = LazyLock::new(Mutex::default);

pub(crate) struct Tunnel(TunnelKey);

impl Tunnel {
    pub(crate) fn register(stream: &TcpStream) -> Result<Self> {
        let key = (stream.peer_addr()?, stream.local_addr()?);
        TUNNELS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(key, Arc::default());
        Ok(Self(key))
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        if let Some(finished) = TUNNELS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.0)
        {
            finished.notify_one();
        }
    }
}

pub(crate) fn tunnel_finished(local: SocketAddr, peer: SocketAddr) -> Option<Arc<Notify>> {
    TUNNELS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&(local, peer))
        .cloned()
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RelayHostIdentity {
    device_seed: [u8; 32],
}

impl RelayHostIdentity {
    pub fn generate() -> Result<Self> {
        Ok(Self {
            device_seed: random_bytes()?,
        })
    }

    pub fn from_seed(device_seed: [u8; 32]) -> Self {
        Self { device_seed }
    }

    pub(crate) fn seed(&self) -> [u8; 32] {
        self.device_seed
    }

    pub(crate) fn host_id(&self) -> Result<String> {
        Ok(fingerprint(&signing_key(&self.device_seed)?))
    }

    pub(super) fn sign_disabled(&self, headers: &mut HeaderMap) -> Result<()> {
        let key = signing_key(&self.device_seed)?;
        host_proof(headers, &key, &fingerprint(&key), "remote-disabled-v1")
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Route {
    pub(super) relay: String,
    pub(super) host_id: String,
}

pub(super) struct Task(AbortHandle);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Remote disabled")]
pub struct RelayRemoteDisabled;

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostState {
    Ready,
    Reconnecting,
    Disabled,
}

struct HostStatus {
    state: HostState,
    login: Option<HeaderValue>,
}

/// The host-side transport belongs to Core and closes when Core shuts down.
pub struct RelayHost {
    pub(super) route: Route,
    settings: RelaySettings,
    status: watch::Receiver<HostStatus>,
    registrations: mpsc::Sender<InviteRegistration>,
    task: Task,
}

struct InviteRegistration {
    id: String,
    public_key: String,
    sealed_invitation: String,
    result: oneshot::Sender<Result<()>>,
}

impl RelayHost {
    pub(crate) async fn start(
        settings: RelaySettings,
        identity: RelayHostIdentity,
        local: SocketAddr,
        resolve_account_token: RelayAccountToken,
        allow_device: DeviceAllowlist,
        name: String,
        certificate: String,
    ) -> Result<Self> {
        let endpoint = Endpoint::new(&settings, &identity.device_seed, resolve_account_token)?;
        let metadata = DeviceMetadata { name, certificate };
        Self::start_on(settings, endpoint, metadata, local, allow_device).await
    }

    async fn start_on(
        settings: RelaySettings,
        endpoint: Endpoint,
        metadata: DeviceMetadata,
        local: SocketAddr,
        allow_device: DeviceAllowlist,
    ) -> Result<Self> {
        let endpoint = Arc::new(endpoint);
        let host_id = fingerprint(&endpoint.device);
        let (mut control, initial) = endpoint.connect_control(&metadata, &host_id).await?;
        let route = Route {
            relay: endpoint.url.to_string(),
            host_id: host_id.clone(),
        };
        let (status_tx, status) = watch::channel(initial);
        let (registrations, mut registration_rx) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            loop {
                let next = serve_control(
                    &endpoint,
                    &host_id,
                    local,
                    control,
                    &mut registration_rx,
                    &allow_device,
                )
                .await;
                status_tx.send_modify(|status| status.state = next);
                if next == HostState::Disabled {
                    return;
                }
                loop {
                    sleep(Duration::from_secs(2)).await;
                    match endpoint.connect_control(&metadata, &host_id).await {
                        Ok((socket, connected)) => {
                            control = socket;
                            status_tx.send_replace(connected);
                            break;
                        }
                        Err(error) if error.is::<RelayRemoteDisabled>() => {
                            status_tx.send_modify(|status| status.state = HostState::Disabled);
                            return;
                        }
                        Err(_) => {}
                    }
                }
            }
        });
        Ok(Self {
            route,
            settings,
            status,
            registrations,
            task: Task(task.abort_handle()),
        })
    }

    pub fn uses_settings(&self, settings: &RelaySettings) -> bool {
        &self.settings == settings
    }

    pub(crate) fn stop(&self) {
        self.task.0.abort();
    }

    pub(super) fn control_login(&self) -> Result<(RelaySettings, HeaderValue)> {
        let login = self
            .status
            .borrow()
            .login
            .clone()
            .context("Relay host has no account login")?;
        Ok((self.settings.clone(), login))
    }

    pub async fn wait_ready(&self) -> Result<()> {
        let mut status = self.status.clone();
        let current = timeout(
            CONNECT_TIMEOUT,
            status.wait_for(|status| status.state != HostState::Reconnecting),
        )
        .await
        .context("Relay host is reconnecting")??;
        ensure!(current.state != HostState::Disabled, RelayRemoteDisabled);
        ensure!(!self.registrations.is_closed(), "Relay host stopped");
        Ok(())
    }

    pub fn disabled_signal(&self) -> impl Future<Output = Result<()>> + Send + use<> {
        let mut status = self.status.clone();
        async move {
            status
                .wait_for(|status| status.state == HostState::Disabled)
                .await
                .context("Relay host stopped")?;
            Ok(())
        }
    }

    pub async fn wait_disabled(&self) -> Result<()> {
        self.disabled_signal().await
    }

    pub(super) async fn register_short_invite(
        &self,
        invite_key: &Ed25519KeyPair,
        sealed_invitation: String,
    ) -> Result<String> {
        self.wait_ready().await?;
        let id = fingerprint(invite_key);
        let (result, reply) = oneshot::channel();
        timeout(CONNECT_TIMEOUT, async {
            self.registrations
                .send(InviteRegistration {
                    id: id.clone(),
                    public_key: STANDARD.encode(invite_key.public_key().as_ref()),
                    sealed_invitation,
                    result,
                })
                .await
                .map_err(|_| anyhow::anyhow!("Relay host disconnected"))?;
            reply.await.context("Relay host disconnected")?
        })
        .await
        .context("Relay did not confirm the pairing code")??;
        Ok(id)
    }
}

/// A provisional tunnel accepts one local TLS connection using the invite proof.
pub(super) async fn pairing_listener(
    settings: &RelaySettings,
    device_seed: &[u8; 32],
    invite_key: &Ed25519KeyPair,
    host_id: &str,
    resolve_account_token: RelayAccountToken,
) -> Result<(SocketAddr, Task)> {
    validate_host_id(host_id)?;
    let endpoint = Endpoint::new(settings, device_seed, resolve_account_token)?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let remote = endpoint
        .connect(Role::PairingPeer(invite_key), host_id, "")
        .await?;
    let task = tokio::spawn(async move {
        if let Ok(Ok((stream, _))) = timeout(CONNECT_TIMEOUT, listener.accept()).await {
            let _ = bridge(stream, remote).await;
        }
    });
    Ok((address, Task(task.abort_handle())))
}

pub(super) fn peer_listener(
    route: &Route,
    settings: &RelaySettings,
    seed: &[u8; 32],
    resolve_account_token: RelayAccountToken,
) -> Result<(SocketAddr, Task)> {
    validate_host_id(&route.host_id)?;
    let endpoint = Arc::new(Endpoint::new(settings, seed, resolve_account_token)?);
    ensure!(
        endpoint.url.as_str() == route.relay,
        "invitation uses a different Relay than this Vanora instance"
    );
    tokio::runtime::Handle::try_current().context("Relay connections require an async runtime")?;
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let listener = TcpListener::from_std(listener)?;
    let address = listener.local_addr()?;
    let host_id = route.host_id.clone();
    let task = tokio::spawn(async move {
        let mut tunnels = JoinSet::new();
        loop {
            tokio::select! {
                _ = tunnels.join_next(), if !tunnels.is_empty() => {}
                incoming = listener.accept(), if tunnels.len() < MAX_CONNECTIONS => {
                    let Ok((local, _)) = incoming else { break };
                    let endpoint = Arc::clone(&endpoint);
                    let host_id = host_id.clone();
                    tunnels.spawn(async move {
                        let socket = endpoint.connect(Role::Peer, &host_id, "").await?;
                        bridge(local, socket).await
                    });
                }
            }
        }
    });
    Ok((address, Task(task.abort_handle())))
}

struct Endpoint {
    url: Url,
    authorization: Authorization,
    device: Ed25519KeyPair,
    connector: Option<Connector>,
}

enum Authorization {
    Account(RelayAccountToken),
    Static(HeaderValue),
}

pub(super) fn bearer_header(token: &str) -> Result<HeaderValue> {
    ensure!(
        !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "invalid Relay access token"
    );
    let mut header = HeaderValue::from_str(&format!("Bearer {token}"))?;
    header.set_sensitive(true);
    Ok(header)
}

#[derive(Clone, Copy)]
enum Role<'a> {
    Control(&'a DeviceMetadata),
    Host,
    Peer,
    PairingHost,
    PairingPeer(&'a Ed25519KeyPair),
}

impl Endpoint {
    fn new(
        settings: &RelaySettings,
        device_seed: &[u8; 32],
        resolve_account_token: RelayAccountToken,
    ) -> Result<Self> {
        let url = settings.checked_url()?;
        let authorization = if let Some(token) = &settings.token {
            Authorization::Static(bearer_header(token)?)
        } else {
            Authorization::Account(resolve_account_token)
        };
        let connector = (url.scheme() == "wss")
            .then(|| build_websocket_tls_config(&[]).map(Connector::Rustls))
            .transpose()?;
        Ok(Self {
            url,
            authorization,
            device: signing_key(device_seed)?,
            connector,
        })
    }

    async fn request(
        &self,
        role: Role<'_>,
        host_id: &str,
        connection: &str,
    ) -> Result<Request<()>> {
        let mut url = self.url.clone();
        url.path_segments_mut()
            .expect("a Relay URL has a host")
            .pop_if_empty()
            .push("ws");
        // Relay v1 authenticates these exact role and purpose strings.
        let (wire_role, purpose, pairing) = match role {
            Role::Control(_) | Role::Host => ("server", "ws:server", false),
            Role::Peer => ("client", "ws:client", false),
            Role::PairingHost => ("server", "ws:server:pair", true),
            Role::PairingPeer(_) => ("client", "ws:client:pair", true),
        };
        url.query_pairs_mut()
            .append_pair("role", wire_role)
            .append_pair("hostId", host_id);
        if pairing {
            url.query_pairs_mut().append_pair("mode", "pair");
        }
        if !connection.is_empty() {
            ensure!(
                connection.len() <= 256
                    && connection
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
                "invalid Relay connection identifier"
            );
            url.query_pairs_mut()
                .append_pair("connectionId", connection);
        }
        let mut request = url.as_str().into_client_request()?;
        let headers = request.headers_mut();
        let bearer = match &self.authorization {
            Authorization::Account(resolve) => bearer_header(&resolve().await?)?,
            Authorization::Static(bearer) => bearer.clone(),
        };
        headers.insert(AUTHORIZATION, bearer);
        headers.insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(SUBPROTOCOL),
        );
        match role {
            Role::Control(metadata) if matches!(self.authorization, Authorization::Account(_)) => {
                let header = metadata.header()?;
                let hash = HEXLOWER.encode(digest(&SHA256, header.as_bytes()).as_ref());
                headers.insert("x-vanora-device", header);
                host_proof(headers, &self.device, host_id, &format!("device-v1-{hash}"))?;
            }
            Role::Control(_) | Role::Host | Role::PairingHost => {
                host_proof(headers, &self.device, host_id, connection)?;
            }
            Role::Peer | Role::PairingPeer(_) => proof(
                headers,
                "client",
                &self.device,
                &[
                    "vanora-relay-client-v1",
                    &fingerprint(&self.device),
                    purpose,
                    host_id,
                    connection,
                ],
            )?,
        }
        if let Role::PairingPeer(invite) = role {
            proof(
                headers,
                "invite",
                invite,
                &[
                    "vanora-relay-invite-v1",
                    &fingerprint(invite),
                    purpose,
                    host_id,
                    connection,
                ],
            )?;
        }
        Ok(request)
    }

    async fn connect(
        &self,
        role: Role<'_>,
        host_id: &str,
        connection: &str,
    ) -> Result<RelaySocket> {
        let request = self.request(role, host_id, connection).await?;
        self.open(request, false).await
    }

    async fn connect_control(
        &self,
        metadata: &DeviceMetadata,
        host_id: &str,
    ) -> Result<(RelaySocket, HostStatus)> {
        let request = self.request(Role::Control(metadata), host_id, "").await?;
        let login = matches!(self.authorization, Authorization::Account(_))
            .then(|| request.headers()[AUTHORIZATION].clone());
        let socket = match self.open(request, login.is_some()).await {
            Err(error) if login.is_some() && resume_challenge(&error).is_some() => {
                let resume = resume_challenge(&error).expect("validated resume challenge");
                let mut request = self.request(Role::Control(metadata), host_id, "").await?;
                ensure!(
                    login.as_ref() == request.headers().get(AUTHORIZATION),
                    "Relay account changed during resume"
                );
                let headers = request.headers_mut();
                let hash = HEXLOWER
                    .encode(digest(&SHA256, headers["x-vanora-device"].as_bytes()).as_ref());
                headers.insert(RESUME, HeaderValue::from_str(resume)?);
                host_proof(
                    headers,
                    &self.device,
                    host_id,
                    &format!("device-v1-{hash}-{resume}"),
                )?;
                self.open(request, true).await?
            }
            result => result?,
        };
        let status = HostStatus {
            state: HostState::Ready,
            login,
        };
        Ok((socket, status))
    }

    async fn open(&self, request: Request<()>, account_control: bool) -> Result<RelaySocket> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(64 * 1024))
            .max_frame_size(Some(64 * 1024))
            .max_write_buffer_size(256 * 1024);
        let (socket, response) = timeout(
            CONNECT_TIMEOUT,
            connect_async_tls_with_config(request, Some(config), false, self.connector.clone()),
        )
        .await
        .context("Relay connection timed out")?
        .map_err(|error| {
            if account_control
                && let WebSocketError::Http(response) = &error
                && response.status() == StatusCode::FORBIDDEN
                && response
                    .headers()
                    .get("x-vanora-remote-disabled")
                    .is_some_and(|value| value == "1")
            {
                return anyhow::Error::new(RelayRemoteDisabled);
            }
            anyhow::Error::new(error)
        })
        .context("connect to Vanora Relay")?;
        ensure!(
            response
                .headers()
                .get(SEC_WEBSOCKET_PROTOCOL)
                .is_some_and(|value| value == SUBPROTOCOL),
            "Relay did not negotiate {SUBPROTOCOL}"
        );
        Ok(socket)
    }
}

fn resume_challenge(error: &anyhow::Error) -> Option<&str> {
    let WebSocketError::Http(response) = error.downcast_ref::<WebSocketError>()? else {
        return None;
    };
    let value = response.headers().get(RESUME)?.to_str().ok()?;
    (response.status() == StatusCode::CONFLICT
        && value.len() == 32
        && HEXLOWER.decode(value.as_bytes()).is_ok())
    .then_some(value)
}

pub(super) fn signing_key(seed: &[u8; 32]) -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|_| anyhow::anyhow!("initialize Relay signing key"))
}

pub(super) fn fingerprint(key: &Ed25519KeyPair) -> String {
    HEXLOWER.encode(digest(&SHA256, key.public_key().as_ref()).as_ref())
}

pub(super) fn validate_host_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 64 && HEXLOWER.decode(id.as_bytes()).is_ok(),
        "invalid Relay host identifier"
    );
    Ok(())
}

pub(super) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    fill_random(&mut bytes)?;
    Ok(bytes)
}

fn host_proof(
    headers: &mut HeaderMap,
    key: &Ed25519KeyPair,
    host_id: &str,
    binding: &str,
) -> Result<()> {
    proof(
        headers,
        "host",
        key,
        &["vanora-relay-host-v1", host_id, binding],
    )
}

fn proof(headers: &mut HeaderMap, kind: &str, key: &Ed25519KeyPair, fields: &[&str]) -> Result<()> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .to_string();
    let nonce = HEXLOWER.encode(&random_bytes::<16>()?);
    let transcript = [fields, &[&timestamp, &nonce]].concat().join("\n");
    for (name, value) in [
        ("key", STANDARD.encode(key.public_key().as_ref())),
        (
            "signature",
            STANDARD.encode(key.sign(transcript.as_bytes()).as_ref()),
        ),
        ("timestamp", timestamp),
        ("nonce", nonce),
    ] {
        headers.insert(
            HeaderName::from_bytes(format!("x-vanora-{kind}-{name}").as_bytes())?,
            HeaderValue::from_str(&value)?,
        );
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Control {
    Connected {
        #[serde(rename = "connectionId")]
        id: String,
        mode: Option<String>,
        #[serde(rename = "peerHostId")]
        peer_host_id: Option<String>,
    },
    Sync {
        #[serde(rename = "connectionIds")]
        ids: Vec<String>,
        #[serde(default, rename = "peerHostIds")]
        peers: HashMap<String, String>,
    },
    #[serde(rename = "pair_invite_registered")]
    InviteRegistered {
        #[serde(rename = "inviteId")]
        id: String,
        #[serde(rename = "lookupAvailable", default)]
        lookup_available: bool,
    },
    #[serde(rename = "pair_invite_rejected")]
    InviteRejected,
    #[serde(other)]
    Other,
}

async fn serve_control(
    endpoint: &Arc<Endpoint>,
    host_id: &str,
    local: SocketAddr,
    mut control: RelaySocket,
    registrations: &mut mpsc::Receiver<InviteRegistration>,
    allow_device: &DeviceAllowlist,
) -> HostState {
    let mut keepalive = interval(Duration::from_secs(20));
    let mut silence = Box::pin(sleep(Duration::from_secs(60)));
    let mut active = HashSet::new();
    let mut tunnels = JoinSet::new();
    let mut registration: Option<InviteRegistration> = None;
    let mut registration_timeout = Box::pin(sleep(CONNECT_TIMEOUT));
    loop {
        let incoming = tokio::select! {
            _ = &mut silence => return HostState::Reconnecting,
            _ = &mut registration_timeout, if registration.is_some() => return HostState::Reconnecting,
            Some(request) = registrations.recv(), if registration.is_none() => {
                if request.result.is_closed() {
                    continue;
                }
                let command = serde_json::json!({
                    "type": "register_pair_invite",
                    "invitePublicKey": request.public_key,
                    "sealedInvitation": request.sealed_invitation,
                    "ttlSecs": crate::protocol::lan::INVITE_TTL_SECONDS,
                });
                if !matches!(timeout(CONNECT_TIMEOUT, control.send(Message::text(command.to_string()))).await, Ok(Ok(()))) {
                    return HostState::Reconnecting;
                }
                registration_timeout.as_mut().reset(tokio::time::Instant::now() + CONNECT_TIMEOUT);
                registration = Some(request);
                continue;
            }
            _ = keepalive.tick() => {
                if !matches!(timeout(CONNECT_TIMEOUT, control.send(Message::Ping(Default::default()))).await, Ok(Ok(()))) {
                    return HostState::Reconnecting;
                }
                continue;
            }
            Some(Ok(id)) = tunnels.join_next(), if !tunnels.is_empty() => {
                active.remove(&id);
                continue;
            }
            incoming = control.next() => incoming,
        };
        silence
            .as_mut()
            .reset(tokio::time::Instant::now() + Duration::from_secs(60));
        let ids = match incoming {
            Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                Ok(Control::Connected {
                    id,
                    mode: None,
                    peer_host_id,
                }) => vec![(id, Role::Host, peer_host_id)],
                Ok(Control::Connected {
                    id,
                    mode: Some(mode),
                    ..
                }) if mode == "pair" => {
                    vec![(id, Role::PairingHost, None)]
                }
                Ok(Control::Sync { ids, mut peers }) => ids
                    .into_iter()
                    .map(|id| {
                        let peer = peers.remove(&id);
                        (id, Role::Host, peer)
                    })
                    .collect(),
                Ok(Control::InviteRegistered {
                    id,
                    lookup_available,
                }) => {
                    if registration
                        .as_ref()
                        .is_some_and(|request| request.id == id)
                    {
                        let request = registration.take().expect("matching invite registration");
                        let result = if lookup_available {
                            Ok(())
                        } else {
                            Err(anyhow::anyhow!(
                                "The configured Relay needs an update to support pairing codes"
                            ))
                        };
                        let _ = request.result.send(result);
                    }
                    continue;
                }
                Ok(Control::InviteRejected) => {
                    if let Some(request) = registration.take() {
                        let _ = request.result.send(Err(anyhow::anyhow!(
                            "Relay rejected the pairing code registration"
                        )));
                    }
                    continue;
                }
                _ => continue,
            },
            Some(Ok(Message::Ping(_))) => {
                if !matches!(timeout(CONNECT_TIMEOUT, control.flush()).await, Ok(Ok(()))) {
                    return HostState::Reconnecting;
                }
                continue;
            }
            Some(Ok(Message::Close(Some(frame))))
                if matches!(endpoint.authorization, Authorization::Account(_))
                    && frame.code == CloseCode::Policy
                    && frame.reason.as_str() == "Remote disabled" =>
            {
                return HostState::Disabled;
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return HostState::Reconnecting,
            _ => continue,
        };
        for (id, role, peer_host_id) in ids {
            if id.is_empty() || active.len() >= MAX_CONNECTIONS || active.contains(&id) {
                continue;
            }
            if matches!(role, Role::Host) {
                let allow = Arc::clone(allow_device);
                let peer = peer_host_id.clone();
                let permitted =
                    tokio::task::spawn_blocking(move || peer.is_some_and(|peer| allow(&peer)))
                        .await
                        .unwrap_or(false);
                if !permitted {
                    let reject = serde_json::json!({"type":"reject_client", "connectionId":id, "peerHostId":peer_host_id});
                    if !matches!(
                        timeout(
                            CONNECT_TIMEOUT,
                            control.send(Message::text(reject.to_string()))
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        return HostState::Reconnecting;
                    }
                    continue;
                }
            }
            active.insert(id.clone());
            let endpoint = Arc::clone(endpoint);
            let host_id = host_id.to_owned();
            tunnels.spawn(async move {
                let _ = async {
                    let socket = endpoint.connect(role, &host_id, &id).await?;
                    let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(local)).await??;
                    let _tunnel = Tunnel::register(&stream)?;
                    bridge(stream, socket).await
                }
                .await;
                id
            });
        }
    }
}

async fn bridge(local: TcpStream, remote: RelaySocket) -> Result<()> {
    let (mut reader, mut writer) = local.into_split();
    let (mut outgoing, mut incoming) = remote.split();
    let upload = async {
        let mut buffer = [0; TLS_CHUNK];
        loop {
            let length = reader.read(&mut buffer).await?;
            // An empty binary frame conveys TCP FIN. The other direction can
            // finish delivering its own bytes independently.
            outgoing
                .send(Message::Binary(buffer[..length].to_vec().into()))
                .await?;
            if length == 0 {
                return Ok::<_, anyhow::Error>(());
            }
        }
    };
    let download = async {
        while let Some(frame) = incoming.next().await {
            match frame? {
                Message::Binary(bytes) if bytes.is_empty() => {
                    writer.shutdown().await?;
                    return Ok(());
                }
                Message::Binary(bytes) if bytes.len() <= TLS_CHUNK => {
                    writer.write_all(&bytes).await?
                }
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(_) => break,
                _ => bail!("invalid Relay TLS frame"),
            }
        }
        bail!("Relay closed the TLS tunnel")
    };
    tokio::try_join!(upload, download)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        extract::ws::{CloseFrame, Message as ServerMessage, WebSocketUpgrade},
        response::IntoResponse,
        routing::get,
    };
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ring::signature::{ED25519, UnparsedPublicKey};

    fn metadata() -> Result<DeviceMetadata> {
        Ok(DeviceMetadata {
            name: "My 工作站".into(),
            certificate: rcgen::generate_simple_self_signed(vec!["localhost".into()])?
                .cert
                .pem(),
        })
    }

    fn verify_host_proof(headers: &HeaderMap, host_id: &str, binding: &str) -> Result<()> {
        let key = STANDARD.decode(headers["x-vanora-host-key"].as_bytes())?;
        assert_eq!(HEXLOWER.encode(digest(&SHA256, &key).as_ref()), host_id);
        let signature = STANDARD.decode(headers["x-vanora-host-signature"].as_bytes())?;
        let timestamp = headers["x-vanora-host-timestamp"].to_str()?;
        let nonce = headers["x-vanora-host-nonce"].to_str()?;
        let transcript =
            format!("vanora-relay-host-v1\n{host_id}\n{binding}\n{timestamp}\n{nonce}");
        UnparsedPublicKey::new(&ED25519, key)
            .verify(transcript.as_bytes(), &signature)
            .map_err(|_| anyhow::anyhow!("incorrect host proof"))
    }

    #[tokio::test]
    async fn only_oauth_control_binds_metadata_and_ack_uses_its_own_proof() -> Result<()> {
        let identity = RelayHostIdentity::from_seed([7; 32]);
        let host_id = identity.host_id()?;
        let metadata = metadata()?;
        let endpoint = Endpoint::new(&RelaySettings::official()?, &identity.seed(), || {
            Box::pin(async { Ok("account".into()) })
        })?;
        let request = endpoint
            .request(Role::Control(&metadata), &host_id, "")
            .await?;
        assert_eq!(request.uri().path(), "/ws");
        assert_eq!(
            request.uri().query().unwrap(),
            format!("role=server&hostId={host_id}")
        );
        let headers = request.headers();
        let header = headers["x-vanora-device"].as_bytes();
        let decoded: serde_json::Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header)?)?;
        assert_eq!(decoded, serde_json::to_value(&metadata)?);
        let hash = HEXLOWER.encode(digest(&SHA256, header).as_ref());
        verify_host_proof(headers, &host_id, &format!("device-v1-{hash}"))?;
        assert!(verify_host_proof(headers, &host_id, "").is_err());

        for role in [Role::Host, Role::PairingHost] {
            let tunnel = endpoint.request(role, &host_id, "tunnel-1").await?;
            assert!(!tunnel.headers().contains_key("x-vanora-device"));
            verify_host_proof(tunnel.headers(), &host_id, "tunnel-1")?;
        }
        let invite = signing_key(&[9; 32])?;
        for role in [Role::Peer, Role::PairingPeer(&invite)] {
            let request = endpoint.request(role, &host_id, "").await?;
            assert!(!request.headers().contains_key("x-vanora-device"));
            assert!(request.headers().contains_key("x-vanora-client-signature"));
            assert_eq!(
                request.headers().contains_key("x-vanora-invite-signature"),
                matches!(role, Role::PairingPeer(_))
            );
        }
        let mut ack = HeaderMap::new();
        identity.sign_disabled(&mut ack)?;
        verify_host_proof(&ack, &host_id, "remote-disabled-v1")?;
        assert!(verify_host_proof(&ack, &host_id, "").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn static_control_omits_metadata_and_account_credentials() -> Result<()> {
        let settings = RelaySettings::new("ws://127.0.0.1:8123/custom", "s".repeat(32))?;
        let endpoint = Endpoint::new(&settings, &[5; 32], || panic!("unexpected OAuth lookup"))?;
        let host_id = fingerprint(&endpoint.device);
        let request = endpoint
            .request(Role::Control(&metadata()?), &host_id, "")
            .await?;
        assert_eq!(request.uri().path(), "/custom/ws");
        assert!(!request.headers().contains_key("x-vanora-device"));
        assert!(!request.uri().query().unwrap().contains("connectionId"));
        verify_host_proof(request.headers(), &host_id, "")
    }

    async fn local_host(app: Router, account: bool) -> Result<(RelayHost, Task)> {
        local_host_with_login(app, account, || Box::pin(async { Ok("account".into()) })).await
    }

    async fn local_host_with_login(
        app: Router,
        account: bool,
        resolve: RelayAccountToken,
    ) -> Result<(RelayHost, Task)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let url = format!("ws://{address}");
        let settings = if account {
            RelaySettings::official()?
        } else {
            RelaySettings::new(&url, "s".repeat(32))?
        };
        let mut endpoint = Endpoint::new(&settings, &[2; 32], resolve)?;
        endpoint.url = Url::parse(&url)?;
        endpoint.connector = None;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let task = Task(server.abort_handle());
        let host = RelayHost::start_on(
            settings,
            endpoint,
            metadata()?,
            address,
            Arc::new(|_| false),
        )
        .await?;
        Ok((host, task))
    }

    #[tokio::test]
    async fn only_a_valid_oauth_resume_challenge_retries_once() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let valid = "0123456789abcdef0123456789abcdef";
        for (account, challenge, expected) in [
            (true, valid, 2),
            (false, valid, 1),
            (true, "short", 1),
            (true, "0123456789ABCDEF0123456789ABCDEF", 1),
        ] {
            let attempts = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&attempts);
            let app = Router::new().route(
                "/ws",
                get(move |headers: HeaderMap| {
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    async move {
                        assert_eq!(
                            headers.get(RESUME).map(|value| value.as_bytes()),
                            (attempt == 1).then_some(valid.as_bytes())
                        );
                        (StatusCode::CONFLICT, [(RESUME, challenge)])
                    }
                }),
            );
            assert!(local_host(app, account).await.is_err());
            assert_eq!(attempts.load(Ordering::SeqCst), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_explicit_account_handshake_denials_disable_remote() -> Result<()> {
        for (account, status, marker, disabled) in [
            (true, StatusCode::FORBIDDEN, "1", true),
            (false, StatusCode::FORBIDDEN, "1", false),
            (true, StatusCode::FORBIDDEN, "0", false),
            (true, StatusCode::UNAUTHORIZED, "1", false),
        ] {
            let app = Router::new().route(
                "/ws",
                get(move || async move { (status, [("x-vanora-remote-disabled", marker)]) }),
            );
            let error = local_host(app, account)
                .await
                .err()
                .context("expected handshake rejection")?;
            assert_eq!(error.is::<RelayRemoteDisabled>(), disabled, "{error:#}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn account_policy_close_stops_reconnecting_and_wakes_late_waiters() -> Result<()> {
        let app = Router::new().route(
            "/ws",
            get(|upgrade: WebSocketUpgrade| async move {
                upgrade
                    .protocols([SUBPROTOCOL])
                    .on_upgrade(|mut socket| async move {
                        let _ = socket
                            .send(ServerMessage::Close(Some(CloseFrame {
                                code: 1008,
                                reason: "Remote disabled".into(),
                            })))
                            .await;
                        let _ = socket.recv().await;
                    })
            }),
        );
        let (host, _server) = local_host(app, true).await?;
        timeout(Duration::from_secs(3), host.disabled_signal()).await??;
        host.wait_disabled().await?;
        assert!(
            host.wait_ready()
                .await
                .unwrap_err()
                .is::<RelayRemoteDisabled>()
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_relogin_keeps_last_control_login_for_detached_ack() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static LOGINS: AtomicUsize = AtomicUsize::new(0);
        let app = Router::new().route(
            "/ws",
            get(|headers: HeaderMap, upgrade: WebSocketUpgrade| async move {
                if headers[AUTHORIZATION] == "Bearer account-0" {
                    return upgrade
                        .protocols([SUBPROTOCOL])
                        .on_upgrade(|mut socket| async move {
                            let _ = socket.send(ServerMessage::Close(None)).await;
                        });
                }
                (StatusCode::FORBIDDEN, [("x-vanora-remote-disabled", "1")]).into_response()
            }),
        );
        let (host, _server) = local_host_with_login(app, true, || {
            Box::pin(async {
                let index = LOGINS.fetch_add(1, Ordering::SeqCst);
                Ok(format!("account-{index}"))
            })
        })
        .await?;
        timeout(Duration::from_secs(6), host.wait_disabled()).await??;
        let identity = RelayHostIdentity::from_seed([2; 32]);
        let host_id = identity.host_id()?;
        let request = host.disabled_request(&identity);
        let wrong_identity = host.acknowledge_disabled(&RelayHostIdentity::from_seed([3; 32]));
        drop(host);
        assert!(wrong_identity.await.is_err());
        let request = request.await?.build()?;
        assert_eq!(request.method(), reqwest::Method::POST);
        assert_eq!(request.url().path(), format!("/peers/{host_id}/disabled"));
        let login = &request.headers()[AUTHORIZATION];
        assert!(login.is_sensitive() && login == "Bearer account-0");
        verify_host_proof(request.headers(), &host_id, "remote-disabled-v1")?;
        assert_eq!(LOGINS.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn stop_aborts_control_even_when_an_invitation_keeps_the_host_alive() -> Result<()> {
        let app = Router::new().route(
            "/ws",
            get(|upgrade: WebSocketUpgrade| async move {
                upgrade
                    .protocols([SUBPROTOCOL])
                    .on_upgrade(|mut socket| async move {
                        while let Some(Ok(_)) = socket.recv().await {}
                    })
            }),
        );
        let (host, _server) = local_host(app, false).await?;
        let host = Arc::new(host);
        let invitation = Arc::clone(&host);
        let disabled = host.disabled_signal();
        let ack = host.acknowledge_disabled(&RelayHostIdentity::from_seed([2; 32]));
        host.stop();
        drop(host);
        assert!(timeout(Duration::from_secs(3), disabled).await?.is_err());
        assert!(invitation.wait_ready().await.is_err());
        assert!(ack.await.is_err());
        Ok(())
    }
}
