//! WeCom REST client with an access-token cache.

use std::{
    fmt,
    time::{Duration, Instant},
};

use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use vanora_channel::{ActionError, error_code};

use crate::{
    config::Config,
    outbound::{self, MessageBody},
};

const TOKEN_ERROR_CODES: [i64; 3] = [40014, 42001, 42007];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Client for the WeCom application API.
pub struct WecomClient {
    http: Client,
    api_base: String,
    corp_id: String,
    corp_secret: String,
    agent_id: i64,
    token: Mutex<Option<CachedToken>>,
}

struct CachedToken {
    value: String,
    expires_at: Instant,
}

#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    errcode: i64,
    #[serde(default)]
    errmsg: String,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct SendResponse {
    #[serde(default)]
    errcode: i64,
    #[serde(default)]
    errmsg: String,
    #[serde(default)]
    msgid: Option<Value>,
}

/// A failed WeCom API call.
#[derive(Debug)]
pub enum SendFailure {
    Api { errcode: i64, message: String },
    Transport(String),
}

impl SendFailure {
    /// The protocol error to report to the bridge.
    pub fn action_error(&self) -> ActionError {
        let (code, permanent) = match self {
            Self::Transport(_) => (error_code::TRANSIENT, false),
            Self::Api { errcode, .. } => match *errcode {
                45009 => (error_code::RATE_LIMITED, false),
                40001 | 40013 | 60020 => (error_code::PERMISSION_DENIED, true),
                40003 | 40031 | 81013 => (error_code::INVALID_REQUEST, true),
                _ => (error_code::TRANSIENT, false),
            },
        };
        ActionError {
            code: code.into(),
            message: self.to_string(),
            retry_after_ms: None,
            permanent,
        }
    }
}

impl fmt::Display for SendFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api { errcode, message } => {
                write!(formatter, "WeCom API error {errcode}: {message}")
            }
            Self::Transport(message) => write!(formatter, "WeCom request failed: {message}"),
        }
    }
}

impl std::error::Error for SendFailure {}

impl WecomClient {
    pub fn new(config: &Config) -> Self {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            http,
            api_base: config.api_base.clone(),
            corp_id: config.corp_id.clone(),
            corp_secret: config.corp_secret.clone(),
            agent_id: config.agent_id,
            token: Mutex::new(None),
        }
    }

    /// Send one message to a user. Returns the platform message ID when WeCom
    /// reports one.
    pub async fn send_message(
        &self,
        to_user: &str,
        markdown: &str,
    ) -> Result<Option<String>, SendFailure> {
        let body = MessageBody::from_markdown(markdown);
        let payload = outbound::send_payload(self.agent_id, to_user, &body);
        let token = self.access_token().await?;
        let response = self
            .http
            .post(format!("{}/cgi-bin/message/send", self.api_base))
            .query(&[("access_token", token.as_str())])
            .json(&payload)
            .send()
            .await
            .map_err(transport)?;
        let status = response.status();
        if !status.is_success() {
            return Err(SendFailure::Transport(format!(
                "message/send returned HTTP {status}"
            )));
        }
        let response: SendResponse = response.json().await.map_err(transport)?;
        if response.errcode != 0 {
            if is_token_error(response.errcode) {
                self.invalidate_token(&token).await;
            }
            return Err(SendFailure::Api {
                errcode: response.errcode,
                message: response.errmsg,
            });
        }
        Ok(response.msgid.and_then(|value| match value {
            Value::String(text) => Some(text),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        }))
    }

    async fn access_token(&self) -> Result<String, SendFailure> {
        let mut cached = self.token.lock().await;
        if let Some(token) = cached.as_ref()
            && token.expires_at > Instant::now()
        {
            return Ok(token.value.clone());
        }
        let response = self
            .http
            .get(format!("{}/cgi-bin/gettoken", self.api_base))
            .query(&[
                ("corpid", self.corp_id.as_str()),
                ("corpsecret", self.corp_secret.as_str()),
            ])
            .send()
            .await
            .map_err(transport)?;
        let status = response.status();
        if !status.is_success() {
            return Err(SendFailure::Transport(format!(
                "gettoken returned HTTP {status}"
            )));
        }
        let response: TokenResponse = response.json().await.map_err(transport)?;
        if response.errcode != 0 {
            return Err(SendFailure::Api {
                errcode: response.errcode,
                message: response.errmsg,
            });
        }
        let Some(value) = response.access_token.filter(|token| !token.is_empty()) else {
            return Err(SendFailure::Transport(
                "gettoken response has no access_token".into(),
            ));
        };
        let expires_in = response.expires_in.unwrap_or(7200);
        *cached = Some(CachedToken {
            value: value.clone(),
            expires_at: Instant::now() + Duration::from_secs(expires_in),
        });
        Ok(value)
    }

    async fn invalidate_token(&self, stale: &str) {
        let mut cached = self.token.lock().await;
        if cached.as_ref().is_some_and(|token| token.value == stale) {
            *cached = None;
        }
    }
}

