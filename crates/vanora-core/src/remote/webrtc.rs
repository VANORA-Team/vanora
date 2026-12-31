//! Pure-Rust WebRTC data channels for direct P2P paths, backed by `webrtc-rs`.
//!
//! Each peer connection exchanges a complete SDP description (no trickle ICE)
//! and carries reliable, ordered binary data channels with backpressure in both
//! directions. DTLS uses the workspace's `ring` + `rustls` stack with no C/C++
//! dependencies.

use std::{net::IpAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use tokio::{
    sync::{Notify, mpsc, watch},
    time::timeout,
};
use webrtc::{
    api::{
        APIBuilder,
        setting_engine::{SctpMaxMessageSize, SettingEngine},
    },
    data::data_channel::DataChannel as DetachedDataChannel,
    data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState},
    ice::{mdns::MulticastDnsMode, network_type::NetworkType},
    ice_transport::ice_server::RTCIceServer,
    peer_connection::{
        RTCPeerConnection, configuration::RTCConfiguration,
        peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription,
    },
};

/// The largest message a channel accepts, announced to the other side.
pub(crate) const MAX_MESSAGE: usize = 16 * 1024;
/// A sender waits above this many queued bytes, and continues below a quarter.
const SEND_BUFFER: usize = 1024 * 1024;

/// How a peer connection finds its addresses.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Config<'a> {
    /// The STUN server to ask for a public address, as `host:port`.
    pub(crate) stun_server: Option<&'a str>,
    /// Use only this local address instead of every interface.
    pub(crate) bind_address: Option<&'a str>,
}

/// Something that happened to a peer connection.
#[derive(Debug)]
pub(crate) enum Event {
    /// The encrypted path is up.
    Connected,
    /// The path failed or either side closed it. Nothing follows.
    Ended,
    /// The other side opened a channel.
    Channel(DataChannel),
}

/// Events of one [`PeerConnection`], in the order they happened.
pub(crate) type Events = mpsc::UnboundedReceiver<Event>;

/// One end of a WebRTC connection. Dropping it closes the path and all of its
/// channels.
pub(crate) struct PeerConnection {
    peer: Arc<RTCPeerConnection>,
    peer_closed_tx: watch::Sender<bool>,
    #[cfg(test)]
    peer_closed_rx: watch::Receiver<bool>,
}

impl PeerConnection {
    pub(crate) async fn new(config: Config<'_>) -> Result<(Self, Events)> {
        let mut setting_engine = SettingEngine::default();
        setting_engine.detach_data_channels();
        setting_engine.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
        setting_engine.set_sctp_max_message_size_can_receive(MAX_MESSAGE as u32);
        setting_engine
            .set_sctp_max_message_size_can_send(SctpMaxMessageSize::Bounded(MAX_MESSAGE as u32));
        if let Some(bind) = config.bind_address {
            let bound_ip: IpAddr = bind.parse().context("invalid WebRTC bind address")?;
            if bound_ip.is_loopback() {
                setting_engine.set_include_loopback_candidate(true);
            }
            let network_type = if bound_ip.is_ipv4() {
                NetworkType::Udp4
            } else {
                NetworkType::Udp6
            };
            setting_engine.set_network_types(vec![network_type]);
            setting_engine.set_ip_filter(Box::new(move |ip| ip == bound_ip));
        } else {
            setting_engine.set_network_types(vec![NetworkType::Udp4, NetworkType::Udp6]);
        }

        let api = APIBuilder::new()
            .with_setting_engine(setting_engine)
            .build();
        let ice_servers = match config.stun_server {
            Some(server) => vec![RTCIceServer {
                urls: vec![format!("stun:{server}")],
                ..Default::default()
            }],
            None => Vec::new(),
        };
        let peer = Arc::new(
            api.new_peer_connection(RTCConfiguration {
                ice_servers,
                ..Default::default()
            })
            .await?,
        );

        let (events_tx, events) = mpsc::unbounded_channel();
        let (peer_closed_tx, peer_closed_rx) = watch::channel(false);

        let state_events_tx = events_tx.clone();
        let state_closed_tx = peer_closed_tx.clone();
        peer.on_peer_connection_state_change(Box::new(move |state| {
            match state {
                RTCPeerConnectionState::Connected => {
                    let _ = state_events_tx.send(Event::Connected);
                }
                RTCPeerConnectionState::Disconnected
                | RTCPeerConnectionState::Failed
                | RTCPeerConnectionState::Closed => {
                    let _ = state_closed_tx.send(true);
                    let _ = state_events_tx.send(Event::Ended);
                }
                _ => {}
            }
            Box::pin(async {})
        }));

        let dc_events_tx = events_tx;
        let dc_closed_rx = peer_closed_rx.clone();
        peer.on_data_channel(Box::new(move |rtc| {
            let channel = DataChannel::wrap(rtc, dc_closed_rx.clone());
            let _ = dc_events_tx.send(Event::Channel(channel));
            Box::pin(async {})
        }));

        Ok((
            Self {
                peer,
                peer_closed_tx,
                #[cfg(test)]
                peer_closed_rx,
            },
            events,
        ))
    }

