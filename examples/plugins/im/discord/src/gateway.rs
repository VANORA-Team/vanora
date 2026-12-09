//! Discord gateway session handling.
//!
//! One task owns the websocket. It answers heartbeats, keeps the session for
//! resuming, and does only cheap, synchronous work per frame. Attachment
//! downloads, interaction acknowledgements, and writes to the bridge run in
//! other tasks, so slow work never delays a heartbeat. Records keep gateway
//! order within each chat; a slow download holds up only its own chat.

use std::{
    collections::hash_map::RandomState,
    hash::BuildHasher,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt, future::join_all, stream::SplitSink};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    net::TcpStream,
    sync::{Semaphore, mpsc},
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{
        Message,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};
use vanora_plugin_sdk::channel::{
    AdapterNotice, AdapterRecord, Attachment, NoticeLevel,
    sdk::{ChatLanes, InboundFilter, lane_key},
};

use crate::{
    api::{DiscordApi, gateway_connect_url, is_loopback_host},
    capabilities::ATTACHMENT_MAX_BYTES,
    normalize::{
        NormalizedAction, NormalizedMessage, Normalizer, PendingAttachment, RawChannel, RawGuild,
        RawInteraction, RawMessage, RawRole,
    },
};

/// Discord intent for guild lifecycle events.
pub const INTENT_GUILDS: u64 = 1 << 0;
/// Discord intent for guild message events.
pub const INTENT_GUILD_MESSAGES: u64 = 1 << 9;
/// Discord intent for direct message events.
pub const INTENT_DIRECT_MESSAGES: u64 = 1 << 12;
/// Discord intent that exposes message text.
pub const INTENT_MESSAGE_CONTENT: u64 = 1 << 15;
/// The intents this adapter subscribes to.
pub const INTENTS: u64 =
    INTENT_GUILDS | INTENT_GUILD_MESSAGES | INTENT_DIRECT_MESSAGES | INTENT_MESSAGE_CONTENT;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounds one frame write, so a wedged socket cannot stall the session.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// Discord fails a button press unless the callback arrives within 3 s.
const INTERACTION_ACK_TIMEOUT: Duration = Duration::from_secs(2);
/// Attachment downloads that may run at the same time.
const DOWNLOAD_CONCURRENCY: usize = 4;
/// The close code the adapter sends when it drops a connection it wants to
/// resume. Discord ends the session on 1000 and 1001.
const RESUMABLE_CLOSE: u16 = 4000;
/// Failed connections to the resume URL before the adapter identifies again.
const RESUME_CONNECT_ATTEMPTS: u32 = 3;
/// The lane of adapter notices that concern no chat.
const NOTICE_LANE: &str = "";

/// Where the adapter connects, where it spools downloaded attachments, and
/// which messages it forwards.
#[derive(Clone, Debug)]
pub struct GatewayConfig {
    /// Fixed gateway URL; when absent the adapter asks `/gateway/bot`.
    pub url: Option<String>,
    pub token: String,
    pub spool_dir: PathBuf,
    /// Drops messages the bridge would ignore before their attachments are
    /// downloaded.
    pub filter: InboundFilter,
}

/// Reconnect pacing.
#[derive(Clone, Copy, Debug)]
pub struct GatewayTiming {
    /// First reconnect delay; it doubles after every short-lived session.
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// A session that stayed established this long resets the backoff.
    pub stable_session: Duration,
    /// How long to wait for `HELLO` after connecting.
    pub hello_timeout: Duration,
    /// Bounds of the random wait before identifying again after a
    /// non-resumable `INVALID_SESSION`.
    pub reidentify_delay: (Duration, Duration),
}

impl Default for GatewayTiming {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_secs(1),
            // A session that keeps failing may cost an identify each time;
            // 120 s keeps that below Discord's 1000 identifies per day.
            max_backoff: Duration::from_secs(120),
            stable_session: Duration::from_secs(60),
            hello_timeout: Duration::from_secs(20),
            reidentify_delay: (Duration::from_secs(1), Duration::from_secs(5)),
        }
    }
}

/// One decoded gateway frame.
#[derive(Clone, Debug, Deserialize)]
pub struct GatewayPayload {
    pub op: u8,
    #[serde(default)]
    pub d: Value,
    #[serde(default)]
    pub s: Option<i64>,
    #[serde(default)]
    pub t: Option<String>,
}

/// What the adapter has to do for one gateway frame.
#[derive(Clone, Debug, PartialEq)]
pub enum GatewayCommand {
    /// The connection is open; `heartbeat_interval_ms` paces the heartbeat.
    Hello { heartbeat_interval_ms: u64 },
    /// A dispatched event such as `MESSAGE_CREATE`.
    Dispatch { event: String, data: Value },
    /// Discord asks the adapter to reconnect and resume.
    Reconnect,
    /// Discord invalidated the session; `resumable` says whether a resume
    /// may still succeed.
    InvalidSession { resumable: bool },
    /// Discord asks for an immediate heartbeat.
    HeartbeatRequest,
    /// Discord confirmed a heartbeat.
    HeartbeatAck,
    /// An operation this adapter does not implement.
    Ignored,
}

impl GatewayPayload {
    /// Classify the frame by its opcode.
    pub fn command(&self) -> GatewayCommand {
        match self.op {
            0 => GatewayCommand::Dispatch {
                event: self.t.clone().unwrap_or_default(),
                data: self.d.clone(),
            },
            1 => GatewayCommand::HeartbeatRequest,
            7 => GatewayCommand::Reconnect,
            9 => GatewayCommand::InvalidSession {
                resumable: self.d.as_bool().unwrap_or(false),
            },
            10 => GatewayCommand::Hello {
                heartbeat_interval_ms: self
                    .d
                    .get("heartbeat_interval")
                    .and_then(Value::as_f64)
                    .unwrap_or_default()
                    .max(0.0) as u64,
            },
            11 => GatewayCommand::HeartbeatAck,
            _ => GatewayCommand::Ignored,
        }
    }
}

/// The identify frame that starts a new session.
pub fn identify_payload(token: &str) -> Value {
    json!({
        "op": 2,
        "d": {
            "token": token,
            "intents": INTENTS,
            "properties": {
                "os": std::env::consts::OS,
                "browser": "vanora",
                "device": "vanora",
            }
        }
    })
}

