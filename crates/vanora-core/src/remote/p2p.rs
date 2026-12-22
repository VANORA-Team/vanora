//! Short-lived, mutually authenticated QUIC routes for Vanora Core.

use std::{
    net::{SocketAddr, UdpSocket},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{Connection, Endpoint, RecvStream, SendStream, TransportConfig};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{self, AsyncWriteExt},
    net::TcpStream,
    task::JoinSet,
    time::timeout,
};

use super::stun;

const NAME: &str = "peer.vanora.invalid";
const PROTOCOL: &[u8] = crate::protocol::remote::P2P_ALPN;
const MAX_STREAMS: usize = 32;

/// Exchanged over the already authenticated and certificate-pinned Core channel.
/// A separate short-lived key pair is issued on each side for every negotiation.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Description {
    version: u8,
    candidates: Vec<SocketAddr>,
    certificate: String,
}

impl Description {
    fn roots(&self) -> Result<Arc<rustls::RootCertStore>> {
        ensure!(
            self.version == 1 && (1..=2).contains(&self.candidates.len()),
            "invalid peer description"
        );
        ensure!(self.certificate.len() <= 2048, "invalid peer certificate");
        for addr in &self.candidates {
            ensure!(stun::candidate(*addr), "invalid peer address");
            ensure!(
                self.candidates
                    .iter()
                    .filter(|a| a.is_ipv4() == addr.is_ipv4())
                    .count()
                    == 1,
                "duplicate address family"
            );
        }
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(STANDARD.decode(&self.certificate)?))?;
        Ok(Arc::new(roots))
    }

    /// Validate before allocating any sockets or doing discovery.
    pub(crate) fn validate(&self) -> Result<()> {
        self.roots().map(drop)
    }
}

/// What the P2P transport of one Core is doing now, counted from the
/// negotiations and connections themselves.
#[derive(Default)]
pub(crate) struct Activity(Mutex<ActivityCounts>);

#[derive(Clone, Default)]
pub(crate) struct ActivityCounts {
    /// Peers that are discovering addresses or shaking hands.
    pub(crate) negotiating: usize,
    /// Established connections being served.
    pub(crate) connections: usize,
    /// Why the last negotiation failed.
    pub(crate) failure: Option<&'static str>,
}

impl Activity {
    fn counts_mut(&self) -> MutexGuard<'_, ActivityCounts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn counts(&self) -> ActivityCounts {
        self.counts_mut().clone()
    }

    pub(crate) fn negotiate(self: &Arc<Self>) -> PeerRoute {
        self.counts_mut().negotiating += 1;
        PeerRoute {
            activity: Arc::clone(self),
            established: false,
        }
    }

    pub(crate) fn forget_failure(&self) {
        self.counts_mut().failure = None;
    }
}

/// One controller's direct path, from its offer until its connection closes.
/// Dropping it ends what it counts for, so a cancelled negotiation or an
/// aborted connection leaves nothing behind.
pub(crate) struct PeerRoute {
    activity: Arc<Activity>,
    established: bool,
}

impl PeerRoute {
    pub(crate) fn established(&mut self) {
        if !std::mem::replace(&mut self.established, true) {
            let mut counts = self.activity.counts_mut();
            counts.negotiating -= 1;
            counts.connections += 1;
            counts.failure = None;
        }
    }

    pub(crate) fn failed(self, reason: &'static str) {
        self.activity.counts_mut().failure = Some(reason);
    }
}

impl Drop for PeerRoute {
    fn drop(&mut self) {
        let mut counts = self.activity.counts_mut();
        if self.established {
            counts.connections -= 1;
        } else {
            counts.negotiating -= 1;
        }
    }
}

/// Holds the exact UDP sockets used for discovery until both peers are ready.
pub(crate) struct Prepared {
    sockets: Vec<(UdpSocket, SocketAddr)>,
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
}

fn transport() -> Arc<TransportConfig> {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_bidi_streams((MAX_STREAMS as u32).into())
        .max_concurrent_uni_streams(1_u32.into())
        .keep_alive_interval(Some(Duration::from_secs(8)))
        .max_idle_timeout(Duration::from_secs(25).try_into().ok());
    Arc::new(config)
}

impl Prepared {
    /// Learn this computer's public UDP addresses from `servers`, in order.
    pub(crate) async fn discover(servers: &[String]) -> Result<Self> {
        // Each family has its own deadline, so one without an answer does not
        // discard the address the other one found.
        let (v4, v6) = tokio::join!(
            stun::discover(servers, false),
            stun::discover(servers, true)
        );
        Self::new([v6, v4].into_iter().flatten().collect())
    }

