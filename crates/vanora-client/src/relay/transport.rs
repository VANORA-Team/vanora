//! Relay WebSocket routing for opaque Core TLS streams.

use std::{
    collections::HashSet,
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
    hkdf,
    signature::{Ed25519KeyPair, KeyPair as _},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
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
use crate::{build_websocket_tls_config, lan_discovery::fill_random};

const SUBPROTOCOL: &str = "vanora.relay.v1";
const TLS_CHUNK: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone, Deserialize, Serialize)]
pub struct RelayHostIdentity {
    device_seed: [u8; 32],
    circle_seed: [u8; 32],
}

impl RelayHostIdentity {
    pub fn generate() -> Result<Self> {
        Ok(Self {
            device_seed: random_bytes()?,
            circle_seed: random_bytes()?,
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Route {
    pub(super) relay: String,
    pub(super) host_id: String,
    circle_seed: [u8; 32],
}

pub(super) struct Task(AbortHandle);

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
    _task: Task,
}

impl RelayHost {
    pub async fn start(
        settings: RelaySettings,
        identity: RelayHostIdentity,
        local: SocketAddr,
        resolve_account_token: RelayAccountToken,
    ) -> Result<Self> {
        let endpoint = Arc::new(Endpoint::new(
            &settings,
            &identity.device_seed,
            &identity.circle_seed,
            resolve_account_token,
        )?);
        let host_id = fingerprint(&endpoint.device);
        let mut control = endpoint.connect(Role::Host, &host_id, "").await?;
        let route = Route {
            relay: endpoint.url.to_string(),
            host_id: host_id.clone(),
            circle_seed: identity.circle_seed,
        };
        let (ready_tx, ready) = watch::channel(true);
        let task = tokio::spawn(async move {
            loop {
                serve_control(&endpoint, &host_id, local, control).await;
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
}

pub(super) fn client_listener(
    route: &Route,
    settings: &RelaySettings,
    seed: &[u8; 32],
    resolve_account_token: RelayAccountToken,
) -> Result<(SocketAddr, Task)> {
    validate_host_id(&route.host_id)?;
    let endpoint = Arc::new(Endpoint::new(
        settings,
        seed,
        &route.circle_seed,
        resolve_account_token,
    )?);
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
                        let socket = endpoint.connect(Role::Client, &host_id, "").await?;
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
    circle: Ed25519KeyPair,
    connector: Option<Connector>,
}

enum Authorization {
    Account(RelayAccountToken),
    Static(HeaderValue),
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
enum Role {
    Host,
    Client,
}

impl Endpoint {
    fn new(
        settings: &RelaySettings,
        device_seed: &[u8; 32],
        circle_seed: &[u8; 32],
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
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]).extract(circle_seed);
        let mut circle_key = [0; 32];
        prk.expand(&[b"vanora-circle-ed25519-v1"], hkdf::HKDF_SHA256)
            .and_then(|key| key.fill(&mut circle_key))
            .map_err(|_| anyhow::anyhow!("derive Relay Circle key"))?;
        let connector = (url.scheme() == "wss")
            .then(|| build_websocket_tls_config(&[]).map(Connector::Rustls))
            .transpose()?;
        Ok(Self {
            url,
            authorization,
            device: signing_key(device_seed)?,
            circle: signing_key(&circle_key)?,
            connector,
        })
    }

    async fn connect(&self, role: Role, host_id: &str, connection: &str) -> Result<RelaySocket> {
        let mut url = self.url.clone();
        url.path_segments_mut()
            .expect("a Relay URL has a host")
            .pop_if_empty()
            .push("ws");
        let (wire_role, purpose) = match role {
            Role::Host => ("server", "ws:server"),
            Role::Client => ("client", "ws:client"),
        };
        url.query_pairs_mut()
            .append_pair("role", wire_role)
            .append_pair("hostId", host_id);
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
            Role::Host => proof(
                headers,
                "host",
                &self.device,
                &["vanora-relay-host-v1", host_id, connection],
            )?,
            Role::Client => proof(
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
        proof(
            headers,
            "circle",
            &self.circle,
            &[
                "vanora-relay-circle-v1",
                &fingerprint(&self.circle),
                purpose,
                host_id,
                connection,
            ],
        )?;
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

fn signing_key(seed: &[u8; 32]) -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|_| anyhow::anyhow!("initialize Relay signing key"))
}

fn fingerprint(key: &Ed25519KeyPair) -> String {
    HEXLOWER.encode(digest(&SHA256, key.public_key().as_ref()).as_ref())
}

fn validate_host_id(id: &str) -> Result<()> {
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
    },
    Sync {
        #[serde(rename = "connectionIds")]
        ids: Vec<String>,
    },
    #[serde(other)]
    Other,
}

async fn serve_control(
    endpoint: &Arc<Endpoint>,
    host_id: &str,
    local: SocketAddr,
    mut control: RelaySocket,
) {
    let mut keepalive = interval(Duration::from_secs(20));
    let mut silence = Box::pin(sleep(Duration::from_secs(60)));
    let mut active = HashSet::new();
    let mut tunnels = JoinSet::new();
    loop {
        let incoming = tokio::select! {
            _ = &mut silence => return,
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
                Ok(Control::Connected { id, mode: None }) => vec![id],
                Ok(Control::Sync { ids }) => ids,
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
        for id in ids {
            if id.is_empty() || active.len() >= MAX_CONNECTIONS || !active.insert(id.clone()) {
                continue;
            }
            let endpoint = Arc::clone(endpoint);
            let host_id = host_id.to_owned();
            tunnels.spawn(async move {
                let _ = async {
                    let socket = endpoint.connect(Role::Host, &host_id, &id).await?;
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
