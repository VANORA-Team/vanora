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
    collections::BTreeMap,
    ffi::{CStr, CString, c_char, c_int, c_void},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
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
    fn vanora_rtc_register_atexit(join_deletes: extern "C" fn());
    fn vanora_rtc_create(
        stun_url: *const c_char,
        bind_address: *const c_char,
        max_message_size: c_int,
    ) -> c_int;
    fn rtcDeletePeerConnection(peer: c_int) -> c_int;
    fn rtcSetStateChangeCallback(peer: c_int, callback: StateCallback) -> c_int;
    fn rtcSetGatheringStateChangeCallback(peer: c_int, callback: StateCallback) -> c_int;
    fn rtcSetDataChannelCallback(peer: c_int, callback: Option<StateCallback>) -> c_int;
    fn rtcSetRemoteDescription(peer: c_int, sdp: *const c_char, kind: *const c_char) -> c_int;
    fn rtcGetLocalDescription(peer: c_int, buffer: *mut c_char, size: c_int) -> c_int;
    fn rtcCreateDataChannel(peer: c_int, label: *const c_char) -> c_int;
    fn rtcClose(channel: c_int) -> c_int;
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

/// What the callbacks of live connections or channels reach, by their ID.
///
/// A callback gets no pointer, because deleting a connection does not always
/// wait for the callbacks that still run: when a path ends, the library reports
/// that outside the locks that deleting takes. A late callback finds nothing
/// here. The library never uses an ID twice.
struct Registry<T>(Mutex<BTreeMap<c_int, T>>);

static PEERS: Registry<mpsc::UnboundedSender<Event>> = Registry::new();
static CHANNELS: Registry<Arc<Wake>> = Registry::new();
static DELETES: Mutex<Vec<thread::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Stores a live deletion thread and reaps any already-finished handles so
/// long-lived processes do not accumulate completed threads.
fn record_delete(handle: thread::JoinHandle<()>) {
    let mut finished = Vec::new();
    {
        let mut deletes = DELETES.lock().unwrap_or_else(PoisonError::into_inner);
        let mut index = 0;
        while index < deletes.len() {
            if deletes[index].is_finished() {
                finished.push(deletes.swap_remove(index));
            } else {
                index += 1;
            }
        }
        deletes.push(handle);
    }
    for done in finished {
        let _ = done.join();
    }
}

/// Joins all in-flight `rtc delete` threads before C++ static destructors tear
/// down libdatachannel's C-API maps during process exit.
extern "C" fn join_deletes() {
    loop {
        let batch = {
            let mut deletes = DELETES.lock().unwrap_or_else(PoisonError::into_inner);
            if deletes.is_empty() {
                break;
            }
            std::mem::take(&mut *deletes)
        };
        for handle in batch {
            let _ = handle.join();
        }
    }
}

impl<T: Clone> Registry<T> {
    const fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }

    fn live(&self) -> MutexGuard<'_, BTreeMap<c_int, T>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn insert(&self, id: c_int, target: T) {
        self.live().insert(id, target);
    }

    /// A copy, so that nothing happens to the target under the lock.
    fn get(&self, id: c_int) -> Option<T> {
        self.live().get(&id).cloned()
    }

    fn remove(&self, id: c_int) {
        let _dropped_after_the_lock = self.live().remove(&id);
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
        let peer = Self { id };
        let (sender, events) = mpsc::unbounded_channel();
        PEERS.insert(id, sender);
        // SAFETY: the callbacks may run at any time, as they use only the ID.
        unsafe {
            check(rtcSetStateChangeCallback(id, on_state))?;
            check(rtcSetGatheringStateChangeCallback(id, on_gathering))?;
            check(rtcSetDataChannelCallback(id, Some(on_channel)))?;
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
        let id = self.id;
        // SAFETY: registering at drop time places our exit hook after
        // libdatachannel's static maps and SDP tables have initialized, so
        // LIFO termination runs `join_deletes` and `rtcCleanup` before C++
        // static destructors destroy them.
        unsafe {
            vanora_rtc_register_atexit(join_deletes);
        }
        let delete = move || {
            // SAFETY: `id` is live until here, and nothing else uses it now.
            unsafe {
                // The library would keep a channel that the other side opens
                // while the connection is being deleted, as nobody takes it.
                rtcSetDataChannelCallback(id, None);
                rtcDeletePeerConnection(id);
            }
            PEERS.remove(id);
        };
        // Deleting waits for the thread that delivers the messages of this
        // path. That one may wait for room in a channel which is dropped later,
        // perhaps by this very thread.
        match thread::Builder::new()
            .name("rtc delete".to_owned())
            .spawn(delete)
        {
            Ok(handle) => record_delete(handle),
            Err(_) => delete(),
        }
    }
}

fn emit(peer: c_int, event: Event) {
    if let Some(events) = PEERS.get(peer) {
        // The receiver may be gone already, while the connection is dropped.
        let _ = events.send(event);
    }
}

extern "C" fn on_state(peer: c_int, state: c_int, _: *mut c_void) {
    // rtcState: 2 connected, 3 disconnected, 4 failed, 5 closed. libjuice
    // reports a lost path only after consent expired, so it does not come back.
    let event = match state {
        2 => Event::Connected,
        3..=5 => Event::Ended,
        _ => return,
    };
    emit(peer, event);
}

extern "C" fn on_gathering(peer: c_int, state: c_int, _: *mut c_void) {
    if state == 2 {
        emit(peer, Event::Gathered);
    }
}

