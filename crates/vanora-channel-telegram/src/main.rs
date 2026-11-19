//! Telegram channel adapter for the Vanora IM bridge.
//!
//! The adapter long polls `getUpdates` and turns updates into protocol records
//! while the bridge sends [`BridgeRecord`] actions back over standard input.

use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::{BufReader, stdin, stdout},
    sync::mpsc,
    time::sleep,
};
use vanora_channel::{
    ActionReply, AdapterNotice, AdapterRecord, AdapterSession, Attachment, AttachmentCapability,
    AttachmentKind, BridgeRecord, ButtonsCapability, Capabilities, DeleteCapability, DeliveryMode,
    EditCapability, Hello, InboundCapability, Limits, NoticeLevel, OutboundCapability,
    PROTOCOL_VERSION, StreamingCapability, TextCapability, ThreadKind, ThreadsCapability,
};

use crate::{
    telegram::{ApiError, BotUser, TelegramClient},
    update::{MAX_ATTACHMENT_BYTES, MediaRequest},
};

mod markdown;
mod telegram;
mod update;

const DEFAULT_API_BASE: &str = "https://api.telegram.org";
const DEFAULT_INSTANCE: &str = "telegram";
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(10);
const EVENT_CAPACITY: usize = 64;
const GET_ME_ATTEMPTS: u32 = 3;

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::from_env()?;
    let hello = Hello {
        protocol: PROTOCOL_VERSION,
        channel: "telegram".into(),
        instance: config.instance.clone(),
        account: None,
        capabilities: telegram_capabilities(),
    };
    let mut session = AdapterSession::start(BufReader::new(stdin()), stdout(), hello)
        .await
        .context("telegram channel handshake")?;
    let spool = session.hello_ok().spool_dir.join(&config.instance);
    fs::create_dir_all(&spool)
        .with_context(|| format!("create telegram spool directory {}", spool.display()))?;

    let client = TelegramClient::new(&config.api_base, &config.token)?;
    let bot = get_me(&client).await?;

    let (records, mut incoming) = mpsc::channel(EVENT_CAPACITY);
    tokio::spawn(poll_updates(client.clone(), bot, spool, records));

    loop {
        let next = tokio::select! {
            action = session.next_action() => match action.context("read bridge action")? {
                Some(action) => Next::Action(action),
                None => Next::Closed,
            },
            record = incoming.recv() => match record {
                Some(record) => Next::Record(Box::new(record)),
                None => Next::Closed,
            },
        };
        match next {
            Next::Closed => break,
            Next::Action(action) => {
                if let Some(reply) = handle_action(&client, action).await {
                    session.reply(reply).await.context("send action reply")?;
                }
            }
            Next::Record(record) => session.send(*record).await.context("send record")?,
        }
    }
    Ok(())
}

/// What one iteration of the adapter loop produced.
enum Next {
    Action(BridgeRecord),
    Record(Box<AdapterRecord>),
    Closed,
}

struct Config {
    token: String,
    api_base: String,
    instance: String,
}

impl Config {
    fn from_env() -> Result<Self> {
        let token = env::var("TELEGRAM_BOT_TOKEN")
            .ok()
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .context("TELEGRAM_BOT_TOKEN is required")?;
        let api_base = env::var("TELEGRAM_API_BASE")
            .ok()
            .map(|base| base.trim().to_owned())
            .filter(|base| !base.is_empty())
            .unwrap_or_else(|| DEFAULT_API_BASE.to_owned());
        validate_api_base(&api_base)?;
        let instance = env::var("TELEGRAM_INSTANCE")
            .ok()
            .map(|instance| instance.trim().to_owned())
            .filter(|instance| !instance.is_empty())
            .unwrap_or_else(|| DEFAULT_INSTANCE.to_owned());
        Ok(Self {
            token,
            api_base,
            instance,
        })
    }
}

