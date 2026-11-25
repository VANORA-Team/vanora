//! HTTP webhook front end for Feishu event callbacks.

use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header::HeaderName},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{
        OwnedSemaphorePermit, Semaphore,
        mpsc::{self, OwnedPermit},
        oneshot,
    },
};
use vanora_im::channel::{
    ActionEvent, AdapterRecord, ChatRef,
    sdk::{InboundJournal, lane_key},
};

use crate::{
    adapter::FeishuAdapter,
    config::FeishuConfig,
    crypto,
    event::{self, Callback, NormalizedMessage},
};

/// Path Feishu delivers event callbacks to.
pub const EVENT_PATH: &str = "/feishu/event";
/// Request signature header Feishu sets for encrypted apps.
const SIGNATURE_HEADER: HeaderName = HeaderName::from_static("x-lark-signature");
/// Request timestamp header the signature covers.
const TIMESTAMP_HEADER: HeaderName = HeaderName::from_static("x-lark-request-timestamp");
/// Request nonce header the signature covers.
const NONCE_HEADER: HeaderName = HeaderName::from_static("x-lark-request-nonce");

/// The callback endpoint: configuration, adapter, and the bridge record sink.
pub struct Webhook {
    config: FeishuConfig,
    adapter: Arc<FeishuAdapter>,
    records: mpsc::Sender<AdapterRecord>,
    permits: Arc<Semaphore>,
    tails: Arc<Mutex<HashMap<String, LaneTail>>>,
    journal: Option<InboundJournal>,
    admission: Mutex<()>,
    queue_wait: Duration,
}

struct LaneTail {
    id: Arc<()>,
    written: oneshot::Receiver<()>,
}

#[derive(Deserialize, Serialize)]
enum PendingCallback {
    Message(Box<NormalizedMessage>),
    Action(Box<ActionEvent>),
}

impl PendingCallback {
    fn needs_download(&self) -> bool {
        matches!(self, Self::Message(message) if !message.downloads.is_empty())
    }

    fn event_id(&self) -> &str {
        match self {
            Self::Message(message) => &message.event.event_id,
            Self::Action(action) => &action.event_id,
        }
    }

    fn chat(&self) -> &ChatRef {
        match self {
            Self::Message(message) => &message.event.chat,
            Self::Action(action) => &action.chat,
        }
    }
}

/// Bound concurrent callback downloads so a flood cannot exhaust memory.
const MAX_INFLIGHT_CALLBACKS: usize = 8;
/// Feishu event bodies are small; images are downloaded by key, not inline.
const MAX_CALLBACK_BODY_BYTES: usize = 1024 * 1024;
/// How long a callback waits for room in the bridge queue. Feishu expects an
/// answer within 3 seconds and redelivers a callback it got no 2xx for.
const QUEUE_WAIT: Duration = Duration::from_secs(2);

impl Webhook {
    /// Build the webhook state.
    pub fn new(
        config: FeishuConfig,
        adapter: Arc<FeishuAdapter>,
        records: mpsc::Sender<AdapterRecord>,
    ) -> Arc<Self> {
        Self::with_queue_wait(config, adapter, records, QUEUE_WAIT, None)
    }

    pub(crate) fn durable(
        config: FeishuConfig,
        adapter: Arc<FeishuAdapter>,
        records: mpsc::Sender<AdapterRecord>,
        journal: InboundJournal,
    ) -> Arc<Self> {
        Self::with_queue_wait(config, adapter, records, QUEUE_WAIT, Some(journal))
    }

