//! Relay WebSocket routing for opaque Core TLS streams.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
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
        protocol::{CloseFrame, WebSocketConfig, frame::coding::CloseCode},
    },
};

use super::{
    RelayAccountToken, RelaySettings,
    peers::DeviceMetadata,
    task_reports::{ActiveReports, TaskReports},
};
use crate::remote::{build_websocket_tls_config, lan_discovery::fill_random};

const SUBPROTOCOL: &str = crate::protocol::remote::RELAY_WEBSOCKET_SUBPROTOCOL;
const TLS_CHUNK: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE: Duration = Duration::from_secs(20);
const SILENCE: Duration = Duration::from_secs(60);
/// Idle Host Data sockets kept open ahead of demand. A phone opens its HTTP
/// connection and its session stream back to back, so two cover one device
/// while replacements dial in the background.
const STANDBY_TARGET: usize = 2;
const STANDBY_RETRY: Duration = Duration::from_secs(2);
const STANDBY_RETRY_MAX: Duration = Duration::from_secs(60);
/// The Host Proof binding of a standby socket, which has no connection ID yet.
const STANDBY_BINDING: &str = "standby-v1";
const RESUME: &str = "x-vanora-device-resume";
type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type DeviceAllowlist = Arc<dyn Fn(&str) -> bool + Send + Sync>;

type TunnelKey = (SocketAddr, SocketAddr);
type Tunnels = HashMap<TunnelKey, (TunnelKind, Arc<Notify>)>;
static TUNNELS: LazyLock<Mutex<Tunnels>> = LazyLock::new(Mutex::default);

fn tunnels() -> MutexGuard<'static, Tunnels> {
    TUNNELS.lock().unwrap_or_else(|error| error.into_inner())
}

/// What opened a loopback connection to the Core on a remote client's behalf.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum TunnelKind {
    /// A paired or same-account client, through Relay.
    Relay,
    /// A device that is pairing through Relay and has no access yet.
    RelayPairing,
    /// A stream of a direct P2P connection.
    Peer,
}

pub(crate) struct Tunnel(TunnelKey);

impl Tunnel {
    pub(crate) fn register(stream: &TcpStream, kind: TunnelKind) -> Result<Self> {
        let key = (stream.peer_addr()?, stream.local_addr()?);
        tunnels().insert(key, (kind, Arc::default()));
        Ok(Self(key))
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        if let Some((_, finished)) = tunnels().remove(&self.0) {
            finished.notify_one();
        }
    }
}

pub(crate) fn tunnel_finished(local: SocketAddr, peer: SocketAddr) -> Option<Arc<Notify>> {
    tunnels()
        .get(&(local, peer))
        .map(|(_, finished)| Arc::clone(finished))
}

/// Whether a client reaches the Core listening on `local` through Relay now.
pub(crate) fn relay_carries_client(local: SocketAddr) -> bool {
    tunnels()
        .iter()
        .any(|((core, _), (kind, _))| *core == local && *kind == TunnelKind::Relay)
}

use crate::runtime::storage::state::StoredRelayIdentity;

#[derive(Clone, Deserialize, Serialize)]
#[serde(transparent)]
pub struct RelayHostIdentity(StoredRelayIdentity);

impl RelayHostIdentity {
    pub fn generate() -> Result<Self> {
        Ok(Self::from_seed(random_bytes()?))
    }

    pub fn from_seed(device_seed: [u8; 32]) -> Self {
        Self(StoredRelayIdentity { device_seed })
    }

    pub(crate) fn seed(&self) -> [u8; 32] {
        self.0.device_seed
    }

    pub(crate) fn host_id(&self) -> Result<String> {
        Ok(fingerprint(&signing_key(&self.0.device_seed)?))
    }

