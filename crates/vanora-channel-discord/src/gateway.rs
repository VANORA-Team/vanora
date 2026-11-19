//! Discord gateway session handling.

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep, sleep_until},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use vanora_channel::{AdapterNotice, AdapterRecord, Attachment, NoticeLevel};

use crate::{
    api::DiscordApi,
    capabilities::ATTACHMENT_MAX_BYTES,
    normalize::{NormalizedMessage, Normalizer, PendingAttachment, RawInteraction, RawMessage},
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

const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Used while no heartbeat interval is known yet, so the timer never fires.
const NO_HEARTBEAT_YET: Duration = Duration::from_secs(3600);
const INTERACTION_ACK_TIMEOUT: Duration = Duration::from_secs(2);

/// Where the adapter connects and where it spools downloaded attachments.
#[derive(Clone, Debug)]
pub struct GatewayConfig {
    pub url: String,
    pub token: String,
    pub spool_dir: PathBuf,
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
    /// The session started; `heartbeat_interval_ms` bounds the heartbeat.
    Hello { heartbeat_interval_ms: u64 },
    /// A dispatched event such as `MESSAGE_CREATE`.
    Dispatch { event: String, data: Value },
    /// Discord asks for a fresh connection.
    Reconnect,
    /// Discord invalidated the session; only a new process can recover.
    InvalidSession,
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
            9 => GatewayCommand::InvalidSession,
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

/// The identify frame this adapter sends after `hello`.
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

/// The heartbeat frame; `d` carries the last sequence number when known.
pub fn heartbeat_payload(sequence: Option<i64>) -> Value {
    json!({ "op": 1, "d": sequence })
}

/// A gateway failure the adapter has to react to.
enum SessionFault {
    /// Retry the connection.
    Recoverable(anyhow::Error),
    /// Give up; the supervisor restarts the adapter.
    Fatal(anyhow::Error),
}

/// The gateway side of the adapter.
pub struct Gateway {
    api: DiscordApi,
    config: GatewayConfig,
    out: mpsc::Sender<AdapterRecord>,
    normalizer: Normalizer,
}

impl Gateway {
    pub fn new(api: DiscordApi, config: GatewayConfig, out: mpsc::Sender<AdapterRecord>) -> Self {
        Self {
            api,
            config,
            out,
            normalizer: Normalizer::new(),
        }
    }

    /// Stay connected until a fatal gateway error occurs.
    pub async fn run(mut self) -> Result<()> {
        let mut backoff = INITIAL_BACKOFF;
        loop {
            match self.session().await {
                Ok(()) => {
                    self.announce(
                        NoticeLevel::Info,
                        "discord closed the gateway session; reconnecting".to_owned(),
                    )
                    .await;
                    backoff = INITIAL_BACKOFF;
                }
                Err(SessionFault::Fatal(error)) => return Err(error),
                Err(SessionFault::Recoverable(error)) => {
                    self.announce(
                        NoticeLevel::Warn,
                        format!("discord gateway connection lost: {error:#}"),
                    )
                    .await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
            sleep(backoff).await;
        }
    }

    /// Run one websocket session. `Ok(())` means Discord asked for a reconnect.
    async fn session(&mut self) -> std::result::Result<(), SessionFault> {
        let (socket, _) = connect_async(&self.config.url).await.map_err(|error| {
            SessionFault::Recoverable(anyhow!("connect the discord gateway: {error}"))
        })?;
        let (mut sink, mut stream) = socket.split();
        let mut last_sequence: Option<i64> = None;
        let mut heartbeat_interval = NO_HEARTBEAT_YET;
        let mut next_heartbeat: Option<Instant> = None;
        loop {
            let deadline = next_heartbeat.unwrap_or_else(|| Instant::now() + NO_HEARTBEAT_YET);
            tokio::select! {
                _ = sleep_until(deadline) => {
                    send_json(&mut sink, heartbeat_payload(last_sequence)).await?;
                    next_heartbeat = Some(Instant::now() + heartbeat_interval);
                }
                message = stream.next() => {
                    let Some(message) = message else {
                        return Err(SessionFault::Recoverable(anyhow!("the discord gateway closed the socket")));
                    };
                    let message = message.map_err(|error| {
                        SessionFault::Recoverable(anyhow!("read the discord gateway: {error}"))
                    })?;
                    let Message::Text(text) = message else {
                        if matches!(message, Message::Close(_)) {
                            return Ok(());
                        }
                        continue;
                    };
                    let payload: GatewayPayload = serde_json::from_str(text.as_str())
                        .map_err(|error| SessionFault::Recoverable(anyhow!("decode a gateway payload: {error}")))?;
                    if let Some(sequence) = payload.s {
                        last_sequence = Some(sequence);
                    }
                    match payload.command() {
                        GatewayCommand::Hello { heartbeat_interval_ms } => {
                            heartbeat_interval = Duration::from_millis(heartbeat_interval_ms.max(1));
                            next_heartbeat = Some(Instant::now() + heartbeat_interval);
                            send_json(&mut sink, identify_payload(&self.config.token)).await?;
                        }
                        GatewayCommand::HeartbeatRequest => {
                            send_json(&mut sink, heartbeat_payload(last_sequence)).await?;
                        }
                        GatewayCommand::HeartbeatAck | GatewayCommand::Ignored => {}
                        GatewayCommand::Dispatch { event, data } => self.dispatch(&event, data).await,
                        GatewayCommand::Reconnect => return Ok(()),
                        GatewayCommand::InvalidSession => {
                            return Err(SessionFault::Fatal(anyhow!(
                                "discord invalidated the gateway session (op 9); restart the adapter to identify again"
                            )));
                        }
                    }
                }
            }
        }
    }

    async fn dispatch(&mut self, event: &str, data: Value) {
        let outcome = match event {
            "READY" => ready_bot_id(&data)
                .map(|bot_id| self.normalizer.set_bot_id(bot_id))
                .ok_or_else(|| anyhow!("the READY payload carries no bot user id")),
            "MESSAGE_CREATE" => self.ingest_message(&data).await,
            "INTERACTION_CREATE" => self.ingest_interaction(&data).await,
            _ => Ok(()),
        };
        if let Err(error) = outcome {
            self.announce(
                NoticeLevel::Warn,
                format!("discord {event} handling failed: {error:#}"),
            )
            .await;
        }
    }

    async fn ingest_message(&mut self, data: &Value) -> Result<()> {
        let raw: RawMessage =
            serde_json::from_value(data.clone()).context("decode a MESSAGE_CREATE payload")?;
        let Some(mut message) = self.normalizer.message(&raw) else {
            return Ok(());
        };
        self.download_attachments(&raw.id, &mut message).await;
        self.out
            .send(AdapterRecord::Message(Box::new(message.event)))
            .await
            .map_err(|_| anyhow!("the bridge record queue is closed"))
    }

    async fn ingest_interaction(&mut self, data: &Value) -> Result<()> {
        let raw: RawInteraction =
            serde_json::from_value(data.clone()).context("decode an INTERACTION_CREATE payload")?;
        let Some(action) = self.normalizer.interaction(&raw) else {
            return Ok(());
        };
        if let Some(token) = action.token.as_deref() {
            let acknowledgement = tokio::time::timeout(
                INTERACTION_ACK_TIMEOUT,
                self.api.defer_interaction(&action.event.action_id, token),
            )
            .await;
            let failure = match acknowledgement {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{}: {}", error.code, error.message)),
                Err(_) => Some("the callback did not answer in time".to_owned()),
            };
            if let Some(failure) = failure {
                self.announce(
                    NoticeLevel::Warn,
                    format!("discord interaction acknowledgement failed: {failure}"),
                )
                .await;
            }
        }
        self.out
            .send(AdapterRecord::Action(action.event))
            .await
            .map_err(|_| anyhow!("the bridge record queue is closed"))
    }

    async fn download_attachments(&self, message_id: &str, message: &mut NormalizedMessage) {
        let mut attachments = Vec::with_capacity(message.pending.len());
        for pending in &message.pending {
            match self.download_attachment(message_id, pending).await {
                Ok(attachment) => attachments.push(attachment),
                Err(error) => {
                    self.announce(
                        NoticeLevel::Warn,
                        format!(
                            "discord attachment {} was not downloaded: {error:#}",
                            pending.attachment.name
                        ),
                    )
                    .await;
                }
            }
        }
        message.event.attachments = attachments;
    }

    async fn download_attachment(
        &self,
        message_id: &str,
        pending: &PendingAttachment,
    ) -> Result<Attachment> {
        let path = self.config.spool_dir.join(spool_file_name(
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

    async fn announce(&self, level: NoticeLevel, message: String) {
        let _ = self
            .out
            .send(AdapterRecord::Notice(AdapterNotice {
                level,
                message,
                chat: None,
            }))
            .await;
    }
}

async fn send_json(
    sink: &mut futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        Message,
    >,
    payload: Value,
) -> std::result::Result<(), SessionFault> {
    sink.send(Message::Text(payload.to_string().into()))
        .await
        .map_err(|error| {
            SessionFault::Recoverable(anyhow!("send a discord gateway frame: {error}"))
        })
}

fn ready_bot_id(data: &Value) -> Option<String> {
    data.get("user")
        .and_then(|user| user.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A spool file name that cannot escape the spool directory and stays unique
/// per message and attachment.
pub fn spool_file_name(message_id: &str, attachment_id: &str, name: &str) -> String {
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
    format!("{message_id}-{attachment_id}-{stem}")
}

#[cfg(test)]
mod tests {
    use super::*;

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

        for (op, expected) in [
            (7, GatewayCommand::Reconnect),
            (9, GatewayCommand::InvalidSession),
            (11, GatewayCommand::HeartbeatAck),
            (1, GatewayCommand::HeartbeatRequest),
            (6, GatewayCommand::Ignored),
        ] {
            let payload: GatewayPayload =
                serde_json::from_value(json!({ "op": op })).expect("payload");
            assert_eq!(payload.command(), expected);
        }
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
}