    fn with_queue_wait(
        config: FeishuConfig,
        adapter: Arc<FeishuAdapter>,
        records: mpsc::Sender<AdapterRecord>,
        queue_wait: Duration,
        journal: Option<InboundJournal>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            adapter,
            records,
            permits: Arc::new(Semaphore::new(MAX_INFLIGHT_CALLBACKS)),
            tails: Arc::default(),
            journal,
            admission: Mutex::new(()),
            queue_wait,
        })
    }

    /// The address the webhook binds.
    pub fn listen(&self) -> SocketAddr {
        self.config.listen
    }

    /// The axum application serving the callback path.
    pub fn router(webhook: Arc<Self>) -> Router {
        Router::new()
            .route(EVENT_PATH, post(handle))
            .layer(DefaultBodyLimit::max(MAX_CALLBACK_BODY_BYTES))
            .with_state(webhook)
    }

    /// Verify, decode, and route one callback body.
    ///
    /// The process acknowledges admitted events after committing them to its
    /// journal. Image downloads finish in the background, in order per chat.
    pub async fn receive(&self, headers: &HeaderMap, body: &[u8]) -> (StatusCode, Value) {
        let payload = match event::decode(body, self.config.encrypt_key.as_deref()) {
            Ok(payload) => payload,
            Err(error) => {
                eprintln!("feishu: rejected callback: {error:#}");
                return invalid_callback();
            }
        };
        // Feishu sends the url_verification challenge without signature
        // headers, as its SDKs expect; the verification token (and, for an
        // encrypted app, the decryption) authenticates it, and answering only
        // echoes the challenge.
        if !event::is_url_verification(&payload)
            && let Some(encrypt_key) = self.config.encrypt_key.as_deref()
        {
            let timestamp = header_str(headers, &TIMESTAMP_HEADER);
            let nonce = header_str(headers, &NONCE_HEADER);
            let signature = header_str(headers, &SIGNATURE_HEADER);
            let (Some(timestamp), Some(nonce), Some(signature)) = (timestamp, nonce, signature)
            else {
                return (
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "missing Feishu signature headers" }),
                );
            };
            if !crypto::verify(encrypt_key, timestamp, nonce, body, signature) {
                return (
                    StatusCode::FORBIDDEN,
                    json!({ "error": "Feishu signature mismatch" }),
                );
            }
            if !crypto::timestamp_is_fresh(timestamp, crypto::unix_now_secs()) {
                return (
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "stale Feishu callback" }),
                );
            }
        }

        let bot_open_id = self.adapter.bot_open_id();
        match event::interpret(
            &payload,
            self.config.verification_token.as_deref(),
            bot_open_id.as_deref(),
        ) {
            Ok(Callback::Challenge(challenge)) => {
                (StatusCode::OK, json!({ "challenge": challenge }))
            }
            Ok(Callback::Message(message)) if self.adapter.admits(&message.event) => {
                self.admit(PendingCallback::Message(message)).await
            }
            Ok(Callback::Message(_)) => (StatusCode::OK, json!({})),
            Ok(Callback::Action(action)) => self.admit(PendingCallback::Action(action)).await,
            Ok(Callback::Ignored(reason)) => {
                eprintln!("feishu: ignoring callback: {reason}");
                (StatusCode::OK, json!({}))
            }
            Err(error) => {
                eprintln!("feishu: rejected callback: {error:#}");
                invalid_callback()
            }
        }
    }

    async fn admit(&self, callback: PendingCallback) -> (StatusCode, Value) {
        let download = if callback.needs_download() {
            let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
                return busy();
            };
            Some(permit)
        } else {
            None
        };
        let Some(slot) = self.reserve().await else {
            return busy();
        };
        // The journal order and lane order must match even when different
        // runtime workers receive callbacks concurrently.
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(journal) = &self.journal {
            match journal.stage(callback.event_id(), &callback) {
                Ok(true) => {}
                Ok(false) => return (StatusCode::OK, json!({})),
                Err(error) => {
                    eprintln!("feishu: could not persist callback: {error:#}");
                    return busy();
                }
            }
        }
        self.deliver(callback, slot, download);
        (StatusCode::OK, json!({}))
    }

    /// Replay all unsettled callbacks before accepting fresh webhook traffic,
    /// while the adapter's writer is already draining the output channel.
    pub(crate) async fn recover(&self) -> Result<()> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        for callback in journal.pending::<PendingCallback>()? {
            let download = if callback.needs_download() {
                Some(Arc::clone(&self.permits).acquire_owned().await?)
            } else {
                None
            };
            let slot = self.records.clone().reserve_owned().await?;
            self.deliver(callback, slot, download);
        }
        Ok(())
    }

    fn deliver(
        &self,
        callback: PendingCallback,
        slot: OwnedPermit<AdapterRecord>,
        download: Option<OwnedSemaphorePermit>,
    ) {
        let adapter = Arc::clone(&self.adapter);
        self.enqueue(lane_key(callback.chat()), slot, async move {
            let _download = download;
            match callback {
                PendingCallback::Message(message) => adapter.emit_message(*message).await,
                PendingCallback::Action(action) => adapter.emit_action(*action),
            }
        });
    }

    fn enqueue(
        &self,
        key: String,
        slot: OwnedPermit<AdapterRecord>,
        record: impl Future<Output = AdapterRecord> + Send + 'static,
    ) {
        let (report, written) = oneshot::channel();
        let id = Arc::new(());
        let tails = Arc::clone(&self.tails);
        let previous = tails.lock().unwrap_or_else(PoisonError::into_inner).insert(
            key.clone(),
            LaneTail {
                id: id.clone(),
                written,
            },
        );
        tokio::spawn(async move {
            // Queue before downloading so later callbacks cannot overtake this
            // one, but let downloads run in parallel across and within chats.
            let record = record.await;
            if let Some(previous) = previous {
                let _ = previous.written.await;
            }
            slot.send(record);
            let mut tails = tails.lock().unwrap_or_else(PoisonError::into_inner);
            if tails
                .get(&key)
                .is_some_and(|tail| Arc::ptr_eq(&tail.id, &id))
            {
                tails.remove(&key);
            }
            let _ = report.send(());
        });
    }

    /// A slot in the bridge queue, waiting briefly for one to free up.
    async fn reserve(&self) -> Option<OwnedPermit<AdapterRecord>> {
        match tokio::time::timeout(self.queue_wait, self.records.clone().reserve_owned()).await {
            Ok(Ok(slot)) => Some(slot),
            Ok(Err(_)) => {
                eprintln!("feishu: the bridge record queue is closed");
                None
            }
            Err(_) => {
                eprintln!("feishu: the bridge record queue is full; Feishu will redeliver");
                None
            }
        }
    }
}

