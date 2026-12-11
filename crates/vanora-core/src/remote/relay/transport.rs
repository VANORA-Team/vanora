//! Relay WebSocket routing for opaque Core TLS streams.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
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
    sync::{mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
    time::{interval, sleep, timeout},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::{
            HeaderMap, HeaderName, HeaderValue,
            header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL},
        },
        protocol::WebSocketConfig,
    },
};

use super::{OFFICIAL_RELAY_URL, RelayAccountToken, RelaySettings};
use crate::remote::{build_websocket_tls_config, lan_discovery::fill_random};

const SUBPROTOCOL: &str = "vanora.relay.v1";
const TLS_CHUNK: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type DeviceAllowlist = Arc<dyn Fn(&str) -> bool + Send + Sync>;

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

    pub(crate) fn host_id(&self) -> Result<String> {
        Ok(fingerprint(&signing_key(&self.device_seed)?))
    }

    pub(crate) fn sign_publication(
        &self,
        headers: &mut reqwest::header::HeaderMap,
        circle: &str,
        access_token: &str,
        body: &[u8],
    ) -> Result<()> {
        let key = signing_key(&self.device_seed)?;
        let token_hash = HEXLOWER.encode(digest(&SHA256, access_token.as_bytes()).as_ref());
        let body_hash = HEXLOWER.encode(digest(&SHA256, body).as_ref());
        let binding = format!("circle-publication-v1\n{circle}\n{token_hash}\n{body_hash}");
        let proof_id = HEXLOWER.encode(digest(&SHA256, binding.as_bytes()).as_ref());
        proof(
            headers,
            "host",
            &key,
            &["vanora-relay-host-v1", &fingerprint(&key), &proof_id],
        )
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Route {
    pub(super) relay: String,
    pub(super) host_id: String,
}

pub(crate) struct Task(AbortHandle);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The host-side transport belongs to Core and closes when Core shuts down.
pub struct RelayHost {
    pub(super) route: Route,
    settings: RelaySettings,
    ready: watch::Receiver<bool>,
    registrations: mpsc::Sender<InviteRegistration>,
    _task: Task,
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
    ) -> Result<Self> {
        let endpoint = Arc::new(Endpoint::new(
            &settings,
            &identity.device_seed,
            resolve_account_token,
        )?);
        let host_id = fingerprint(&endpoint.device);
        let mut control = endpoint.connect(Role::Host, &host_id, "").await?;
        let route = Route {
            relay: endpoint.url.to_string(),
            host_id: host_id.clone(),
        };
        let (ready_tx, ready) = watch::channel(true);
        let (registrations, mut registration_rx) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            loop {
                serve_control(
                    &endpoint,
                    &host_id,
                    local,
                    control,
                    &mut registration_rx,
                    Some(&allow_device),
                )
                .await;
                ready_tx.send_replace(false);
                loop {
                    sleep(Duration::from_secs(2)).await;
                    if let Ok(socket) = endpoint.connect(Role::Host, &host_id, "").await {
                        control = socket;
                        ready_tx.send_replace(true);
                        break;
                    }
                }
            }
        });
        Ok(Self {
            route,
            settings,
            ready,
            registrations,
            _task: Task(task.abort_handle()),
        })
    }

    pub fn uses_settings(&self, settings: &RelaySettings) -> bool {
        &self.settings == settings
    }

    pub async fn wait_ready(&self) -> Result<()> {
        let mut ready = self.ready.clone();
        timeout(CONNECT_TIMEOUT, ready.wait_for(|ready| *ready))
            .await
            .context("Relay host is reconnecting")??;
        Ok(())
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
    Shared(watch::Receiver<Option<String>>),
}