    /// Open a reliable, ordered channel.
    #[cfg(test)]
    pub(crate) async fn open_channel(&self, label: &str) -> Result<DataChannel> {
        let rtc = self.peer.create_data_channel(label, None).await?;
        Ok(DataChannel::wrap(rtc, self.peer_closed_rx.clone()))
    }

    /// Create an SDP offer and gather ICE candidates until completion or
    /// `gather_timeout`.
    #[cfg(test)]
    pub(crate) async fn create_offer_and_gather(&self, gather_timeout: Duration) -> Result<String> {
        let offer = self.peer.create_offer(None).await?;
        let mut gather_complete = self.peer.gathering_complete_promise().await;
        self.peer.set_local_description(offer).await?;
        let _ = timeout(gather_timeout, gather_complete.recv()).await;
        let desc = self
            .peer
            .local_description()
            .await
            .context("missing local offer")?;
        Ok(desc.sdp)
    }

    /// Apply a remote offer, create an answer, and begin ICE gathering.
    pub(crate) async fn start_answer(&self, offer_sdp: &str) -> Result<mpsc::Receiver<()>> {
        let remote = RTCSessionDescription::offer(offer_sdp.to_owned())?;
        self.peer.set_remote_description(remote).await?;
        let answer = self.peer.create_answer(None).await?;
        let gather_complete = self.peer.gathering_complete_promise().await;
        self.peer.set_local_description(answer).await?;
        Ok(gather_complete)
    }

    /// Wait for ICE gathering to finish (or `gather_timeout`) and return the
    /// complete answer SDP.
    pub(crate) async fn finish_answer(
        &self,
        gather_complete: &mut mpsc::Receiver<()>,
        gather_timeout: Duration,
    ) -> Result<String> {
        let _ = timeout(gather_timeout, gather_complete.recv()).await;
        let desc = self
            .peer
            .local_description()
            .await
            .context("missing local answer")?;
        Ok(desc.sdp)
    }

    /// Apply the peer's answer SDP.
    #[cfg(test)]
    pub(crate) async fn set_remote_answer(&self, answer_sdp: &str) -> Result<()> {
        let remote = RTCSessionDescription::answer(answer_sdp.to_owned())?;
        self.peer.set_remote_description(remote).await?;
        Ok(())
    }
}

impl Drop for PeerConnection {
    fn drop(&mut self) {
        let _ = self.peer_closed_tx.send(true);
        let peer = Arc::clone(&self.peer);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = peer.close().await;
            });
        }
    }
}

#[derive(Clone)]
enum DetachedState {
    Connecting,
    Open(Arc<DetachedDataChannel>),
    Closed,
}

/// A reliable, ordered stream of binary messages. One task may read while
/// another writes. Dropping it closes the channel after messages already sent.
pub(crate) struct DataChannel {
    label: String,
    rtc: Arc<RTCDataChannel>,
    state: watch::Receiver<DetachedState>,
    writable: Arc<Notify>,
    peer_closed: watch::Receiver<bool>,
}

impl std::fmt::Debug for DataChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataChannel")
            .field("label", &self.label)
            .field("state", &self.rtc.ready_state())
            .finish()
    }
}