fn is_token_error(errcode: i64) -> bool {
    TOKEN_ERROR_CODES.contains(&errcode)
}

fn transport(error: reqwest::Error) -> SendFailure {
    SendFailure::Transport(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex as StdMutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use axum::{
        Json, Router,
        extract::{Query, State},
        routing::{get, post},
    };
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::*;

    #[derive(Clone, Default)]
    struct MockApi {
        token_calls: Arc<AtomicUsize>,
        sends: Arc<StdMutex<Vec<Value>>>,
        expires_in: u64,
    }

    async fn gettoken(
        State(api): State<MockApi>,
        Query(query): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        assert_eq!(query.get("corpid").map(String::as_str), Some("corp"));
        assert_eq!(query.get("corpsecret").map(String::as_str), Some("secret"));
        api.token_calls.fetch_add(1, Ordering::SeqCst);
        Json(json!({
            "errcode": 0,
            "errmsg": "ok",
            "access_token": "cached-token",
            "expires_in": api.expires_in,
        }))
    }

    async fn send(
        State(api): State<MockApi>,
        Query(query): Query<HashMap<String, String>>,
        Json(payload): Json<Value>,
    ) -> Json<Value> {
        assert_eq!(
            query.get("access_token").map(String::as_str),
            Some("cached-token")
        );
        api.sends.lock().expect("sends").push(payload);
        Json(json!({ "errcode": 0, "errmsg": "ok", "msgid": "message-1" }))
    }

    async fn mock_api(expires_in: u64) -> (String, MockApi) {
        let api = MockApi {
            expires_in,
            ..MockApi::default()
        };
        let router = Router::new()
            .route("/cgi-bin/gettoken", get(gettoken))
            .route("/cgi-bin/message/send", post(send))
            .with_state(api.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock API");
        let address = listener.local_addr().expect("mock API address");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("mock API");
        });
        (format!("http://{address}"), api)
    }

    fn config(api_base: String) -> Config {
        Config {
            corp_id: "corp".into(),
            corp_secret: "secret".into(),
            agent_id: 42,
            token: "callback-token".into(),
            encoding_aes_key: "k".repeat(43),
            listen: "127.0.0.1:0".into(),
            api_base,
        }
    }

    #[tokio::test]
    async fn caches_the_access_token_and_sends_wecom_payloads() {
        let (api_base, mock) = mock_api(3600).await;
        let client = WecomClient::new(&config(api_base));
        let message_id = client
            .send_message("user1", "hello")
            .await
            .expect("send text");
        assert_eq!(message_id.as_deref(), Some("message-1"));
        client
            .send_message("user1", "**bold**")
            .await
            .expect("send markdown");

        assert_eq!(mock.token_calls.load(Ordering::SeqCst), 1);
        let sends = mock.sends.lock().expect("sends");
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0]["msgtype"], "text");
        assert_eq!(sends[0]["text"]["content"], "hello");
        assert_eq!(sends[0]["touser"], "user1");
        assert_eq!(sends[0]["agentid"], 42);
        assert_eq!(sends[1]["msgtype"], "markdown");
        assert_eq!(sends[1]["markdown"]["content"], "**bold**");
    }

    #[tokio::test]
    async fn refetches_the_access_token_after_expiry() {
        let (api_base, mock) = mock_api(0).await;
        let client = WecomClient::new(&config(api_base));
        client
            .send_message("user1", "one")
            .await
            .expect("first send");
        client
            .send_message("user1", "two")
            .await
            .expect("second send");
        assert_eq!(mock.token_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rate_limit_errors_are_retryable() {
        let error = SendFailure::Api {
            errcode: 45009,
            message: "api freq out of limit".into(),
        }
        .action_error();
        assert_eq!(error.code, error_code::RATE_LIMITED);
        assert!(!error.permanent);
    }
}
