//! Telegram channel adapter for the Vanora IM bridge.
//!
//! The adapter long polls `getUpdates` and turns updates into protocol records
//! while the bridge sends [`BridgeRecord`] actions back over standard input.
//! [`vanora_plugin_sdk::channel::sdk::serve`] runs every action in its own task, so a slow
//! Bot API call never holds up inbound updates. Attachment downloads run side
//! by side too, and only hold up later records of their own chat.

use std::{
    collections::HashSet,
    env, fs,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{BufReader, stdin, stdout},
    sync::{Semaphore, mpsc},
    time::{Instant, sleep},
};
use vanora_plugin_sdk::channel::{
    ActionError, ActionEvent, AdapterNotice, AdapterRecord, AdapterSession, Attachment,
    AttachmentCapability, AttachmentKind, BridgeRecord, ButtonsCapability, Capabilities,
    DeleteCapability, DeliveryMode, EditCapability, Hello, InboundCapability, Limits, MessageEvent,
    NoticeLevel, OutboundCapability, PROTOCOL_VERSION, StreamingCapability, TextCapability,
    ThreadKind, ThreadsCapability, error_code,
    sdk::{
        self, ChatLanes, DURABLE_INBOUND, Inbound, InboundFilter, InboundJournal, Performed,
        Platform, ServeOptions, lane_key,
    },
};

use crate::{
    telegram::{ApiError, BotUser, MAX_PHOTO_BYTES, TelegramClient},
    update::{MAX_ATTACHMENT_BYTES, MediaRequest},
};

mod markdown;
mod telegram;
#[cfg(test)]
mod test_support;
mod update;

const DEFAULT_API_BASE: &str = "https://api.telegram.org";
const DEFAULT_INSTANCE: &str = "telegram";
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(10);
const EVENT_CAPACITY: usize = 64;
const GET_ME_ATTEMPTS: u32 = 3;
/// Hard limit on one action. The client finishes within its own, shorter
/// budget; this only guards against a stuck task. The bridge waits 30 s.
const ACTION_DEADLINE: Duration = Duration::from_secs(25);
/// How long a button press waits for the bridge's `answer_action` before the
/// adapter answers it without text, so the client's spinner stops.
const CALLBACK_ANSWER_FALLBACK: Duration = Duration::from_secs(10);
/// Bots can delete a message only while it is younger than 48 hours.
const DELETE_WINDOW_MS: u64 = 48 * 60 * 60 * 1000;
/// Messages whose attachments download at the same time. Each download
/// holds up to [`MAX_ATTACHMENT_BYTES`] in memory.
const DOWNLOAD_CONCURRENCY: usize = 4;

/// Run the adapter on standard input and output, configured from the
/// environment, until the bridge closes the channel. Both the standalone
pub async fn run() -> Result<()> {
    let config = Config::from_env()?;
    let mut capabilities = telegram_capabilities();
    capabilities
        .extensions
        .insert(DURABLE_INBOUND.into(), true.into());
    let hello = Hello {
        protocol: PROTOCOL_VERSION,
        channel: "telegram".into(),
        instance: config.instance.clone(),
        account: None,
        capabilities,
    };
    let mut session = AdapterSession::start(BufReader::new(stdin()), stdout(), hello)
        .await
        .context("telegram channel handshake")?;
    let channel_spool = &session.hello_ok().spool_dir;
    let journal = session
        .hello_ok()
        .durable_inbound
        .then(|| InboundJournal::open(channel_spool, &config.instance))
        .transpose()?;
    let spool = channel_spool.join(&config.instance);
    fs::create_dir_all(&spool)
        .with_context(|| format!("create telegram spool directory {}", spool.display()))?;

    let client = TelegramClient::new(&config.api_base, &config.token)?;
    let bot = match get_me(&client).await {
        Ok(bot) => bot,
        Err(error) => {
            let message = format!("{error:#}");
            let _ = session
                .send(AdapterRecord::Notice(notice(NoticeLevel::Error, message)))
                .await;
            return Err(error);
        }
    };

    let filter = InboundFilter::new(&config.instance, session.hello_ok());
    let (outbound, inbox) = mpsc::channel(EVENT_CAPACITY);
    let adapter = Adapter::new(client, outbound);
    let mut poller = Poller::new(adapter.clone(), bot, spool, filter);
    poller.journal = journal.map(Arc::new);
    let polling_adapter = adapter.clone();
    tokio::spawn(async move {
        if let Err(error) = poller.run().await {
            let notice = notice(
                NoticeLevel::Error,
                format!("Telegram inbound journal: {error:#}"),
            );
            let _ = polling_adapter.outbound.send(Inbound::Fatal(notice)).await;
        }
    });
    sdk::serve(session, Arc::new(adapter), inbox, serve_options()).await
}

