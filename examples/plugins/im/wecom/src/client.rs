//! WeCom REST client with an access-token cache.

use std::{
    fmt,
    time::{Duration, Instant},
};

use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use tokio::{sync::Mutex, time::timeout_at};
use vanora_plugin_sdk::channel::{ActionError, error_code};

use crate::{
    config::Config,
    outbound::{self, MessageBody},
};

/// Errcodes that mean the access token is missing, invalid, or expired.
const TOKEN_ERROR_CODES: [i64; 4] = [40014, 41001, 42001, 42007];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Refresh a cached access token this long before WeCom expires it.
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(300);
/// WeCom blocks a caller for 60 seconds after it exceeds a per-minute limit.
const RATE_LIMIT_RETRY: Duration = Duration::from_secs(60);
/// A concurrency limit clears as soon as the calls in flight finish.
const CONCURRENCY_RETRY: Duration = Duration::from_secs(1);
/// The code for a send that may have been delivered although WeCom did not
/// confirm it. The error is permanent so the bridge does not post the message
/// twice.
pub const OUTCOME_UNKNOWN: &str = vanora_plugin_sdk::channel::error_code::OUTCOME_UNKNOWN;
const REDACTED: &str = "[redacted]";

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
    /// WeCom answered with a non-zero errcode.
    Api { errcode: i64, message: String },
    /// The call failed before WeCom could have acted on it.
    Transport(String),
    /// The message may have been delivered, but WeCom did not confirm it.
    Unknown(String),
}

impl SendFailure {
    /// The protocol error to report to the bridge.
    pub fn action_error(&self) -> ActionError {
        let (code, permanent, retry_after) = match self {
            Self::Transport(_) => (error_code::TRANSIENT, false, None),
            Self::Unknown(_) => (OUTCOME_UNKNOWN, true, None),
            Self::Api { errcode, .. } => match *errcode {
                // 45009: call frequency limit. 45036: abnormal traffic limit.
                45009 | 45036 => (error_code::RATE_LIMITED, false, Some(RATE_LIMIT_RETRY)),
                // 45033: too many concurrent calls to one API.
                45033 => (error_code::RATE_LIMITED, false, Some(CONCURRENCY_RETRY)),
                40001 | 40013 | 60020 => (error_code::PERMISSION_DENIED, true, None),
                40003 | 40008 | 40031 | 44004 | 45002 | 81013 | 82001 => {
                    (error_code::INVALID_REQUEST, true, None)
                }
                _ => (error_code::TRANSIENT, false, None),
            },
        };
        ActionError {
            code: code.into(),
            message: self.to_string(),
            retry_after_ms: retry_after.map(|delay| delay.as_millis() as u64),
            permanent,
        }
    }

    fn is_token_error(&self) -> bool {
        matches!(self, Self::Api { errcode, .. } if TOKEN_ERROR_CODES.contains(errcode))
    }