extern "C" fn on_channel(peer: c_int, channel: c_int, _: *mut c_void) {
    if let Ok(channel) = DataChannel::new(channel) {
        emit(peer, Event::Channel(channel));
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
    wake: Arc<Wake>,
}

impl DataChannel {
    fn new(id: c_int) -> Result<Self> {
        let mut channel = Self {
            id,
            label: String::new(),
            wake: Arc::default(),
        };
        CHANNELS.insert(id, Arc::clone(&channel.wake));
        // SAFETY: the callbacks may run at any time, as they use only the ID.
        unsafe {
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
        // One byte more than a message, for the NUL that ends a text.
        let mut message = vec![0u8; MAX_MESSAGE + 1];
        let mut size = message.len() as c_int;
        // SAFETY: `id` is live until the last call, and the buffer has the
        // size that is passed with it.
        unsafe {
            rtcClose(self.id);
            // The library's queue for unread messages holds 1024. When it is
            // full, the thread that delivers the messages of this path waits
            // for room, and nobody would make any after this. A closed channel
            // takes no further message, so room for that one is enough.
            rtcReceiveMessage(self.id, message.as_mut_ptr().cast(), &mut size);
            rtcDeleteDataChannel(self.id);
        }
        CHANNELS.remove(self.id);
    }
}

extern "C" fn on_readable(channel: c_int, _: *mut c_void) {
    if let Some(wake) = CHANNELS.get(channel) {
        wake.readable.notify_one();
    }
}

extern "C" fn on_writable(channel: c_int, _: *mut c_void) {
    if let Some(wake) = CHANNELS.get(channel) {
        wake.writable.notify_one();
    }
}

extern "C" fn on_closed(channel: c_int, _: *mut c_void) {
    if let Some(wake) = CHANNELS.get(channel) {
        wake.closed.store(true, Ordering::Release);
        wake.readable.notify_one();
        wake.writable.notify_one();
    }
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

    async fn opened(events: &mut Events) -> DataChannel {
        match until(events, |event| matches!(event, Event::Channel(_))).await {
            Event::Channel(channel) => channel,
            _ => unreachable!(),
        }
    }

    /// One end of a path with one channel.
    struct End {
        peer: PeerConnection,
        events: Events,
        channel: DataChannel,
    }

    /// The caller, which opened the channel `label`, and the callee.
    async fn connected(label: &str) -> Result<(End, End)> {
        let (caller, mut caller_events) = PeerConnection::new(LOOPBACK)?;
        let outgoing = caller.open_channel(label)?;
        let offer = gathered(&caller, &mut caller_events).await;
        let (callee, mut callee_events) = PeerConnection::new(LOOPBACK)?;
        callee.set_remote_description(Kind::Offer, &offer)?;
        let answer = gathered(&callee, &mut callee_events).await;
        caller.set_remote_description(Kind::Answer, &answer)?;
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

        drop(caller.peer);
        until(&mut callee.events, |event| matches!(event, Event::Ended)).await;
        Ok(())
    }

    /// Send more messages than the library queues for a channel, and wait until
    /// that many arrived at `unread`.
    async fn overfill(channel: &DataChannel, unread: &DataChannel) -> Result<()> {
        unsafe extern "C" {
            fn rtcGetAvailableAmount(channel: c_int) -> c_int;
        }
        const QUEUED: c_int = 1024;
        for _ in 0..2 * QUEUED {
            channel.send(b"x").await?;
        }
        timeout(Duration::from_secs(10), async {
            // SAFETY: `unread` is live. No callback reports a full queue.
            while unsafe { rtcGetAvailableAmount(unread.id) } < QUEUED {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a full queue");
        Ok(())
    }

    // The library delivers the messages of all channels on one thread, and that
    // thread waits while the queue of one channel is full.
    #[tokio::test]
    async fn an_unread_channel_holds_up_neither_the_others_nor_the_end() -> Result<()> {
        let (mut caller, mut callee) = connected("unread").await?;
        let outgoing = caller.peer.open_channel("other")?;
        let incoming = opened(&mut callee.events).await;
        overfill(&caller.channel, &callee.channel).await?;
        drop(callee.channel);
        outgoing.send(b"after").await?;
        let received = timeout(Duration::from_secs(10), incoming.recv()).await;
        assert_eq!(received.expect("a message")?, Some(b"after".to_vec()));

        overfill(&outgoing, &incoming).await?;
        drop(callee.peer);
        drop(incoming);
        until(&mut caller.events, |event| matches!(event, Event::Ended)).await;
        Ok(())
    }

    // Dropping active connections right before process exit must join `rtc delete`
    // threads and tear down libdatachannel before C++ static destructors run.
    #[tokio::test]
    async fn dropping_connections_at_process_exit_does_not_abort() -> Result<()> {
        const CHILD_ENV: &str = "VANORA_RTC_EXIT_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let (caller, callee) = connected("exit").await?;
            caller.channel.send(b"ping").await?;
            assert_eq!(callee.channel.recv().await?, Some(b"ping".to_vec()));
            drop((caller, callee));
            return Ok(());
        }
        let exe = std::env::current_exe().expect("test executable path");
        for attempt in 0..5 {
            let output = std::process::Command::new(&exe)
                .env(CHILD_ENV, "1")
                .args([
                    "--exact",
                    "tests::dropping_connections_at_process_exit_does_not_abort",
                    "--nocapture",
                ])
                .output()
                .expect("spawn exit-teardown child");
            assert!(
                output.status.success(),
                "attempt {attempt} failed with status {:?}\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }
}