impl DataChannel {
    fn wrap(rtc: Arc<RTCDataChannel>, peer_closed: watch::Receiver<bool>) -> Self {
        let label = rtc.label().to_owned();
        let writable = Arc::new(Notify::new());
        let (state_tx, state) = watch::channel(DetachedState::Connecting);

        let close_tx = state_tx.clone();
        let close_writable = Arc::clone(&writable);
        rtc.on_close(Box::new(move || {
            // Keep an already-opened detached channel in `Open` so `recv`
            // drains every queued message before observing stream EOF.
            close_tx.send_modify(|current| {
                if matches!(current, DetachedState::Connecting) {
                    *current = DetachedState::Closed;
                }
            });
            close_writable.notify_waiters();
            Box::pin(async {})
        }));

        let rtc_open = Arc::clone(&rtc);
        let open_tx = state_tx;
        let open_writable = Arc::clone(&writable);
        rtc.on_open(Box::new(move || {
            let rtc_open = Arc::clone(&rtc_open);
            let open_tx = open_tx.clone();
            let open_writable = Arc::clone(&open_writable);
            Box::pin(async move {
                match rtc_open.detach().await {
                    Ok(dc) => {
                        dc.set_buffered_amount_low_threshold(SEND_BUFFER / 4);
                        let low_writable = Arc::clone(&open_writable);
                        dc.on_buffered_amount_low(Box::new(move || {
                            low_writable.notify_waiters();
                            Box::pin(async {})
                        }));
                        let _ = open_tx.send(DetachedState::Open(dc));
                    }
                    Err(_) => {
                        let _ = open_tx.send(DetachedState::Closed);
                    }
                }
                open_writable.notify_waiters();
            })
        }));

        Self {
            label,
            rtc,
            state,
            writable,
            peer_closed,
        }
    }

    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    async fn wait_detached(&self) -> Option<Arc<DetachedDataChannel>> {
        let mut state = self.state.clone();
        let mut peer_closed = self.peer_closed.clone();
        loop {
            match &*state.borrow_and_update() {
                DetachedState::Open(dc) => return Some(Arc::clone(dc)),
                DetachedState::Closed => return None,
                DetachedState::Connecting => {}
            }
            if *peer_closed.borrow_and_update() {
                return None;
            }
            tokio::select! {
                res = state.changed() => {
                    if res.is_err() {
                        return None;
                    }
                }
                res = peer_closed.changed() => {
                    if res.is_err() || *peer_closed.borrow() {
                        return None;
                    }
                }
            }
        }
    }

    /// Send one binary message of at most [`MAX_MESSAGE`] bytes, which may be
    /// empty. Waits until the channel is open and has buffer room.
    pub(crate) async fn send(&self, message: &[u8]) -> Result<()> {
        ensure!(
            message.len() <= MAX_MESSAGE,
            "the peer sent a message this side does not accept"
        );
        let dc = self
            .wait_detached()
            .await
            .context("the data channel is closed")?;
        let mut peer_closed = self.peer_closed.clone();
        loop {
            let notified = self.writable.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if matches!(
                self.rtc.ready_state(),
                RTCDataChannelState::Closing | RTCDataChannelState::Closed
            ) || *peer_closed.borrow_and_update()
            {
                bail!("the data channel is closed");
            }
            if dc.buffered_amount() < SEND_BUFFER {
                break;
            }
            tokio::select! {
                _ = &mut notified => {}
                res = peer_closed.changed() => {
                    if res.is_err() || *peer_closed.borrow() {
                        bail!("the data channel is closed");
                    }
                }
            }
        }
        dc.write_data_channel(&Bytes::copy_from_slice(message), false)
            .await
            .map_err(|_| anyhow::anyhow!("the data channel is closed"))?;
        Ok(())
    }

    /// The next binary message, or `None` once the other side closed the
    /// channel and everything it sent was read. Cancelling this loses no
    /// message.
    pub(crate) async fn recv(&self) -> Result<Option<Vec<u8>>> {
        let Some(dc) = self.wait_detached().await else {
            return Ok(None);
        };
        let mut buffer = vec![0u8; MAX_MESSAGE];
        match dc.read_message(&mut buffer).await? {
            None => Ok(None),
            Some((size, is_string)) => {
                ensure!(!is_string, "unexpected text frame on binary data channel");
                buffer.truncate(size);
                Ok(Some(buffer))
            }
        }
    }
}