/// The resume frame that continues `session_id` after `sequence`.
pub fn resume_payload(token: &str, session_id: &str, sequence: i64) -> Value {
    json!({
        "op": 6,
        "d": {
            "token": token,
            "session_id": session_id,
            "seq": sequence,
        }
    })
}

/// The heartbeat frame; `d` carries the last sequence number when known.
pub fn heartbeat_payload(sequence: Option<i64>) -> Value {
    json!({ "op": 1, "d": sequence })
}

/// How the adapter reacts to a close code from Discord.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CloseReaction {
    /// Reconnect and resume the session.
    Resume,
    /// Reconnect and identify again; the session cannot continue.
    Reidentify,
    /// Stop: no reconnect can succeed until the configuration changes.
    Fatal(&'static str),
}

/// Classify a gateway close code.
pub fn close_reaction(code: u16) -> CloseReaction {
    match code {
        4004 => CloseReaction::Fatal("authentication failed; check DISCORD_BOT_TOKEN"),
        4010 => CloseReaction::Fatal("the gateway rejected the shard"),
        4011 => CloseReaction::Fatal("the bot is in too many guilds and needs sharding"),
        4012 => CloseReaction::Fatal("the gateway API version is not supported"),
        4013 => CloseReaction::Fatal("the gateway rejected the requested intents"),
        4014 => CloseReaction::Fatal(
            "the bot is not allowed a privileged intent; enable the Message Content intent in the Discord developer portal",
        ),
        // Invalid sequence and session timeout: the session is gone.
        4007 | 4009 => CloseReaction::Reidentify,
        _ => CloseReaction::Resume,
    }
}

/// The parts of `READY` the adapter keeps.
#[derive(Clone, Debug, PartialEq)]
pub struct Ready {
    pub bot_id: String,
    pub session_id: Option<String>,
    pub resume_url: Option<String>,
}

/// Read the bot id and the resume details from a `READY` payload.
pub fn parse_ready(data: &Value) -> Option<Ready> {
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
    Some(Ready {
        bot_id: text(data.get("user").and_then(|user| user.get("id")))?,
        session_id: text(data.get("session_id")),
        resume_url: text(data.get("resume_gateway_url")),
    })
}

/// The connect URL for a resume. The bot token travels on this connection,
/// so only TLS, or plain websocket to loopback, is accepted.
pub fn resume_connect_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let allowed = match parsed.scheme() {
        "wss" => true,
        "ws" => parsed.host_str().is_some_and(is_loopback_host),
        _ => false,
    };
    allowed.then(|| gateway_connect_url(url))
}

/// Reconnect delays that grow while sessions keep failing.
#[derive(Debug)]
struct Backoff {
    next: Duration,
    timing: GatewayTiming,
}

impl Backoff {
    fn new(timing: GatewayTiming) -> Self {
        Self {
            next: timing.initial_backoff,
            timing,
        }
    }

    /// The wait before reconnecting, given how long the last session stayed
    /// established (`None` when it never was).
    fn delay(&mut self, lasted: Option<Duration>) -> Duration {
        if lasted.is_some_and(|lasted| lasted >= self.timing.stable_session) {
            self.next = self.timing.initial_backoff;
        }
        let delay = self.next;
        self.next = (self.next * 2).min(self.timing.max_backoff);
        delay
    }
}

/// A session Discord can resume.
#[derive(Clone, Debug, PartialEq)]
struct ResumableSession {
    session_id: String,
    /// Full connect URL, including version and encoding.
    url: String,
}

/// Why a websocket session ended and how to continue.
#[derive(Debug)]
enum SessionEnd {
    /// Reconnect, resuming the session when one is known.
    Reconnect { level: NoticeLevel, reason: String },
    /// Forget the session and identify again, no sooner than `delay`.
    Reidentify { reason: String, delay: Duration },
    /// Stop the adapter.
    Fatal(anyhow::Error),
}

impl SessionEnd {
    fn lost(reason: impl Into<String>) -> Self {
        Self::Reconnect {
            level: NoticeLevel::Warn,
            reason: reason.into(),
        }
    }
}

/// Heartbeat state of one connection.
#[derive(Debug)]
struct Heartbeat {
    interval: Duration,
    due: Instant,
    /// A heartbeat was sent and Discord has not acknowledged it yet.
    awaiting_ack: bool,
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Sink = SplitSink<Socket, Message>;

/// The gateway side of the adapter.
pub struct Gateway {
    api: DiscordApi,
    config: GatewayConfig,
    timing: GatewayTiming,
    normalizer: Normalizer,
    /// Queuing never blocks, so the socket loop cannot wait on the bridge.
    lanes: ChatLanes,
    downloads: Arc<Semaphore>,
    session: Option<ResumableSession>,
    sequence: Option<i64>,
    /// When the current session was established by `READY` or `RESUMED`.
    established_at: Option<Instant>,
    resume_connect_failures: u32,
}

impl Gateway {
    /// Call it inside a tokio runtime; the lanes start their writer task.
    pub fn new(api: DiscordApi, config: GatewayConfig, out: mpsc::Sender<AdapterRecord>) -> Self {
        Self {
            api,
            config,
            timing: GatewayTiming::default(),
            normalizer: Normalizer::new(),
            lanes: ChatLanes::new(out),
            downloads: Arc::new(Semaphore::new(DOWNLOAD_CONCURRENCY)),
            session: None,
            sequence: None,
            established_at: None,
            resume_connect_failures: 0,
        }
    }

    /// Replace the reconnect pacing.
    #[cfg(test)]
    pub fn with_timing(mut self, timing: GatewayTiming) -> Self {
        self.timing = timing;
        self
    }

    /// Stay connected until a fatal gateway error occurs.
    pub async fn run(mut self) -> Result<()> {
        let identify_url = match self.config.url.clone() {
            Some(url) => url,
            None => self
                .api
                .gateway_url()
                .await
                .context("resolve the discord gateway url")?,
        };
        let mut backoff = Backoff::new(self.timing);
        loop {
            self.established_at = None;
            let end = self.session(&identify_url).await;
            let lasted = self.established_at.map(|since| since.elapsed());
            let delay = match end {
                SessionEnd::Fatal(error) => return Err(error),
                SessionEnd::Reconnect { level, reason } => {
                    let action = if self.session.is_some() {
                        "resuming"
                    } else {
                        "reconnecting"
                    };
                    self.announce(level, format!("{reason}; {action}"));
                    backoff.delay(lasted)
                }
                SessionEnd::Reidentify { reason, delay } => {
                    self.session = None;
                    self.sequence = None;
                    self.announce(
                        NoticeLevel::Warn,
                        format!("{reason}; starting a new session"),
                    );
                    backoff.delay(lasted).max(delay)
                }
            };
            sleep(delay).await;
        }
    }