    fn new(sockets: Vec<(UdpSocket, SocketAddr)>) -> Result<Self> {
        ensure!(!sockets.is_empty(), "no public UDP candidate");
        let identity = rcgen::generate_simple_self_signed(vec![NAME.to_owned()])?;
        Ok(Self {
            sockets,
            cert: identity.cert.der().clone(),
            key: identity.signing_key.serialize_der().into(),
        })
    }

    pub(crate) fn description(&self) -> Description {
        Description {
            version: 1,
            candidates: self.sockets.iter().map(|(_, a)| *a).collect(),
            certificate: STANDARD.encode(&self.cert),
        }
    }

    /// Accept exactly one mutually authenticated channel. The single outbound
    /// datagram opens the local NAT mapping before the client's QUIC Initial.
    pub(crate) async fn accept(self, client: Description) -> Result<Connection> {
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            client.roots()?,
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()?;
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![self.cert], self.key.into())?;
        tls.alpn_protocols = vec![PROTOCOL.to_vec()];
        let mut config =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        config.transport_config(transport()).migration(false);
        let mut tasks = JoinSet::new();
        for (socket, local) in self.sockets {
            let Some(&remote) = client
                .candidates
                .iter()
                .find(|a| a.is_ipv4() == local.is_ipv4())
            else {
                continue;
            };
            let cfg = config.clone();
            tasks.spawn(async move {
                socket.send_to(&[0], remote)?;
                let endpoint = Endpoint::new(
                    Default::default(),
                    Some(cfg),
                    socket,
                    Arc::new(quinn::TokioRuntime),
                )?;
                while let Some(incoming) = endpoint.accept().await {
                    if incoming.remote_address().ip() != remote.ip() {
                        incoming.ignore();
                        continue;
                    }
                    if let Ok(Ok(connection)) =
                        timeout(Duration::from_secs(3), incoming.into_future()).await
                    {
                        return Ok(connection);
                    }
                }
                bail!("peer endpoint closed")
            });
        }
        let connection = first_connection(tasks, Duration::from_secs(12)).await?;
        let mut ack = connection.open_uni().await?;
        ack.write_all(&[1]).await?;
        ack.finish()?;
        Ok(connection)
    }
}

async fn first_connection(
    mut tasks: JoinSet<Result<Connection>>,
    budget: Duration,
) -> Result<Connection> {
    timeout(budget, async {
        while let Some(result) = tasks.join_next().await {
            if let Ok(Ok(connection)) = result {
                return Ok(connection);
            }
        }
        bail!("no authenticated peer path")
    })
    .await
    .context("peer handshake timed out")?
}

// Keep half-close semantics. The bytes are still protected by the inner
// certificate-pinned Core TLS session, exactly as with the remote Relay.
async fn bridge(tcp: TcpStream, (mut send, mut recv): (SendStream, RecvStream)) -> Result<()> {
    tcp.set_nodelay(true)?;
    let (mut reader, mut writer) = tcp.into_split();
    tokio::try_join!(
        async {
            io::copy(&mut reader, &mut send).await?;
            send.finish()?;
            Ok::<_, anyhow::Error>(())
        },
        async {
            io::copy(&mut recv, &mut writer).await?;
            writer.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        }
    )?;
    Ok(())
}

/// Only the trusted host supplies the target. Register each connection with
/// Core's remote admission layer before forwarding any application data.
pub(crate) async fn serve<G: Send + 'static>(
    connection: Connection,
    target: SocketAddr,
    register: fn(&TcpStream) -> Result<G>,
) -> Result<()> {
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            _ = connection.closed() => return Ok(()),
            _ = streams.join_next(), if !streams.is_empty()=>{},
            stream = connection.accept_bi(), if streams.len()<MAX_STREAMS=>{
                let stream=stream?;
                streams.spawn(async move {
                    let tcp=timeout(Duration::from_secs(5),TcpStream::connect(target)).await??;
                    let _registration=register(&tcp)?;
                    bridge(tcp,stream).await
                });
            }
        }
    }
}

/// The controller's half of the exchange. Vanora's controllers implement it
/// against the wire contract in `docs/remote-devices.md`; tests drive the
/// Core's half with this one.
#[cfg(test)]
pub(crate) mod controller {
    use quinn::crypto::rustls::QuicClientConfig;
    use tokio::net::TcpListener;

    use super::*;
    use crate::remote::RemotePeer;