/// The answer to a callback the adapter cannot take yet; Feishu redelivers it.
fn busy() -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({ "error": "Feishu callback queue is busy" }),
    )
}

fn invalid_callback() -> (StatusCode, Value) {
    (
        StatusCode::BAD_REQUEST,
        json!({ "error": "invalid Feishu callback" }),
    )
}

/// Bind the configured address and serve callbacks until the process exits.
pub async fn serve(webhook: Arc<Webhook>) -> Result<()> {
    let listen = webhook.listen();
    if !listen.ip().is_loopback() && std::env::var_os("FEISHU_ALLOW_PLAINTEXT").is_none() {
        anyhow::bail!(
            "refusing to bind the Feishu webhook on {listen} without TLS; set FEISHU_ALLOW_PLAINTEXT=1 only behind a TLS reverse proxy"
        );
    }
    let listener = TcpListener::bind(webhook.listen())
        .await
        .with_context(|| format!("bind the Feishu webhook on {}", webhook.listen()))?;
    axum::serve(listener, Webhook::router(webhook))
        .await
        .context(
            "serve the Feishu webhook; check that Feishu can reach the configured listen address",
        )
}

async fn handle(State(webhook): State<Arc<Webhook>>, headers: HeaderMap, body: Bytes) -> Response {
    let (status, payload) = webhook.receive(&headers, &body).await;
    (status, Json(payload)).into_response()
}

