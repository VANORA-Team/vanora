//! Feishu REST calls: tenant token, message send and update, image transfer.

use std::{
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use vanora_channel::{ActionError, error_code};

use crate::{card::SendRequest, config::FeishuConfig};

/// Upper bound for one Feishu API call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Refresh the tenant token this long before Feishu expires it.
const TOKEN_REFRESH_SKEW: Duration = Duration::from_secs(300);
/// Token lifetime Feishu reports when the response omits `expire`.
const DEFAULT_TOKEN_LIFETIME: Duration = Duration::from_secs(7200);

/// Tenant token cache.
#[derive(Debug, Default)]
pub struct TokenCache {
    entry: Option<CachedToken>,
}

#[derive(Debug)]
struct CachedToken {
    token: String,
    refresh_at: Instant,
}

impl TokenCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// The cached token when it is still worth using at `now`.
    pub fn get(&self, now: Instant) -> Option<&str> {
        self.entry
            .as_ref()
            .filter(|entry| now < entry.refresh_at)
            .map(|entry| entry.token.as_str())
    }

    /// Cache a token Feishu says lives for `lifetime`.
    pub fn store(&mut self, token: String, lifetime: Duration, now: Instant) {
        let ttl = lifetime
            .saturating_sub(TOKEN_REFRESH_SKEW)
            .max(Duration::from_secs(1));
        self.entry = Some(CachedToken {
            token,
            refresh_at: now + ttl,
        });
    }

    /// Drop the cached token, for example after Feishu rejected it.
    pub fn clear(&mut self) {
        self.entry = None;
    }
}

/// The Feishu API used by the adapter.
pub struct FeishuApi {
    client: Client,
    base: String,
    app_id: String,
    app_secret: String,
    tokens: Mutex<TokenCache>,
}