fn serve_options() -> ServeOptions {
    ServeOptions::new("telegram").with_deadline(ACTION_DEADLINE)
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
    Capabilities {
        text: TextCapability {
            max_len: 4096,
            length_unit: vanora_plugin_sdk::channel::LengthUnit::Utf16,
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
            attachments: AttachmentCapability {
                kinds: vec![AttachmentKind::Image, AttachmentKind::File],
                max_bytes: MAX_ATTACHMENT_BYTES,
                delivery: vec![DeliveryMode::LocalPath],
            },
        },
        outbound: OutboundCapability {
            attachments: AttachmentCapability {
                kinds: vec![AttachmentKind::Image],
                max_bytes: MAX_PHOTO_BYTES,
                delivery: vec![DeliveryMode::LocalPath],
            },
        },
        typing: true,
        reply: true,
        ephemeral: false,
        delete: DeleteCapability {
            supported: true,
            max_age_ms: Some(DELETE_WINDOW_MS),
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

/// Button presses forwarded to the bridge and not answered yet.
#[derive(Clone, Default)]
struct PendingCallbacks(Arc<Mutex<HashSet<String>>>);

impl PendingCallbacks {
    /// Start waiting for an answer; false when the press is already pending.
    fn insert(&self, query_id: &str) -> bool {
        self.lock().insert(query_id.to_owned())
    }

    /// Stop waiting; true when the press was still unanswered.
    fn take(&self, query_id: &str) -> bool {
        self.lock().remove(query_id)
    }

    fn lock(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// State shared by the poller and the action tasks.
#[derive(Clone)]
struct Adapter {
    client: TelegramClient,
    callbacks: PendingCallbacks,
    outbound: mpsc::Sender<Inbound>,
    callback_fallback: Duration,
}

impl Platform for Adapter {
    fn perform(
        &self,
        action: BridgeRecord,
        _deadline: Instant,
    ) -> impl Future<Output = Performed> + Send {
        // Every Bot API call already finishes within the client's own, shorter
        // budget; `serve` only guards against a stuck task.
        self.handle(action)
    }
}

impl Adapter {
    fn new(client: TelegramClient, outbound: mpsc::Sender<Inbound>) -> Self {
        Self {
            client,
            callbacks: PendingCallbacks::default(),
            outbound,
            callback_fallback: CALLBACK_ANSWER_FALLBACK,
        }
    }

    /// Hand a record to the bridge writer; false once the adapter is stopping.
    async fn emit(&self, record: AdapterRecord) -> bool {
        self.outbound.send(Inbound::Record(record)).await.is_ok()
    }

    async fn handle(&self, action: BridgeRecord) -> Performed {
        let client = &self.client;
        let failed = |error: ApiError| Performed::failed(error.into_action_error());
        match action {
            // `serve` answers the handshake itself, so this never happens.
            BridgeRecord::HelloOk(_) => Performed::failed(ActionError {
                code: error_code::INVALID_REQUEST.to_owned(),
                message: "hello_ok is not an action".to_owned(),
                retry_after_ms: None,
                permanent: true,
            }),
            BridgeRecord::Post(post) => match client.post(&post).await {
                Ok(posted) => Performed {
                    result: Ok(Some(posted.message_id)),
                    notices: posted
                        .undelivered
                        .map(|message| AdapterNotice {
                            level: NoticeLevel::Warn,
                            message,
                            chat: Some(post.chat.clone()),
                        })
                        .into_iter()
                        .collect(),
                },
                Err(error) => failed(error),
            },
            BridgeRecord::Edit(edit) => match client.edit(&edit).await {
                Ok(()) => Performed::ok(Some(edit.message_id.clone())),
                Err(error) => failed(error),
            },
            BridgeRecord::Delete(delete) => match client.delete(&delete).await {
                Ok(()) => Performed::ok(None),
                Err(error) => failed(error),
            },
            BridgeRecord::Typing(typing) => match client.typing(&typing).await {
                Ok(()) => Performed::ok(None),
                Err(error) => failed(error),
            },
            BridgeRecord::AnswerAction(answer) => {
                // Cancel the fallback. If it already answered, Telegram calls
                // this query stale and the client treats that as success.
                self.callbacks.take(&answer.action_id);
                match client
                    .answer_callback_query(&answer.action_id, answer.text.as_deref(), answer.alert)
                    .await
                {
                    Ok(()) => Performed::ok(None),
                    Err(error) => failed(error),
                }
            }
        }
    }

    /// Leave a forwarded press for the bridge to answer, with its text, but
    /// answer it without text if the bridge has not within the fallback
    /// delay. Telegram accepts one answer per query.
    fn await_answer(&self, query_id: &str) {
        if !self.callbacks.insert(query_id) {
            return;
        }
        let adapter = self.clone();
        let query_id = query_id.to_owned();
        tokio::spawn(async move {
            sleep(adapter.callback_fallback).await;
            if adapter.callbacks.take(&query_id) {
                adapter.answer_without_text(&query_id).await;
            }
        });
    }

    /// Answer a press the bridge never sees, so its spinner stops.
    fn answer_now(&self, query_id: &str) {
        let adapter = self.clone();
        let query_id = query_id.to_owned();
        tokio::spawn(async move { adapter.answer_without_text(&query_id).await });
    }

    async fn answer_without_text(&self, query_id: &str) {
        if let Err(error) = self
            .client
            .answer_callback_query(query_id, None, false)
            .await
        {
            self.emit(AdapterRecord::Notice(notice(
                NoticeLevel::Warn,
                format!("answer callback {query_id} failed: {}", error.message),
            )))
            .await;
        }
    }
}

#[derive(Deserialize, Serialize)]
enum PendingUpdate {
    Message {
        event: Box<MessageEvent>,
        media: Vec<MediaRequest>,
    },
    Action(Box<ActionEvent>),
}

impl PendingUpdate {
    fn event_id(&self) -> &str {
        match self {
            Self::Message { event, .. } => &event.event_id,
            Self::Action(event) => &event.event_id,
        }
    }
}

/// Turns Telegram updates into records for the bridge.
///
/// Messages the bridge would ignore are dropped before their attachments are
/// downloaded. Downloads run side by side, and each chat's records stay in
/// update order on its lane, so one large file holds up only its own chat.
struct Poller {
    adapter: Adapter,
    bot: BotUser,
    spool: PathBuf,
    filter: InboundFilter,
    lanes: ChatLanes,
    downloads: Arc<Semaphore>,
    journal: Option<Arc<InboundJournal>>,
}

impl Poller {
    /// Call it inside a tokio runtime; the lanes start their writer task.
    fn new(adapter: Adapter, bot: BotUser, spool: PathBuf, filter: InboundFilter) -> Self {
        let lanes = ChatLanes::new(adapter.outbound.clone());
        Self {
            adapter,
            bot,
            spool,
            filter,
            lanes,
            downloads: Arc::new(Semaphore::new(DOWNLOAD_CONCURRENCY)),
            journal: None,
        }
    }

    /// Confirm updates with the next poll only after retaining the events the
    /// bridge needs, including the descriptors for unfinished downloads.
    async fn run(self) -> Result<()> {
        if let Some(journal) = &self.journal {
            for update in journal.pending()? {
                self.queue(update);
            }
        }
        let mut offset = 0i64;
        let mut backoff = INITIAL_BACKOFF;
        while !self.adapter.outbound.is_closed() {
            match self.adapter.client.get_updates(offset).await {
                Ok(updates) => {
                    backoff = INITIAL_BACKOFF;
                    for update in updates {
                        let next = update.update_id.saturating_add(1);
                        self.dispatch(update)?;
                        offset = offset.max(next);
                    }
                }
                Err(error) if error.is_token_rejected() => {
                    // Every later call fails the same way; polling on would
                    // only hide the problem behind an endless stream of
                    // warnings.
                    let notice = notice(
                        NoticeLevel::Error,
                        format!(
                            "telegram rejected the bot token ({}); stopping the adapter",
                            error.message
                        ),
                    );
                    let _ = self.adapter.outbound.send(Inbound::Fatal(notice)).await;
                    return Ok(());
                }
                Err(error) => {
                    let notice = AdapterRecord::Notice(notice(
                        NoticeLevel::Warn,
                        format!("telegram getUpdates failed: {}", error.message),
                    ));
                    if !self.adapter.emit(notice).await {
                        return Ok(());
                    }
                    sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
        Ok(())
    }

    fn dispatch(&self, update: telegram::Update) -> Result<()> {
        if let Some(message) = &update.message {
            let (event, media) = update::message_event(update.update_id, message, &self.bot);
            if self.filter.admits_message(&event)
                && (!event.text.trim().is_empty() || !media.is_empty())
            {
                self.stage(PendingUpdate::Message {
                    event: Box::new(event),
                    media,
                })?;
            }
        }
        if let Some(query) = &update.callback_query {
            match update::action_event(query) {
                Some(action) => self.stage(PendingUpdate::Action(Box::new(action)))?,
                None => self.adapter.answer_now(&query.id),
            }
        }
        Ok(())
    }

    fn stage(&self, update: PendingUpdate) -> Result<()> {
        if let Some(journal) = &self.journal
            && !journal.stage(update.event_id(), &update)?
        {
            return Ok(());
        }
        self.queue(update);
        Ok(())
    }

    fn queue(&self, update: PendingUpdate) {
        match update {
            PendingUpdate::Action(action) => {
                // Register before forwarding so the bridge's answer finds it.
                self.adapter.await_answer(&action.action_id);
                self.lanes
                    .push_ready(lane_key(&action.chat), vec![AdapterRecord::Action(*action)]);
            }
            PendingUpdate::Message { event, media } => {
                let key = lane_key(&event.chat);
                if media.is_empty() {
                    self.lanes
                        .push_ready(key, vec![AdapterRecord::Message(event)]);
                    return;
                }
                let task = tokio::spawn(message_records(
                    self.adapter.client.clone(),
                    self.spool.clone(),
                    Arc::clone(&self.downloads),
                    self.journal.clone(),
                    *event,
                    media,
                ));
                self.lanes.push(key, task);
            }
        }
    }
}

/// Download a message's media into the spool, then build its records: the
/// message first, then a notice for every attachment that was skipped.
async fn message_records(
    client: TelegramClient,
    spool: PathBuf,
    downloads: Arc<Semaphore>,
    journal: Option<Arc<InboundJournal>>,
    mut event: MessageEvent,
    media: Vec<MediaRequest>,
) -> Vec<AdapterRecord> {
    let mut notices: Vec<AdapterRecord> = Vec::new();
    // One slot covers the message's downloads, which run one after another.
    let _slot = if media.iter().any(|request| !request.too_large()) {
        downloads.acquire_owned().await.ok()
    } else {
        None
    };
    for request in media {
        if request.too_large() {
            notices.push(AdapterRecord::Notice(notice(
                NoticeLevel::Warn,
                skipped_attachment(&request),
            )));
            continue;
        }
        match download_attachment(&client, &spool, &request).await {
            Ok(attachment) => event.attachments.push(attachment),
            Err(error) => notices.push(AdapterRecord::Notice(notice(
                NoticeLevel::Warn,
                format!("download attachment {} failed: {error:#}", request.name),
            ))),
        }
    }
    if event.text.trim().is_empty() && event.attachments.is_empty() {
        if let Some(journal) = journal.as_deref() {
            let _ = journal.complete(&event.event_id);
        }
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
    let destination = spool.join(&request.stored_name);
    if destination.parent() != Some(spool) {
        bail!("attachment name {:?} leaves the spool", request.stored_name);
    }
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
    use axum::http::StatusCode;
    use serde_json::json;
    use tokio::{
        io::{DuplexStream, ReadHalf, WriteHalf, duplex, split},
        time::timeout,
    };
    use vanora_plugin_sdk::channel::{
        ActionOptions, AnswerAction, ChatKind, ChatRef, Document, HelloOk, MAX_RECORD_BYTES,
        PostAction, read_record, write_record,
    };

    use super::*;
    use crate::test_support::{MockTelegram, TempFile, image};

    type TestSession = AdapterSession<BufReader<ReadHalf<DuplexStream>>, WriteHalf<DuplexStream>>;

    /// The bridge's end of a test session.
    struct Bridge {
        read: BufReader<ReadHalf<DuplexStream>>,
        write: WriteHalf<DuplexStream>,
    }

    impl Bridge {
        async fn send(&mut self, record: BridgeRecord) {
            write_record(&mut self.write, &record)
                .await
                .expect("write bridge record");
        }

        async fn receive(&mut self) -> AdapterRecord {
            let line = timeout(
                Duration::from_secs(10),
                read_record(&mut self.read, MAX_RECORD_BYTES),
            )
            .await
            .expect("an adapter record in time")
            .expect("read adapter record")
            .expect("the adapter keeps the channel open");
            serde_json::from_slice(&line).expect("decode adapter record")
        }
    }

    async fn session() -> (TestSession, Bridge) {
        let (adapter_side, bridge_side) = duplex(1 << 16);
        let (adapter_read, adapter_write) = split(adapter_side);
        let (bridge_read, bridge_write) = split(bridge_side);
        let mut bridge = Bridge {
            read: BufReader::new(bridge_read),
            write: bridge_write,
        };
        let hello = Hello {
            protocol: PROTOCOL_VERSION,
            channel: "telegram".into(),
            instance: "telegram".into(),
            account: None,
            capabilities: telegram_capabilities(),
        };
        let (session, ()) = tokio::join!(
            AdapterSession::start(BufReader::new(adapter_read), adapter_write, hello),
            async {
                assert!(matches!(bridge.receive().await, AdapterRecord::Hello(_)));
                bridge
                    .send(BridgeRecord::HelloOk(HelloOk {
                        protocol: PROTOCOL_VERSION,
                        durable_inbound: false,
                        bridge: "test".into(),
                        spool_dir: std::env::temp_dir(),
                        locale: "en".into(),
                        allowed_senders: None,
                    }))
                    .await;
            }
        );
        (session.expect("handshake"), bridge)
    }

    async fn adapter(mock: &MockTelegram) -> (Adapter, mpsc::Receiver<Inbound>) {
        let client = TelegramClient::new(&mock.base, "TEST:TOKEN").expect("client");
        let (outbound, queue) = mpsc::channel(EVENT_CAPACITY);
        (Adapter::new(client, outbound), queue)
    }

    fn poller(adapter: &Adapter, spool: &Path, filter: InboundFilter) -> Poller {
        Poller::new(adapter.clone(), bot(), spool.to_path_buf(), filter)
    }

    /// The next record the poller hands to the bridge writer.
    async fn next_record(queue: &mut mpsc::Receiver<Inbound>) -> AdapterRecord {
        match timeout(Duration::from_secs(10), queue.recv())
            .await
            .expect("a record in time")
            .expect("the adapter keeps running")
        {
            Inbound::Record(record) => record,
            Inbound::Fatal(notice) => panic!("unexpected fatal notice {notice:?}"),
        }
    }

    fn document_update(update_id: i64, from: i64, chat: i64) -> telegram::Update {
        serde_json::from_value(json!({
            "update_id": update_id,
            "message": {
                "message_id": update_id,
                "date": 1,
                "from": { "id": from, "first_name": "Ada" },
                "chat": { "id": chat, "type": "private" },
                "document": { "file_id": "d", "file_name": "report.pdf", "file_size": 4 }
            }
        }))
        .expect("document fixture")
    }

    fn text_update(update_id: i64, from: i64, chat: i64, text: &str) -> telegram::Update {
        serde_json::from_value(json!({
            "update_id": update_id,
            "message": {
                "message_id": update_id,
                "date": 1,
                "from": { "id": from, "first_name": "Ada" },
                "chat": { "id": chat, "type": "private" },
                "text": text
            }
        }))
        .expect("text fixture")
    }

    fn temp_spool(name: &str) -> PathBuf {
        let spool =
            std::env::temp_dir().join(format!("vanora-telegram-{name}-{}", std::process::id()));
        fs::create_dir_all(&spool).expect("spool");
        spool
    }

    fn chat() -> ChatRef {
        ChatRef {
            id: "7".into(),
            thread_id: None,
            kind: ChatKind::Dm,
            title: None,
        }
    }

    fn post(id: &str, markdown: &str) -> PostAction {
        PostAction {
            id: id.into(),
            chat: chat(),
            document: Document {
                markdown: markdown.into(),
                buttons: Vec::new(),
                attachments: Vec::new(),
            },
            reply_to: None,
            options: ActionOptions::default(),
        }
    }

    fn bot() -> BotUser {
        BotUser {
            id: 500,
            username: Some("vanorabot".into()),
        }
    }

    fn callback_update(query_id: &str) -> telegram::Update {
        serde_json::from_value(json!({
            "update_id": 40,
            "callback_query": {
                "id": query_id,
                "from": { "id": 77, "first_name": "Ada" },
                "data": "token-1",
                "message": { "message_id": 80, "date": 30, "chat": { "id": 7, "type": "private" } }
            }
        }))
        .expect("callback fixture")
    }

    #[test]
    fn capabilities_declare_the_telegram_platform() {
        let capabilities = telegram_capabilities();
        capabilities.validate().expect("capabilities validate");
        assert_eq!(capabilities.text.max_len, 4096);
        assert_eq!(
            capabilities.text.length_unit,
            vanora_plugin_sdk::channel::LengthUnit::Utf16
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
        assert_eq!(
            capabilities.outbound.attachments.max_bytes,
            10 * 1024 * 1024,
            "sendPhoto accepts photos up to 10 MB"
        );
        assert!(capabilities.typing);
        assert!(capabilities.reply);
        assert!(capabilities.delete.supported);
        assert_eq!(
            capabilities.delete.max_age_ms,
            Some(48 * 60 * 60 * 1000),
            "bots delete messages younger than 48 hours"
        );
        assert!(capabilities.async_send);
    }

    #[test]
    fn skipped_attachments_are_explained_in_a_notice() {
        let request = MediaRequest {
            file_id: "f".into(),
            kind: AttachmentKind::File,
            name: "big.bin".into(),
            stored_name: "1-0-big.bin".into(),
            mime: None,
            size: MAX_ATTACHMENT_BYTES + 1,
        };
        let message = skipped_attachment(&request);
        assert!(message.contains("big.bin"));
        assert!(message.contains("download limit"));
    }

    #[test]
    fn an_action_always_replies_before_the_bridge_gives_up() {
        assert!(telegram::ACTION_BUDGET < ACTION_DEADLINE);
        assert!(ACTION_DEADLINE < Duration::from_secs(30));
    }

    #[tokio::test]
    async fn actions_do_not_hold_up_inbound_records() {
        let mock = MockTelegram::start(
            StatusCode::OK,
            json!({ "ok": true, "result": { "message_id": 42 } }),
        )
        .await;
        mock.delay("sendMessage", Duration::from_millis(500));
        let (adapter, queue) = adapter(&mock).await;
        let (session, mut bridge) = session().await;
        let inbound = adapter.clone();
        tokio::spawn(sdk::serve(
            session,
            Arc::new(adapter),
            queue,
            serve_options(),
        ));

        bridge
            .send(BridgeRecord::Post(Box::new(post("p1", "slow"))))
            .await;
        // Give the loop time to pick the post up, then deliver an update.
        sleep(Duration::from_millis(100)).await;
        assert!(
            inbound
                .emit(AdapterRecord::Notice(notice(NoticeLevel::Info, "inbound")))
                .await
        );

        match bridge.receive().await {
            AdapterRecord::Notice(notice) => assert_eq!(notice.message, "inbound"),
            other => panic!("the update waited for the post: {other:?}"),
        }
        match bridge.receive().await {
            AdapterRecord::Reply(reply) => {
                assert_eq!(reply.reply_to, "p1");
                assert!(reply.ok);
                assert_eq!(reply.message_id.as_deref(), Some("42"));
            }
            other => panic!("expected the post reply, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_partial_post_replies_ok_and_warns_about_the_image() {
        let mock = MockTelegram::start(
            StatusCode::OK,
            json!({ "ok": true, "result": { "message_id": 42 } }),
        )
        .await;
        mock.on(
            "sendPhoto",
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error_code": 400, "description": "Bad Request: IMAGE_PROCESS_FAILED" }),
        );
        let (adapter, _queue) = adapter(&mock).await;
        let file = TempFile::new("main-partial.png", b"png");
        let mut action = post("p2", "caption text");
        action.document.attachments = vec![image(&file, "plot.png")];

        let performed = adapter.handle(BridgeRecord::Post(Box::new(action))).await;
        assert_eq!(
            performed.result,
            Ok(Some("42".to_owned())),
            "the text is out; a retry would repeat it"
        );
        assert_eq!(performed.notices.len(), 1);
        let warning = &performed.notices[0];
        assert_eq!(warning.level, NoticeLevel::Warn);
        assert!(warning.message.contains("plot.png"), "{}", warning.message);
        assert_eq!(
            warning.chat.as_ref().map(|chat| chat.id.as_str()),
            Some("7")
        );
    }

    #[tokio::test]
    async fn an_unanswered_press_is_answered_without_text_after_the_fallback() {
        let mock = MockTelegram::ok().await;
        let (mut adapter, mut queue) = adapter(&mock).await;
        adapter.callback_fallback = Duration::from_millis(50);

        poller(&adapter, Path::new("."), InboundFilter::pass_all())
            .dispatch(callback_update("cb-1"))
            .expect("dispatch");
        match next_record(&mut queue).await {
            AdapterRecord::Action(action) => {
                assert_eq!(action.action_id, "cb-1");
                assert_eq!(action.value, "token-1");
            }
            other => panic!("expected one action event, got {other:?}"),
        }
        assert!(
            mock.calls_to("answerCallbackQuery").is_empty(),
            "the bridge gets the first chance to answer"
        );

        sleep(Duration::from_millis(400)).await;
        let calls = mock.calls_to("answerCallbackQuery");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].body, json!({ "callback_query_id": "cb-1" }));
    }

    #[tokio::test]
    async fn the_bridge_answer_carries_its_text_and_cancels_the_fallback() {
        let mock = MockTelegram::ok().await;
        let (mut adapter, mut queue) = adapter(&mock).await;
        adapter.callback_fallback = Duration::from_millis(200);

        poller(&adapter, Path::new("."), InboundFilter::pass_all())
            .dispatch(callback_update("cb-2"))
            .expect("dispatch");
        assert!(matches!(
            next_record(&mut queue).await,
            AdapterRecord::Action(_)
        ));
        let performed = adapter
            .handle(BridgeRecord::AnswerAction(AnswerAction {
                id: "ans-1".into(),
                action_id: "cb-2".into(),
                text: Some("This request is no longer active.".into()),
                alert: true,
            }))
            .await;
        assert_eq!(performed.result, Ok(None));

        sleep(Duration::from_millis(500)).await;
        let calls = mock.calls_to("answerCallbackQuery");
        assert_eq!(calls.len(), 1, "Telegram takes one answer per query");
        assert_eq!(calls[0].body["callback_query_id"], "cb-2");
        assert_eq!(calls[0].body["text"], "This request is no longer active.");
        assert_eq!(calls[0].body["show_alert"], true);
    }

    #[tokio::test]
    async fn a_rejected_token_stops_the_adapter_with_an_error_notice() {
        let mock = MockTelegram::start(
            StatusCode::UNAUTHORIZED,
            json!({ "ok": false, "error_code": 401, "description": "Unauthorized" }),
        )
        .await;
        let (adapter, mut queue) = adapter(&mock).await;
        let poller =
            tokio::spawn(poller(&adapter, Path::new("."), InboundFilter::pass_all()).run());
        let fatal = timeout(Duration::from_secs(10), queue.recv())
            .await
            .expect("the poller reports in time")
            .expect("an outbound record");
        let Inbound::Fatal(notice) = fatal else {
            panic!("a rejected token must be fatal");
        };
        assert_eq!(notice.level, NoticeLevel::Error);
        assert!(
            notice.message.contains("Unauthorized"),
            "{}",
            notice.message
        );
        timeout(Duration::from_secs(5), poller)
            .await
            .expect("the poller stops")
            .expect("poller task")
            .expect("poller result");
        assert_eq!(mock.calls_to("getUpdates").len(), 1, "no retries");

        let (session, mut bridge) = session().await;
        adapter
            .outbound
            .send(Inbound::Fatal(notice.clone()))
            .await
            .expect("queue");
        let error = sdk::serve(session, Arc::new(adapter), queue, serve_options())
            .await
            .expect_err("the adapter exits with an error");
        assert!(error.to_string().contains("rejected the bot token"));
        match bridge.receive().await {
            AdapterRecord::Notice(sent) => assert_eq!(sent, notice),
            other => panic!("expected the error notice, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_next_poll_acknowledges_an_attachment_only_after_journaling_it() {
        let mock = MockTelegram::ok().await;
        mock.on(
            "getUpdates",
            StatusCode::OK,
            json!({ "ok": true, "result": [{
                "update_id": 81,
                "message": {
                    "message_id": 81,
                    "date": 1,
                    "from": { "id": 77, "first_name": "Ada" },
                    "chat": { "id": 77, "type": "private" },
                    "document": { "file_id": "d", "file_name": "report.pdf", "file_size": 4 }
                }
            }] }),
        );
        let (first_adapter, mut first_queue) = adapter(&mock).await;
        let spool = temp_spool("inbound-journal");
        let mut first = poller(&first_adapter, &spool, InboundFilter::pass_all());
        first.journal = Some(Arc::new(
            InboundJournal::open(&spool, "telegram").expect("journal"),
        ));
        let _hold_downloads = Arc::clone(&first.downloads)
            .acquire_many_owned(DOWNLOAD_CONCURRENCY as u32)
            .await
            .expect("all download permits");
        let polling = tokio::spawn(first.run());
        timeout(Duration::from_secs(5), async {
            while !mock
                .calls_to("getUpdates")
                .iter()
                .any(|call| call.body["offset"] == 82)
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Telegram saw the advanced offset");
        let journal = InboundJournal::open(&spool, "telegram").expect("reopen journal");
        let pending = journal
            .pending::<PendingUpdate>()
            .expect("read pending event");
        assert!(
            matches!(&pending[..], [PendingUpdate::Message { event, media }]
            if event.event_id == "81" && media[0].file_id == "d")
        );
        assert!(first_queue.try_recv().is_err());

        polling.abort();
        assert!(polling.await.expect_err("stopped poller").is_cancelled());
        mock.on(
            "getUpdates",
            StatusCode::OK,
            json!({"ok": true, "result": []}),
        );
        mock.on(
            "getFile",
            StatusCode::OK,
            json!({"ok": true, "result": {"file_path": "documents/recovered.pdf"}}),
        );
        mock.file("documents/recovered.pdf", b"%PDF");
        let (second_adapter, mut second_queue) = adapter(&mock).await;
        let mut second = poller(&second_adapter, &spool, InboundFilter::pass_all());
        second.journal = Some(Arc::new(journal));
        let restarted = tokio::spawn(second.run());
        let AdapterRecord::Message(message) = next_record(&mut second_queue).await else {
            panic!("expected a recovered message");
        };
        assert_eq!(message.event_id, "81");
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(
            fs::read(message.attachments[0].path.as_ref().expect("spooled file")).expect("file"),
            b"%PDF",
        );
        restarted.abort();
        let _ = restarted.await;
        fs::remove_dir_all(spool).expect("remove test spool");
    }

    #[tokio::test]
    async fn attachments_with_the_same_name_get_separate_spool_files() {
        let mock = MockTelegram::start(
            StatusCode::OK,
            json!({ "ok": true, "result": { "file_path": "documents/file_1.pdf" } }),
        )
        .await;
        mock.file("documents/file_1.pdf", b"%PDF");
        let (adapter, mut queue) = adapter(&mock).await;
        let spool = temp_spool("spool");

        let poller = poller(&adapter, &spool, InboundFilter::pass_all());
        poller
            .dispatch(document_update(50, 77, 77))
            .expect("dispatch");
        poller
            .dispatch(document_update(51, 77, 77))
            .expect("dispatch");
        let mut paths = Vec::new();
        for event_id in ["50", "51"] {
            let AdapterRecord::Message(event) = next_record(&mut queue).await else {
                panic!("expected the message of update {event_id}");
            };
            assert_eq!(
                event.event_id, event_id,
                "a chat's records keep their order"
            );
            let attachment = &event.attachments[0];
            assert_eq!(attachment.name, "report.pdf");
            let path = attachment.path.clone().expect("local path");
            assert_eq!(path.parent(), Some(spool.as_path()));
            assert_eq!(fs::read(&path).expect("spooled file"), b"%PDF");
            paths.push(path);
        }
        assert_ne!(paths[0], paths[1]);
        let _ = fs::remove_dir_all(&spool);
    }

    #[tokio::test]
    async fn a_slow_download_holds_up_only_its_own_chat() {
        let mock = MockTelegram::start(
            StatusCode::OK,
            json!({ "ok": true, "result": { "file_path": "documents/file_1.pdf" } }),
        )
        .await;
        mock.file("documents/file_1.pdf", b"%PDF");
        mock.delay("getFile", Duration::from_millis(800));
        let (adapter, mut queue) = adapter(&mock).await;
        let spool = temp_spool("lanes");

        let poller = poller(&adapter, &spool, InboundFilter::pass_all());
        poller
            .dispatch(document_update(60, 77, 77))
            .expect("dispatch");
        poller
            .dispatch(text_update(61, 77, 77, "after the file"))
            .expect("dispatch");
        poller
            .dispatch(text_update(62, 88, 88, "another chat"))
            .expect("dispatch");
        let order: Vec<String> = [
            next_record(&mut queue).await,
            next_record(&mut queue).await,
            next_record(&mut queue).await,
        ]
        .into_iter()
        .map(|record| match record {
            AdapterRecord::Message(event) => event.event_id,
            other => panic!("expected a message, got {other:?}"),
        })
        .collect();
        assert_eq!(order, ["62", "60", "61"]);
        let _ = fs::remove_dir_all(&spool);
    }

    #[tokio::test]
    async fn messages_the_bridge_ignores_are_dropped_before_any_download() {
        let mock = MockTelegram::start(
            StatusCode::OK,
            json!({ "ok": true, "result": { "file_path": "documents/file_1.pdf" } }),
        )
        .await;
        mock.file("documents/file_1.pdf", b"%PDF");
        let (adapter, mut queue) = adapter(&mock).await;
        let spool = temp_spool("filter");
        let hello_ok = HelloOk {
            protocol: PROTOCOL_VERSION,
            durable_inbound: false,
            bridge: "test".into(),
            spool_dir: spool.clone(),
            locale: "en".into(),
            allowed_senders: Some(vec!["77".into()]),
        };

        let poller = poller(&adapter, &spool, InboundFilter::new("telegram", &hello_ok));
        poller
            .dispatch(document_update(70, 99, 99))
            .expect("dispatch");
        poller
            .dispatch(text_update(71, 77, 77, "from the owner"))
            .expect("dispatch");
        let AdapterRecord::Message(event) = next_record(&mut queue).await else {
            panic!("expected the owner's message");
        };
        assert_eq!(event.event_id, "71");
        assert!(
            mock.calls_to("getFile").is_empty(),
            "the stranger's attachment was not fetched"
        );
        assert!(queue.try_recv().is_err());
        let _ = fs::remove_dir_all(&spool);
    }

    #[tokio::test]
    async fn skipped_media_only_update_settles_inbound_journal() {
        let mock = MockTelegram::start(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "description": "boom" }),
        )
        .await;
        let (adapter, mut queue) = adapter(&mock).await;
        let spool = temp_spool("skipped-media-journal");
        let journal = Arc::new(InboundJournal::open(&spool, "telegram").expect("journal"));
        let mut poller = poller(&adapter, &spool, InboundFilter::pass_all());
        poller.journal = Some(Arc::clone(&journal));
        poller
            .dispatch(document_update(91, 77, 77))
            .expect("dispatch");
        let AdapterRecord::Notice(warn) = next_record(&mut queue).await else {
            panic!("expected a download failure notice");
        };
        assert!(warn.message.contains("download attachment"), "{warn:?}");
        let pending = journal
            .pending::<PendingUpdate>()
            .expect("read pending journal");
        assert!(
            pending.is_empty(),
            "skipped media-only update must be settled in the inbound journal"
        );
        let _ = fs::remove_dir_all(&spool);
    }
}