fn header_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vanora_im::channel::AdapterRecord;

    use super::*;
    use crate::{adapter::FeishuAdapter, api::FeishuApi, crypto};

    fn encrypt_key() -> String {
        "app-encrypt-key".into()
    }

    fn config() -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_1".into(),
            app_secret: "secret".into(),
            verification_token: Some("verify-token".into()),
            encrypt_key: None,
            listen: "127.0.0.1:0".parse().expect("address"),
            api_base: "http://127.0.0.1:1".into(),
            instance: "feishu".into(),
            bot_open_id: None,
        }
    }

    fn webhook(config: FeishuConfig) -> (Arc<Webhook>, mpsc::Receiver<AdapterRecord>) {
        webhook_with_queue(config, 8)
    }

    fn webhook_with_queue(
        config: FeishuConfig,
        capacity: usize,
    ) -> (Arc<Webhook>, mpsc::Receiver<AdapterRecord>) {
        let (records, received) = mpsc::channel(capacity);
        let adapter = Arc::new(FeishuAdapter::new(
            FeishuApi::new(&config).expect("api"),
            std::env::temp_dir(),
        ));
        (
            Webhook::with_queue_wait(config, adapter, records, Duration::from_millis(200), None),
            received,
        )
    }

    fn signed_headers(key: &str, body: &[u8]) -> HeaderMap {
        let timestamp = crypto::unix_now_secs().to_string();
        let signature = crypto::signature(key, &timestamp, "nonce", body);
        let mut headers = HeaderMap::new();
        headers.insert(TIMESTAMP_HEADER, timestamp.parse().expect("timestamp"));
        headers.insert(NONCE_HEADER, "nonce".parse().expect("nonce"));
        headers.insert(SIGNATURE_HEADER, signature.parse().expect("signature"));
        headers
    }

    fn message_body() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "schema": "2.0",
            "header": {
                "event_id": "ev_1",
                "event_type": "im.message.receive_v1",
                "create_time": "1700000000000",
                "token": "verify-token"
            },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_sender" }, "sender_type": "user" },
                "message": {
                    "message_id": "om_1",
                    "create_time": "1700000000123",
                    "chat_id": "oc_chat",
                    "chat_type": "group",
                    "message_type": "text",
                    "content": "{\"text\":\"hello\"}"
                }
            }
        }))
        .expect("json")
    }

    #[tokio::test]
    async fn url_verification_is_answered_with_the_challenge() {
        let (webhook, _received) = webhook(config());
        let body = serde_json::to_vec(&json!({
            "type": "url_verification",
            "challenge": "abc",
            "token": "verify-token"
        }))
        .expect("json");
        let (status, payload) = webhook.receive(&HeaderMap::new(), &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload, json!({ "challenge": "abc" }));
    }

    #[tokio::test]
    async fn message_callbacks_are_forwarded_to_the_bridge() {
        let (webhook, mut received) = webhook(config());
        let (status, payload) = webhook.receive(&HeaderMap::new(), &message_body()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload, json!({}));
        let record = received.recv().await.expect("record");
        let AdapterRecord::Message(message) = record else {
            panic!("expected a message record");
        };
        assert_eq!(message.event_id, "ev_1");
        assert_eq!(message.text, "hello");
    }

    #[tokio::test]
    async fn messages_the_bridge_ignores_are_acknowledged_without_a_record() {
        let config = config();
        let filter = vanora_im::channel::sdk::InboundFilter::new(
            "feishu",
            &vanora_im::channel::HelloOk {
                protocol: vanora_im::channel::PROTOCOL_VERSION,
                durable_inbound: false,
                bridge: "test".into(),
                spool_dir: std::env::temp_dir(),
                locale: "en".into(),
                allowed_senders: Some(vec!["ou_owner".into()]),
            },
        );
        let adapter = Arc::new(
            FeishuAdapter::new(FeishuApi::new(&config).expect("api"), std::env::temp_dir())
                .with_filter(filter),
        );
        let (records, mut received) = mpsc::channel(8);
        let webhook =
            Webhook::with_queue_wait(config, adapter, records, Duration::from_millis(200), None);
        let (status, _) = webhook.receive(&HeaderMap::new(), &message_body()).await;
        assert_eq!(status, StatusCode::OK, "Feishu must not redeliver it");
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn card_actions_are_forwarded_to_the_bridge() {
        let (webhook, mut received) = webhook(config());
        let body = serde_json::to_vec(&json!({
            "schema": "2.0",
            "header": {
                "event_id": "ev_card",
                "event_type": "card.action.trigger",
                "create_time": "1700000000",
                "token": "verify-token"
            },
            "event": {
                "operator": { "open_id": "ou_clicker" },
                "action": { "value": { "value": "button-token" } },
                "context": { "open_message_id": "om_card", "open_chat_id": "oc_chat" }
            }
        }))
        .expect("json");
        let (status, _) = webhook.receive(&HeaderMap::new(), &body).await;
        assert_eq!(status, StatusCode::OK);
        let record = received.recv().await.expect("record");
        let AdapterRecord::Action(action) = record else {
            panic!("expected an action record");
        };
        assert_eq!(action.event_id, "ev_card");
        assert_eq!(action.value, "button-token");
        assert_eq!(action.chat.id, "oc_chat");
    }

    #[tokio::test]
    async fn unbridged_events_are_acknowledged_without_a_record() {
        let (webhook, mut received) = webhook(config());
        let body = serde_json::to_vec(&json!({
            "schema": "2.0",
            "header": {
                "event_type": "im.chat.updated_v1",
                "event_id": "ev_other",
                "token": "verify-token"
            },
            "event": {}
        }))
        .expect("json");
        let (status, payload) = webhook.receive(&HeaderMap::new(), &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload, json!({}));
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn invalid_callbacks_are_rejected() {
        let (webhook, _received) = webhook(config());
        let body = serde_json::to_vec(&json!({ "schema": "2.0" })).expect("json");
        let (status, payload) = webhook.receive(&HeaderMap::new(), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(payload["error"].is_string());
    }

    #[tokio::test]
    async fn encrypted_callbacks_require_matching_signatures() {
        let mut config = config();
        config.encrypt_key = Some(encrypt_key());
        let (webhook, mut received) = webhook(config);

        let body = message_body();
        let (status, _) = webhook.receive(&HeaderMap::new(), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let timestamp = crypto::unix_now_secs().to_string();
        let mut headers = HeaderMap::new();
        headers.insert(TIMESTAMP_HEADER, timestamp.parse().expect("timestamp"));
        headers.insert(NONCE_HEADER, "nonce".parse().expect("nonce"));
        headers.insert(SIGNATURE_HEADER, "deadbeef".parse().expect("signature"));
        let (status, _) = webhook.receive(&headers, &body).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(received.try_recv().is_err());

        let signature = crypto::signature(&encrypt_key(), &timestamp, "nonce", &body);
        headers.insert(SIGNATURE_HEADER, signature.parse().expect("signature"));
        let (status, _) = webhook.receive(&headers, &body).await;
        assert_eq!(status, StatusCode::OK);
        let record = received.recv().await.expect("record");
        assert!(matches!(record, AdapterRecord::Message(_)));
    }

    #[tokio::test]
    async fn stale_encrypted_callbacks_are_rejected() {
        let mut config = config();
        config.encrypt_key = Some(encrypt_key());
        let (webhook, _received) = webhook(config);
        let body = message_body();
        let timestamp = "1700000000";
        let signature = crypto::signature(&encrypt_key(), timestamp, "nonce", &body);
        let mut headers = HeaderMap::new();
        headers.insert(TIMESTAMP_HEADER, timestamp.parse().expect("timestamp"));
        headers.insert(NONCE_HEADER, "nonce".parse().expect("nonce"));
        headers.insert(SIGNATURE_HEADER, signature.parse().expect("signature"));
        let (status, _) = webhook.receive(&headers, &body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn encrypted_bodies_are_decrypted() {
        let key = encrypt_key();
        let mut config = config();
        config.encrypt_key = Some(key.clone());
        let (webhook, mut received) = webhook(config);

        let envelope = crypto::encrypt(&key, &[5u8; 16], &message_body());
        let body = serde_json::to_vec(&json!({ "encrypt": envelope })).expect("json");
        let (status, _) = webhook.receive(&signed_headers(&key, &body), &body).await;
        assert_eq!(status, StatusCode::OK);
        let record = received.recv().await.expect("record");
        let AdapterRecord::Message(message) = record else {
            panic!("expected a message record");
        };
        assert_eq!(message.event_id, "ev_1");
    }

    #[tokio::test]
    async fn encrypted_url_verification_needs_no_signature_headers() {
        let key = encrypt_key();
        let mut config = config();
        config.encrypt_key = Some(key.clone());
        let (webhook, _received) = webhook(config);

        let challenge = |token: &str| {
            let inner = serde_json::to_vec(&json!({
                "type": "url_verification",
                "challenge": "enc-challenge",
                "token": token
            }))
            .expect("json");
            serde_json::to_vec(&json!({
                "encrypt": crypto::encrypt(&key, &[6u8; 16], &inner)
            }))
            .expect("json")
        };
        let (status, payload) = webhook
            .receive(&HeaderMap::new(), &challenge("verify-token"))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload, json!({ "challenge": "enc-challenge" }));

        // The verification token is still checked.
        let (status, _) = webhook
            .receive(&HeaderMap::new(), &challenge("wrong-token"))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unsigned_encrypted_events_are_still_rejected() {
        let key = encrypt_key();
        let mut config = config();
        config.encrypt_key = Some(key.clone());
        let (webhook, mut received) = webhook(config);
        let envelope = crypto::encrypt(&key, &[5u8; 16], &message_body());
        let body = serde_json::to_vec(&json!({ "encrypt": envelope })).expect("json");
        let (status, _) = webhook.receive(&HeaderMap::new(), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn acknowledged_callbacks_can_be_replayed_from_a_new_webhook() {
        let path =
            std::env::temp_dir().join(format!("vanora-feishu-inbound-{}", std::process::id()));
        let config = config();
        let make_webhook = || {
            let adapter = Arc::new(FeishuAdapter::new(
                FeishuApi::new(&config).expect("api"),
                path.clone(),
            ));
            let (records, received) = mpsc::channel(8);
            let journal = InboundJournal::open(&path, "feishu").expect("open journal");
            (
                Webhook::durable(config.clone(), adapter, records, journal),
                received,
            )
        };

        let mut body: Value = serde_json::from_slice(&message_body()).expect("callback");
        // Hold the receiver until the HTTP handler finishes reserving its slot.
        let (webhook, received) = make_webhook();
        for event_id in ["first", "second"] {
            body["header"]["event_id"] = json!(event_id);
            let body = serde_json::to_vec(&body).expect("callback JSON");
            let (status, _) = webhook.receive(&HeaderMap::new(), &body).await;
            assert_eq!(status, StatusCode::OK);
        }
        drop(received);
        drop(webhook);

        let (webhook, mut received) = make_webhook();
        webhook
            .recover()
            .await
            .expect("recover acknowledged callbacks");
        for expected in ["first", "second"] {
            let Some(AdapterRecord::Message(message)) = received.recv().await else {
                panic!("expected a recovered message");
            };
            assert_eq!(message.event_id, expected);
        }
        drop(webhook);
        std::fs::remove_dir_all(path).expect("remove test spool");
    }

    #[tokio::test]
    async fn a_slow_callback_holds_up_only_its_own_chat() {
        let (webhook, mut received) = webhook(config());
        let (release, waiting) = oneshot::channel();
        let notice = |message: &str| {
            AdapterRecord::Notice(vanora_im::channel::AdapterNotice {
                level: vanora_im::channel::NoticeLevel::Info,
                message: message.to_owned(),
                chat: None,
            })
        };
        let first = notice("first");
        webhook.enqueue(
            "same-chat".into(),
            webhook.reserve().await.expect("slot"),
            async move {
                waiting.await.expect("release first callback");
                first
            },
        );
        webhook.enqueue(
            "same-chat".into(),
            webhook.reserve().await.expect("slot"),
            std::future::ready(notice("second")),
        );
        webhook.enqueue(
            "other-chat".into(),
            webhook.reserve().await.expect("slot"),
            std::future::ready(notice("other")),
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .expect("unrelated chat is ready"),
            Some(notice("other")),
        );
        assert!(received.try_recv().is_err());
        release.send(()).expect("release");
        assert_eq!(received.recv().await, Some(notice("first")));
        assert_eq!(received.recv().await, Some(notice("second")));
    }

    #[tokio::test]
    async fn a_full_queue_is_not_acknowledged() {
        let (webhook, mut received) = webhook_with_queue(config(), 1);
        let (status, _) = webhook.receive(&HeaderMap::new(), &message_body()).await;
        assert_eq!(status, StatusCode::OK);

        // The only slot is taken, so Feishu is asked to deliver again.
        let (status, payload) = webhook.receive(&HeaderMap::new(), &message_body()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(payload["error"].is_string());

        // A slot that frees up while the callback waits is used.
        let drain = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let first = received.recv().await.expect("first record");
            let second = received.recv().await.expect("second record");
            (first, second)
        });
        let (status, _) = webhook.receive(&HeaderMap::new(), &message_body()).await;
        assert_eq!(status, StatusCode::OK);
        let (first, second) = drain.await.expect("drain");
        assert!(matches!(first, AdapterRecord::Message(_)));
        assert!(matches!(second, AdapterRecord::Message(_)));
    }

    #[tokio::test]
    async fn mentions_count_only_for_the_known_bot() {
        let body = |open_id: &str| {
            let mut value: Value = serde_json::from_slice(&message_body()).expect("json");
            value["event"]["message"]["content"] = json!("{\"text\":\"@_user_1 hi\"}");
            value["event"]["message"]["mentions"] = json!([
                { "key": "@_user_1", "id": { "open_id": open_id }, "name": "Someone" }
            ]);
            serde_json::to_vec(&value).expect("json")
        };
        let (webhook, mut received) = webhook(config());
        webhook.adapter.set_bot_open_id("ou_bot".into());

        webhook.receive(&HeaderMap::new(), &body("ou_bot")).await;
        let AdapterRecord::Message(message) = received.recv().await.expect("record") else {
            panic!("expected a message record");
        };
        assert!(message.mention);

        webhook.receive(&HeaderMap::new(), &body("ou_other")).await;
        let AdapterRecord::Message(message) = received.recv().await.expect("record") else {
            panic!("expected a message record");
        };
        assert!(!message.mention);
        assert_eq!(message.text, "@Someone hi");
    }

    #[tokio::test]
    async fn the_router_serves_the_callback_path() {
        let (webhook, _received) = webhook(config());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            axum::serve(listener, Webhook::router(webhook))
                .await
                .expect("serve");
        });
        let response = reqwest::Client::new()
            .post(format!("http://{address}{EVENT_PATH}"))
            .json(&json!({
                "type": "url_verification",
                "challenge": "abc",
                "token": "verify-token"
            }))
            .send()
            .await
            .expect("request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let payload: Value = response.json().await.expect("json");
        assert_eq!(payload, json!({ "challenge": "abc" }));
        server.abort();
    }
}