impl Drop for DataChannel {
    fn drop(&mut self) {
        let rtc = Arc::clone(&self.rtc);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = rtc.close().await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOPBACK: Config<'static> = Config {
        stun_server: None,
        bind_address: Some("127.0.0.1"),
    };

    async fn until(events: &mut Events, wanted: impl Fn(&Event) -> bool) -> Event {
        timeout(Duration::from_secs(10), async {
            loop {
                let event = events.recv().await.expect("a live connection");
                if wanted(&event) {
                    return event;
                }
            }
        })
        .await
        .expect("event")
    }

    async fn opened(events: &mut Events) -> DataChannel {
        match until(events, |event| matches!(event, Event::Channel(_))).await {
            Event::Channel(channel) => channel,
            _ => unreachable!(),
        }
    }

    struct End {
        peer: PeerConnection,
        events: Events,
        channel: DataChannel,
    }

    async fn connected(label: &str) -> Result<(End, End)> {
        let (caller, caller_events) = PeerConnection::new(LOOPBACK).await?;
        let outgoing = caller.open_channel(label).await?;
        let offer = caller
            .create_offer_and_gather(Duration::from_secs(3))
            .await?;
        let (callee, mut callee_events) = PeerConnection::new(LOOPBACK).await?;
        let mut gather = callee.start_answer(&offer).await?;
        let answer = callee
            .finish_answer(&mut gather, Duration::from_secs(3))
            .await?;
        caller.set_remote_answer(&answer).await?;
        let incoming = opened(&mut callee_events).await;
        Ok((
            End {
                peer: caller,
                events: caller_events,
                channel: outgoing,
            },
            End {
                peer: callee,
                events: callee_events,
                channel: incoming,
            },
        ))
    }

    #[tokio::test]
    async fn messages_arrive_whole_and_in_order_under_flow_control() -> Result<()> {
        let (caller, mut callee) = connected("data").await?;
        let (outgoing, incoming) = (caller.channel, callee.channel);
        assert_eq!(incoming.label(), "data");

        // Several times what either side buffers, so both have to wait.
        const MESSAGES: u32 = 512;
        let send = async {
            for number in 0..MESSAGES {
                let mut message = vec![number as u8; MAX_MESSAGE];
                message[..4].copy_from_slice(&number.to_be_bytes());
                outgoing.send(&message).await?;
            }
            outgoing.send(&[]).await
        };
        let receive = async {
            for number in 0..MESSAGES {
                let message = incoming.recv().await?.expect("message");
                assert_eq!(message.len(), MAX_MESSAGE);
                assert_eq!(message[..4], number.to_be_bytes());
                assert_eq!(message[MAX_MESSAGE - 1], number as u8);
            }
            assert_eq!(incoming.recv().await?, Some(Vec::new()));
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(30), async {
            tokio::try_join!(send, receive)
        })
        .await
        .expect("transfer")?;

        // What was sent before the channel closed still arrives.
        outgoing.send(b"last").await?;
        drop(outgoing);
        assert_eq!(incoming.recv().await?, Some(b"last".to_vec()));
        assert_eq!(incoming.recv().await?, None);
        assert!(incoming.send(b"late").await.is_err());

        drop(caller.peer);
        until(&mut callee.events, |event| matches!(event, Event::Ended)).await;
        Ok(())
    }

    #[tokio::test]
    async fn an_unread_channel_holds_up_neither_the_others_nor_the_end() -> Result<()> {
        let (mut caller, mut callee) = connected("unread").await?;
        let outgoing = caller.peer.open_channel("other").await?;
        let incoming = opened(&mut callee.events).await;
        for _ in 0..2048 {
            caller.channel.send(b"x").await?;
        }
        drop(callee.channel);
        outgoing.send(b"after").await?;
        let received = timeout(Duration::from_secs(10), incoming.recv()).await;
        assert_eq!(received.expect("a message")?, Some(b"after".to_vec()));

        for _ in 0..2048 {
            outgoing.send(b"x").await?;
        }
        drop(callee.peer);
        drop(incoming);
        until(&mut caller.events, |event| matches!(event, Event::Ended)).await;
        Ok(())
    }
}