    /// Replace every occurrence of `secrets` in the message.
    fn redacted(self, secrets: &[&str]) -> Self {
        let scrub = |mut text: String| {
            for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
                if text.contains(secret) {
                    text = text.replace(secret, REDACTED);
                }
            }
            text
        };
        match self {
            Self::Api { errcode, message } => Self::Api {
                errcode,
                message: scrub(message),
            },
            Self::Transport(message) => Self::Transport(scrub(message)),
            Self::Unknown(message) => Self::Unknown(scrub(message)),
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
            Self::Unknown(message) => write!(
                formatter,
                "WeCom did not confirm the message, which may have been delivered: {message}"
            ),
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

    /// Send one message to a user and finish by `deadline`. Returns the
    /// platform message ID when WeCom reports one.
    ///
    /// A rejected access token is refreshed and the send tried once more,
    /// since WeCom delivered nothing. Error messages never carry the corp
    /// secret or an access token.
    pub async fn send_message(
        &self,
        to_user: &str,
        markdown: &str,
        deadline: tokio::time::Instant,
    ) -> Result<Option<String>, SendFailure> {
        let body = MessageBody::from_markdown(markdown);
        let payload = outbound::send_payload(self.agent_id, to_user, &body);
        let mut refreshed = false;
        loop {
            let token = match timeout_at(deadline, self.access_token()).await {
                Ok(token) => token?,
                Err(_) => {
                    return Err(SendFailure::Transport(
                        "no access token before the action deadline".into(),
                    ));
                }
            };
            let result = timeout_at(deadline, self.post_message(&token, &payload))
                .await
                .unwrap_or_else(|_| {
                    Err(SendFailure::Unknown(
                        "message/send did not answer before the action deadline".into(),
                    ))
                });
            match result {
                Err(failure) if failure.is_token_error() => {
                    // Another task may hold the cache while it fetches a
                    // token; the next pass reports a missed deadline.
                    let _ = timeout_at(deadline, self.invalidate_token(&token)).await;
                    if refreshed {
                        return Err(failure.redacted(&[&self.corp_secret, &token]));
                    }
                    refreshed = true;
                }
                result => {
                    return result
                        .map_err(|failure| failure.redacted(&[&self.corp_secret, &token]));
                }
            }
        }
    }

    async fn post_message(
        &self,
        token: &str,
        payload: &Value,
    ) -> Result<Option<String>, SendFailure> {
        let response = self
            .http
            .post(format!("{}/cgi-bin/message/send", self.api_base))
            .query(&[("access_token", token)])
            .json(payload)
            .send()
            .await
            .map_err(|error| {
                // Only a failed connection proves WeCom never saw the request.
                if error.is_connect() || error.is_builder() {
                    SendFailure::Transport(describe(error))
                } else {
                    SendFailure::Unknown(describe(error))
                }
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(SendFailure::Transport(format!(
                "message/send returned HTTP {status}"
            )));
        }
        let response: SendResponse = response
            .json()
            .await
            .map_err(|error| SendFailure::Unknown(describe(error)))?;
        if response.errcode != 0 {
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
        let (value, lifetime) = self
            .fetch_token()
            .await
            .map_err(|failure| failure.redacted(&[&self.corp_secret]))?;
        *cached = Some(CachedToken {
            value: value.clone(),
            expires_at: Instant::now() + lifetime,
        });
        Ok(value)
    }

    async fn fetch_token(&self) -> Result<(String, Duration), SendFailure> {
        let response = self
            .http
            .get(format!("{}/cgi-bin/gettoken", self.api_base))
            .query(&[
                ("corpid", self.corp_id.as_str()),
                ("corpsecret", self.corp_secret.as_str()),
            ])
            .send()
            .await
            .map_err(|error| SendFailure::Transport(describe(error)))?;
        let status = response.status();
        if !status.is_success() {
            return Err(SendFailure::Transport(format!(
                "gettoken returned HTTP {status}"
            )));
        }
        let response: TokenResponse = response
            .json()
            .await
            .map_err(|error| SendFailure::Transport(describe(error)))?;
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
        Ok((value, token_lifetime(response.expires_in.unwrap_or(7200))))
    }

    async fn invalidate_token(&self, stale: &str) {
        let mut cached = self.token.lock().await;
        if cached.as_ref().is_some_and(|token| token.value == stale) {
            *cached = None;
        }
    }
}

/// How long to use a token WeCom says lives `expires_in` seconds: until
/// [`TOKEN_REFRESH_MARGIN`] before expiry, or half its life when it is short.
fn token_lifetime(expires_in: u64) -> Duration {
    let lifetime = Duration::from_secs(expires_in);
    lifetime - TOKEN_REFRESH_MARGIN.min(lifetime / 2)
}

/// Describe a transport error without its URL, whose query string carries
/// the corp secret or the access token.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, VecDeque},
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
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    #[derive(Clone, Default)]
    struct MockApi {
        token_calls: Arc<AtomicUsize>,
        sends: Arc<StdMutex<Vec<Value>>>,
        /// Errcodes for the next sends; an empty queue means success.
        send_errcodes: Arc<StdMutex<VecDeque<i64>>>,
        send_delay: Duration,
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
        tokio::time::sleep(api.send_delay).await;
        api.sends.lock().expect("sends").push(payload);
        let errcode = api
            .send_errcodes
            .lock()
            .expect("errcodes")
            .pop_front()
            .unwrap_or(0);
        if errcode != 0 {
            return Json(json!({
                "errcode": errcode,
                "errmsg": "rejected, token cached-token secret secret",
            }));
        }
        Json(json!({ "errcode": 0, "errmsg": "ok", "msgid": "message-1" }))
    }

    async fn serve_mock(api: MockApi) -> String {
        let router = Router::new()
            .route("/cgi-bin/gettoken", get(gettoken))
            .route("/cgi-bin/message/send", post(send))
            .with_state(api);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock API");
        let address = listener.local_addr().expect("mock API address");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("mock API");
        });
        format!("http://{address}")
    }

    async fn mock_api(expires_in: u64) -> (String, MockApi) {
        let api = MockApi {
            expires_in,
            ..MockApi::default()
        };
        (serve_mock(api.clone()).await, api)
    }

    fn config(api_base: String) -> Config {
        Config {
            instance: "wecom".into(),
            corp_id: "corp".into(),
            corp_secret: "secret".into(),
            agent_id: 42,
            token: "callback-token".into(),
            encoding_aes_key: "k".repeat(43),
            listen: "127.0.0.1:0".into(),
            api_base,
        }
    }

