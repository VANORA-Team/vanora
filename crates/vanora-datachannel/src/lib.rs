//! WebRTC data channels for async Rust, over a vendored [libdatachannel].
//!
//! The crate covers what a direct path between two devices needs: one peer
//! connection that exchanges complete descriptions (no trickle ICE), and
//! reliable, ordered data channels with flow control in both directions. It
//! contains all the `unsafe` code of that path and knows nothing about Vanora's
//! protocol.
//!
//! libdatachannel calls back on its own threads. The callbacks here only store
//! a flag or wake a task, so they never block it.
//!
//! [libdatachannel]: https://github.com/paullouisageneau/libdatachannel

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::{Notify, mpsc};

/// The largest message a channel accepts, announced to the other side.
pub const MAX_MESSAGE: usize = 16 * 1024;
/// A sender waits above this many queued bytes, and continues below a quarter.
const SEND_BUFFER: c_int = 1024 * 1024;
/// Larger than any description with the most candidates ICE gathers.
const MAX_DESCRIPTION: usize = 64 * 1024;

const RTC_ERR_NOT_AVAIL: c_int = -3;

type StateCallback = extern "C" fn(c_int, c_int, *mut c_void);
type ChannelCallback = extern "C" fn(c_int, *mut c_void);

unsafe extern "C" {
    fn vanora_rtc_create(
        stun_url: *const c_char,
        bind_address: *const c_char,
        max_message_size: c_int,
    ) -> c_int;
    fn rtcSetUserPointer(id: c_int, pointer: *mut c_void);
    fn rtcDeletePeerConnection(peer: c_int) -> c_int;
    fn rtcSetStateChangeCallback(peer: c_int, callback: StateCallback) -> c_int;
    fn rtcSetGatheringStateChangeCallback(peer: c_int, callback: StateCallback) -> c_int;
    fn rtcSetDataChannelCallback(peer: c_int, callback: StateCallback) -> c_int;
    fn rtcSetRemoteDescription(peer: c_int, sdp: *const c_char, kind: *const c_char) -> c_int;
    fn rtcGetLocalDescription(peer: c_int, buffer: *mut c_char, size: c_int) -> c_int;
    fn rtcCreateDataChannel(peer: c_int, label: *const c_char) -> c_int;
    fn rtcDeleteDataChannel(channel: c_int) -> c_int;
    fn rtcGetDataChannelLabel(channel: c_int, buffer: *mut c_char, size: c_int) -> c_int;
    fn rtcSetOpenCallback(channel: c_int, callback: ChannelCallback) -> c_int;
    fn rtcSetClosedCallback(channel: c_int, callback: ChannelCallback) -> c_int;
    fn rtcSetAvailableCallback(channel: c_int, callback: ChannelCallback) -> c_int;
    fn rtcSetBufferedAmountLowCallback(channel: c_int, callback: ChannelCallback) -> c_int;
    fn rtcSetBufferedAmountLowThreshold(channel: c_int, amount: c_int) -> c_int;
    fn rtcGetBufferedAmount(channel: c_int) -> c_int;
    fn rtcSendMessage(channel: c_int, data: *const c_char, size: c_int) -> c_int;
    fn rtcReceiveMessage(channel: c_int, buffer: *mut c_char, size: *mut c_int) -> c_int;
    fn rtcIsOpen(channel: c_int) -> bool;
    fn rtcIsClosed(channel: c_int) -> bool;
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("text contains a NUL byte")]
    Nul(#[from] std::ffi::NulError),
    /// libdatachannel refused an argument, such as a malformed description.
    #[error("libdatachannel refused the request ({0})")]
    Refused(i32),
    #[error("the data channel is closed")]
    Closed,
    #[error("the peer sent a message this side does not accept")]
    Message,
}

pub type Result<T> = std::result::Result<T, Error>;

fn check(code: c_int) -> Result<c_int> {
    if code < 0 {
        Err(Error::Refused(code))
    } else {
        Ok(code)
    }
}