    pub(super) fn sign_disabled(&self, headers: &mut HeaderMap) -> Result<()> {
        let key = signing_key(&self.0.device_seed)?;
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
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn start(
        settings: RelaySettings,
        identity: RelayHostIdentity,
        local: SocketAddr,
        resolve_account_token: RelayAccountToken,
        allow_device: DeviceAllowlist,
        name: String,
        certificate: String,
        reports: Arc<TaskReports>,
    ) -> Result<Self> {
        let endpoint = Endpoint::new(&settings, &identity.seed(), resolve_account_token)?;
        let metadata = DeviceMetadata { name, certificate };
        Self::start_on(settings, endpoint, metadata, local, allow_device, reports).await
    }

    async fn start_on(
        settings: RelaySettings,
        endpoint: Endpoint,
        metadata: DeviceMetadata,
        local: SocketAddr,
        allow_device: DeviceAllowlist,
        reports: Arc<TaskReports>,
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
        // Only an account route has other devices to notify. The guard lives
        // in the task, so stopping the host stops taking reports.
        let active = matches!(endpoint.authorization, Authorization::Account(_))
            .then(|| reports.activate(&host_id));
        let task = tokio::spawn(async move {
            let reports = active.as_ref().map(ActiveReports::reports);
            loop {
                let next = serve_control(
                    &endpoint,
                    &host_id,
                    local,
                    control,
                    &mut registration_rx,
                    &allow_device,
                    reports,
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

    /// Whether Relay holds this host's Control connection now.
    pub(crate) fn connected(&self) -> bool {
        // The task owns the receiver, so a stopped host has closed it.
        !self.registrations.is_closed() && self.status.borrow().state == HostState::Ready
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
        if let Ok(stream) = timeout(CONNECT_TIMEOUT, accept(&listener)).await {
            let _ = bridge(stream, remote).await;
        }
    });
    Ok((address, Task(task.abort_handle())))
}

/// The next connection to `listener`. An accept can fail while the process has
/// no free file descriptor, which passes, so the listener goes on after it.
async fn accept(listener: &TcpListener) -> TcpStream {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => return stream,
            Err(_) => sleep(Duration::from_millis(100)).await,
        }
    }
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
                local = accept(&listener), if tunnels.len() < MAX_CONNECTIONS => {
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
    /// A Host Data socket opened before any client needs it.
    Standby,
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
        let (wire_role, purpose, mode) = match role {
            Role::Control(_) | Role::Host => ("server", "ws:server", None),
            Role::Standby => ("server", "ws:server", Some("standby")),
            Role::Peer => ("client", "ws:client", None),
            Role::PairingHost => ("server", "ws:server:pair", Some("pair")),
            Role::PairingPeer(_) => ("client", "ws:client:pair", Some("pair")),
        };
        url.query_pairs_mut()
            .append_pair("role", wire_role)
            .append_pair("hostId", host_id);
        if let Some(mode) = mode {
            url.query_pairs_mut().append_pair("mode", mode);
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
            Role::Standby => host_proof(headers, &self.device, host_id, STANDBY_BINDING)?,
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
    #[serde(rename = "report_accepted")]
    TaskAccepted { id: String },
    #[serde(rename = "report_rejected")]
    TaskRejected {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        code: String,
    },
    /// Sent on a standby socket, never on Control, once it serves a client.
    Bound {
        #[serde(rename = "peerHostId")]
        peer_host_id: Option<String>,
    },
    #[serde(other)]
    Other,
}

/// Counts standby sockets that are dialing or waiting for a client.
#[derive(Default)]
struct StandbyPool {
    idle: AtomicUsize,
    bound: Notify,
}

/// One idle slot in the pool. Dropping it frees the slot on any exit path.
struct IdleStandby(Arc<StandbyPool>);

impl IdleStandby {
    fn reserve(pool: &Arc<StandbyPool>) -> Self {
        pool.idle.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(pool))
    }

    /// The socket now serves a client, so the pool wants a replacement.
    fn bound(self) {
        let pool = Arc::clone(&self.0);
        drop(self);
        pool.bound.notify_one();
    }
}

impl Drop for IdleStandby {
    fn drop(&mut self) {
        self.0.idle.fetch_sub(1, Ordering::Relaxed);
    }
}

/// How a tunnel task ended, so Control can release what it held.
enum Finished {
    /// A Host Data socket dialed for one announced client.
    Dialed(String),
    Standby(StandbyEnd),
}

enum StandbyEnd {
    Served,
    /// Closed before any client arrived. Control retries after a delay.
    Idle,
    /// This Relay rejects the mode. Control dials per client instead.
    Unsupported,
}

fn rejected_with(error: &anyhow::Error, status: StatusCode) -> bool {
    matches!(
        error.downcast_ref::<WebSocketError>(),
        Some(WebSocketError::Http(response)) if response.status() == status
    )
}

/// Hold one Host Data socket open until Relay binds it to a client, then carry
/// that client's TLS stream. The client skips the wait for a fresh host dial.
async fn standby_tunnel(
    endpoint: Arc<Endpoint>,
    host_id: String,
    local: SocketAddr,
    allow_device: DeviceAllowlist,
    slot: IdleStandby,
) -> StandbyEnd {
    let mut socket = match endpoint.connect(Role::Standby, &host_id, "").await {
        Ok(socket) => socket,
        // A Relay that predates standby sockets answers the unknown mode with 400.
        Err(error) if rejected_with(&error, StatusCode::BAD_REQUEST) => {
            return StandbyEnd::Unsupported;
        }
        Err(_) => return StandbyEnd::Idle,
    };
    let mut keepalive = interval(KEEPALIVE);
    let mut silence = Box::pin(sleep(SILENCE));
    let peer = loop {
        let incoming = tokio::select! {
            _ = &mut silence => return StandbyEnd::Idle,
            _ = keepalive.tick() => {
                let ping = socket.send(Message::Ping(Default::default()));
                if !matches!(timeout(CONNECT_TIMEOUT, ping).await, Ok(Ok(()))) {
                    return StandbyEnd::Idle;
                }
                continue;
            }
            incoming = socket.next() => incoming,
        };
        silence
            .as_mut()
            .reset(tokio::time::Instant::now() + SILENCE);
        match incoming {
            Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                Ok(Control::Bound { peer_host_id }) => break peer_host_id,
                _ => return StandbyEnd::Idle,
            },
            Some(Ok(Message::Ping(_))) => {
                if !matches!(timeout(CONNECT_TIMEOUT, socket.flush()).await, Ok(Ok(()))) {
                    return StandbyEnd::Idle;
                }
            }
            Some(Ok(Message::Pong(_))) => {}
            _ => return StandbyEnd::Idle,
        }
    };
    slot.bound();
    // Relay gives a bound socket only a few seconds to show that its host is
    // still awake. The client's first bytes may take longer than that.
    let alive = socket.send(Message::Pong(Default::default()));
    if !matches!(timeout(CONNECT_TIMEOUT, alive).await, Ok(Ok(()))) {
        return StandbyEnd::Served;
    }
    let permitted =
        tokio::task::spawn_blocking(move || peer.is_some_and(|peer| allow_device(&peer)))
            .await
            .unwrap_or(false);
    if !permitted {
        // Relay reports a policy close on a bound socket as a declined client.
        let decline = CloseFrame {
            code: CloseCode::Policy,
            reason: "Host declined client".into(),
        };
        let _ = timeout(CONNECT_TIMEOUT, socket.close(Some(decline))).await;
        return StandbyEnd::Served;
    }
    let _ = async {
        let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(local)).await??;
        let _tunnel = Tunnel::register(&stream, TunnelKind::Relay)?;
        bridge(stream, socket).await
    }
    .await;
    StandbyEnd::Served
}

async fn serve_control(
    endpoint: &Arc<Endpoint>,
    host_id: &str,
    local: SocketAddr,
    mut control: RelaySocket,
    registrations: &mut mpsc::Receiver<InviteRegistration>,
    allow_device: &DeviceAllowlist,
    reports: Option<&TaskReports>,
) -> HostState {
    // Relay remembers accepted reports, so a report it took just before the
    // previous connection dropped is safe to send again.
    if let Some(reports) = reports {
        reports.reconnected();
    }
    if !send_reports(&mut control, reports, host_id).await {
        return HostState::Reconnecting;
    }
    let mut keepalive = interval(KEEPALIVE);
    let mut silence = Box::pin(sleep(SILENCE));
    let mut active = HashSet::new();
    let mut tunnels = JoinSet::new();
    let mut registration: Option<InviteRegistration> = None;
    let mut registration_timeout = Box::pin(sleep(CONNECT_TIMEOUT));
    // Standby sockets live and die with this Control connection. Relay closes
    // the idle ones when Control drops, and dropping `tunnels` ends the rest.
    let standby = Arc::new(StandbyPool::default());
    let mut standby_asked = false;
    let mut standby_wanted = false;
    let mut standby_retry = STANDBY_RETRY;
    let mut standby_due = Box::pin(sleep(Duration::ZERO));
    loop {
        let incoming = tokio::select! {
            _ = &mut silence => return HostState::Reconnecting,
            _ = &mut registration_timeout, if registration.is_some() => return HostState::Reconnecting,
            _ = &mut standby_due, if standby_wanted
                && standby.idle.load(Ordering::Relaxed) < STANDBY_TARGET
                && tunnels.len() < MAX_CONNECTIONS =>
            {
                tunnels.spawn({
                    let tunnel = standby_tunnel(
                        Arc::clone(endpoint),
                        host_id.to_owned(),
                        local,
                        Arc::clone(allow_device),
                        IdleStandby::reserve(&standby),
                    );
                    async move { Finished::Standby(tunnel.await) }
                });
                // The guard above stops the refill once the pool is full.
                standby_due.as_mut().reset(tokio::time::Instant::now());
                continue;
            }
            _ = standby.bound.notified() => {
                standby_retry = STANDBY_RETRY;
                standby_due.as_mut().reset(tokio::time::Instant::now());
                continue;
            }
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
            () = reports_queued(reports) => {
                if !send_reports(&mut control, reports, host_id).await {
                    return HostState::Reconnecting;
                }
                continue;
            }
            Some(Ok(finished)) = tunnels.join_next(), if !tunnels.is_empty() => {
                match finished {
                    Finished::Dialed(id) => {
                        active.remove(&id);
                    }
                    Finished::Standby(StandbyEnd::Served) => {}
                    Finished::Standby(StandbyEnd::Idle) => {
                        standby_due
                            .as_mut()
                            .reset(tokio::time::Instant::now() + standby_retry);
                        standby_retry = (standby_retry * 2).min(STANDBY_RETRY_MAX);
                    }
                    Finished::Standby(StandbyEnd::Unsupported) => standby_wanted = false,
                }
                continue;
            }
            incoming = control.next() => incoming,
        };
        silence
            .as_mut()
            .reset(tokio::time::Instant::now() + SILENCE);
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
                Ok(Control::Sync { ids, mut peers }) => {
                    // Relay sends `sync` once it has attached this Control
                    // socket. A standby socket opened earlier would find no host.
                    standby_wanted |= !standby_asked;
                    standby_asked = true;
                    ids.into_iter()
                        .map(|id| {
                            let peer = peers.remove(&id);
                            (id, Role::Host, peer)
                        })
                        .collect()
                }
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
                Ok(Control::TaskRejected { id: Some(id), code }) if code == "rate_limited" => {
                    if let Some(reports) = reports {
                        reports.postponed(&id);
                    }
                    continue;
                }
                // Any other refusal would come again, so that report is
                // dropped too.
                Ok(Control::TaskAccepted { id } | Control::TaskRejected { id: Some(id), .. }) => {
                    if let Some(reports) = reports {
                        reports.settled(&id);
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
            // Idle standby sockets are spare capacity. Only tunnels that carry
            // a client count against the limit, whichever way they were opened.
            let serving = tunnels.len() - standby.idle.load(Ordering::Relaxed).min(tunnels.len());
            if id.is_empty() || serving >= MAX_CONNECTIONS || active.contains(&id) {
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
            let kind = if matches!(role, Role::PairingHost) {
                TunnelKind::RelayPairing
            } else {
                TunnelKind::Relay
            };
            tunnels.spawn(async move {
                let _ = async {
                    let socket = endpoint.connect(role, &host_id, &id).await?;
                    let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(local)).await??;
                    let _tunnel = Tunnel::register(&stream, kind)?;
                    bridge(stream, socket).await
                }
                .await;
                Finished::Dialed(id)
            });
        }
    }
}

async fn reports_queued(reports: Option<&TaskReports>) {
    match reports {
        Some(reports) => reports.queued().await,
        None => std::future::pending().await,
    }
}

/// Send every report Relay has not seen on this connection.
async fn send_reports(
    control: &mut RelaySocket,
    reports: Option<&TaskReports>,
    host_id: &str,
) -> bool {
    let Some(reports) = reports else {
        return true;
    };
    for (id, report) in reports.unsent() {
        let command = reports.command(host_id, &id, &report).await;
        let send = control.send(Message::text(command.to_string()));
        if !matches!(timeout(CONNECT_TIMEOUT, send).await, Ok(Ok(()))) {
            return false;
        }
    }
    true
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
        local_host_serving(
            app,
            account,
            resolve,
            None,
            Arc::new(|_| false),
            Arc::default(),
        )
        .await
    }

    async fn local_host_serving(
        app: Router,
        account: bool,
        resolve: RelayAccountToken,
        core: Option<SocketAddr>,
        allow_device: DeviceAllowlist,
        reports: Arc<TaskReports>,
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
            core.unwrap_or(address),
            allow_device,
            reports,
        )
        .await?;
        Ok((host, task))
    }

    // A report stays queued until Relay accepts it. One sent just before the
    // connection dropped goes out again on the next one, sealed for the
    // account's devices, and so does one that the rate limit refused, on the
    // same connection. An accepted report is not sent again.
    #[tokio::test]
    async fn account_control_resends_task_reports_until_relay_accepts_them() -> Result<()> {
        use crate::remote::relay::{InputRequestKind, InputRequestReport, TaskCompletionReport};
        use crate::runtime::{TaskCompletionOutcome, TaskCompletionSummary};
        use ring::aead;

        // Known-answer values computed independently with Node's crypto module.
        assert_eq!(
            super::super::task_reports::report_id(
                &"a".repeat(64),
                "6a1f1f0e-8c1e-4a5e-9a51-0d1d6a2f3b4c",
                "0f4c3a3e-1b2d-4c5e-8f6a-7b8c9d0e1f2a",
            ),
            "242903860a7bc0dce16b6ec469057db9"
        );
        assert_eq!(
            super::super::task_reports::input_request_id(
                &"a".repeat(64),
                "6a1f1f0e-8c1e-4a5e-9a51-0d1d6a2f3b4c",
                4_503_599_627_370_497,
            ),
            "7251e31622c4d5505219fb482f381554"
        );
        let derived_key =
            HEXLOWER.decode(b"2d633f26a78568e74704603b596b21cb9b64e8d916d5039f11d9f0795d09fe27")?;

        let (commands_tx, mut commands) = mpsc::unbounded_channel::<(usize, serde_json::Value)>();
        let connections = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/ws",
            get(move |upgrade: WebSocketUpgrade| {
                let commands_tx = commands_tx.clone();
                let connections = Arc::clone(&connections);
                async move {
                    upgrade
                        .protocols([SUBPROTOCOL])
                        .on_upgrade(move |mut socket| async move {
                            let connection = connections.fetch_add(1, Ordering::SeqCst);
                            let sync = r#"{"type":"sync","connectionIds":[]}"#;
                            let _ = socket.send(ServerMessage::Text(sync.into())).await;
                            let mut answered = 0;
                            while let Some(Ok(message)) = socket.recv().await {
                                let ServerMessage::Text(text) = message else {
                                    continue;
                                };
                                let command: serde_json::Value =
                                    serde_json::from_str(&text).expect("Control commands are JSON");
                                // The rate limit refuses the second report once.
                                let answer = if answered == 1 {
                                    serde_json::json!({
                                        "type": "report_rejected", "id": command["id"],
                                        "code": "rate_limited", "message": "Too many task reports",
                                    })
                                } else {
                                    serde_json::json!({
                                        "type": "report_accepted", "id": command["id"],
                                    })
                                };
                                let _ = commands_tx.send((connection, command));
                                // The first connection drops before it answers.
                                if connection == 0 {
                                    return;
                                }
                                answered += 1;
                                let _ = socket
                                    .send(ServerMessage::Text(answer.to_string().into()))
                                    .await;
                            }
                        })
                }
            }),
        );
        let reports = Arc::new(TaskReports::new(|| Some([7; 32])));
        let (host, _server) = local_host_serving(
            app,
            true,
            || Box::pin(async { Ok("account".into()) }),
            None,
            Arc::new(|_| false),
            Arc::clone(&reports),
        )
        .await?;
        let report = |run_id: &str| TaskCompletionReport {
            session_id: "6a1f1f0e-8c1e-4a5e-9a51-0d1d6a2f3b4c".into(),
            run_id: run_id.into(),
            outcome: TaskCompletionOutcome::Incomplete,
            summary: TaskCompletionSummary {
                task: Some("Summarize the README".into()),
                result: None,
            },
            session_name: Some("Docs".into()),
        };
        reports.submit(report("run-1"));
        let (connection, sent) = commands.recv().await.context("first report")?;
        assert_eq!(connection, 0);
        let (connection, resent) = commands.recv().await.context("resent report")?;
        assert_eq!(connection, 1);
        assert_eq!(resent["type"], "task_completed");
        assert_eq!(resent["id"], sent["id"]);
        assert_eq!(resent["sessionId"], "6a1f1f0e-8c1e-4a5e-9a51-0d1d6a2f3b4c");
        assert_eq!(resent["outcome"], "incomplete");

        let id = resent["id"].as_str().context("report ID")?;
        let mut sealed = URL_SAFE_NO_PAD.decode(resent["sealed"].as_str().context("sealed")?)?;
        let (nonce, ciphertext) = sealed.split_at_mut(aead::NONCE_LEN);
        let key = aead::LessSafeKey::new(
            aead::UnboundKey::new(&aead::AES_256_GCM, &derived_key)
                .map_err(|_| anyhow::anyhow!("derived key"))?,
        );
        let aad = format!("vanora-task-notification-v1\n{}\n{id}", host.route.host_id);
        let plaintext = key
            .open_in_place(
                aead::Nonce::try_assume_unique_for_key(nonce)
                    .map_err(|_| anyhow::anyhow!("nonce"))?,
                aead::Aad::from(aad.as_bytes()),
                ciphertext,
            )
            .map_err(|_| anyhow::anyhow!("open the sealed report"))?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(plaintext)?,
            serde_json::json!({"task": "Summarize the README", "session": "Docs"})
        );

