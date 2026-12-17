//! Feishu and Lark private text messages and authenticated event callbacks.

use super::{MessageEvent, api_base, dm, http, required};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

pub(super) struct Feishu {
    client: Client,
    api: String,
    secret: String,
    listen: std::net::SocketAddr,
    auth: Auth,
    access: super::TokenCache,
}

#[derive(Clone)]
struct Auth {
    app_id: String,
    token: Option<String>,
    key: Option<String>,
}

impl Feishu {
    pub(super) fn new(client: Client, lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let auth = Auth {
            app_id: required(lookup("FEISHU_APP_ID"), "FEISHU_APP_ID")?,
            token: lookup("FEISHU_VERIFICATION_TOKEN").filter(|s| !s.is_empty()),
            key: lookup("FEISHU_ENCRYPT_KEY").filter(|s| !s.is_empty()),
        };
        ensure!(
            auth.key.is_some() || auth.token.is_some(),
            "Feishu callback authentication is required"
        );
        Ok(Self {
            api: api_base(lookup("FEISHU_API_BASE"), "https://open.feishu.cn")?,
            secret: required(lookup("FEISHU_APP_SECRET"), "FEISHU_APP_SECRET")?,
            listen: super::callback_address(lookup("FEISHU_LISTEN"), 8090)?,
            auth,
            client,
            access: Default::default(),
        })
    }

    pub(super) fn listen(&self, tx: mpsc::Sender<MessageEvent>) -> Result<super::Listener> {
        let router = Router::new()
            .route("/feishu/event", post(callback))
            .with_state((self.auth.clone(), tx));
        super::callback_listener(self.listen, router)
    }

    pub(super) async fn post(&self, chat: &str, text: &str) -> Result<()> {
        let token = self
            .access
            .get(async {
                let reply = http(
                    self.client
                        .post(format!(
                            "{}/open-apis/auth/v3/tenant_access_token/internal",
                            self.api
                        ))
                        .json(&json!({"app_id": self.auth.app_id, "app_secret": self.secret})),
                )
                .await?;
                let token = reply["tenant_access_token"]
                    .as_str()
                    .context("Feishu rejected app credentials")?;
                Ok((token.to_owned(), reply["expire"].as_u64().unwrap_or(7200)))
            })
            .await?;
        let body = json!({
            "receive_id": chat,
            "msg_type": "text",
            "content": json!({ "text": text }).to_string(),
        });
        let reply = http(
            self.client
                .post(format!("{}/open-apis/im/v1/messages", self.api))
                .bearer_auth(token)
                .query(&[("receive_id_type", "chat_id")])
                .json(&body),
        )
        .await?;
        ensure!(reply["code"] == 0, "Feishu rejected the text message");
        Ok(())
    }
}

impl Auth {
    fn verify(&self, headers: &HeaderMap, body: &[u8]) -> Option<Value> {
        let mut value: Value = serde_json::from_slice(body).ok()?;
        if let Some(key) = &self.key {
            let signed = headers.contains_key("x-lark-signature")
                || headers.contains_key("x-lark-request-timestamp")
                || headers.contains_key("x-lark-request-nonce");
            if signed {
                let time = headers.get("x-lark-request-timestamp")?.to_str().ok()?;
                let nonce = headers.get("x-lark-request-nonce")?.to_str().ok()?;
                let signature = headers.get("x-lark-signature")?.to_str().ok()?;
                let expected = crate::runtime::sha256_hex(
                    &[time.as_bytes(), nonce.as_bytes(), key.as_bytes(), body].concat(),
                );
                if !super::fresh(time) || !super::matches_secret(signature, &expected) {
                    return None;
                }
            }
            let envelope = STANDARD.decode(value["encrypt"].as_str()?).ok()?;
            let (iv, ciphertext) = envelope.split_at_checked(16)?;
            let plain = cbc::Decryptor::<aes::Aes256>::new_from_slices(&Sha256::digest(key), iv)
                .ok()?
                .decrypt_padded_vec::<Pkcs7>(ciphertext)
                .ok()?;
            value = serde_json::from_slice(&plain).ok()?;
            // Feishu sends its encrypted URL challenge without the event signature headers.
            if !signed && value["type"] != "url_verification" {
                return None;
            }
        }
        if let Some(token) = &self.token {
            let sent = if value["type"] == "url_verification" {
                &value["token"]
            } else {
                &value["header"]["token"]
            };
            if !super::matches_secret(sent.as_str()?, token) {
                return None;
            }
        }
        Some(value)
    }
}

async fn callback(
    State((auth, tx)): State<(Auth, mpsc::Sender<MessageEvent>)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, StatusCode> {
    let value = auth
        .verify(&headers, &body)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if value["type"] == "url_verification" {
        return Ok(Json(
            json!({"challenge":value["challenge"].as_str().ok_or(StatusCode::BAD_REQUEST)?}),
        ));
    }
    let header = &value["header"];
    let message = &value["event"]["message"];
    let sender = &value["event"]["sender"];
    if header["app_id"] != auth.app_id {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if header["event_type"] == "im.message.receive_v1"
        && sender["sender_type"] == "user"
        && message["chat_type"] == "p2p"
        && message["message_type"] == "text"
    {
        let field = |value: &Value| {
            value
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or(StatusCode::BAD_REQUEST)
        };
        let content: Value = serde_json::from_str(&field(&message["content"])?)
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        let mut event = dm(
            field(&header["event_id"])?,
            field(&message["chat_id"])?,
            field(&sender["sender_id"]["open_id"])?,
            field(&content["text"])?,
        );
        event.message_id = message["message_id"].as_str().map(str::to_owned);
        tx.try_send(event)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    Ok(Json(json!({})))
}