/// Which half of the exchange a description is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Offer,
    Answer,
}

/// How a peer connection finds its addresses.
#[derive(Clone, Copy, Debug, Default)]
pub struct Config<'a> {
    /// The STUN server to ask for a public address, as `host:port`.
    pub stun_server: Option<&'a str>,
    /// Use only this local address instead of every interface.
    pub bind_address: Option<&'a str>,
}

/// Something that happened to a peer connection.
#[derive(Debug)]
pub enum Event {
    /// [`PeerConnection::local_description`] has every candidate now.
    Gathered,
    /// The encrypted path is up.
    Connected,
    /// The path failed or either side closed it. Nothing follows.
    Ended,
    /// The other side opened a channel.
    Channel(DataChannel),
}

/// Events of one [`PeerConnection`], in the order they happened.
pub type Events = mpsc::UnboundedReceiver<Event>;

/// One end of a WebRTC connection. Dropping it closes the path and all of its
/// channels.
#[derive(Debug)]
pub struct PeerConnection {
    id: c_int,
    // The callbacks' user pointer. Deleting the connection waits for running
    // callbacks, so this has to outlive the call in `drop`.
    _events: Box<mpsc::UnboundedSender<Event>>,
}

impl PeerConnection {
    pub fn new(config: Config<'_>) -> Result<(Self, Events)> {
        let stun = config
            .stun_server
            .map(|server| CString::new(format!("stun:{server}")))
            .transpose()?;
        let bind = config.bind_address.map(CString::new).transpose()?;
        let pointer =
            |text: &Option<CString>| text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
        // SAFETY: both strings outlive the call, which copies them.
        let id = check(unsafe {
            vanora_rtc_create(pointer(&stun), pointer(&bind), MAX_MESSAGE as c_int)
        })?;
        let (sender, events) = mpsc::unbounded_channel();
        let peer = Self {
            id,
            _events: Box::new(sender),
        };
        // SAFETY: the box keeps its address when `peer` moves, and outlives
        // every callback (see `drop`).
        unsafe {
            rtcSetUserPointer(id, (&raw const *peer._events).cast_mut().cast());
            check(rtcSetStateChangeCallback(id, on_state))?;
            check(rtcSetGatheringStateChangeCallback(id, on_gathering))?;
            check(rtcSetDataChannelCallback(id, on_channel))?;
        }
        Ok((peer, events))
    }

    /// Open a reliable, ordered channel. The first one also starts an offer.
    pub fn open_channel(&self, label: &str) -> Result<DataChannel> {
        let text = CString::new(label)?;
        // SAFETY: the label outlives the call, which copies it.
        let id = check(unsafe { rtcCreateDataChannel(self.id, text.as_ptr()) })?;
        DataChannel::new(id)
    }

    /// Apply the other side's description. An offer also starts the answer.
    pub fn set_remote_description(&self, kind: Kind, sdp: &str) -> Result<()> {
        let sdp = CString::new(sdp)?;
        let kind = match kind {
            Kind::Offer => c"offer",
            Kind::Answer => c"answer",
        };
        // SAFETY: both strings outlive the call, which copies them.
        check(unsafe { rtcSetRemoteDescription(self.id, sdp.as_ptr(), kind.as_ptr()) }).map(drop)
    }

    /// This side's description with the candidates gathered so far.
    pub fn local_description(&self) -> Result<String> {
        read_text(MAX_DESCRIPTION, |buffer, size| unsafe {
            // SAFETY: `read_text` passes a writable buffer of that size.
            rtcGetLocalDescription(self.id, buffer, size)
        })
    }
}

impl Drop for PeerConnection {
    fn drop(&mut self) {
        // SAFETY: `id` is live until here. The call returns after the last
        // callback did, and only then is the user pointer freed.
        unsafe { rtcDeletePeerConnection(self.id) };
    }
}

