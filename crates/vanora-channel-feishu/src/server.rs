//! HTTP webhook front end for Feishu event callbacks.

use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header::HeaderName},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc},
};
use vanora_channel::AdapterRecord;

use crate::{adapter::FeishuAdapter, config::FeishuConfig, crypto, event::Callback};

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
}

/// Bound concurrent callback downloads so a flood cannot exhaust memory.
const MAX_INFLIGHT_CALLBACKS: usize = 8;
/// Feishu event bodies are small; images are downloaded by key, not inline.
const MAX_CALLBACK_BODY_BYTES: usize = 1024 * 1024;

impl Webhook {
    /// Build the webhook state.
    pub fn new(
        config: FeishuConfig,
        adapter: Arc<FeishuAdapter>,
        records: mpsc::Sender<AdapterRecord>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            adapter,
            records,
            permits: Arc::new(Semaphore::new(MAX_INFLIGHT_CALLBACKS)),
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
    /// The response is produced without waiting for the bridge, so Feishu sees
    /// an acknowledgement immediately.
    pub async fn receive(&self, headers: &HeaderMap, body: &[u8]) -> (StatusCode, Value) {
        if let Some(encrypt_key) = self.config.encrypt_key.as_deref() {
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

        match crate::event::parse(
            body,
            self.config.encrypt_key.as_deref(),
            self.config.verification_token.as_deref(),
        ) {
            Ok(Callback::Challenge(challenge)) => {
                (StatusCode::OK, json!({ "challenge": challenge }))
            }
            Ok(Callback::Message(message)) => {
                let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        json!({ "error": "Feishu callback queue is busy" }),
                    );
                };
                let adapter = Arc::clone(&self.adapter);
                let records = self.records.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let record = adapter.emit_message(*message).await;
                    if let Err(error) = records.try_send(record) {
                        eprintln!("feishu: bridge record queue is full: {error}");
                    }
                });
                (StatusCode::OK, json!({}))
            }
            Ok(Callback::Action(action)) => {
                let record = self.adapter.emit_action(*action);
                if let Err(error) = self.records.try_send(record) {
                    eprintln!("feishu: bridge record queue is full: {error}");
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        json!({ "error": "Feishu callback queue is busy" }),
                    );
                }
                (StatusCode::OK, json!({}))
            }
            Ok(Callback::Ignored(reason)) => {
                eprintln!("feishu: ignoring callback: {reason}");
                (StatusCode::OK, json!({}))
            }
            Err(error) => {
                eprintln!("feishu: rejected callback: {error:#}");
                (
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "invalid Feishu callback" }),
                )
            }
        }
    }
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
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::json;
    use vanora_channel::AdapterRecord;

    use super::*;
    use crate::{adapter::FeishuAdapter, api::FeishuApi, crypto};

    fn encrypt_key() -> String {
        STANDARD.encode([9u8; 32])
    }

    fn config() -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_1".into(),
            app_secret: "secret".into(),
            verification_token: Some("verify-token".into()),
            encrypt_key: None,
            listen: "127.0.0.1:0".parse().expect("address"),
            api_base: "http://127.0.0.1:1".into(),
        }
    }

    fn webhook(config: FeishuConfig) -> (Arc<Webhook>, mpsc::Receiver<AdapterRecord>) {
        let (records, received) = mpsc::channel(8);
        let adapter = Arc::new(FeishuAdapter::new(
            FeishuApi::new(&config).expect("api"),
            std::env::temp_dir(),
        ));
        (Webhook::new(config, adapter, records), received)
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
        use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};

        let key = encrypt_key();
        let mut config = config();
        config.encrypt_key = Some(key.clone());
        let (webhook, mut received) = webhook(config);

        let plaintext = message_body();
        let key_bytes = STANDARD.decode(&key).expect("key");
        let iv = [5u8; 16];
        let mut buffer = vec![0u8; plaintext.len() + 16];
        buffer[..plaintext.len()].copy_from_slice(&plaintext);
        let ciphertext = cbc::Encryptor::<aes::Aes256>::new_from_slices(&key_bytes, &iv)
            .expect("key and IV")
            .encrypt_padded::<Pkcs7>(&mut buffer, plaintext.len())
            .expect("encrypt")
            .to_vec();
        let mut envelope = iv.to_vec();
        envelope.extend_from_slice(&ciphertext);
        let body =
            serde_json::to_vec(&json!({ "encrypt": STANDARD.encode(envelope) })).expect("json");

        let timestamp = crypto::unix_now_secs().to_string();
        let signature = crypto::signature(&key, &timestamp, "nonce", &body);
        let mut headers = HeaderMap::new();
        headers.insert(TIMESTAMP_HEADER, timestamp.parse().expect("timestamp"));
        headers.insert(NONCE_HEADER, "nonce".parse().expect("nonce"));
        headers.insert(SIGNATURE_HEADER, signature.parse().expect("signature"));
        let (status, _) = webhook.receive(&headers, &body).await;
        assert_eq!(status, StatusCode::OK);
        let record = received.recv().await.expect("record");
        let AdapterRecord::Message(message) = record else {
            panic!("expected a message record");
        };
        assert_eq!(message.event_id, "ev_1");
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
