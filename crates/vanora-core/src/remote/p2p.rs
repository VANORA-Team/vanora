//! Short-lived, mutually authenticated WebRTC routes for Vanora Core.
//!
//! The wire contract is `docs/remote-devices.md`. Controllers implement it on
//! their own; nothing here is shared with them.

use std::{
    net::SocketAddr,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::timeout,
};
#[path = "webrtc.rs"]
mod webrtc;

use self::webrtc::{Config, DataChannel, Event, Events, MAX_MESSAGE, PeerConnection};

use crate::protocol::remote::{P2P_CONTROL_CHANNEL, P2P_READY};

pub(crate) const MAX_STREAMS: usize = 32;
/// Messages a stream may send while it waits for a place. A client sends its
/// TLS greeting, which takes one or two, and then waits for the Core's.
const MAX_EARLY_MESSAGES: usize = 16;
/// Larger than an offer with the most candidates ICE gathers.
pub(crate) const MAX_SDP: usize = 64 * 1024;
/// How long to wait for the STUN server's answer, after which the candidates
/// found so far have to do.
const GATHERING_TIMEOUT: Duration = Duration::from_secs(3);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);

/// Tests connect over loopback, which ICE otherwise leaves out.
const BIND_ADDRESS: Option<&str> = if cfg!(test) { Some("127.0.0.1") } else { None };

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum DescriptionType {
    Offer,
    Answer,
}

/// A complete session description, exchanged over the already authenticated
/// and certificate-pinned Core channel. It names the fingerprint of a
/// certificate made for this negotiation, the only one the other side accepts.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Description {
    #[serde(rename = "type")]
    kind: DescriptionType,
    sdp: String,
}