    fn deadline() -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_secs(20)
    }

    #[tokio::test]
    async fn caches_the_access_token_and_sends_wecom_payloads() {
        let (api_base, mock) = mock_api(3600).await;
        let client = WecomClient::new(&config(api_base));
        let message_id = client
            .send_message("user1", "hello", deadline())
            .await
            .expect("send text");
        assert_eq!(message_id.as_deref(), Some("message-1"));
        client
            .send_message("user1", "**bold**", deadline())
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
            .send_message("user1", "one", deadline())
            .await
            .expect("first send");
        client
            .send_message("user1", "two", deadline())
            .await
            .expect("second send");
        assert_eq!(mock.token_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn tokens_are_refreshed_before_wecom_expires_them() {
        assert_eq!(token_lifetime(7200), Duration::from_secs(6900));
        assert_eq!(token_lifetime(600), Duration::from_secs(300));
        assert_eq!(token_lifetime(200), Duration::from_secs(100));
        assert_eq!(token_lifetime(0), Duration::ZERO);
    }

    #[tokio::test]
    async fn a_rejected_token_is_refreshed_and_the_send_retried_once() {
        let api = MockApi {
            expires_in: 7200,
            ..MockApi::default()
        };
        api.send_errcodes.lock().expect("errcodes").push_back(42001);
        let client = WecomClient::new(&config(serve_mock(api.clone()).await));
        let message_id = client
            .send_message("user1", "hello", deadline())
            .await
            .expect("send after refresh");
        assert_eq!(message_id.as_deref(), Some("message-1"));
        assert_eq!(api.token_calls.load(Ordering::SeqCst), 2);
        assert_eq!(api.sends.lock().expect("sends").len(), 2);

        // A second rejection in a row is reported, without the credentials.
        api.send_errcodes
            .lock()
            .expect("errcodes")
            .extend([40014, 40014]);
        let failure = client
            .send_message("user1", "again", deadline())
            .await
            .expect_err("token rejected twice");
        let error = failure.action_error();
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(!error.permanent);
        assert!(!error.message.contains("cached-token"), "{}", error.message);
        assert!(!error.message.contains("secret"), "{}", error.message);
    }

    #[tokio::test]
    async fn a_send_without_an_answer_by_the_deadline_has_an_unknown_outcome() {
        let api = MockApi {
            expires_in: 7200,
            send_delay: Duration::from_secs(5),
            ..MockApi::default()
        };
        let client = WecomClient::new(&config(serve_mock(api).await));
        let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
        let failure = client
            .send_message("user1", "hello", deadline)
            .await
            .expect_err("deadline");
        assert!(matches!(failure, SendFailure::Unknown(_)), "{failure}");
        let error = failure.action_error();
        assert_eq!(error.code, OUTCOME_UNKNOWN);
        assert!(error.permanent);
    }

    /// An API that answers gettoken and drops message/send connections after
    /// reading the request, the way a failed proxy or network would.
    async fn dropping_api() -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind dropping API");
        let address = listener.local_addr().expect("dropping API address");
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 4096];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => request.extend_from_slice(&buffer[..read]),
                        }
                    }
                    if request.starts_with(b"GET /cgi-bin/gettoken") {
                        let body =
                            r#"{"errcode":0,"access_token":"cached-token","expires_in":7200}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                    // Dropping the socket closes the connection unanswered.
                });
            }
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn transport_errors_do_not_reveal_the_access_token() {
        let client = WecomClient::new(&config(dropping_api().await));
        let failure = client
            .send_message("user1", "hello", deadline())
            .await
            .expect_err("dropped connection");
        assert!(matches!(failure, SendFailure::Unknown(_)), "{failure}");
        let message = failure.action_error().message;
        assert!(!message.contains("access_token"), "{message}");
        assert!(!message.contains("cached-token"), "{message}");
        assert!(!message.contains("message/send?"), "{message}");
    }

    #[tokio::test]
    async fn transport_errors_do_not_reveal_the_corp_secret() {
        // Nothing listens on the address once the listener is dropped.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let mut config = config(format!("http://{address}"));
        config.corp_secret = "s3cr3t-value".into();
        let client = WecomClient::new(&config);
        let failure = client
            .send_message("user1", "hello", deadline())
            .await
            .expect_err("refused connection");
        assert!(matches!(failure, SendFailure::Transport(_)), "{failure}");
        let error = failure.action_error();
        assert!(!error.permanent);
        assert!(!error.message.contains("corpsecret"), "{}", error.message);
        assert!(!error.message.contains("s3cr3t-value"), "{}", error.message);
    }

    #[test]
    fn rate_limit_errors_are_retryable_after_a_delay() {
        for (errcode, delay) in [(45009, 60_000), (45036, 60_000), (45033, 1_000)] {
            let error = SendFailure::Api {
                errcode,
                message: "api freq out of limit".into(),
            }
            .action_error();
            assert_eq!(error.code, error_code::RATE_LIMITED);
            assert_eq!(error.retry_after_ms, Some(delay));
            assert!(!error.permanent);
        }
    }

    #[test]
    fn requests_that_always_fail_are_permanent() {
        for errcode in [40001, 40003, 44004, 45002, 81013, 82001] {
            let error = SendFailure::Api {
                errcode,
                message: "rejected".into(),
            }
            .action_error();
            assert!(error.permanent, "{errcode}");
        }
        let busy = SendFailure::Api {
            errcode: -1,
            message: "system busy".into(),
        }
        .action_error();
        assert_eq!(busy.code, error_code::TRANSIENT);
        assert!(!busy.permanent);
    }
}