        reports.submit(report("run-2"));
        let (connection, next) = commands.recv().await.context("second report")?;
        assert_eq!(connection, 1);
        assert_ne!(next["id"], sent["id"]);
        let (connection, repeated) = timeout(Duration::from_secs(20), commands.recv())
            .await?
            .context("postponed report")?;
        assert_eq!((connection, &repeated["id"]), (1, &next["id"]));

        // A waiting question goes out on the same queue with its own type.
        reports.submit(InputRequestReport {
            session_id: "6a1f1f0e-8c1e-4a5e-9a51-0d1d6a2f3b4c".into(),
            interaction_id: 4_503_599_627_370_497,
            kind: InputRequestKind::Question,
            request: Some("Which database should I use?".into()),
            session_name: None,
        });
        let (_, question) = commands.recv().await.context("input request")?;
        assert_eq!(
            (&question["type"], &question["kind"], &question["id"]),
            (
                &serde_json::json!("input_required"),
                &serde_json::json!("question"),
                &serde_json::json!(super::super::task_reports::input_request_id(
                    &host.route.host_id,
                    "6a1f1f0e-8c1e-4a5e-9a51-0d1d6a2f3b4c",
                    4_503_599_627_370_497,
                )),
            )
        );
        assert!(question.get("outcome").is_none());
        Ok(())
    }

    // The standby pool replaces the per-client host dial. This drives it
    // through a Relay that only ever binds standby sockets, so a tunnel that
    // reaches Core proves the host served it without a `connected` on Control.
    #[tokio::test]
    async fn standby_sockets_carry_bound_clients_and_decline_unknown_devices() -> Result<()> {
        use axum::extract::{Query, ws::WebSocket};

        let core = TcpListener::bind("127.0.0.1:0").await?;
        let (sockets, mut standby) = mpsc::unbounded_channel::<(WebSocket, HeaderMap)>();
        let app = Router::new().route(
            "/ws",
            get(
                move |Query(query): Query<HashMap<String, String>>,
                      headers: HeaderMap,
                      upgrade: WebSocketUpgrade| {
                    let sockets = sockets.clone();
                    async move {
                        upgrade
                            .protocols([SUBPROTOCOL])
                            .on_upgrade(move |mut socket| async move {
                                if query.get("mode").is_some_and(|mode| mode == "standby") {
                                    assert!(!query.contains_key("connectionId"));
                                    let _ = sockets.send((socket, headers));
                                    return;
                                }
                                let sync = r#"{"type":"sync","connectionIds":[]}"#;
                                let _ = socket.send(ServerMessage::Text(sync.into())).await;
                                while let Some(Ok(_)) = socket.recv().await {}
                            })
                    }
                },
            ),
        );
        let (_host, _server) = local_host_serving(
            app,
            false,
            || panic!("unexpected OAuth lookup"),
            Some(core.local_addr()?),
            Arc::new(|peer: &str| peer == "trusted"),
            Arc::default(),
        )
        .await?;
        let host_id = fingerprint(&signing_key(&[2; 32])?);
        let bound = |peer: &str| {
            let frame = serde_json::json!({"type":"bound","connectionId":"c1","peerHostId":peer});
            ServerMessage::Text(frame.to_string().into())
        };
        // The host keeps an idle socket alive with pings of its own.
        async fn next_frame(socket: &mut WebSocket) -> Option<ServerMessage> {
            loop {
                match socket.recv().await?.ok()? {
                    ServerMessage::Ping(_) => {}
                    frame => return Some(frame),
                }
            }
        }
        // Relay drops a bound socket whose host shows no sign of life, so the
        // host has to confirm before it does anything slower.
        async fn confirmed(socket: &mut WebSocket) -> bool {
            matches!(next_frame(socket).await, Some(ServerMessage::Pong(_)))
        }

        let (mut trusted, headers) = standby.recv().await.context("first standby socket")?;
        verify_host_proof(&headers, &host_id, STANDBY_BINDING)?;
        let (mut stranger, _) = standby.recv().await.context("second standby socket")?;

        trusted.send(bound("trusted")).await?;
        assert!(confirmed(&mut trusted).await);
        let (mut stream, _) = core.accept().await?;
        trusted
            .send(ServerMessage::Binary(b"hello".to_vec().into()))
            .await?;
        let mut received = [0; 5];
        stream.read_exact(&mut received).await?;
        assert_eq!(&received, b"hello");
        stream.write_all(b"reply").await?;
        assert_eq!(
            next_frame(&mut trusted).await,
            Some(ServerMessage::Binary(b"reply".to_vec().into()))
        );
        // Serving a client frees a slot, and the host fills it again.
        standby.recv().await.context("replacement standby socket")?;

        stranger.send(bound("stranger")).await?;
        assert!(confirmed(&mut stranger).await);
        let Some(ServerMessage::Close(Some(close))) = next_frame(&mut stranger).await else {
            bail!("expected the host to decline the unknown device");
        };
        assert_eq!(close.code, 1008);
        Ok(())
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