    /// Run one websocket connection until it ends.
    async fn session(&mut self, identify_url: &str) -> SessionEnd {
        let resuming = self.session.is_some();
        let url = self
            .session
            .as_ref()
            .map_or(identify_url, |session| session.url.as_str())
            .to_owned();
        let socket = match timeout(CONNECT_TIMEOUT, connect_async(url.as_str())).await {
            Ok(Ok((socket, _))) => socket,
            Ok(Err(error)) => {
                return self.connect_failed(
                    resuming,
                    format!("could not connect to the discord gateway: {error}"),
                );
            }
            Err(_) => {
                return self.connect_failed(
                    resuming,
                    "connecting to the discord gateway timed out".to_owned(),
                );
            }
        };
        self.resume_connect_failures = 0;
        let (mut sink, mut stream) = socket.split();
        let hello_deadline = Instant::now() + self.timing.hello_timeout;
        let mut heartbeat: Option<Heartbeat> = None;
        loop {
            let deadline = heartbeat.as_ref().map_or(hello_deadline, |beat| beat.due);
            tokio::select! {
                () = sleep_until(deadline) => {
                    let Some(beat) = heartbeat.as_mut() else {
                        close_resumable(&mut sink).await;
                        return SessionEnd::lost("discord sent no hello after connecting");
                    };
                    if beat.awaiting_ack {
                        close_resumable(&mut sink).await;
                        return SessionEnd::lost(
                            "discord did not acknowledge the last heartbeat",
                        );
                    }
                    if let Err(end) = send_json(&mut sink, heartbeat_payload(self.sequence)).await {
                        return end;
                    }
                    beat.awaiting_ack = true;
                    beat.due = Instant::now() + beat.interval;
                }
                frame = stream.next() => {
                    let text = match frame {
                        None => return SessionEnd::lost("the discord gateway closed the socket"),
                        Some(Err(error)) => {
                            return SessionEnd::lost(format!("reading the discord gateway failed: {error}"));
                        }
                        Some(Ok(Message::Close(frame))) => return closed_by_discord(frame.as_ref()),
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(_)) => continue,
                    };
                    let payload: GatewayPayload = match serde_json::from_str(text.as_str()) {
                        Ok(payload) => payload,
                        Err(error) => {
                            close_resumable(&mut sink).await;
                            return SessionEnd::lost(format!("could not decode a gateway frame: {error}"));
                        }
                    };
                    if let Some(sequence) = payload.s {
                        self.sequence = Some(sequence);
                    }
                    match payload.command() {
                        GatewayCommand::Hello { heartbeat_interval_ms } => {
                            let interval = Duration::from_millis(heartbeat_interval_ms.max(1));
                            // Discord asks for a random offset before the first beat.
                            heartbeat = Some(Heartbeat {
                                interval,
                                due: Instant::now() + interval.mul_f64(random_fraction()),
                                awaiting_ack: false,
                            });
                            if let Err(end) = send_json(&mut sink, self.login_payload()).await {
                                return end;
                            }
                        }
                        GatewayCommand::HeartbeatRequest => {
                            if let Err(end) = send_json(&mut sink, heartbeat_payload(self.sequence)).await {
                                return end;
                            }
                        }
                        GatewayCommand::HeartbeatAck => {
                            if let Some(beat) = heartbeat.as_mut() {
                                beat.awaiting_ack = false;
                            }
                        }
                        GatewayCommand::Dispatch { event, data } => self.dispatch(&event, data),
                        GatewayCommand::Reconnect => {
                            close_resumable(&mut sink).await;
                            return SessionEnd::Reconnect {
                                level: NoticeLevel::Info,
                                reason: "discord asked for a reconnect (op 7)".to_owned(),
                            };
                        }
                        GatewayCommand::InvalidSession { resumable: true } => {
                            close_resumable(&mut sink).await;
                            return SessionEnd::Reconnect {
                                level: NoticeLevel::Info,
                                reason: "discord interrupted the session (op 9)".to_owned(),
                            };
                        }
                        GatewayCommand::InvalidSession { resumable: false } => {
                            close_resumable(&mut sink).await;
                            return SessionEnd::Reidentify {
                                reason: "discord invalidated the gateway session (op 9)".to_owned(),
                                delay: self.reidentify_delay(),
                            };
                        }
                        GatewayCommand::Ignored => {}
                    }
                }
            }
        }
    }

    /// Resume the known session, or identify when there is none.
    fn login_payload(&self) -> Value {
        match (&self.session, self.sequence) {
            (Some(session), Some(sequence)) => {
                resume_payload(&self.config.token, &session.session_id, sequence)
            }
            _ => identify_payload(&self.config.token),
        }
    }

    fn connect_failed(&mut self, resuming: bool, reason: String) -> SessionEnd {
        if resuming {
            self.resume_connect_failures += 1;
            if self.resume_connect_failures >= RESUME_CONNECT_ATTEMPTS {
                self.resume_connect_failures = 0;
                return SessionEnd::Reidentify {
                    reason: format!("{reason}; the resume URL keeps failing"),
                    delay: Duration::ZERO,
                };
            }
        }
        SessionEnd::lost(reason)
    }

    fn reidentify_delay(&self) -> Duration {
        let (shortest, longest) = self.timing.reidentify_delay;
        shortest + longest.saturating_sub(shortest).mul_f64(random_fraction())
    }

