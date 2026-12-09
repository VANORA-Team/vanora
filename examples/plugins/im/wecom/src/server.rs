//! The WeCom callback HTTP endpoint.

use std::{str, sync::Arc};

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use tokio::sync::mpsc;
use vanora_plugin_sdk::channel::MessageEvent;

use crate::{crypto::Crypto, inbound::InboundMessage, xml::Fields};

/// Shared state for the callback handlers.
#[derive(Clone)]
pub struct AppState {
    pub crypto: Crypto,
    pub inbound: mpsc::Sender<MessageEvent>,
    pub corp_id: String,
    /// Callbacks for another agent of the same corp are ignored.
    pub agent_id: i64,
}

/// Build the callback router.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/wecom/callback", get(verify).post(callback))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .with_state(state)
}

#[derive(Deserialize)]
struct VerifyQuery {
    msg_signature: String,
    timestamp: String,
    nonce: String,
    echostr: String,
}

#[derive(Deserialize)]
struct CallbackQuery {
    msg_signature: String,
    timestamp: String,
    nonce: String,
}

async fn verify(
    State(state): State<Arc<AppState>>,
    Query(query): Query<VerifyQuery>,
) -> Result<String, (StatusCode, String)> {
    if !state.crypto.verify_signature(
        &query.msg_signature,
        &query.timestamp,
        &query.nonce,
        &query.echostr,
    ) {
        return Err((StatusCode::FORBIDDEN, "invalid signature".into()));
    }
    if !Crypto::timestamp_is_fresh(&query.timestamp) {
        return Err((StatusCode::FORBIDDEN, "stale callback".into()));
    }
    state.crypto.decrypt(&query.echostr).map_err(|error| {
        eprintln!("vanora wecom: rejected verification callback: {error:#}");
        (StatusCode::BAD_REQUEST, "invalid callback".into())
    })
}