fn validate_api_base(api_base: &str) -> Result<()> {
    let url = reqwest::Url::parse(api_base).context("parse TELEGRAM_API_BASE")?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if url.host_str().is_some_and(is_loopback_host) => Ok(()),
        "http" => bail!("TELEGRAM_API_BASE must use https for a non-loopback host"),
        scheme => bail!("TELEGRAM_API_BASE must use http or https, not {scheme:?}"),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

fn telegram_capabilities() -> Capabilities {
    let attachments = AttachmentCapability {
        kinds: vec![AttachmentKind::Image, AttachmentKind::File],
        max_bytes: MAX_ATTACHMENT_BYTES,
        delivery: vec![DeliveryMode::LocalPath],
    };
    Capabilities {
        text: TextCapability {
            max_len: 4096,
            length_unit: vanora_channel::LengthUnit::Utf16,
        },
        edit: EditCapability {
            supported: true,
            min_interval_ms: 1000,
            max_age_ms: None,
            notifies: false,
        },
        streaming: StreamingCapability::default(),
        buttons: ButtonsCapability {
            supported: true,
            max_rows: 8,
            max_per_row: 5,
            callback_data_max_bytes: 64,
        },
        threads: ThreadsCapability {
            supported: true,
            kinds: vec![ThreadKind::Topic],
            max_depth: 1,
        },
        inbound: InboundCapability {
            attachments: attachments.clone(),
        },
        outbound: OutboundCapability {
            attachments: AttachmentCapability {
                kinds: vec![AttachmentKind::Image],
                delivery: vec![DeliveryMode::LocalPath],
                ..attachments
            },
        },
        typing: true,
        reply: true,
        ephemeral: false,
        delete: DeleteCapability {
            supported: true,
            max_age_ms: None,
        },
        async_send: true,
        sync_reply_deadline_ms: None,
        addressing: Default::default(),
        limits: Limits::default(),
        extensions: Default::default(),
    }
}

async fn get_me(client: &TelegramClient) -> Result<BotUser> {
    let mut backoff = INITIAL_BACKOFF;
    for attempt in 1..=GET_ME_ATTEMPTS {
        match client.get_me().await {
            Ok(bot) => return Ok(bot),
            Err(error) => {
                if error.permanent || attempt == GET_ME_ATTEMPTS {
                    bail!("telegram getMe failed: {}", error.message);
                }
                eprintln!(
                    "vanora-channel-telegram: getMe failed: {}; retrying",
                    error.message
                );
                sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
    unreachable!("the retry loop always returns")
}

async fn handle_action(client: &TelegramClient, action: BridgeRecord) -> Option<ActionReply> {
    match action {
        BridgeRecord::HelloOk(_) => None,
        BridgeRecord::Post(post) => Some(match client.post(&post).await {
            Ok(message_id) => ok_reply(&post.id, Some(message_id)),
            Err(error) => error_reply(&post.id, error),
        }),
        BridgeRecord::Edit(edit) => Some(match client.edit(&edit).await {
            Ok(()) => ok_reply(&edit.id, Some(edit.message_id.clone())),
            Err(error) => error_reply(&edit.id, error),
        }),
        BridgeRecord::Delete(delete) => Some(match client.delete(&delete).await {
            Ok(()) => ok_reply(&delete.id, None),
            Err(error) => error_reply(&delete.id, error),
        }),
        BridgeRecord::Typing(typing) => Some(match client.typing(&typing).await {
            Ok(()) => ok_reply(&typing.id, None),
            Err(error) => error_reply(&typing.id, error),
        }),
        BridgeRecord::AnswerAction(answer) => Some(
            match client
                .answer_callback_query(&answer.action_id, answer.text.as_deref(), answer.alert)
                .await
            {
                Ok(()) => ok_reply(&answer.id, None),
                Err(error) => error_reply(&answer.id, error),
            },
        ),
    }
}

fn ok_reply(id: &str, message_id: Option<String>) -> ActionReply {
    ActionReply {
        reply_to: id.to_owned(),
        ok: true,
        message_id,
        error: None,
    }
}

fn error_reply(id: &str, error: ApiError) -> ActionReply {
    ActionReply {
        reply_to: id.to_owned(),
        ok: false,
        message_id: None,
        error: Some(error.into_action_error()),
    }
}

async fn poll_updates(
    client: TelegramClient,
    bot: BotUser,
    spool: PathBuf,
    records: mpsc::Sender<AdapterRecord>,
) {
    let mut offset = 0i64;
    let mut backoff = INITIAL_BACKOFF;
    loop {
        match client.get_updates(offset).await {
            Ok(updates) => {
                backoff = INITIAL_BACKOFF;
                for update in updates {
                    offset = offset.max(update.update_id.saturating_add(1));
                    for record in collect_records(&client, &bot, &spool, update).await {
                        if records.send(record).await.is_err() {
                            return;
                        }
                    }
                }
            }
            Err(error) => {
                let notice = AdapterRecord::Notice(notice(
                    NoticeLevel::Warn,
                    format!("telegram getUpdates failed: {}", error.message),
                ));
                if records.send(notice).await.is_err() {
                    return;
                }
                sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

async fn collect_records(
    client: &TelegramClient,
    bot: &BotUser,
    spool: &Path,
    update: telegram::Update,
) -> Vec<AdapterRecord> {
    let mut records = Vec::new();
    if let Some(message) = &update.message {
        records.extend(message_records(client, bot, spool, update.update_id, message).await);
    }
    if let Some(query) = &update.callback_query {
        if let Some(action) = update::action_event(query) {
            records.push(AdapterRecord::Action(action));
        }
        // Telegram shows a spinner on the pressed button until the query is
        // answered, so acknowledge it before the bridge decides what to do.
        if let Err(error) = client.answer_callback_query(&query.id, None, false).await {
            records.push(AdapterRecord::Notice(notice(
                NoticeLevel::Warn,
                format!("answer callback {} failed: {}", query.id, error.message),
            )));
        }
    }
    records
}

async fn message_records(
    client: &TelegramClient,
    bot: &BotUser,
    spool: &Path,
    update_id: i64,
    message: &telegram::Message,
) -> Vec<AdapterRecord> {
    let (mut event, media) = update::message_event(update_id, message, bot);
    let mut notices: Vec<AdapterRecord> = Vec::new();
    for request in media {
        if request.too_large() {
            notices.push(AdapterRecord::Notice(notice(
                NoticeLevel::Warn,
                skipped_attachment(&request),
            )));
            continue;
        }
        match download_attachment(client, spool, &request).await {
            Ok(attachment) => event.attachments.push(attachment),
            Err(error) => notices.push(AdapterRecord::Notice(notice(
                NoticeLevel::Warn,
                format!("download attachment {} failed: {error:#}", request.name),
            ))),
        }
    }
    if event.text.trim().is_empty() && event.attachments.is_empty() {
        return notices;
    }
    notices.insert(0, AdapterRecord::Message(Box::new(event)));
    notices
}

fn skipped_attachment(request: &MediaRequest) -> String {
    format!(
        "skipped attachment {} ({} bytes) over the {MAX_ATTACHMENT_BYTES} byte download limit",
        request.name, request.size
    )
}

async fn download_attachment(
    client: &TelegramClient,
    spool: &Path,
    request: &MediaRequest,
) -> Result<Attachment> {
    let file_path = client
        .get_file_path(&request.file_id)
        .await
        .map_err(|error| anyhow!("getFile: {}", error.message))?;
    let bytes = client
        .download(&file_path, MAX_ATTACHMENT_BYTES)
        .await
        .map_err(|error| anyhow!("download {file_path}: {}", error.message))?;
    if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
        bail!(
            "attachment is {} bytes, over the {MAX_ATTACHMENT_BYTES} byte limit",
            bytes.len()
        );
    }
    let destination = spool.join(&request.name);
    tokio::fs::write(&destination, &bytes)
        .await
        .with_context(|| format!("write attachment {}", destination.display()))?;
    Ok(Attachment {
        kind: request.kind,
        name: request.name.clone(),
        mime: request.mime.clone(),
        size: bytes.len() as u64,
        path: Some(destination),
        data: None,
    })
}

fn notice(level: NoticeLevel, message: impl Into<String>) -> AdapterNotice {
    AdapterNotice {
        level,
        message: message.into(),
        chat: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_declare_the_telegram_platform() {
        let capabilities = telegram_capabilities();
        capabilities.validate().expect("capabilities validate");
        assert_eq!(capabilities.text.max_len, 4096);
        assert_eq!(
            capabilities.text.length_unit,
            vanora_channel::LengthUnit::Utf16
        );
        assert!(capabilities.edit.supported);
        assert_eq!(capabilities.edit.min_interval_ms, 1000);
        assert_eq!(capabilities.buttons.max_rows, 8);
        assert_eq!(capabilities.buttons.max_per_row, 5);
        assert_eq!(capabilities.buttons.callback_data_max_bytes, 64);
        assert_eq!(capabilities.threads.kinds, vec![ThreadKind::Topic]);
        assert_eq!(capabilities.threads.max_depth, 1);
        assert_eq!(
            capabilities.inbound.attachments.kinds,
            vec![AttachmentKind::Image, AttachmentKind::File]
        );
        assert_eq!(
            capabilities.inbound.attachments.max_bytes,
            MAX_ATTACHMENT_BYTES
        );
        assert_eq!(
            capabilities.inbound.attachments.delivery,
            vec![DeliveryMode::LocalPath]
        );
        assert_eq!(
            capabilities.outbound.attachments.kinds,
            vec![AttachmentKind::Image]
        );
        assert!(capabilities.typing);
        assert!(capabilities.reply);
        assert!(capabilities.delete.supported);
        assert!(capabilities.async_send);
    }

    #[test]
    fn skipped_attachments_are_explained_in_a_notice() {
        let request = MediaRequest {
            file_id: "f".into(),
            kind: AttachmentKind::File,
            name: "big.bin".into(),
            mime: None,
            size: MAX_ATTACHMENT_BYTES + 1,
        };
        let message = skipped_attachment(&request);
        assert!(message.contains("big.bin"));
        assert!(message.contains("download limit"));
    }
}