/// # Safety
/// `pointer` must be the user pointer of a live peer connection.
unsafe fn emit(pointer: *mut c_void, event: Event) {
    // SAFETY: the caller passes what `PeerConnection::new` stored.
    let events = unsafe { &*pointer.cast::<mpsc::UnboundedSender<Event>>() };
    // The receiver may be gone already, while the connection is dropped.
    let _ = events.send(event);
}

extern "C" fn on_state(_: c_int, state: c_int, pointer: *mut c_void) {
    // rtcState: 2 connected, 3 disconnected, 4 failed, 5 closed. libjuice
    // reports a lost path only after consent expired, so it does not come back.
    let event = match state {
        2 => Event::Connected,
        3..=5 => Event::Ended,
        _ => return,
    };
    // SAFETY: called for a live connection only.
    unsafe { emit(pointer, event) }
}

extern "C" fn on_gathering(_: c_int, state: c_int, pointer: *mut c_void) {
    if state == 2 {
        // SAFETY: called for a live connection only.
        unsafe { emit(pointer, Event::Gathered) }
    }
}

extern "C" fn on_channel(_: c_int, channel: c_int, pointer: *mut c_void) {
    // The channel inherited the connection's user pointer, which `new`
    // replaces before the first callback of the channel.
    if let Ok(channel) = DataChannel::new(channel) {
        // SAFETY: called for a live connection only.
        unsafe { emit(pointer, Event::Channel(channel)) }
    }
}

fn read_text(size: usize, read: impl FnOnce(*mut c_char, c_int) -> c_int) -> Result<String> {
    let mut buffer = vec![0u8; size];
    check(read(buffer.as_mut_ptr().cast(), size as c_int))?;
    Ok(CStr::from_bytes_until_nul(&buffer)
        .map_err(|_| Error::Message)?
        .to_string_lossy()
        .into_owned())
}

/// Wakes the one task that reads a channel and the one that writes to it.
#[derive(Debug, Default)]
struct Wake {
    readable: Notify,
    writable: Notify,
    closed: AtomicBool,
}

/// A reliable, ordered stream of messages. One task may read it while another
/// one writes. Dropping it closes the channel after the messages already sent.
#[derive(Debug)]
pub struct DataChannel {
    id: c_int,
    label: String,
    // The callbacks' user pointer, with the same rule as in `PeerConnection`.
    wake: Arc<Wake>,
}

