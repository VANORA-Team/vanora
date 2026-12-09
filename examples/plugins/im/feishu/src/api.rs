//! Feishu REST calls: tenant token, bot identity, message send and update,
//! image transfer.

use std::{
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, RequestBuilder, Response, StatusCode, header::HeaderMap};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use vanora_plugin_sdk::channel::{ActionError, error_code};

use crate::{card::SendRequest, config::FeishuConfig, hello::OUTBOUND_IMAGE_MAX_BYTES};

/// Upper bound for one Feishu API call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Refresh the tenant token this long before Feishu expires it.
const TOKEN_REFRESH_SKEW: Duration = Duration::from_secs(300);
/// Token lifetime Feishu reports when the response omits `expire`.
const DEFAULT_TOKEN_LIFETIME: Duration = Duration::from_secs(7200);
/// Seconds until a Feishu rate limit resets.
const RATE_LIMIT_RESET_HEADER: &str = "x-ogw-ratelimit-reset";
/// Wait suggested after a rate limit that names no reset time. Feishu's
/// per-chat and per-message limits are counted per second.
const DEFAULT_RATE_LIMIT_WAIT: Duration = Duration::from_secs(1);
/// Longest wait passed on to the bridge.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);
/// Bytes of an error response body kept for a log line.
const ERROR_DETAIL_BYTES: usize = 2048;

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

    /// The bot's own open_id, from `GET /open-apis/bot/v3/info`.
    pub async fn bot_open_id(&self) -> Result<String, ActionError> {
        let token = self.tenant_access_token().await?;
        let body = self
            .send_json(
                self.client
                    .get(self.url("/open-apis/bot/v3/info"))
                    .bearer_auth(&token),
            )
            .await?;
        body.pointer("/bot/open_id")
            .and_then(Value::as_str)
            .filter(|open_id| !open_id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| failure("Feishu bot info has no open_id", false))
    }

    /// Send one message and return the message id Feishu assigned.
    pub async fn send(&self, request: &SendRequest) -> Result<String, ActionError> {
        let mut body = json!({
            "msg_type": request.msg_type,
            "content": request.content,
        });
        if let Some(uuid) = &request.uuid {
            body["uuid"] = json!(uuid);
        }
        let builder = match &request.reply_to_message_id {
            Some(root) => {
                body["reply_in_thread"] = json!(true);
                self.client
                    .post(self.message_url(&[root, "reply"])?)
                    .json(&body)
            }
            None => {
                body["receive_id"] = json!(request.receive_id);
                self.client
                    .post(self.url("/open-apis/im/v1/messages"))
                    .query(&[("receive_id_type", request.receive_id_type)])
                    .json(&body)
            }
        };
        let token = self.tenant_access_token().await?;
        let body = self.send_json(builder.bearer_auth(&token)).await?;
        body.pointer("/data/message_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| failure("Feishu response has no message_id", false))
    }

    /// Replace the card of a message this app sent with an encoded card.
    pub async fn patch_message(&self, message_id: &str, content: &str) -> Result<(), ActionError> {
        let url = self.message_url(&[message_id])?;
        let token = self.tenant_access_token().await?;
        self.send_json(
            self.client
                .patch(url)
                .bearer_auth(&token)
                .json(&crate::card::patch_body(content)),
        )
        .await
        .map(|_| ())
    }

    /// Upload a local image and return its Feishu image key.
    pub async fn upload_image(&self, path: &Path) -> Result<String, ActionError> {
        let unreadable = |error: std::io::Error| {
            invalid(format!("read outbound image {}: {error}", path.display()))
        };
        let size = tokio::fs::metadata(path).await.map_err(unreadable)?.len();
        if size == 0 || size > OUTBOUND_IMAGE_MAX_BYTES {
            return Err(invalid(format!(
                "outbound image {} is {size} bytes; Feishu accepts 1 to {OUTBOUND_IMAGE_MAX_BYTES}",
                path.display()
            )));
        }
        let bytes = tokio::fs::read(path).await.map_err(unreadable)?;
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image".into());
        let boundary = multipart_boundary();
        let body = multipart_body(&boundary, &file_name, &bytes);
        let token = self.tenant_access_token().await?;
        let value = self
            .send_json(
                self.client
                    .post(self.url("/open-apis/im/v1/images"))
                    .bearer_auth(&token)
                    .header(
                        reqwest::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(body),
            )
            .await?;
        value
            .pointer("/data/image_key")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| failure("Feishu image upload returned no image_key", false))
    }

    /// Download the image resource of a message, refusing bodies larger than
    /// `max_bytes`.
    pub async fn download_image(
        &self,
        message_id: &str,
        file_key: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        let url = self
            .message_url(&[message_id, "resources", file_key])
            .map_err(|error| anyhow!("{}", error.message))?;
        let token = self
            .tenant_access_token()
            .await
            .map_err(|error| anyhow!("{}: {}", error.code, error.message))?;
        let mut response = self
            .client
            .get(url)
            .query(&[("type", "image")])
            .bearer_auth(&token)
            .send()
            .await
            .with_context(|| format!("download image {file_key} of message {message_id}"))?;
        let status = response.status();
        if !status.is_success() {
            if status == StatusCode::UNAUTHORIZED {
                self.tokens.lock().await.clear();
            }
            let detail = bounded_text(response, ERROR_DETAIL_BYTES).await;
            bail!("download image {file_key} of message {message_id}: {status} {detail}");
        }
        if let Some(length) = response.content_length()
            && length > max_bytes
        {
            bail!("image {file_key} is {length} bytes; the limit is {max_bytes}");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .context("read the downloaded image body")?
        {
            if (bytes.len() + chunk.len()) as u64 > max_bytes {
                bail!("image {file_key} exceeds the {max_bytes}-byte limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// The URL of `/open-apis/im/v1/messages/{segments…}` with every segment
    /// percent-encoded.
    fn message_url(&self, segments: &[&str]) -> Result<String, ActionError> {
        let mut url = self.url("/open-apis/im/v1/messages");
        for segment in segments {
            let encoded = path_segment(segment)
                .ok_or_else(|| invalid(format!("{segment:?} is not a valid Feishu id")))?;
            url.push('/');
            url.push_str(&encoded);
        }
        Ok(url)
    }

    async fn send_json(&self, builder: RequestBuilder) -> Result<Value, ActionError> {
        let request = builder
            .build()
            .map_err(|error| failure(format!("build the Feishu request: {error}"), false))?;
        let described = format!("{} {}", request.method(), request.url().path());
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|error| failure(format!("{described}: {error}"), false))?;
        let status = response.status();
        let retry_after = retry_after(response.headers());
        let body: Value = match response.json().await {
            Ok(body) => body,
            Err(error) if status.is_success() => {
                return Err(failure(
                    format!("decode the Feishu response to {described}: {error}"),
                    false,
                ));
            }
            Err(_) => Value::Null,
        };
        match api_error(status, &body, retry_after) {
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

/// Percent-encode one URL path segment. Ids that would change the path's
/// meaning (empty, `.` or `..`) are refused.
pub fn path_segment(value: &str) -> Option<String> {
    if value.is_empty() || value == "." || value == ".." {
        return None;
    }
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(encoded)
}

/// The wait a rate-limited response asks for.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    [RATE_LIMIT_RESET_HEADER, "retry-after"]
        .iter()
        .find_map(|name| {
            headers
                .get(*name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
        })
        .map(Duration::from_secs)
}

/// Convert a Feishu response into a failure, when it is one.
///
/// Returns the structured failure and whether the tenant token was rejected,
/// which the caller answers by dropping the cached token.
fn api_error(
    status: StatusCode,
    body: &Value,
    retry_after: Option<Duration>,
) -> Option<(ActionError, bool)> {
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
    Some((classify(status, code, message, retry_after), token_rejected))
}

/// Map a Feishu failure onto a protocol error code.
///
/// Feishu answers most failures with HTTP 400 and a numeric code, so the code
/// decides. Failures that the same request can never get past are permanent,
/// so the bridge does not retry them; unknown codes stay transient.
fn classify(
    status: StatusCode,
    code: i64,
    message: &str,
    retry_after: Option<Duration>,
) -> ActionError {
    let (error_code, permanent) = match (status, code) {
        (StatusCode::TOO_MANY_REQUESTS, _) | (_, 99991400 | 230020) => {
            (error_code::RATE_LIMITED, false)
        }
        (_, 99991661 | 99991663 | 99991668) => (error_code::TRANSIENT, false),
        // The message was recalled or deleted, or is past the 14-day window
        // in which Feishu lets a bot update it.
        (_, 230011 | 230031 | 230110) => (error_code::EDIT_WINDOW_EXPIRED, true),
        (
            _,
            230002 | 230006 | 230013 | 230018 | 230027 | 230029 | 230035 | 230036 | 230038 | 230050
            | 230053 | 232009 | 234004 | 234007 | 234009 | 234038 | 234040 | 234041 | 99991672
            | 99991679,
        )
        | (StatusCode::FORBIDDEN, _) => (error_code::PERMISSION_DENIED, true),
        (_, 230015 | 230054 | 230071 | 230072 | 230075 | 230111 | 234043) => {
            (error_code::UNSUPPORTED, true)
        }
        (
            _,
            230001 | 230017 | 230019 | 230022 | 230025 | 230028 | 230034 | 230055 | 230099 | 234001
            | 234003 | 234006 | 234010 | 234011 | 234037 | 234039,
        ) => (error_code::INVALID_REQUEST, true),
        (StatusCode::NOT_FOUND, _) => (error_code::UNSUPPORTED, true),
        _ => (error_code::TRANSIENT, false),
    };
    let retry_after_ms = (error_code == error_code::RATE_LIMITED).then(|| {
        let wait = retry_after
            .unwrap_or(DEFAULT_RATE_LIMIT_WAIT)
            .clamp(Duration::from_millis(100), MAX_RATE_LIMIT_WAIT);
        u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)
    });
    ActionError {
        code: error_code.into(),
        message: format!("feishu code {code} (HTTP {}): {message}", status.as_u16()),
        retry_after_ms,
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

/// A request the adapter refuses before, or Feishu rejects for, its content.
pub(crate) fn invalid(message: impl Into<String>) -> ActionError {
    ActionError {
        code: error_code::INVALID_REQUEST.into(),
        message: message.into(),
        retry_after_ms: None,
        permanent: true,
    }
}

/// Up to `limit` bytes of a response body, for an error message.
async fn bounded_text(mut response: Response, limit: usize) -> String {
    let mut bytes = Vec::new();
    while bytes.len() < limit {
        match response.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            _ => break,
        }
    }
    bytes.truncate(limit);
    String::from_utf8_lossy(&bytes).into_owned()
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
    // A quote or line break would end the header the name sits in.
    let file_name = file_name.replace(['"', '\\', '\r', '\n'], "_");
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
    use reqwest::header::HeaderValue;

    use super::*;

    fn failure_for(body: Value) -> ActionError {
        api_error(StatusCode::BAD_REQUEST, &body, None)
            .expect("failure")
            .0
    }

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
        assert_eq!(api_error(StatusCode::OK, &ok, None), None);
    }

    #[test]
    fn platform_codes_are_classified() {
        let body = json!({ "code": 230020, "msg": "rate limited" });
        let (error, token_rejected) = api_error(StatusCode::OK, &body, None).expect("failure");
        assert_eq!(error.code, error_code::RATE_LIMITED);
        assert!(!error.permanent);
        assert!(!token_rejected);
        assert!(error.message.contains("rate limited"));

        let body = json!({ "code": 230002, "msg": "bot is not in the chat" });
        let (error, _) = api_error(StatusCode::OK, &body, None).expect("failure");
        assert_eq!(error.code, error_code::PERMISSION_DENIED);
        assert!(error.permanent);
        assert!(error.message.contains("230002"));

        let body = json!({ "code": 230001, "msg": "invalid parameter" });
        let (error, _) = api_error(StatusCode::OK, &body, None).expect("failure");
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert!(error.permanent);

        let body = json!({ "code": 99991663, "msg": "invalid access token" });
        let (error, token_rejected) = api_error(StatusCode::OK, &body, None).expect("failure");
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(token_rejected);
        assert!(!error.permanent);

        let (_, token_rejected) =
            api_error(StatusCode::UNAUTHORIZED, &json!({}), None).expect("failure");
        assert!(token_rejected);
    }

    #[test]
    fn failures_that_cannot_succeed_are_permanent() {
        for code in [230025, 230099, 230022, 230028, 230034, 234006, 234011] {
            let error = failure_for(json!({ "code": code, "msg": "rejected" }));
            assert_eq!(error.code, error_code::INVALID_REQUEST, "code {code}");
            assert!(error.permanent, "code {code}");
        }
        for code in [230006, 230013, 230027, 230035, 230053, 232009] {
            let error = failure_for(json!({ "code": code, "msg": "denied" }));
            assert_eq!(error.code, error_code::PERMISSION_DENIED, "code {code}");
            assert!(error.permanent, "code {code}");
        }
        for code in [230011, 230031, 230110] {
            let error = failure_for(json!({ "code": code, "msg": "gone" }));
            assert_eq!(error.code, error_code::EDIT_WINDOW_EXPIRED, "code {code}");
            assert!(error.permanent, "code {code}");
        }
        let error = failure_for(json!({ "code": 230075, "msg": "encrypted chat" }));
        assert_eq!(error.code, error_code::UNSUPPORTED);
        assert!(error.permanent);

        // Unknown codes may clear up, so the bridge keeps retrying them.
        let error = failure_for(json!({ "code": 230049, "msg": "still sending" }));
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(!error.permanent);
    }

    #[test]
    fn http_failures_without_a_code_are_failures() {
        let (error, _) = api_error(StatusCode::BAD_GATEWAY, &json!({}), None).expect("failure");
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(!error.permanent);

        let (error, _) =
            api_error(StatusCode::TOO_MANY_REQUESTS, &json!({}), None).expect("failure");
        assert_eq!(error.code, error_code::RATE_LIMITED);
    }

    #[test]
    fn rate_limits_carry_a_retry_delay() {
        let error = failure_for(json!({ "code": 230020, "msg": "slow down" }));
        assert_eq!(error.retry_after_ms, Some(1000));

        let mut headers = HeaderMap::new();
        headers.insert(RATE_LIMIT_RESET_HEADER, HeaderValue::from_static("7"));
        let wait = retry_after(&headers);
        assert_eq!(wait, Some(Duration::from_secs(7)));
        let (error, _) = api_error(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({ "code": 99991400, "msg": "request trigger frequency limit" }),
            wait,
        )
        .expect("failure");
        assert_eq!(error.retry_after_ms, Some(7000));

        headers.insert(RATE_LIMIT_RESET_HEADER, HeaderValue::from_static("3600"));
        let (error, _) = api_error(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({}),
            retry_after(&headers),
        )
        .expect("failure");
        assert_eq!(error.retry_after_ms, Some(60_000));

        let error = failure_for(json!({ "code": 230001, "msg": "bad" }));
        assert_eq!(error.retry_after_ms, None);
    }

    #[test]
    fn path_segments_are_percent_encoded() {
        assert_eq!(path_segment("om_abc-123").as_deref(), Some("om_abc-123"));
        assert_eq!(
            path_segment("a/b?c#d e").as_deref(),
            Some("a%2Fb%3Fc%23d%20e")
        );
        assert_eq!(path_segment("%2e%2e").as_deref(), Some("%252e%252e"));
        assert_eq!(path_segment("..\\x").as_deref(), Some("..%5Cx"));
        assert_eq!(path_segment(""), None);
        assert_eq!(path_segment("."), None);
        assert_eq!(path_segment(".."), None);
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

    #[test]
    fn multipart_file_names_cannot_break_the_header() {
        let body = multipart_body("boundary", "a\"b\r\nc.png", b"x");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("filename=\"a_b__c.png\""));
    }
}