    /// Handle one dispatch without waiting on anything.
    fn dispatch(&mut self, event: &str, data: Value) {
        match event {
            "READY" => self.ready(&data),
            "RESUMED" => self.established_at = Some(Instant::now()),
            "GUILD_CREATE" => {
                if let Some(guild) = self.decode::<RawGuild>(event, data) {
                    self.normalizer.observe_guild(&guild);
                }
            }
            "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" => {
                let role = data.get("role").cloned().unwrap_or_default();
                if let Some(role) = self.decode::<RawRole>(event, role) {
                    self.normalizer.observe_role(&role);
                }
            }
            "GUILD_ROLE_DELETE" => {
                if let Some(role_id) = data.get("role_id").and_then(Value::as_str) {
                    self.normalizer.forget_role(role_id);
                }
            }
            "THREAD_CREATE" | "THREAD_UPDATE" => {
                if let Some(thread) = self.decode::<RawChannel>(event, data) {
                    self.normalizer.observe_channel(&thread);
                }
            }
            "THREAD_LIST_SYNC" => {
                let threads = data.get("threads").cloned().unwrap_or_default();
                for thread in self
                    .decode::<Vec<RawChannel>>(event, threads)
                    .unwrap_or_default()
                {
                    self.normalizer.observe_channel(&thread);
                }
            }
            "MESSAGE_CREATE" => self.ingest_message(data),
            "INTERACTION_CREATE" => self.ingest_interaction(data),
            _ => {}
        }
    }

    fn ready(&mut self, data: &Value) {
        let Some(ready) = parse_ready(data) else {
            self.announce(
                NoticeLevel::Warn,
                "the discord READY payload carries no bot user id".to_owned(),
            );
            return;
        };
        self.normalizer.set_bot_id(ready.bot_id);
        self.established_at = Some(Instant::now());
        self.session = match (ready.session_id, ready.resume_url) {
            (Some(session_id), Some(url)) => match resume_connect_url(&url) {
                Some(url) => Some(ResumableSession { session_id, url }),
                None => {
                    self.announce(
                        NoticeLevel::Warn,
                        "discord sent an insecure resume URL; the session will not be resumed"
                            .to_owned(),
                    );
                    None
                }
            },
            _ => None,
        };
    }

    fn ingest_message(&mut self, data: Value) {
        let Some(raw) = self.decode::<RawMessage>("MESSAGE_CREATE", data) else {
            return;
        };
        let Some(message) = self.normalizer.message(&raw) else {
            return;
        };
        // Strangers and guild chatter that does not address the bot are
        // dropped here, before any attachment is downloaded.
        if !self.config.filter.admits_message(&message.event) {
            return;
        }
        let lane = lane_key(&message.event.chat);
        if message.pending.is_empty() {
            self.lanes
                .push_ready(lane, vec![AdapterRecord::Message(Box::new(message.event))]);
            return;
        }
        let downloader = Downloader {
            api: self.api.clone(),
            spool_dir: self.config.spool_dir.clone(),
            permits: self.downloads.clone(),
        };
        self.lanes
            .push(lane, tokio::spawn(downloader.complete(raw.id, message)));
    }

    fn ingest_interaction(&mut self, data: Value) {
        let Some(raw) = self.decode::<RawInteraction>("INTERACTION_CREATE", data) else {
            return;
        };
        let Some(action) = self.normalizer.interaction(&raw) else {
            return;
        };
        // Remember the interaction before handing it to the bridge so an
        // `answer_action` with feedback text (for example on an expired button)
        // can post an ephemeral followup message.
        self.api.remember_interaction(
            action.event.action_id.clone(),
            action.application_id.clone(),
            action.token.clone(),
            action.event.chat.clone(),
        );
        // Spawned now, so the acknowledgement does not wait for earlier
        // records; only the bridge delivery keeps the chat's order.
        let lane = lane_key(&action.event.chat);
        self.lanes
            .push(lane, tokio::spawn(acknowledge(self.api.clone(), action)));
    }

    fn decode<T: DeserializeOwned>(&self, event: &str, data: Value) -> Option<T> {
        match serde_json::from_value(data) {
            Ok(value) => Some(value),
            Err(error) => {
                self.announce(
                    NoticeLevel::Warn,
                    format!("could not decode a discord {event} payload: {error}"),
                );
                None
            }
        }
    }

    fn announce(&self, level: NoticeLevel, message: String) {
        self.lanes
            .push_ready(NOTICE_LANE.to_owned(), vec![notice(level, message)]);
    }
}

/// Acknowledge a button press, then hand it to the bridge.
async fn acknowledge(api: DiscordApi, action: NormalizedAction) -> Vec<AdapterRecord> {
    let mut records = Vec::with_capacity(2);
    if let Some(token) = action.token.as_deref() {
        let acknowledgement = timeout(
            INTERACTION_ACK_TIMEOUT,
            api.defer_interaction(&action.event.action_id, token),
        )
        .await;
        let failure = match acknowledgement {
            Ok(Ok(())) => None,
            // API errors never carry the request URL or the token.
            Ok(Err(error)) => Some(format!("{}: {}", error.code, error.message)),
            Err(_) => Some("the callback did not answer in time".to_owned()),
        };
        if let Some(failure) = failure {
            records.push(notice(
                NoticeLevel::Warn,
                format!("discord interaction acknowledgement failed: {failure}"),
            ));
        }
    }
    records.push(AdapterRecord::Action(action.event));
    records
}

/// Fetches a message's attachments into the spool directory.
struct Downloader {
    api: DiscordApi,
    spool_dir: PathBuf,
    permits: Arc<Semaphore>,
}

impl Downloader {
    /// Download every attachment and return the warnings, then the message.
    async fn complete(self, message_id: String, message: NormalizedMessage) -> Vec<AdapterRecord> {
        let NormalizedMessage { mut event, pending } = message;
        let results = join_all(
            pending
                .iter()
                .map(|attachment| self.download(&message_id, attachment)),
        )
        .await;
        let mut records = Vec::new();
        for (attachment, result) in pending.iter().zip(results) {
            match result {
                Ok(downloaded) => event.attachments.push(downloaded),
                Err(error) => records.push(notice(
                    NoticeLevel::Warn,
                    format!(
                        "discord attachment {} was not downloaded: {error:#}",
                        attachment.attachment.name
                    ),
                )),
            }
        }
        records.push(AdapterRecord::Message(Box::new(event)));
        records
    }

    async fn download(&self, message_id: &str, pending: &PendingAttachment) -> Result<Attachment> {
        let _permit = self
            .permits
            .acquire()
            .await
            .context("the download limiter closed")?;
        let path = self.spool_dir.join(spool_file_name(
            message_id,
            &pending.id,
            &pending.attachment.name,
        ));
        let size = self
            .api
            .download_attachment(&pending.url, &path, ATTACHMENT_MAX_BYTES)
            .await?;
        let mut attachment = pending.attachment.clone();
        attachment.size = size;
        attachment.path = Some(path);
        Ok(attachment)
    }
}

fn notice(level: NoticeLevel, message: String) -> AdapterRecord {
    AdapterRecord::Notice(AdapterNotice {
        level,
        message,
        chat: None,
    })
}