impl FeishuApi {
    /// Build the API client for `config`.
    pub fn new(config: &FeishuConfig) -> Result<Self> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("build the Feishu HTTP client")?;
        Ok(Self {
            client,
            base: config.api_base.trim_end_matches('/').to_owned(),
            app_id: config.app_id.clone(),
            app_secret: config.app_secret.clone(),
            tokens: Mutex::new(TokenCache::new()),
        })
    }

    /// A tenant access token, cached until shortly before it expires.
    pub async fn tenant_access_token(&self) -> Result<String, ActionError> {
        let mut tokens = self.tokens.lock().await;
        if let Some(token) = tokens.get(Instant::now()) {
            return Ok(token.to_owned());
        }
        let body = self
            .send_json(
                self.client
                    .post(self.url("/open-apis/auth/v3/tenant_access_token/internal"))
                    .json(&json!({
                        "app_id": self.app_id,
                        "app_secret": self.app_secret,
                    })),
            )
            .await?;
        let token = body
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| failure("Feishu returned no tenant_access_token", false))?
            .to_owned();
        let lifetime = body
            .get("expire")
            .and_then(Value::as_u64)
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_TOKEN_LIFETIME);
        tokens.store(token.clone(), lifetime, Instant::now());
        Ok(token)
    }

    /// Send one message and return the message id Feishu assigned.
    pub async fn send(&self, request: &SendRequest) -> Result<String, ActionError> {
        let token = self.tenant_access_token().await?;
        let builder = match &request.reply_to_message_id {
            Some(root) => self
                .client
                .post(self.url(&format!("/open-apis/im/v1/messages/{root}/reply")))
                .bearer_auth(&token)
                .json(&json!({
                    "msg_type": request.msg_type,
                    "content": request.content,
                    "reply_in_thread": true,
                })),
            None => self
                .client
                .post(self.url("/open-apis/im/v1/messages"))
                .query(&[("receive_id_type", request.receive_id_type)])
                .bearer_auth(&token)
                .json(&json!({
                    "receive_id": request.receive_id,
                    "msg_type": request.msg_type,
                    "content": request.content,
                })),
        };
        let body = self.send_json(builder).await?;
        body.pointer("/data/message_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| failure("Feishu response has no message_id", false))
    }

    /// Replace the content of a message this app sent.
    pub async fn patch_message(&self, message_id: &str, card: &Value) -> Result<(), ActionError> {
        let token = self.tenant_access_token().await?;
        self.send_json(
            self.client
                .patch(self.url(&format!("/open-apis/im/v1/messages/{message_id}")))
                .bearer_auth(&token)
                .json(&crate::card::patch_body(card)),
        )
        .await
        .map(|_| ())
    }

    /// Upload a local image and return its Feishu image key.
    pub async fn upload_image(&self, path: &Path) -> Result<String> {
        let bytes = tokio::fs::read(path)
            .await
            .with_context(|| format!("read outbound image {}", path.display()))?;
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image".into());
        let boundary = multipart_boundary();
        let body = multipart_body(&boundary, &file_name, &bytes);
        let token = self
            .tenant_access_token()
            .await
            .map_err(|error| anyhow!("{}: {}", error.code, error.message))?;
        let response = self
            .client
            .post(self.url("/open-apis/im/v1/images"))
            .bearer_auth(&token)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .context("upload a Feishu image")?;
        let status = response.status();
        let value: Value = response
            .json()
            .await
            .context("decode the Feishu image upload response")?;
        if let Some((error, _)) = api_error(status, &value) {
            bail!("{}: {}", error.code, error.message);
        }
        value
            .pointer("/data/image_key")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("Feishu image upload returned no image_key"))
    }

    /// Download the image resource of a message.
    pub async fn download_image(&self, message_id: &str, file_key: &str) -> Result<Vec<u8>> {
        let token = self
            .tenant_access_token()
            .await
            .map_err(|error| anyhow!("{}: {}", error.code, error.message))?;
        let response = self
            .client
            .get(self.url(&format!(
                "/open-apis/im/v1/messages/{message_id}/resources/{file_key}"
            )))
            .query(&[("type", "image")])
            .bearer_auth(&token)
            .send()
            .await
            .with_context(|| format!("download image {file_key} of message {message_id}"))?;
        let status = response.status();
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            bail!("download image {file_key} of message {message_id}: {status} {detail}");
        }
        Ok(response
            .bytes()
            .await
            .context("read the downloaded image body")?
            .to_vec())
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn send_json(&self, builder: RequestBuilder) -> Result<Value, ActionError> {
        let request = builder
            .build()
            .map_err(|error| failure(format!("build the Feishu request: {error}"), false))?;
        let described = format!("{} {}", request.method(), request.url());
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|error| failure(format!("{described}: {error}"), false))?;
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .map_err(|error| failure(format!("decode the Feishu response: {error}"), false))?;
        match api_error(status, &body) {
            Some((error, token_rejected)) => {
                if token_rejected {
                    self.tokens.lock().await.clear();
                }
                Err(error)
            }
            None => Ok(body),
        }
    }
}

/// Convert a Feishu response into a failure, when it is one.
///
/// Returns the structured failure and whether the tenant token was rejected,
/// which the caller answers by dropping the cached token.
fn api_error(status: StatusCode, body: &Value) -> Option<(ActionError, bool)> {
    let code = body.get("code").and_then(Value::as_i64).unwrap_or_default();
    if status.is_success() && code == 0 {
        return None;
    }
    let message = body
        .get("msg")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("Feishu rejected the request");
    let token_rejected = status == StatusCode::UNAUTHORIZED || is_token_error_code(code);
    Some((classify(status, code, message), token_rejected))
}

/// Map a Feishu failure onto a protocol error code.
fn classify(status: StatusCode, code: i64, message: &str) -> ActionError {
    let (error_code, permanent) = match (status, code) {
        (StatusCode::TOO_MANY_REQUESTS, _) | (_, 99991400 | 230020) => {
            (error_code::RATE_LIMITED, false)
        }
        (_, 99991661 | 99991663 | 99991668) => (error_code::TRANSIENT, false),
        (StatusCode::FORBIDDEN, _) | (_, 230002 | 230006 | 99991672 | 99991679) => {
            (error_code::PERMISSION_DENIED, true)
        }
        (StatusCode::NOT_FOUND, _) => (error_code::UNSUPPORTED, true),
        (_, 230001 | 230099) => (error_code::INVALID_REQUEST, true),
        _ => (error_code::TRANSIENT, false),
    };
    ActionError {
        code: error_code.into(),
        message: format!("feishu code {code}: {message}"),
        retry_after_ms: None,
        permanent,
    }
}

