//! WeCom private text delivery and encrypted callbacks for a self-built app.

use super::{MessageEvent, api_base, dm, http, required};
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    routing::get,
};
use base64::{
    Engine, alphabet,
    engine::{
        GeneralPurpose,
        general_purpose::{NO_PAD, STANDARD},
    },
};
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::NoPadding};
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use sha1::{Digest, Sha1};
use tokio::sync::mpsc;

pub(super) struct Wecom {
    api: String,
    client: Client,
    secret: String,
    listen: std::net::SocketAddr,
    auth: Auth,
    access: super::TokenCache,
}

#[derive(Clone)]
struct Auth {
    corp: String,
    agent: u64,
    token: String,
    key: [u8; 32],
}

impl Wecom {
    pub(super) fn new(client: Client, lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let field = |name: &str| required(lookup(name), name);
        // WeCom's 43-character key can have non-zero trailing base64 bits.
        let key = GeneralPurpose::new(
            &alphabet::STANDARD,
            NO_PAD.with_decode_allow_trailing_bits(true),
        )
        .decode(field("WECOM_ENCODING_AES_KEY")?)
        .context("invalid WeCom AES key")?;
        Ok(Self {
            client,
            api: api_base(lookup("WECOM_API_BASE"), "https://qyapi.weixin.qq.com")?,
            secret: field("WECOM_CORP_SECRET")?,
            listen: super::callback_address(lookup("WECOM_LISTEN"), 8091)?,
            auth: Auth {
                corp: field("WECOM_CORP_ID")?,
                agent: field("WECOM_AGENT_ID")?.parse()?,
                token: field("WECOM_TOKEN")?,
                key: key
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("invalid WeCom AES key length"))?,
            },
            access: Default::default(),
        })
    }

    pub(super) fn listen(&self, tx: mpsc::Sender<MessageEvent>) -> Result<super::Listener> {
        let router = Router::new()
            .route("/wecom/callback", get(verify).post(callback))
            .with_state((self.auth.clone(), tx));
        super::callback_listener(self.listen, router)
    }

    pub(super) async fn post(&self, chat: &str, text: &str) -> Result<()> {
        ensure!(
            !chat.contains('|') && chat != "@all",
            "expected a single WeCom recipient"
        );
        let token = self
            .access
            .get(async {
                let reply = http(
                    self.client
                        .get(format!("{}/cgi-bin/gettoken", self.api))
                        .query(&[("corpid", &self.auth.corp), ("corpsecret", &self.secret)]),
                )
                .await?;
                let token = reply["access_token"]
                    .as_str()
                    .context("WeCom rejected app credentials")?;
                Ok((
                    token.to_owned(),
                    reply["expires_in"].as_u64().unwrap_or(7200),
                ))
            })
            .await?;
        let body = json!({
            "touser": chat,
            "agentid": self.auth.agent,
            "msgtype": "text",
            "text": { "content": text },
        });
        let reply = http(
            self.client
                .post(format!("{}/cgi-bin/message/send", self.api))
                .query(&[("access_token", token)])
                .json(&body),
        )
        .await?;
        ensure!(reply["errcode"] == 0, "WeCom rejected the text message");
        Ok(())
    }
}

#[derive(Deserialize)]
struct Signature {
    msg_signature: String,
    timestamp: String,
    nonce: String,
    echostr: Option<String>,
}

impl Auth {
    fn decrypt(&self, query: &Signature, encrypted: &str) -> Option<String> {
        let mut parts = [
            self.token.as_str(),
            &query.timestamp,
            &query.nonce,
            encrypted,
        ];
        parts.sort_unstable();
        let expected = format!("{:x}", Sha1::digest(parts.concat()));
        if !super::fresh(&query.timestamp)
            || !super::matches_secret(&query.msg_signature, &expected)
        {
            return None;
        }
        let body = STANDARD.decode(encrypted).ok()?;
        let plain = cbc::Decryptor::<aes::Aes256>::new_from_slices(&self.key, &self.key[..16])
            .ok()?
            .decrypt_padded_vec::<NoPadding>(&body)
            .ok()?;
        // WeCom pads to 32 bytes, twice the AES block size. Authenticate the trailing
        // corp ID before exposing either a URL verification echo or message text.
        let pad = usize::from(*plain.last()?);
        if !(1..=32).contains(&pad) || plain.len() % 32 != 0 {
            return None;
        }
        let (payload, padding) = plain.split_at(plain.len() - pad);
        if padding.iter().any(|byte| usize::from(*byte) != pad) {
            return None;
        }
        let len = u32::from_be_bytes(payload.get(16..20)?.try_into().ok()?) as usize;
        let (xml, corp) = payload.get(20..)?.split_at_checked(len)?;
        if corp != self.corp.as_bytes() {
            return None;
        }
        String::from_utf8(xml.to_vec()).ok()
    }
}

type Callback = (Auth, mpsc::Sender<MessageEvent>);
async fn verify(
    State((auth, _)): State<Callback>,
    Query(query): Query<Signature>,
) -> Result<String, StatusCode> {
    auth.decrypt(
        &query,
        query.echostr.as_deref().ok_or(StatusCode::BAD_REQUEST)?,
    )
    .ok_or(StatusCode::UNAUTHORIZED)
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "Encrypt")]
    encrypt: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Message {
    to_user_name: String,
    from_user_name: String,
    #[serde(rename = "AgentID")]
    agent_id: u64,
    msg_type: String,
    msg_id: Option<String>,
    content: Option<String>,
}

async fn callback(
    State((auth, tx)): State<Callback>,
    Query(query): Query<Signature>,
    body: String,
) -> Result<&'static str, StatusCode> {
    let envelope: Envelope = quick_xml::de::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let xml = auth
        .decrypt(&query, &envelope.encrypt)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let message: Message = quick_xml::de::from_str(&xml).map_err(|_| StatusCode::BAD_REQUEST)?;
    if message.to_user_name != auth.corp || message.agent_id != auth.agent {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if message.msg_type == "text" {
        let user = message.from_user_name;
        let event = dm(
            message.msg_id.ok_or(StatusCode::BAD_REQUEST)?,
            user.clone(),
            user,
            message.content.ok_or(StatusCode::BAD_REQUEST)?,
        );
        tx.try_send(event)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    Ok("success")
}