/// Decide what a close frame from Discord means.
fn closed_by_discord(frame: Option<&CloseFrame>) -> SessionEnd {
    let Some(frame) = frame else {
        return SessionEnd::lost("discord closed the gateway without a close code");
    };
    let code = u16::from(&frame.code);
    let detail = if frame.reason.is_empty() {
        format!("close code {code}")
    } else {
        format!("close code {code}: {}", frame.reason.as_str())
    };
    match close_reaction(code) {
        CloseReaction::Resume => SessionEnd::lost(format!("discord closed the gateway ({detail})")),
        CloseReaction::Reidentify => SessionEnd::Reidentify {
            reason: format!("discord ended the gateway session ({detail})"),
            delay: Duration::ZERO,
        },
        CloseReaction::Fatal(hint) => {
            SessionEnd::Fatal(anyhow!("discord closed the gateway ({detail}): {hint}"))
        }
    }
}

/// Drop a connection without ending the session, so it can be resumed.
async fn close_resumable(sink: &mut Sink) {
    let frame = CloseFrame {
        code: CloseCode::from(RESUMABLE_CLOSE),
        reason: "reconnecting".into(),
    };
    let _ = timeout(CLOSE_TIMEOUT, sink.send(Message::Close(Some(frame)))).await;
}

async fn send_json(sink: &mut Sink, payload: Value) -> std::result::Result<(), SessionEnd> {
    match timeout(
        SEND_TIMEOUT,
        sink.send(Message::Text(payload.to_string().into())),
    )
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(SessionEnd::lost(format!(
            "sending a discord gateway frame failed: {error}"
        ))),
        Err(_) => Err(SessionEnd::lost(
            "sending a discord gateway frame timed out",
        )),
    }
}

/// A pseudo-random fraction in `[0, 1)` for jitter.
fn random_fraction() -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let bits = RandomState::new().hash_one(nanos) >> 11;
    bits as f64 / (1u64 << 53) as f64
}