/// Whether the failure means the tenant token must be fetched again.
fn is_token_error_code(code: i64) -> bool {
    matches!(code, 99991661 | 99991663 | 99991668)
}

fn failure(message: impl Into<String>, permanent: bool) -> ActionError {
    ActionError {
        code: error_code::TRANSIENT.into(),
        message: message.into(),
        retry_after_ms: None,
        permanent,
    }
}

fn multipart_boundary() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    format!("vanora-feishu-{nanos:08x}")
}

/// The `POST /open-apis/im/v1/images` body: an `image_type` field and the file.
fn multipart_body(boundary: &str, file_name: &str, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image_type\"\r\n\r\nmessage\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{file_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_serves_tokens_until_the_refresh_skew() {
        let now = Instant::now();
        let mut cache = TokenCache::new();
        assert_eq!(cache.get(now), None);
        cache.store("t-1".into(), Duration::from_secs(7200), now);
        assert_eq!(cache.get(now), Some("t-1"));
        assert_eq!(cache.get(now + Duration::from_secs(6899)), Some("t-1"));
        assert_eq!(cache.get(now + Duration::from_secs(6900)), None);
    }

    #[test]
    fn short_lived_tokens_are_still_reused_briefly() {
        let now = Instant::now();
        let mut cache = TokenCache::new();
        cache.store("t-short".into(), Duration::from_secs(60), now);
        assert_eq!(cache.get(now), Some("t-short"));
        assert_eq!(cache.get(now + Duration::from_secs(1)), None);
    }

    #[test]
    fn clearing_the_cache_forces_a_new_token() {
        let now = Instant::now();
        let mut cache = TokenCache::new();
        cache.store("t-1".into(), Duration::from_secs(7200), now);
        cache.clear();
        assert_eq!(cache.get(now), None);
    }

    #[test]
    fn successful_responses_are_not_failures() {
        let ok = json!({ "code": 0, "msg": "success", "data": { "message_id": "om_1" } });
        assert_eq!(api_error(StatusCode::OK, &ok), None);
    }

    #[test]
    fn platform_codes_are_classified() {
        let body = json!({ "code": 230020, "msg": "rate limited" });
        let (error, token_rejected) = api_error(StatusCode::OK, &body).expect("failure");
        assert_eq!(error.code, error_code::RATE_LIMITED);
        assert!(!error.permanent);
        assert!(!token_rejected);
        assert!(error.message.contains("rate limited"));

        let body = json!({ "code": 230002, "msg": "bot is not in the chat" });
        let (error, _) = api_error(StatusCode::OK, &body).expect("failure");
        assert_eq!(error.code, error_code::PERMISSION_DENIED);
        assert!(error.permanent);
        assert!(error.message.contains("230002"));

        let body = json!({ "code": 230001, "msg": "invalid parameter" });
        let (error, _) = api_error(StatusCode::OK, &body).expect("failure");
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert!(error.permanent);

        let body = json!({ "code": 99991663, "msg": "invalid access token" });
        let (error, token_rejected) = api_error(StatusCode::OK, &body).expect("failure");
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(token_rejected);
        assert!(!error.permanent);

        let (_, token_rejected) = api_error(StatusCode::UNAUTHORIZED, &json!({})).expect("failure");
        assert!(token_rejected);
    }

    #[test]
    fn http_failures_without_a_code_are_failures() {
        let (error, _) = api_error(StatusCode::BAD_GATEWAY, &json!({})).expect("failure");
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(!error.permanent);

        let (error, _) = api_error(StatusCode::TOO_MANY_REQUESTS, &json!({})).expect("failure");
        assert_eq!(error.code, error_code::RATE_LIMITED);
    }

    #[test]
    fn multipart_bodies_carry_the_image_field_and_bytes() {
        let body = multipart_body("boundary", "shot.png", b"PNGBYTES");
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with(
            "--boundary\r\nContent-Disposition: form-data; name=\"image_type\"\r\n\r\nmessage\r\n"
        ));
        assert!(text.contains("name=\"image\"; filename=\"shot.png\""));
        assert!(text.contains("PNGBYTES"));
        assert!(text.ends_with("\r\n--boundary--\r\n"));
    }
}