async fn callback(
    State(state): State<Arc<AppState>>,
    Query(query): Query<CallbackQuery>,
    body: Bytes,
) -> Result<&'static str, (StatusCode, String)> {
    let body = str::from_utf8(&body)
        .map_err(|_| (StatusCode::BAD_REQUEST, "callback body is not UTF-8".into()))?;
    let envelope = Fields::parse(body);
    let Some(encrypted) = envelope.as_ref().and_then(|fields| fields.get("Encrypt")) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "callback body has no Encrypt".into(),
        ));
    };
    if !state.crypto.verify_signature(
        &query.msg_signature,
        &query.timestamp,
        &query.nonce,
        encrypted,
    ) {
        return Err((StatusCode::FORBIDDEN, "invalid signature".into()));
    }
    if !Crypto::timestamp_is_fresh(&query.timestamp) {
        return Err((StatusCode::FORBIDDEN, "stale callback".into()));
    }
    let decrypted = state.crypto.decrypt(encrypted).map_err(|error| {
        eprintln!("vanora wecom: rejected encrypted callback: {error:#}");
        (StatusCode::BAD_REQUEST, "invalid callback".into())
    })?;
    let parsed = InboundMessage::parse(&decrypted);
    if parsed.is_none() {
        eprintln!("vanora wecom: ignored a callback that is not a well-formed WeCom message");
    }
    if let Some(message) = parsed
        .filter(|message| message.to_user == state.corp_id)
        .filter(|message| {
            message
                .agent_id
                .is_none_or(|agent_id| agent_id == state.agent_id)
        })
        && let Some(event) = message.event()
        && state.inbound.try_send(event).is_err()
    {
        eprintln!("vanora wecom: inbound queue is full; asking WeCom to retry");
        return Err((StatusCode::SERVICE_UNAVAILABLE, "busy".into()));
    }
    Ok("success")
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use axum::serve;
    use tokio::net::TcpListener;

    use super::*;
    use vanora_plugin_sdk::channel::ChatKind;

    const AES_KEY: &str = "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C";
    const CORP_ID: &str = "wx5823bf96d3bd56c7";
    const AGENT_ID: i64 = 7;
    fn timestamp() -> String {
        crate::crypto::unix_now_secs_for_test().to_string()
    }
    const NONCE: &str = "nonce";

    async fn spawn(state: AppState) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind callback server");
        let address = listener.local_addr().expect("callback address");
        let router = router(Arc::new(state));
        tokio::spawn(async move {
            serve(listener, router).await.expect("callback server");
        });
        address
    }

    async fn crypto_and_server() -> (Crypto, mpsc::Receiver<MessageEvent>, SocketAddr) {
        let crypto = Crypto::new("callback-token", AES_KEY, CORP_ID).expect("crypto");
        let (inbound, receiver) = mpsc::channel(8);
        let address = spawn(AppState {
            crypto: crypto.clone(),
            inbound,
            corp_id: CORP_ID.into(),
            agent_id: AGENT_ID,
        })
        .await;
        (crypto, receiver, address)
    }

    #[tokio::test]
    async fn get_callback_returns_the_decrypted_echo() {
        let (crypto, _receiver, address) = crypto_and_server().await;
        let echo = crypto.encrypt_for_test("verified", CORP_ID, [3u8; 16]);
        let timestamp = timestamp();
        let signature = crypto.signature(&timestamp, NONCE, &echo);
        let response = reqwest::Client::new()
            .get(format!("http://{address}/wecom/callback"))
            .query(&[
                ("msg_signature", signature.as_str()),
                ("timestamp", timestamp.as_str()),
                ("nonce", NONCE),
                ("echostr", echo.as_str()),
            ])
            .send()
            .await
            .expect("GET callback");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.expect("echo body"), "verified");
    }

    /// POST one encrypted callback whose inner message has `content`.
    async fn post_text(
        crypto: &Crypto,
        address: SocketAddr,
        content: &str,
        msg_id: &str,
    ) -> reqwest::Response {
        let inner = format!(
            "<xml><ToUserName><![CDATA[{CORP_ID}]]></ToUserName>\
             <FromUserName><![CDATA[user1]]></FromUserName>\
             <CreateTime>1700000000</CreateTime>\
             <MsgType><![CDATA[text]]></MsgType>\
             <Content><![CDATA[{content}]]></Content>\
             <MsgId>{msg_id}</MsgId><AgentID>{AGENT_ID}</AgentID></xml>"
        );
        let encrypted = crypto.encrypt_for_test(&inner, CORP_ID, [5u8; 16]);
        let timestamp = timestamp();
        let signature = crypto.signature(&timestamp, NONCE, &encrypted);
        let outer = format!(
            "<xml><ToUserName><![CDATA[{CORP_ID}]]></ToUserName>\
             <Encrypt><![CDATA[{encrypted}]]></Encrypt>\
             <AgentID><![CDATA[{AGENT_ID}]]></AgentID></xml>"
        );
        reqwest::Client::new()
            .post(format!("http://{address}/wecom/callback"))
            .query(&[
                ("msg_signature", signature.as_str()),
                ("timestamp", timestamp.as_str()),
                ("nonce", NONCE),
            ])
            .body(outer)
            .send()
            .await
            .expect("POST callback")
    }

    #[tokio::test]
    async fn post_callback_queues_the_message_and_returns_success() {
        let (crypto, mut receiver, address) = crypto_and_server().await;
        let response = post_text(&crypto, address, "hello agent", "123456789").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.expect("callback body"), "success");

        let message = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("inbound queue")
            .expect("inbound message");
        assert_eq!(message.event_id, "123456789");
        assert_eq!(message.chat.id, "user1");
        assert_eq!(message.chat.kind, ChatKind::Dm);
        assert_eq!(message.text, "hello agent");
        assert_eq!(message.timestamp_ms, 1_700_000_000_000);
    }

    #[tokio::test]
    async fn tags_in_user_text_do_not_change_ids_or_the_agent_filter() {
        let (crypto, mut receiver, address) = crypto_and_server().await;
        let content = "<MsgId>1</MsgId><AgentID>9</AgentID></Content>";
        let response = post_text(&crypto, address, content, "555").await;
        assert_eq!(response.status(), StatusCode::OK);

        let message = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("inbound queue")
            .expect("inbound message");
        assert_eq!(message.event_id, "555");
        assert_eq!(message.message_id.as_deref(), Some("555"));
        assert_eq!(message.text, content);
    }

    #[tokio::test]
    async fn an_echo_for_another_corp_is_rejected() {
        let (crypto, _receiver, address) = crypto_and_server().await;
        let echo = crypto.encrypt_for_test("verified", "wwanothercorp", [3u8; 16]);
        let timestamp = timestamp();
        let signature = crypto.signature(&timestamp, NONCE, &echo);
        let response = reqwest::Client::new()
            .get(format!("http://{address}/wecom/callback"))
            .query(&[
                ("msg_signature", signature.as_str()),
                ("timestamp", timestamp.as_str()),
                ("nonce", NONCE),
                ("echostr", echo.as_str()),
            ])
            .send()
            .await
            .expect("GET callback");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn stale_callbacks_are_rejected() {
        let (crypto, _receiver, address) = crypto_and_server().await;
        let echo = crypto.encrypt_for_test("verified", CORP_ID, [3u8; 16]);
        let timestamp = "1700000000";
        let signature = crypto.signature(timestamp, NONCE, &echo);
        let response = reqwest::Client::new()
            .get(format!("http://{address}/wecom/callback"))
            .query(&[
                ("msg_signature", signature.as_str()),
                ("timestamp", timestamp),
                ("nonce", NONCE),
                ("echostr", echo.as_str()),
            ])
            .send()
            .await
            .expect("GET callback");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn invalid_signatures_are_rejected() {
        let (crypto, _receiver, address) = crypto_and_server().await;
        let echo = crypto.encrypt_for_test("verified", CORP_ID, [3u8; 16]);
        let timestamp = timestamp();
        let response = reqwest::Client::new()
            .get(format!("http://{address}/wecom/callback"))
            .query(&[
                ("msg_signature", "00"),
                ("timestamp", timestamp.as_str()),
                ("nonce", NONCE),
                ("echostr", echo.as_str()),
            ])
            .send()
            .await
            .expect("GET callback");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