impl Description {
    /// Refuse what this contract never sends before allocating anything:
    /// media, another fingerprint than SHA-256, or more than one of either.
    pub(crate) fn validate_offer(&self) -> Result<()> {
        ensure!(self.kind == DescriptionType::Offer, "not an offer");
        ensure!(self.sdp.len() <= MAX_SDP, "the offer is too large");
        let count = |prefix| self.sdp.lines().filter(|l| l.starts_with(prefix)).count();
        ensure!(
            count("m=") == 1 && count("m=application ") == 1,
            "an offer has one data channel section"
        );
        ensure!(
            count("a=fingerprint:") == 1 && count("a=fingerprint:sha-256 ") == 1,
            "an offer has one SHA-256 fingerprint"
        );
        Ok(())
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

/// A peer connection before its path is up.
pub(crate) struct Prepared {
    peer: PeerConnection,
    events: Events,
    gather_complete: Option<tokio::sync::mpsc::Receiver<()>>,
}

impl Prepared {
    async fn new(stun_server: Option<&str>) -> Result<Self> {
        let (peer, events) = PeerConnection::new(Config {
            stun_server,
            bind_address: BIND_ADDRESS,
        })
        .await?;
        Ok(Self {
            peer,
            events,
            gather_complete: None,
        })
    }

    /// Start to answer a controller's offer, which fails if it is malformed.
    pub(crate) async fn answer(offer: &Description, stun_server: Option<&str>) -> Result<Self> {
        let mut prepared = Self::new(stun_server).await?;
        let gather_complete = prepared.peer.start_answer(&offer.sdp).await?;
        prepared.gather_complete = Some(gather_complete);
        Ok(prepared)
    }

    #[cfg(test)]
    async fn describe_offer(&self) -> Result<Description> {
        // Without an answer from STUN the local addresses remain, which are
        // enough inside one network or VPN.
        let sdp = self.peer.create_offer_and_gather(GATHERING_TIMEOUT).await?;
        ensure!(sdp.contains("\na=candidate:"), "no UDP candidate");
        Ok(Description {
            kind: DescriptionType::Offer,
            sdp,
        })
    }

    /// The answer to send back, once this computer's addresses are known.
    pub(crate) async fn description(&mut self) -> Result<Description> {
        let mut gather_complete = self
            .gather_complete
            .take()
            .context("answer negotiation not started")?;
        let sdp = self
            .peer
            .finish_answer(&mut gather_complete, GATHERING_TIMEOUT)
            .await?;
        ensure!(sdp.contains("\na=candidate:"), "no UDP candidate");
        Ok(Description {
            kind: DescriptionType::Answer,
            sdp,
        })
    }

    /// Wait for the controller. Its control channel opens first, over a path
    /// that only the holder of the offered certificate can encrypt, and gets
    /// the byte that tells it the path is ready.
    pub(crate) async fn accept(mut self) -> Result<Connection> {
        let control = timeout(HANDSHAKE_TIMEOUT, async {
            loop {
                match self.events.recv().await {
                    Some(Event::Channel(channel)) => {
                        ensure!(
                            channel.label() == P2P_CONTROL_CHANNEL,
                            "unexpected first channel"
                        );
                        channel.send(P2P_READY).await?;
                        return Ok(channel);
                    }
                    Some(Event::Connected) => {}
                    Some(Event::Ended) | None => bail!("no authenticated peer path"),
                }
            }
        })
        .await
        .context("peer handshake timed out")??;
        Ok(Connection {
            control,
            events: self.events,
            _peer: self.peer,
        })
    }
}

/// An established path. Dropping it closes the path for both sides.
pub(crate) struct Connection {
    // Fields drop in this order, channels before the connection they use.
    control: DataChannel,
    events: Events,
    _peer: PeerConnection,
}

impl Connection {
    /// The next channel the controller opened, or `None` once the path ended.
    /// The control channel lives as long as the path and carries nothing else.
    async fn accept_stream(&mut self) -> Option<DataChannel> {
        loop {
            tokio::select! {
                event = self.events.recv() => match event {
                    Some(Event::Channel(channel)) => return Some(channel),
                    Some(Event::Connected) => {}
                    Some(Event::Ended) | None => return None,
                },
                message = self.control.recv() => if !matches!(message, Ok(Some(_))) {
                    return None;
                },
            }
        }
    }
}

/// Wait for one of the `places` and return it with the messages that `channel`
/// received meanwhile. All messages of a path arrive on one thread, which would
/// stop for every stream once the queue of an unread one is full.
async fn wait_for_place(
    channel: &DataChannel,
    places: Arc<Semaphore>,
) -> Result<(OwnedSemaphorePermit, Vec<Vec<u8>>)> {
    let mut early = Vec::new();
    let mut place = pin!(places.acquire_owned());
    loop {
        tokio::select! {
            biased;
            place = &mut place => return Ok((place?, early)),
            message = channel.recv() => {
                ensure!(
                    early.len() < MAX_EARLY_MESSAGES,
                    "the stream did not wait for its place"
                );
                early.push(message?.context("the stream closed before it had a place")?);
            }
        }
    }
}

/// Carry one TCP connection over one channel until both directions finished,
/// beginning with the messages that were already received. An empty message
/// ends its direction only, like a TCP half-close. The bytes are still
/// protected by the inner certificate-pinned Core TLS session, exactly as with
/// the remote Relay.
async fn bridge(tcp: TcpStream, channel: DataChannel, early: Vec<Vec<u8>>) -> Result<()> {
    tcp.set_nodelay(true)?;
    let (mut reader, mut writer) = tcp.into_split();
    tokio::try_join!(
        async {
            let mut buffer = vec![0; MAX_MESSAGE];
            loop {
                let read = reader.read(&mut buffer).await?;
                channel.send(&buffer[..read]).await?;
                if read == 0 {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        },
        async {
            let mut early = early.into_iter();
            loop {
                let message = match early.next() {
                    Some(message) => message,
                    None => channel
                        .recv()
                        .await?
                        .context("the stream closed before its end")?,
                };
                if message.is_empty() {
                    writer.shutdown().await?;
                    return Ok::<_, anyhow::Error>(());
                }
                writer.write_all(&message).await?;
            }
        }
    )?;
    Ok(())
}

/// Only the trusted host supplies the target. Register each connection with
/// Core's remote admission layer before forwarding any application data.
pub(crate) async fn serve<G: Send + 'static>(
    mut connection: Connection,
    target: SocketAddr,
    register: fn(&TcpStream) -> Result<G>,
) {
    let places = Arc::new(Semaphore::new(MAX_STREAMS));
    let mut streams = JoinSet::new();
    while let Some(channel) = connection.accept_stream().await {
        while streams.try_join_next().is_some() {}
        // A controller opens its next stream as soon as it sees one finish,
        // which can be just before this side does. So as many again may wait.
        if streams.len() >= 2 * MAX_STREAMS {
            continue;
        }
        let places = Arc::clone(&places);
        streams.spawn(async move {
            let (_place, early) = wait_for_place(&channel, places).await?;
            let tcp = timeout(Duration::from_secs(5), TcpStream::connect(target)).await??;
            let _registration = register(&tcp)?;
            bridge(tcp, channel, early).await
        });
    }
}

/// The controller's half of the exchange. Vanora's controllers implement it
/// against the wire contract in `docs/remote-devices.md`; tests drive the
/// Core's half with this one.
#[cfg(test)]
pub(crate) mod controller {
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

    impl Description {
        /// The same description, made as long as an offer may be.
        pub(crate) fn padded(&self) -> Self {
            const PADDING: &str = "a=x-padding:0123456789abcdef0123456789abcdef\r\n";
            // The answer repeats unknown attributes of the media section only.
            let (session, media) = self.sdp.split_once("\r\nm=").unwrap();
            let count = (MAX_SDP - self.sdp.len()) / PADDING.len();
            Self {
                kind: self.kind,
                sdp: format!("{session}\r\n{}m={media}", PADDING.repeat(count)),
            }
        }

        /// The same description with a certificate nobody holds.
        pub(crate) fn with_another_certificate(&self) -> Self {
            let (head, rest) = self.sdp.split_once("a=fingerprint:sha-256 ").unwrap();
            let end = rest.find(['\r', '\n']).unwrap();
            let sdp = format!(
                "{head}a=fingerprint:sha-256 {}{}",
                vec!["00"; 32].join(":"),
                &rest[end..]
            );
            Self {
                kind: self.kind,
                sdp,
            }
        }
    }

    /// A controller that made its offer.
    pub(crate) struct Offered {
        control: DataChannel,
        prepared: Prepared,
        offer: Description,
    }

    impl Offered {
        pub(crate) async fn new(stun_server: Option<&str>) -> Result<Self> {
            let prepared = Prepared::new(stun_server).await?;
            let control = prepared.peer.open_channel(P2P_CONTROL_CHANNEL).await?;
            let offer = prepared.describe_offer().await?;
            Ok(Self {
                control,
                prepared,
                offer,
            })
        }

        pub(crate) fn description(&self) -> &Description {
            &self.offer
        }

        /// Wait for the Core's ready byte on the path its answer describes.
        pub(crate) async fn connect(self, answer: &Description) -> Result<Connection> {
            let Self {
                control, prepared, ..
            } = self;
            ensure!(answer.kind == DescriptionType::Answer, "not an answer");
            prepared.peer.set_remote_answer(&answer.sdp).await?;
            let mut connection = Connection {
                control,
                events: prepared.events,
                _peer: prepared.peer,
            };
            timeout(HANDSHAKE_TIMEOUT, async {
                loop {
                    tokio::select! {
                        event = connection.events.recv() => ensure!(
                            !matches!(event, Some(Event::Ended) | None),
                            "the path failed"
                        ),
                        ready = connection.control.recv() => {
                            ensure!(
                                ready?.as_deref() == Some(P2P_READY),
                                "invalid peer acknowledgement"
                            );
                            return Ok(());
                        }
                    }
                }
            })
            .await??;
            Ok(connection)
        }
    }

    /// Export one local connection per independent channel.
    pub(crate) async fn forward(mut connection: Connection, listener: TcpListener) -> Result<()> {
        let mut streams = JoinSet::new();
        let mut opened = 0;
        loop {
            tokio::select! {
                stream = connection.accept_stream() => {
                    ensure!(stream.is_none(), "the Core opened a stream");
                    return Ok(());
                }
                _ = streams.join_next(), if !streams.is_empty() => {}
                incoming = listener.accept(), if streams.len() < MAX_STREAMS => {
                    let (tcp, _) = incoming?;
                    let channel = connection._peer.open_channel(&format!("s-{opened}")).await?;
                    opened += 1;
                    streams.spawn(bridge(tcp, channel, Vec::new()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        controller::{Offered, forward},
        *,
    };
    use tokio::{io::AsyncReadExt, net::TcpListener};

    /// More connections than one path carries at a time, so finished streams
    /// have to make room.
    #[tokio::test]
    async fn concurrent_streams_preserve_bytes_and_half_close() -> Result<()> {
        let phone = Offered::new(None).await?;
        let mut pc = Prepared::answer(phone.description(), None).await?;
        let answer = pc.description().await?;
        let (server, client) = tokio::try_join!(pc.accept(), phone.connect(&answer))?;
        let target = TcpListener::bind("127.0.0.1:0").await?;
        let entry = TcpListener::bind("127.0.0.1:0").await?;
        let addr = entry.local_addr()?;
        let server_task = tokio::spawn(serve(server, target.local_addr()?, |_| Ok(())));
        let client_task = tokio::spawn(forward(client, entry));
        const CONNECTIONS: u8 = MAX_STREAMS as u8 + 8;
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        timeout(Duration::from_secs(60), async {
            let mut clients = JoinSet::new();
            for byte in 1..=CONNECTIONS {
                let completed = Arc::clone(&completed);
                clients.spawn(async move {
                    let mut stream = TcpStream::connect(addr)
                        .await
                        .context("connect to the entry")?;
                    // Wait until the path has a place for this stream before
                    // sending, as a TLS client waits for the server's greeting.
                    let mut ready = [0u8; 1];
                    stream
                        .read_exact(&mut ready)
                        .await
                        .context("read the stream greeting")?;
                    assert_eq!(ready, [0]);
                    let payload = vec![byte; 131_072];
                    stream
                        .write_all(&payload)
                        .await
                        .context("send the payload")?;
                    stream.shutdown().await.context("half-close the stream")?;
                    let mut received = Vec::new();
                    stream
                        .read_to_end(&mut received)
                        .await
                        .context("read the echoed payload")?;
                    assert_eq!(received, payload);
                    completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok::<_, anyhow::Error>(())
                });
            }
            let echoes = tokio::spawn(async move {
                let mut accepts = JoinSet::new();
                for _ in 0..CONNECTIONS {
                    let (mut stream, _) = target.accept().await?;
                    accepts.spawn(async move {
                        stream.write_all(&[0]).await?;
                        let mut data = Vec::new();
                        stream.read_to_end(&mut data).await?;
                        stream.write_all(&data).await?;
                        stream.shutdown().await?;
                        Ok::<_, anyhow::Error>(())
                    });
                }
                while let Some(task) = accepts.join_next().await {
                    task??;
                }
                Ok::<_, anyhow::Error>(())
            });
            let run_clients = async {
                while let Some(task) = clients.join_next().await {
                    task??;
                }
                Ok::<_, anyhow::Error>(())
            };
            let run_echoes = async {
                echoes.await??;
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(run_clients, run_echoes)?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "concurrent streams timed out after {}/{}",
                completed.load(std::sync::atomic::Ordering::Relaxed),
                CONNECTIONS
            )
        })??;
        // Revoked: the controller notices without waiting for a timeout.
        server_task.abort();
        timeout(Duration::from_secs(5), client_task).await???;
        Ok(())
    }

    #[tokio::test]
    async fn a_waiting_stream_keeps_its_first_message_and_cannot_stop_the_others() -> Result<()> {
        let phone = Offered::new(None).await?;
        let mut pc = Prepared::answer(phone.description(), None).await?;
        let answer = pc.description().await?;
        let (server, client) = tokio::try_join!(pc.accept(), phone.connect(&answer))?;
        let target = TcpListener::bind("127.0.0.1:0").await?;
        let server_task = tokio::spawn(serve(server, target.local_addr()?, |_| Ok(())));
        timeout(Duration::from_secs(20), async {
            let mut running = Vec::new();
            for number in 0..MAX_STREAMS as u8 {
                let channel = client._peer.open_channel("running").await?;
                channel.send(&[number]).await?;
                let (mut stream, _) = target.accept().await?;
                assert_eq!(stream.read_u8().await?, number);
                running.push((channel, stream));
            }
            let patient = client._peer.open_channel("patient").await?;
            patient.send(b"hello").await?;

            // More than the queue of an unread channel holds.
            let hasty = client._peer.open_channel("hasty").await?;
            for _ in 0..2048 {
                if hasty.send(b"x").await.is_err() {
                    break;
                }
            }
            assert_eq!(hasty.recv().await?, None);
            let (channel, mut stream) = running.pop().context("a running stream")?;
            channel.send(b"more").await?;
            let mut received = [0; 4];
            stream.read_exact(&mut received).await?;
            assert_eq!(&received, b"more");

            drop((channel, stream));
            let (mut stream, _) = target.accept().await?;
            let mut received = [0; 5];
            stream.read_exact(&mut received).await?;
            assert_eq!(&received, b"hello");
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        server_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_different_controller_cannot_use_an_offer() -> Result<()> {
        let phone = Offered::new(None).await?;
        let stolen = phone.description().with_another_certificate();
        let mut pc = Prepared::answer(&stolen, None).await?;
        let answer = pc.description().await?;
        let (served, connected) = tokio::join!(pc.accept(), phone.connect(&answer));
        assert!(served.is_err());
        assert!(connected.is_err());
        Ok(())
    }
}