impl DataChannel {
    fn new(id: c_int) -> Result<Self> {
        let mut channel = Self {
            id,
            label: String::new(),
            wake: Arc::default(),
        };
        // SAFETY: `wake` outlives every callback (see `drop`).
        unsafe {
            rtcSetUserPointer(id, Arc::as_ptr(&channel.wake).cast_mut().cast());
            check(rtcSetOpenCallback(id, on_writable))?;
            check(rtcSetClosedCallback(id, on_closed))?;
            check(rtcSetAvailableCallback(id, on_readable))?;
            check(rtcSetBufferedAmountLowThreshold(id, SEND_BUFFER / 4))?;
            check(rtcSetBufferedAmountLowCallback(id, on_writable))?;
        }
        channel.label = read_text(u16::MAX as usize + 1, |buffer, size| unsafe {
            // SAFETY: `read_text` passes a writable buffer of that size.
            rtcGetDataChannelLabel(id, buffer, size)
        })?;
        Ok(channel)
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// Send one message of at most [`MAX_MESSAGE`] bytes, which may be empty.
    /// Waits until the channel is open and has room.
    pub async fn send(&self, message: &[u8]) -> Result<()> {
        if message.len() > MAX_MESSAGE {
            return Err(Error::Message);
        }
        loop {
            // SAFETY: `id` is live until `drop`.
            let (open, closed, queued) = unsafe {
                (
                    rtcIsOpen(self.id),
                    rtcIsClosed(self.id),
                    rtcGetBufferedAmount(self.id),
                )
            };
            if closed || self.wake.closed.load(Ordering::Acquire) {
                return Err(Error::Closed);
            }
            if open && queued < SEND_BUFFER {
                break;
            }
            self.wake.writable.notified().await;
        }
        // SAFETY: the message outlives the call, which copies it.
        let sent =
            unsafe { rtcSendMessage(self.id, message.as_ptr().cast(), message.len() as c_int) };
        check(sent).map(drop).map_err(|_| Error::Closed)
    }

    /// The next message, or `None` once the other side closed the channel and
    /// everything it sent was read. Cancelling this loses no message.
    pub async fn recv(&self) -> Result<Option<Vec<u8>>> {
        loop {
            // Read the flag first: messages that arrived before the channel
            // closed are still there.
            let closed = self.wake.closed.load(Ordering::Acquire);
            let mut message = vec![0u8; MAX_MESSAGE];
            let mut size = MAX_MESSAGE as c_int;
            // SAFETY: the buffer has the size that is passed with it.
            match unsafe { rtcReceiveMessage(self.id, message.as_mut_ptr().cast(), &mut size) } {
                0 if size >= 0 => {
                    message.truncate(size as usize);
                    return Ok(Some(message));
                }
                RTC_ERR_NOT_AVAIL if closed => return Ok(None),
                RTC_ERR_NOT_AVAIL => self.wake.readable.notified().await,
                // Text, or more than this side announced to accept.
                _ => return Err(Error::Message),
            }
        }
    }
}

impl Drop for DataChannel {
    fn drop(&mut self) {
        // SAFETY: `id` is live until here. The call returns after the last
        // callback did, and only then is the user pointer released.
        unsafe { rtcDeleteDataChannel(self.id) };
    }
}

/// # Safety
/// `pointer` must be the user pointer of a live data channel.
unsafe fn wake<'a>(pointer: *mut c_void) -> &'a Wake {
    // SAFETY: the caller passes what `DataChannel::new` stored.
    unsafe { &*pointer.cast::<Wake>() }
}

extern "C" fn on_readable(_: c_int, pointer: *mut c_void) {
    // SAFETY: called for a live channel only.
    unsafe { wake(pointer) }.readable.notify_one();
}

extern "C" fn on_writable(_: c_int, pointer: *mut c_void) {
    // SAFETY: called for a live channel only.
    unsafe { wake(pointer) }.writable.notify_one();
}

extern "C" fn on_closed(_: c_int, pointer: *mut c_void) {
    // SAFETY: called for a live channel only.
    let wake = unsafe { wake(pointer) };
    wake.closed.store(true, Ordering::Release);
    wake.readable.notify_one();
    wake.writable.notify_one();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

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

    async fn gathered(peer: &PeerConnection, events: &mut Events) -> String {
        until(events, |event| matches!(event, Event::Gathered)).await;
        peer.local_description().expect("description")
    }

    #[tokio::test]
    async fn messages_arrive_whole_and_in_order_under_flow_control() -> Result<()> {
        let (caller, mut caller_events) = PeerConnection::new(LOOPBACK)?;
        let outgoing = caller.open_channel("data")?;
        let offer = gathered(&caller, &mut caller_events).await;
        let (callee, mut callee_events) = PeerConnection::new(LOOPBACK)?;
        callee.set_remote_description(Kind::Offer, &offer)?;
        let answer = gathered(&callee, &mut callee_events).await;
        caller.set_remote_description(Kind::Answer, &answer)?;
        let Event::Channel(incoming) = until(&mut callee_events, |event| {
            matches!(event, Event::Channel(_))
        })
        .await
        else {
            unreachable!()
        };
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
            Ok::<_, Error>(())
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
        assert!(matches!(incoming.send(b"late").await, Err(Error::Closed)));

        drop(caller);
        until(&mut callee_events, |event| matches!(event, Event::Ended)).await;
        Ok(())
    }
}