    impl RemotePeer {
        /// Send an offer over this route and return the Core's answer.
        pub(crate) async fn offer_direct_path(&self, offer: &Description) -> Result<Description> {
            let url = self.endpoint(&["v2", "remote", "peer"])?;
            self.get_json(self.http.post(url).json(offer)).await
        }
    }

    impl Prepared {
        /// Race the compatible families. A completed handshake must also receive
        /// the server's acknowledgement so both ends select the same winning path.
        pub(crate) async fn connect(self, server: Description) -> Result<Connection> {
            let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(server.roots()?)
            .with_client_auth_cert(vec![self.cert], self.key.into())?;
            tls.alpn_protocols = vec![PROTOCOL.to_vec()];
            let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
            config.transport_config(transport());
            let mut tasks = JoinSet::new();
            for (socket, local) in self.sockets {
                let Some(&remote) = server
                    .candidates
                    .iter()
                    .find(|a| a.is_ipv4() == local.is_ipv4())
                else {
                    continue;
                };
                let cfg = config.clone();
                tasks.spawn(async move {
                    let endpoint = Endpoint::new(
                        Default::default(),
                        None,
                        socket,
                        Arc::new(quinn::TokioRuntime),
                    )?;
                    let connection = endpoint.connect_with(cfg, remote, NAME)?.await?;
                    ensure!(
                        connection.accept_uni().await?.read_to_end(1).await? == [1],
                        "invalid peer acknowledgement"
                    );
                    Ok(connection)
                });
            }
            first_connection(tasks, Duration::from_secs(5)).await
        }
    }

    /// Export one local connection per independent QUIC stream.
    pub(crate) async fn forward(connection: Connection, listener: TcpListener) -> Result<()> {
        let mut streams = JoinSet::new();
        loop {
            tokio::select! {
                _ = connection.closed() => return Ok(()),
                _ = streams.join_next(), if !streams.is_empty()=>{},
                incoming=listener.accept(), if streams.len()<MAX_STREAMS=>{
                    let (tcp,_)=incoming?;
                    let conn=connection.clone();
                    streams.spawn(async move {bridge(tcp,conn.open_bi().await?).await});
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{controller::forward, *};
    use tokio::{io::AsyncReadExt, net::TcpListener};

    fn local() -> Result<Prepared> {
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        socket.set_nonblocking(true)?;
        let addr = socket.local_addr()?;
        Prepared::new(vec![(socket, addr)])
    }

    #[tokio::test]
    async fn concurrent_streams_preserve_bytes_and_half_close() -> Result<()> {
        let pc = local()?;
        let phone = local()?;
        let answer = pc.description();
        let offer = phone.description();
        let (server, client) = tokio::try_join!(pc.accept(offer), phone.connect(answer))?;
        let target = TcpListener::bind("127.0.0.1:0").await?;
        let entry = TcpListener::bind("127.0.0.1:0").await?;
        let addr = entry.local_addr()?;
        let server_task = tokio::spawn(serve(server.clone(), target.local_addr()?, |_| Ok(())));
        let client_task = tokio::spawn(forward(client, entry));
        timeout(Duration::from_secs(8), async {
            let mut tasks = JoinSet::new();
            for byte in 1..=4 {
                tasks.spawn(async move {
                    let mut stream = TcpStream::connect(addr).await?;
                    let payload = vec![byte; 131_072];
                    stream.write_all(&payload).await?;
                    stream.shutdown().await?;
                    let mut received = Vec::new();
                    stream.read_to_end(&mut received).await?;
                    assert_eq!(received, payload);
                    Ok::<_, anyhow::Error>(())
                });
            }
            for _ in 0..4 {
                let (mut stream, _) = target.accept().await?;
                tasks.spawn(async move {
                    let mut data = Vec::new();
                    stream.read_to_end(&mut data).await?;
                    stream.write_all(&data).await?;
                    stream.shutdown().await?;
                    Ok::<_, anyhow::Error>(())
                });
            }
            while let Some(task) = tasks.join_next().await {
                task??;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        server.close(0u32.into(), b"revoked");
        timeout(Duration::from_secs(2), client_task).await???;
        let _ = server_task.await?;
        ensure!(TcpStream::connect(addr).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_different_controller_cannot_reuse_an_offer() -> Result<()> {
        let pc = local()?;
        let phone = local()?;
        let mut offer = phone.description();
        offer.certificate = local()?.description().certificate;
        let answer = pc.description();
        let service = tokio::spawn(pc.accept(offer));
        assert!(phone.connect(answer).await.is_err());
        service.abort();
        Ok(())
    }
}