fn bearer_header(token: &str) -> Result<HeaderValue> {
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
    Host,
    Peer,
    PairingHost,
    PairingPeer(&'a Ed25519KeyPair),
}

impl Endpoint {
    fn shared(
        relay: &str,
        seed: &[u8; 32],
        ticket: watch::Receiver<Option<String>>,
    ) -> Result<Self> {
        let url = super::service_url(relay)?;
        let connector = (url.scheme() == "wss")
            .then(|| build_websocket_tls_config(&[]).map(Connector::Rustls))
            .transpose()?;
        Ok(Self {
            url,
            authorization: Authorization::Shared(ticket),
            device: signing_key(seed)?,
            connector,
        })
    }

    fn new(
        settings: &RelaySettings,
        device_seed: &[u8; 32],
        resolve_account_token: RelayAccountToken,
    ) -> Result<Self> {
        let url = super::service_url(&settings.url)?;
        let authorization = if let Some(token) = &settings.token {
            Authorization::Static(bearer_header(token)?)
        } else {
            ensure!(
                url == super::service_url(OFFICIAL_RELAY_URL)?,
                "Vanora account login requires the official Relay"
            );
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

    async fn connect(
        &self,
        role: Role<'_>,
        host_id: &str,
        connection: &str,
    ) -> Result<RelaySocket> {
        let mut url = self.url.clone();
        url.path_segments_mut()
            .expect("a Relay URL has a host")
            .pop_if_empty()
            .push("ws");
        // Relay v1 authenticates these exact role and purpose strings.
        let (wire_role, purpose, pairing) = match role {
            Role::Host => ("server", "ws:server", false),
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
            Authorization::Shared(ticket) => {
                let ticket = ticket.borrow();
                bearer_header(
                    ticket
                        .as_deref()
                        .context("no current shared-circle ticket")?,
                )?
            }
        };
        headers.insert(AUTHORIZATION, bearer);
        headers.insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(SUBPROTOCOL),
        );
        match role {
            Role::Host | Role::PairingHost => proof(
                headers,
                "host",
                &self.device,
                &["vanora-relay-host-v1", host_id, connection],
            )?,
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

pub(crate) fn shared_host(
    relay: &str,
    identity: &RelayHostIdentity,
    mut ticket: watch::Receiver<Option<String>>,
    local: SocketAddr,
) -> Result<Task> {
    let endpoint = Arc::new(Endpoint::shared(
        relay,
        &identity.device_seed,
        ticket.clone(),
    )?);
    let host_id = identity.host_id()?;
    let task = tokio::spawn(async move {
        let (_registrations, mut receiver) = mpsc::channel(1);
        loop {
            if ticket.wait_for(Option::is_some).await.is_err() {
                return;
            }
            if let Ok(control) = endpoint.connect(Role::Host, &host_id, "").await {
                serve_control(&endpoint, &host_id, local, control, &mut receiver, None).await;
            }
            sleep(Duration::from_secs(2)).await;
        }
    });
    Ok(Task(task.abort_handle()))
}

pub(super) async fn shared_client(
    relay: &str,
    host_id: &str,
    ticket: String,
) -> Result<(SocketAddr, Task)> {
    validate_host_id(host_id)?;
    let (_ticket, receiver) = watch::channel(Some(ticket));
    let endpoint = Arc::new(Endpoint::shared(relay, &random_bytes()?, receiver)?);
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let host_id = host_id.to_owned();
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
                        let socket = endpoint.connect(Role::Client, &host_id, "").await?;
                        bridge(local, socket).await
                    });
                }
            }
        }
    });
    Ok((address, Task(task.abort_handle())))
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
    allow_device: Option<&DeviceAllowlist>,
) {
    let mut keepalive = interval(Duration::from_secs(20));
    let mut silence = Box::pin(sleep(Duration::from_secs(60)));
    let mut active = HashSet::new();
    let mut tunnels = JoinSet::new();
    let mut registration: Option<InviteRegistration> = None;
    let mut registration_timeout = Box::pin(sleep(CONNECT_TIMEOUT));
    loop {
        let incoming = tokio::select! {
            _ = &mut silence => return,
            _ = &mut registration_timeout, if registration.is_some() => return,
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
                    return;
                }
                registration_timeout.as_mut().reset(tokio::time::Instant::now() + CONNECT_TIMEOUT);
                registration = Some(request);
                continue;
            }
            _ = keepalive.tick() => {
                if !matches!(timeout(CONNECT_TIMEOUT, control.send(Message::Ping(Default::default()))).await, Ok(Ok(()))) {
                    return;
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
                }) if mode == "pair" && allow_device.is_some() => {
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
                    return;
                }
                continue;
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
            _ => continue,
        };
        for (id, role, peer_host_id) in ids {
            if id.is_empty() || active.len() >= MAX_CONNECTIONS || active.contains(&id) {
                continue;
            }
            if let (Role::Host, Some(allow)) = (role, allow_device) {
                let allow = Arc::clone(allow);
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
                        return;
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