/// A spool file name that cannot escape the spool directory and stays unique
/// per message and attachment.
pub fn spool_file_name(message_id: &str, attachment_id: &str, name: &str) -> String {
    const MAX_STEM_BYTES: usize = 100;
    const MAX_EXT_BYTES: usize = 16;

    let stem: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let stem = stem.trim_matches('.').trim();
    if stem.is_empty() {
        return format!("{message_id}-{attachment_id}-attachment");
    }
    let bounded = if stem.len() <= MAX_STEM_BYTES {
        stem.to_owned()
    } else if let Some((base, ext)) = stem.rsplit_once('.')
        && !base.is_empty()
        && !ext.is_empty()
        && ext.len() <= MAX_EXT_BYTES
    {
        let keep = MAX_STEM_BYTES.saturating_sub(ext.len() + 1);
        let prefix = base[..base.len().min(keep)].trim_end_matches('.');
        if prefix.is_empty() {
            stem[..MAX_STEM_BYTES].to_owned()
        } else {
            format!("{prefix}.{ext}")
        }
    } else {
        stem[..MAX_STEM_BYTES].to_owned()
    };
    format!("{message_id}-{attachment_id}-{bounded}")
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use tokio::{net::TcpListener, task::JoinHandle};
    use tokio_tungstenite::tungstenite::handshake::server;
    use vanora_plugin_sdk::channel::{HelloOk, PROTOCOL_VERSION};

    use super::*;

    const BOT_ID: &str = "1180000000000000100";

    #[test]
    fn identify_declares_the_message_intents() {
        let payload = identify_payload("bot-token");
        assert_eq!(payload["op"], 2);
        assert_eq!(payload["d"]["token"], "bot-token");
        assert_eq!(payload["d"]["intents"], 37_377);
        assert_eq!(
            payload["d"]["intents"],
            json!(
                INTENT_GUILDS
                    + INTENT_GUILD_MESSAGES
                    + INTENT_DIRECT_MESSAGES
                    + INTENT_MESSAGE_CONTENT
            )
        );
        assert_eq!(payload["d"]["properties"]["browser"], "vanora");
    }

    #[test]
    fn heartbeats_carry_the_last_sequence() {
        let first = heartbeat_payload(None);
        assert_eq!(first["op"], 1);
        assert_eq!(first["d"], Value::Null);
        let later = heartbeat_payload(Some(7));
        assert_eq!(later["op"], 1);
        assert_eq!(later["d"], 7);
    }

    #[test]
    fn resume_frames_name_the_session_and_sequence() {
        let payload = resume_payload("bot-token", "session-1", 42);
        assert_eq!(payload["op"], 6);
        assert_eq!(payload["d"]["token"], "bot-token");
        assert_eq!(payload["d"]["session_id"], "session-1");
        assert_eq!(payload["d"]["seq"], 42);
    }

    #[test]
    fn gateway_frames_map_to_commands() {
        let hello: GatewayPayload = serde_json::from_value(json!({
            "op": 10,
            "d": { "heartbeat_interval": 41250 }
        }))
        .expect("hello");
        assert_eq!(
            hello.command(),
            GatewayCommand::Hello {
                heartbeat_interval_ms: 41_250
            }
        );

        let dispatch: GatewayPayload = serde_json::from_value(json!({
            "op": 0,
            "s": 12,
            "t": "MESSAGE_CREATE",
            "d": { "id": "1" }
        }))
        .expect("dispatch");
        assert_eq!(dispatch.s, Some(12));
        match dispatch.command() {
            GatewayCommand::Dispatch { event, data } => {
                assert_eq!(event, "MESSAGE_CREATE");
                assert_eq!(data["id"], "1");
            }
            other => panic!("unexpected command {other:?}"),
        }

        for (frame, expected) in [
            (json!({ "op": 7 }), GatewayCommand::Reconnect),
            (
                json!({ "op": 9, "d": false }),
                GatewayCommand::InvalidSession { resumable: false },
            ),
            (
                json!({ "op": 9, "d": true }),
                GatewayCommand::InvalidSession { resumable: true },
            ),
            (
                json!({ "op": 9 }),
                GatewayCommand::InvalidSession { resumable: false },
            ),
            (json!({ "op": 11 }), GatewayCommand::HeartbeatAck),
            (json!({ "op": 1 }), GatewayCommand::HeartbeatRequest),
            (json!({ "op": 6 }), GatewayCommand::Ignored),
        ] {
            let payload: GatewayPayload = serde_json::from_value(frame).expect("payload");
            assert_eq!(payload.command(), expected);
        }
    }

    #[test]
    fn configuration_close_codes_are_fatal() {
        for code in [4004, 4010, 4011, 4012, 4013, 4014] {
            assert!(
                matches!(close_reaction(code), CloseReaction::Fatal(_)),
                "close code {code} must stop the adapter"
            );
        }
        for code in [4007, 4009] {
            assert_eq!(close_reaction(code), CloseReaction::Reidentify);
        }
        for code in [1000, 1001, 1006, 4000, 4001, 4002, 4003, 4005, 4008] {
            assert_eq!(close_reaction(code), CloseReaction::Resume);
        }
    }

    #[test]
    fn the_backoff_grows_until_a_session_stays_up() {
        let timing = GatewayTiming {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(8),
            stable_session: Duration::from_secs(60),
            ..GatewayTiming::default()
        };
        let mut backoff = Backoff::new(timing);
        let short = Some(Duration::from_secs(2));
        let delays: Vec<u64> = (0..6)
            .map(|attempt| {
                let lasted = if attempt % 2 == 0 { None } else { short };
                backoff.delay(lasted).as_secs()
            })
            .collect();
        assert_eq!(delays, vec![1, 2, 4, 8, 8, 8]);
        assert_eq!(backoff.delay(Some(Duration::from_secs(61))).as_secs(), 1);
        assert_eq!(backoff.delay(None).as_secs(), 2);
    }

    #[test]
    fn ready_yields_the_bot_and_resume_details() {
        let ready = parse_ready(&json!({
            "v": 10,
            "user": { "id": BOT_ID, "username": "vanora" },
            "session_id": "session-1",
            "resume_gateway_url": "wss://gateway-us-east1-b.discord.gg"
        }))
        .expect("ready");
        assert_eq!(ready.bot_id, BOT_ID);
        assert_eq!(ready.session_id.as_deref(), Some("session-1"));
        assert_eq!(
            ready.resume_url.as_deref(),
            Some("wss://gateway-us-east1-b.discord.gg")
        );
        assert!(parse_ready(&json!({ "session_id": "session-1" })).is_none());
    }

    #[test]
    fn resume_urls_must_be_secure_or_local() {
        assert_eq!(
            resume_connect_url("wss://gateway-us-east1-b.discord.gg").as_deref(),
            Some("wss://gateway-us-east1-b.discord.gg?v=10&encoding=json")
        );
        assert!(resume_connect_url("ws://127.0.0.1:9000/resume").is_some());
        assert!(resume_connect_url("ws://gateway.example").is_none());
        assert!(resume_connect_url("https://gateway.example").is_none());
        assert!(resume_connect_url("not a url").is_none());
    }

    #[test]
    fn spool_names_cannot_escape_the_spool_directory() {
        assert_eq!(
            spool_file_name("1180000000000000001", "1180000000000000500", "diagram.png"),
            "1180000000000000001-1180000000000000500-diagram.png"
        );
        assert_eq!(
            spool_file_name(
                "1180000000000000001",
                "1180000000000000500",
                "../../etc/passwd"
            ),
            "1180000000000000001-1180000000000000500-_.._etc_passwd"
        );
        assert_eq!(
            spool_file_name("1180000000000000001", "1180000000000000500", ".."),
            "1180000000000000001-1180000000000000500-attachment"
        );
    }

    type ServerSocket = WebSocketStream<TcpStream>;

    /// A websocket server standing in for the Discord gateway.
    struct MockGateway {
        base: String,
        connections: mpsc::UnboundedReceiver<(String, ServerSocket)>,
    }

    impl MockGateway {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind the mock gateway");
            let address = listener.local_addr().expect("mock gateway address");
            let (accepted, connections) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let accepted = accepted.clone();
                    tokio::spawn(async move {
                        let mut path = String::new();
                        // tungstenite fixes this signature.
                        #[allow(clippy::result_large_err)]
                        let callback = |request: &server::Request,
                                        response: server::Response|
                         -> std::result::Result<
                            server::Response,
                            server::ErrorResponse,
                        > {
                            path = request.uri().to_string();
                            Ok(response)
                        };
                        let socket = tokio_tungstenite::accept_hdr_async(stream, callback).await;
                        if let Ok(socket) = socket {
                            let _ = accepted.send((path, socket));
                        }
                    });
                }
            });
            Self {
                base: format!("ws://{address}"),
                connections,
            }
        }

        fn identify_url(&self) -> String {
            format!("{}/gateway", self.base)
        }

        fn resume_url(&self) -> String {
            format!("{}/resume", self.base)
        }

        /// The next connection from the adapter and the path it asked for.
        async fn accept(&mut self) -> (String, ServerSocket) {
            timeout(Duration::from_secs(10), self.connections.recv())
                .await
                .expect("the adapter connects in time")
                .expect("the mock gateway is running")
        }
    }

    async fn send(socket: &mut ServerSocket, frame: Value) {
        socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .expect("send a gateway frame");
    }

    /// The next JSON frame before `deadline`, or `None` once the adapter
    /// closed the connection or the deadline passed.
    async fn receive_until(socket: &mut ServerSocket, deadline: Instant) -> Option<Value> {
        loop {
            let frame = timeout(
                deadline.saturating_duration_since(Instant::now()),
                socket.next(),
            )
            .await
            .ok()?;
            match frame {
                Some(Ok(Message::Text(text))) => {
                    return Some(serde_json::from_str(text.as_str()).expect("a JSON frame"));
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    }

    async fn receive(socket: &mut ServerSocket) -> Option<Value> {
        receive_until(socket, Instant::now() + Duration::from_secs(10)).await
    }

    async fn close(socket: &mut ServerSocket, code: u16) {
        let _ = socket
            .close(Some(CloseFrame {
                code: CloseCode::from(code),
                reason: "mock".into(),
            }))
            .await;
    }

    fn hello(interval_ms: u64) -> Value {
        json!({ "op": 10, "d": { "heartbeat_interval": interval_ms } })
    }

    fn ready_frame(sequence: i64, resume_url: &str) -> Value {
        json!({
            "op": 0,
            "s": sequence,
            "t": "READY",
            "d": {
                "v": 10,
                "user": { "id": BOT_ID, "username": "vanora", "bot": true },
                "session_id": "session-1",
                "resume_gateway_url": resume_url
            }
        })
    }

    fn start_gateway(
        url: String,
        api_base: &str,
        spool_dir: PathBuf,
    ) -> (JoinHandle<Result<()>>, mpsc::Receiver<AdapterRecord>) {
        start_filtered_gateway(url, api_base, spool_dir, InboundFilter::pass_all())
    }

    fn start_filtered_gateway(
        url: String,
        api_base: &str,
        spool_dir: PathBuf,
        filter: InboundFilter,
    ) -> (JoinHandle<Result<()>>, mpsc::Receiver<AdapterRecord>) {
        let (out, records) = mpsc::channel(64);
        let api = DiscordApi::from_client(reqwest::Client::new(), api_base, "bot-token");
        let config = GatewayConfig {
            url: Some(url),
            token: "bot-token".to_owned(),
            spool_dir,
            filter,
        };
        let timing = GatewayTiming {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(50),
            stable_session: Duration::from_secs(60),
            hello_timeout: Duration::from_secs(5),
            reidentify_delay: (Duration::from_millis(10), Duration::from_millis(20)),
        };
        let gateway = Gateway::new(api, config, out).with_timing(timing);
        (tokio::spawn(gateway.run()), records)
    }

    async fn fatal_error(task: JoinHandle<Result<()>>) -> String {
        let result = timeout(Duration::from_secs(10), task)
            .await
            .expect("the gateway stops in time")
            .expect("join the gateway task");
        format!(
            "{:#}",
            result.expect_err("the gateway must stop with an error")
        )
    }

    fn temp_spool(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("vanora-discord-{name}-{}", std::process::id()))
    }

    #[tokio::test]
    async fn a_dropped_session_resumes_and_a_bad_token_is_fatal() {
        let mut mock = MockGateway::start().await;
        let (task, _records) = start_gateway(
            mock.identify_url(),
            "http://127.0.0.1:9",
            temp_spool("resume"),
        );

        let (path, mut first) = mock.accept().await;
        assert!(path.starts_with("/gateway"), "{path}");
        send(&mut first, hello(45_000)).await;
        let identify = receive(&mut first).await.expect("identify");
        assert_eq!(identify["op"], 2);
        send(&mut first, ready_frame(1, &mock.resume_url())).await;
        send(
            &mut first,
            json!({ "op": 0, "s": 5, "t": "TYPING_START", "d": {} }),
        )
        .await;
        close(&mut first, 4000).await;

        let (path, mut second) = mock.accept().await;
        assert!(path.starts_with("/resume"), "{path}");
        assert!(path.contains("v=10"), "{path}");
        send(&mut second, hello(45_000)).await;
        let resume = receive(&mut second).await.expect("resume");
        assert_eq!(resume["op"], 6);
        assert_eq!(resume["d"]["session_id"], "session-1");
        assert_eq!(resume["d"]["seq"], 5);
        assert_eq!(resume["d"]["token"], "bot-token");
        close(&mut second, 4004).await;

        let error = fatal_error(task).await;
        assert!(error.contains("4004"), "{error}");
        assert!(error.contains("DISCORD_BOT_TOKEN"), "{error}");
        assert!(!error.contains("bot-token"), "{error}");
    }

    #[tokio::test]
    async fn a_missing_heartbeat_ack_reconnects_and_resumes() {
        let mut mock = MockGateway::start().await;
        let (task, _records) = start_gateway(
            mock.identify_url(),
            "http://127.0.0.1:9",
            temp_spool("zombie"),
        );

        let (_, mut first) = mock.accept().await;
        send(&mut first, hello(100)).await;
        assert_eq!(receive(&mut first).await.expect("identify")["op"], 2);
        send(&mut first, ready_frame(1, &mock.resume_url())).await;
        let beat = receive(&mut first).await.expect("heartbeat");
        assert_eq!(beat["op"], 1);
        assert_eq!(beat["d"], 1);
        // No ACK: when the next beat is due the adapter drops the connection.
        assert!(
            receive(&mut first).await.is_none(),
            "the adapter must close a zombie connection"
        );

        let (path, mut second) = mock.accept().await;
        assert!(path.starts_with("/resume"), "{path}");
        send(&mut second, hello(45_000)).await;
        let resume = receive(&mut second).await.expect("resume");
        assert_eq!(resume["op"], 6);
        assert_eq!(resume["d"]["seq"], 1);
        close(&mut second, 4014).await;

        let error = fatal_error(task).await;
        assert!(error.contains("4014"), "{error}");
        assert!(error.contains("intent"), "{error}");
    }

    #[tokio::test]
    async fn a_non_resumable_invalid_session_identifies_again() {
        let mut mock = MockGateway::start().await;
        let (task, _records) = start_gateway(
            mock.identify_url(),
            "http://127.0.0.1:9",
            temp_spool("invalid"),
        );

        let (_, mut first) = mock.accept().await;
        send(&mut first, hello(45_000)).await;
        assert_eq!(receive(&mut first).await.expect("identify")["op"], 2);
        send(&mut first, ready_frame(1, &mock.resume_url())).await;
        send(&mut first, json!({ "op": 9, "d": false })).await;

        let (path, mut second) = mock.accept().await;
        assert!(path.starts_with("/gateway"), "{path}");
        send(&mut second, hello(45_000)).await;
        let identify = receive(&mut second).await.expect("identify");
        assert_eq!(identify["op"], 2, "a fresh session starts with identify");
        close(&mut second, 4013).await;
        assert!(fatal_error(task).await.contains("4013"));
    }

    #[tokio::test]
    async fn heartbeats_and_acknowledgements_do_not_wait_for_downloads() {
        let (callbacks, mut callback_paths) = mpsc::unbounded_channel();
        let app = Router::new().fallback(move |request: Request<Body>| {
            let callbacks = callbacks.clone();
            async move {
                let path = request.uri().path().to_owned();
                if path.starts_with("/attachments/") {
                    sleep(Duration::from_millis(1500)).await;
                    return Response::new(Body::from("data"));
                }
                let _ = callbacks.send(path);
                Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(Body::empty())
                    .expect("callback response")
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the mock api");
        let api_base = format!("http://{}", listener.local_addr().expect("api address"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let spool = temp_spool("downloads");
        let mut mock = MockGateway::start().await;
        let (task, mut records) = start_gateway(mock.identify_url(), &api_base, spool.clone());
        let (_, mut socket) = mock.accept().await;
        send(&mut socket, hello(100)).await;
        assert_eq!(receive(&mut socket).await.expect("identify")["op"], 2);
        send(&mut socket, ready_frame(1, &mock.resume_url())).await;
        send(
            &mut socket,
            json!({
                "op": 0, "s": 2, "t": "MESSAGE_CREATE",
                "d": {
                    "id": "1180000000000000001",
                    "channel_id": "1180000000000000200",
                    "guild_id": "1180000000000000300",
                    "author": { "id": "1180000000000000030", "username": "alice" },
                    "content": "look",
                    "attachments": [{
                        "id": "1180000000000000500",
                        "filename": "diagram.png",
                        "size": 4,
                        "url": format!("{api_base}/attachments/1/2/diagram.png"),
                        "content_type": "image/png"
                    }]
                }
            }),
        )
        .await;
        send(
            &mut socket,
            json!({
                "op": 0, "s": 3, "t": "INTERACTION_CREATE",
                "d": {
                    "id": "1180000000000000600",
                    "type": 3,
                    "token": "interaction-token",
                    "channel_id": "1180000000000000200",
                    "guild_id": "1180000000000000300",
                    "data": { "custom_id": "allow-7" },
                    "member": { "user": { "id": "1180000000000000030", "username": "alice" } }
                }
            }),
        )
        .await;

        // The download takes 1.5 s; heartbeats keep flowing meanwhile.
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut beats = 0;
        while let Some(frame) = receive_until(&mut socket, deadline).await {
            if frame["op"] == 1 {
                beats += 1;
                send(&mut socket, json!({ "op": 11 })).await;
            }
        }
        assert!(beats >= 5, "only {beats} heartbeats while downloading");
        assert_eq!(
            callback_paths.try_recv().ok().as_deref(),
            Some("/interactions/1180000000000000600/interaction-token/callback"),
            "the button press is acknowledged before the download ends"
        );

        // Heartbeats go unacknowledged from here on, so a "resuming" notice can arrive while the
        // download runs. Notices belong to no chat, so they no longer queue behind it; skip them.
        let mut chat_records = Vec::new();
        while chat_records.len() < 2 {
            let record = timeout(Duration::from_secs(10), records.recv())
                .await
                .expect("the chat's records arrive")
                .expect("record");
            if !matches!(record, AdapterRecord::Notice(_)) {
                chat_records.push(record);
            }
        }
        let mut chat_records = chat_records.into_iter();
        let message = chat_records.next().expect("message");
        let AdapterRecord::Message(message) = message else {
            panic!("expected the message first, got {message:?}");
        };
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].size, 4);
        let action = chat_records.next().expect("action");
        assert!(matches!(action, AdapterRecord::Action(_)), "{action:?}");

        task.abort();
        let _ = std::fs::remove_dir_all(&spool);
    }

    #[tokio::test]
    async fn ignored_messages_are_dropped_before_their_attachments_download() {
        const OWNER: &str = "1180000000000000030";
        let (requests, mut request_paths) = mpsc::unbounded_channel();
        let app = Router::new().fallback(move |request: Request<Body>| {
            let requests = requests.clone();
            async move {
                let _ = requests.send(request.uri().path().to_owned());
                Response::new(Body::from("data"))
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the mock api");
        let api_base = format!("http://{}", listener.local_addr().expect("api address"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let filter = InboundFilter::new(
            "discord",
            &HelloOk {
                protocol: PROTOCOL_VERSION,
                durable_inbound: false,
                bridge: "test".to_owned(),
                spool_dir: PathBuf::from("."),
                locale: "en".to_owned(),
                allowed_senders: Some(vec![OWNER.to_owned()]),
            },
        );

        let spool = temp_spool("filter");
        let mut mock = MockGateway::start().await;
        let (task, mut records) =
            start_filtered_gateway(mock.identify_url(), &api_base, spool.clone(), filter);
        let (_, mut socket) = mock.accept().await;
        send(&mut socket, hello(45_000)).await;
        assert_eq!(receive(&mut socket).await.expect("identify")["op"], 2);
        send(&mut socket, ready_frame(1, &mock.resume_url())).await;
        let message = |sequence: i64, id: &str, author: &str, content: &str| {
            json!({
                "op": 0, "s": sequence, "t": "MESSAGE_CREATE",
                "d": {
                    "id": id,
                    "channel_id": "1180000000000000200",
                    "guild_id": "1180000000000000300",
                    "author": { "id": author, "username": "someone" },
                    "content": content,
                    "attachments": [{
                        "id": "1180000000000000500",
                        "filename": "diagram.png",
                        "size": 4,
                        "url": format!("{api_base}/attachments/1/2/diagram.png"),
                        "content_type": "image/png"
                    }]
                }
            })
        };
        let mention = format!("<@{BOT_ID}> look");
        // A stranger, and an owner who does not address the bot in a guild.
        let stranger = message(2, "1180000000000000001", "1180000000000000099", &mention);
        send(&mut socket, stranger).await;
        send(
            &mut socket,
            message(3, "1180000000000000002", OWNER, "look"),
        )
        .await;
        send(
            &mut socket,
            message(4, "1180000000000000003", OWNER, &mention),
        )
        .await;

        let record = timeout(Duration::from_secs(10), records.recv())
            .await
            .expect("the owner's message arrives")
            .expect("record");
        let AdapterRecord::Message(event) = record else {
            panic!("expected the owner's message, got {record:?}");
        };
        assert_eq!(event.event_id, "1180000000000000003");
        assert_eq!(event.attachments.len(), 1);
        let mut downloads = Vec::new();
        while let Ok(path) = request_paths.try_recv() {
            downloads.push(path);
        }
        assert_eq!(
            downloads.len(),
            1,
            "only the owner's attachment: {downloads:?}"
        );
        assert!(records.try_recv().is_err());

        task.abort();
        let _ = std::fs::remove_dir_all(&spool);
    }

    #[test]
    fn spool_file_name_bounds_long_attachment_names() {
        let long_name = format!("{}.tar.gz", "a".repeat(300));
        let file = spool_file_name("1180000000000000001", "1180000000000000002", &long_name);
        assert!(
            file.len() < 160,
            "spool file name must fit well under 255 bytes: len={}",
            file.len()
        );
        assert!(file.ends_with(".gz"), "extension preserved: {file}");
    }
}
