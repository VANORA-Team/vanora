//! Discord REST calls used for inbound downloads and outbound actions.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, anyhow};
use reqwest::Method;
use serde_json::{Value, json};
use vanora_channel::{
    ActionError, Button, ButtonStyle, ChatRef, Document, OutboundAttachment, error_code,
};

/// Discord rejects requests that arrive without a descriptive user agent.
const USER_AGENT: &str = "VanoraDiscordAdapter (https://github.com/vanora, 0.1.0)";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Discord interaction callback type for a deferred component update.
const DEFERRED_UPDATE_MESSAGE: u8 = 6;

/// Result of one Discord call, reported back to the bridge on failure.
pub type ApiResult<T> = std::result::Result<T, ActionError>;

/// A minimal Discord REST client.
#[derive(Clone, Debug)]
pub struct DiscordApi {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl DiscordApi {
    /// Build a client for `base`, such as `https://discord.com/api/v10`.
    pub fn new(base: &str, token: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(USER_AGENT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("build the discord http client")?;
        Ok(Self::from_client(http, base, token))
    }

    /// Use a caller-provided client so tests can target a mock server.
    pub fn from_client(http: reqwest::Client, base: &str, token: &str) -> Self {
        Self {
            http,
            base: base.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
        }
    }

    /// Resolve the gateway websocket URL from `GET /gateway/bot`.
    pub async fn gateway_url(&self) -> Result<String> {
        let response = self
            .request(Method::GET, "/gateway/bot")
            .send()
            .await
            .context("request the discord gateway url")?;
        let status = response.status();
        let body = response
            .text()
            .await
            .context("read the discord gateway response")?;
        if !status.is_success() {
            let error = map_error(status.as_u16(), None, body.as_bytes());
            return Err(anyhow!(
                "discord gateway lookup failed: {} ({})",
                error.message,
                error.code
            ));
        }
        let value: Value =
            serde_json::from_str(&body).context("decode the discord gateway response")?;
        let url = value
            .get("url")
            .and_then(Value::as_str)
            .context("the discord gateway response has no url")?;
        Ok(gateway_connect_url(url))
    }

    /// Publish a message and return its id.
    pub async fn post_message(
        &self,
        chat: &ChatRef,
        document: &Document,
        reply_to: Option<&str>,
    ) -> ApiResult<String> {
        let path = format!("/channels/{}/messages", target_channel_id(chat));
        let response = self
            .send(
                Method::POST,
                &path,
                document_payload(document, reply_to),
                document,
            )
            .await?;
        let body = complete(response).await?;
        body.get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| ActionError {
                code: error_code::INVALID_REQUEST.to_owned(),
                message: "discord returned no message id".to_owned(),
                retry_after_ms: None,
                permanent: false,
            })
    }

    /// Replace the content of a message this adapter published.
    pub async fn edit_message(
        &self,
        chat: &ChatRef,
        message_id: &str,
        document: &Document,
    ) -> ApiResult<()> {
        let path = format!(
            "/channels/{}/messages/{message_id}",
            target_channel_id(chat)
        );
        let response = self
            .send(
                Method::PATCH,
                &path,
                document_payload(document, None),
                document,
            )
            .await?;
        complete(response).await.map(|_| ())
    }

    /// Delete a message this adapter published.
    pub async fn delete_message(&self, chat: &ChatRef, message_id: &str) -> ApiResult<()> {
        let path = format!(
            "/channels/{}/messages/{message_id}",
            target_channel_id(chat)
        );
        let response = self
            .request(Method::DELETE, &path)
            .send()
            .await
            .map_err(transport_error)?;
        complete(response).await.map(|_| ())
    }

    /// Show the typing indicator in a channel.
    pub async fn trigger_typing(&self, chat: &ChatRef) -> ApiResult<()> {
        let path = format!("/channels/{}/typing", target_channel_id(chat));
        let response = self
            .request(Method::POST, &path)
            .send()
            .await
            .map_err(transport_error)?;
        complete(response).await.map(|_| ())
    }

    /// Acknowledge a button press with Discord's deferred update callback.
    pub async fn defer_interaction(
        &self,
        interaction_id: &str,
        interaction_token: &str,
    ) -> ApiResult<()> {
        let path = format!("/interactions/{interaction_id}/{interaction_token}/callback");
        let response = self
            .request(Method::POST, &path)
            .json(&json!({ "type": DEFERRED_UPDATE_MESSAGE }))
            .send()
            .await
            .map_err(transport_error)?;
        complete(response).await.map(|_| ())
    }

    /// Download an attachment into the spool directory and report its size.
    pub async fn download_attachment(&self, url: &str, path: &Path, max_bytes: u64) -> Result<u64> {
        let url = validate_download_url(url)?;
        let response = self
            .http
            .get(url.as_str())
            .send()
            .await
            .with_context(|| format!("download the attachment from {url}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow!("the attachment download failed with HTTP {status}"));
        }
        if let Some(length) = response.content_length()
            && length > max_bytes
        {
            return Err(anyhow!(
                "the attachment is {length} bytes; the adapter limit is {max_bytes}"
            ));
        }
        let bytes = response.bytes().await.context("read the attachment body")?;
        if bytes.len() as u64 > max_bytes {
            return Err(anyhow!(
                "the attachment is {} bytes; the adapter limit is {max_bytes}",
                bytes.len()
            ));
        }
        write_spool_file(path, bytes.to_vec()).await?;
        Ok(bytes.len() as u64)
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bot {}", self.token),
            )
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        payload: Value,
        document: &Document,
    ) -> ApiResult<reqwest::Response> {
        let request = self.request(method, path);
        if document.attachments.is_empty() {
            return request.json(&payload).send().await.map_err(transport_error);
        }
        let files = read_attachments(&document.attachments)
            .await
            .map_err(|error| ActionError {
                code: error_code::INVALID_REQUEST.to_owned(),
                message: format!("{error:#}"),
                retry_after_ms: None,
                permanent: true,
            })?;
        let (content_type, body) = multipart_body(&payload, &files);
        request
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
            .send()
            .await
            .map_err(transport_error)
    }
}

/// The channel a record is delivered to; Discord threads are channels.
fn target_channel_id(chat: &ChatRef) -> &str {
    chat.thread_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(&chat.id)
}

/// Discord renders the gateway URL with an explicit API version and encoding.
pub fn gateway_connect_url(url: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}v=10&encoding=json")
}

fn document_payload(document: &Document, reply_to: Option<&str>) -> Value {
    let mut payload = serde_json::Map::new();
    if !document.markdown.is_empty() {
        payload.insert("content".to_owned(), json!(document.markdown));
    }
    if !document.buttons.is_empty() {
        payload.insert("components".to_owned(), components(&document.buttons));
    }
    if let Some(reply_to) = reply_to {
        payload.insert(
            "message_reference".to_owned(),
            json!({ "message_id": reply_to, "fail_if_not_exists": false }),
        );
    }
    if !document.attachments.is_empty() {
        let metadata: Vec<Value> = document
            .attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| {
                json!({ "id": index.to_string(), "filename": attachment.name })
            })
            .collect();
        payload.insert("attachments".to_owned(), Value::Array(metadata));
    }
    if payload.is_empty() {
        payload.insert("content".to_owned(), json!(""));
    }
    Value::Object(payload)
}

fn components(rows: &[Vec<Button>]) -> Value {
    let rows: Vec<Value> = rows
        .iter()
        .map(|row| {
            let buttons: Vec<Value> = row
                .iter()
                .map(|button| {
                    json!({
                        "type": 2,
                        "style": button_style(button.style),
                        "label": button.text,
                        "custom_id": button.value,
                    })
                })
                .collect();
            json!({ "type": 1, "components": buttons })
        })
        .collect();
    Value::Array(rows)
}

fn button_style(style: ButtonStyle) -> u8 {
    match style {
        ButtonStyle::Default => 2,
        ButtonStyle::Primary => 1,
        ButtonStyle::Danger => 4,
    }
}

async fn read_attachments(attachments: &[OutboundAttachment]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let path = attachment.path.clone();
        let label = path.display().to_string();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(&path))
            .await
            .context("join the attachment read")?
            .with_context(|| format!("read the outbound attachment {label}"))?;
        files.push((attachment.name.clone(), bytes));
    }
    Ok(files)
}

/// Encode a `multipart/form-data` body. Discord expects a `payload_json` part
/// plus one `files[n]` part per upload, and the workspace `reqwest` build
/// carries no multipart feature.
fn multipart_body(payload: &Value, files: &[(String, Vec<u8>)]) -> (String, Vec<u8>) {
    let boundary = format!("vanora{:016x}", boundary_seed());
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n{payload}\r\n"
        )
        .as_bytes(),
    );
    for (index, (name, bytes)) in files.iter().enumerate() {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"files[{index}]\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
                escape_filename(name)
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn boundary_seed() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default()
}

fn escape_filename(name: &str) -> String {
    name.chars()
        .filter(|character| !character.is_control())
        .map(|character| {
            if character == '"' || character == '\\' {
                '_'
            } else {
                character
            }
        })
        .collect()
}

async fn write_spool_file(path: &Path, bytes: Vec<u8>) -> Result<()> {
    let path = path.to_path_buf();
    let label = path.display().to_string();
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &bytes)
    })
    .await
    .context("join the attachment write")?
    .with_context(|| format!("write the spooled attachment {label}"))
}

async fn complete(response: reqwest::Response) -> ApiResult<Value> {
    let status = response.status();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response.bytes().await.map_err(transport_error)?;
    if status.is_success() {
        if body.is_empty() {
            return Ok(Value::Null);
        }
        return Ok(serde_json::from_slice(&body).unwrap_or(Value::Null));
    }
    Err(map_error(status.as_u16(), retry_after.as_deref(), &body))
}

fn transport_error(error: reqwest::Error) -> ActionError {
    ActionError {
        code: error_code::TRANSIENT.to_owned(),
        message: format!("the discord request failed: {error}"),
        retry_after_ms: None,
        permanent: false,
    }
}

/// Translate a Discord failure into the protocol's error codes.
pub fn map_error(status: u16, retry_after: Option<&str>, body: &[u8]) -> ActionError {
    let value: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("discord returned HTTP {status}"));
    let retry_after_ms = value
        .get("retry_after")
        .and_then(Value::as_f64)
        .or_else(|| retry_after.and_then(|seconds| seconds.parse::<f64>().ok()))
        .map(seconds_to_ms);
    match status {
        429 => ActionError {
            code: error_code::RATE_LIMITED.to_owned(),
            message,
            retry_after_ms,
            permanent: false,
        },
        403 => ActionError {
            code: error_code::PERMISSION_DENIED.to_owned(),
            message,
            retry_after_ms: None,
            permanent: true,
        },
        404 => ActionError {
            code: error_code::UNSUPPORTED.to_owned(),
            message,
            retry_after_ms: None,
            permanent: true,
        },
        500..=599 => ActionError {
            code: error_code::TRANSIENT.to_owned(),
            message,
            retry_after_ms,
            permanent: false,
        },
        _ => ActionError {
            code: error_code::INVALID_REQUEST.to_owned(),
            message,
            retry_after_ms: None,
            permanent: true,
        },
    }
}

fn validate_download_url(url: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(url).context("parse the attachment URL")?;
    if url.host_str().is_some_and(is_loopback_host) {
        return Ok(url);
    }
    if url.scheme() != "https" {
        return Err(anyhow!("refusing a non-https attachment URL"));
    }
    let host = url.host_str().unwrap_or_default();
    if !matches!(host, "cdn.discordapp.com" | "media.discordapp.net") {
        return Err(anyhow!("refusing an attachment from {host}"));
    }
    Ok(url)
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

fn seconds_to_ms(seconds: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    (seconds * 1000.0).ceil() as u64
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use serde_json::json;
    use vanora_channel::{AttachmentKind, ChatKind};

    use super::*;

    #[derive(Clone, Debug)]
    struct CapturedRequest {
        method: String,
        path: String,
        authorization: Option<String>,
        content_type: Option<String>,
        body: Vec<u8>,
    }

    #[derive(Debug)]
    struct MockState {
        captured: Mutex<Vec<CapturedRequest>>,
        status: u16,
        body: String,
    }

    struct MockDiscord {
        base: String,
        state: Arc<MockState>,
    }

    impl MockDiscord {
        async fn start(status: u16, body: &str) -> Self {
            let state = Arc::new(MockState {
                captured: Mutex::new(Vec::new()),
                status,
                body: body.to_owned(),
            });
            let handler_state = state.clone();
            let app = Router::new().fallback(move |request: Request<Body>| {
                let state = handler_state.clone();
                async move { capture(state, request).await }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind the mock server");
            let address = listener.local_addr().expect("mock server address");
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                base: format!("http://{address}"),
                state,
            }
        }

        fn api(&self) -> DiscordApi {
            DiscordApi::from_client(reqwest::Client::new(), &self.base, "bot-token")
        }

        fn requests(&self) -> Vec<CapturedRequest> {
            self.state
                .captured
                .lock()
                .expect("captured requests")
                .clone()
        }

        fn only_request(&self) -> CapturedRequest {
            let mut requests = self.requests();
            assert_eq!(requests.len(), 1, "expected exactly one request");
            requests.remove(0)
        }
    }

    async fn capture(state: Arc<MockState>, request: Request<Body>) -> Response<Body> {
        let method = request.method().as_str().to_owned();
        let path = request.uri().path().to_owned();
        let authorization = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let content_type = request
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = axum::body::to_bytes(request.into_body(), 8 * 1024 * 1024)
            .await
            .map(|bytes| bytes.to_vec())
            .unwrap_or_default();
        state
            .captured
            .lock()
            .expect("captured requests")
            .push(CapturedRequest {
                method,
                path,
                authorization,
                content_type,
                body,
            });
        Response::builder()
            .status(StatusCode::from_u16(state.status).expect("mock status"))
            .header("content-type", "application/json")
            .body(Body::from(state.body.clone()))
            .expect("mock response")
    }

    fn channel() -> ChatRef {
        ChatRef {
            id: "1180000000000000200".to_owned(),
            thread_id: None,
            kind: ChatKind::Group,
            title: None,
        }
    }

    fn thread() -> ChatRef {
        ChatRef {
            id: "1180000000000000400".to_owned(),
            thread_id: Some("1180000000000000400".to_owned()),
            kind: ChatKind::Thread,
            title: None,
        }
    }

    fn document() -> Document {
        Document {
            markdown: "**deploy?** markdown stays verbatim".to_owned(),
            buttons: vec![vec![
                Button {
                    text: "Allow".to_owned(),
                    value: "allow-7".to_owned(),
                    style: ButtonStyle::Primary,
                },
                Button {
                    text: "Deny".to_owned(),
                    value: "deny-7".to_owned(),
                    style: ButtonStyle::Danger,
                },
            ]],
            attachments: Vec::new(),
        }
    }

    #[tokio::test]
    async fn post_message_sends_content_components_and_a_reference() {
        let mock =
            MockDiscord::start(200, &json!({ "id": "1180000000000000800" }).to_string()).await;
        let api = mock.api();
        let message_id = api
            .post_message(&thread(), &document(), Some("1180000000000000001"))
            .await
            .expect("post the message");
        assert_eq!(message_id, "1180000000000000800");

        let request = mock.only_request();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/channels/1180000000000000400/messages");
        assert_eq!(request.authorization.as_deref(), Some("Bot bot-token"));
        let body: Value = serde_json::from_slice(&request.body).expect("json body");
        assert_eq!(body["content"], "**deploy?** markdown stays verbatim");
        assert_eq!(body["components"][0]["type"], 1);
        assert_eq!(body["components"][0]["components"][0]["type"], 2);
        assert_eq!(body["components"][0]["components"][0]["style"], 1);
        assert_eq!(body["components"][0]["components"][0]["label"], "Allow");
        assert_eq!(
            body["components"][0]["components"][0]["custom_id"],
            "allow-7"
        );
        assert_eq!(body["components"][0]["components"][1]["style"], 4);
        assert_eq!(
            body["message_reference"]["message_id"],
            "1180000000000000001"
        );
        assert_eq!(body["message_reference"]["fail_if_not_exists"], false);
    }

    #[tokio::test]
    async fn edit_message_patches_without_a_reference() {
        let mock =
            MockDiscord::start(200, &json!({ "id": "1180000000000000800" }).to_string()).await;
        let api = mock.api();
        api.edit_message(&channel(), "1180000000000000800", &document())
            .await
            .expect("edit the message");

        let request = mock.only_request();
        assert_eq!(request.method, "PATCH");
        assert_eq!(
            request.path,
            "/channels/1180000000000000200/messages/1180000000000000800"
        );
        let body: Value = serde_json::from_slice(&request.body).expect("json body");
        assert_eq!(body["content"], "**deploy?** markdown stays verbatim");
        assert!(body.get("message_reference").is_none());
        assert_eq!(
            body["components"][0]["components"].as_array().map(Vec::len),
            Some(2)
        );
    }

    #[tokio::test]
    async fn delete_and_typing_use_the_channel_routes() {
        let mock = MockDiscord::start(204, "").await;
        let api = mock.api();
        api.delete_message(&channel(), "1180000000000000800")
            .await
            .expect("delete");
        api.trigger_typing(&channel()).await.expect("typing");

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "DELETE");
        assert_eq!(
            requests[0].path,
            "/channels/1180000000000000200/messages/1180000000000000800"
        );
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/channels/1180000000000000200/typing");
    }

    #[tokio::test]
    async fn deferred_interaction_callback_sends_type_six() {
        let mock = MockDiscord::start(204, "").await;
        let api = mock.api();
        api.defer_interaction("1180000000000000600", "interaction-token")
            .await
            .expect("defer");
        let request = mock.only_request();
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/interactions/1180000000000000600/interaction-token/callback"
        );
        let body: Value = serde_json::from_slice(&request.body).expect("json body");
        assert_eq!(body["type"], 6);
    }

    #[tokio::test]
    async fn rate_limits_report_the_retry_delay_in_milliseconds() {
        let mock = MockDiscord::start(
            429,
            &json!({ "message": "You are being rate limited.", "retry_after": 0.25 }).to_string(),
        )
        .await;
        let error = mock
            .api()
            .trigger_typing(&channel())
            .await
            .expect_err("429");
        assert_eq!(error.code, error_code::RATE_LIMITED);
        assert_eq!(error.retry_after_ms, Some(250));
        assert!(!error.permanent);
    }

    #[test]
    fn permission_and_missing_message_failures_are_permanent() {
        let forbidden = map_error(403, None, br#"{"message":"Missing Permissions"}"#);
        assert_eq!(forbidden.code, error_code::PERMISSION_DENIED);
        assert!(forbidden.permanent);
        let missing = map_error(404, None, br#"{"message":"Unknown Message"}"#);
        assert_eq!(missing.code, error_code::UNSUPPORTED);
        assert!(missing.permanent);
        assert_eq!(missing.message, "Unknown Message");
    }

    #[test]
    fn server_failures_are_transient_and_honour_the_retry_header() {
        let error = map_error(502, Some("1.5"), b"");
        assert_eq!(error.code, error_code::TRANSIENT);
        assert_eq!(error.retry_after_ms, Some(1500));
        assert!(!error.permanent);
        assert_eq!(error.message, "discord returned HTTP 502");
    }

    #[test]
    fn gateway_urls_carry_the_api_version_and_encoding() {
        assert_eq!(
            gateway_connect_url("wss://gateway.discord.gg"),
            "wss://gateway.discord.gg?v=10&encoding=json"
        );
        assert_eq!(
            gateway_connect_url("ws://127.0.0.1:8081/socket?compress=zlib"),
            "ws://127.0.0.1:8081/socket?compress=zlib&v=10&encoding=json"
        );
    }

    #[tokio::test]
    async fn multipart_posts_include_attachment_metadata() {
        let path = std::env::temp_dir().join(format!("vanora-discord-{}.png", std::process::id()));
        std::fs::write(&path, b"\x89PNG fake").expect("write the fixture image");
        let mock =
            MockDiscord::start(200, &json!({ "id": "1180000000000000900" }).to_string()).await;
        let api = mock.api();
        let document = Document {
            markdown: "chart".to_owned(),
            buttons: Vec::new(),
            attachments: vec![OutboundAttachment {
                kind: AttachmentKind::Image,
                path: path.clone(),
                name: "chart.png".to_owned(),
                mime: Some("image/png".to_owned()),
            }],
        };
        let message_id = api
            .post_message(&channel(), &document, None)
            .await
            .expect("upload the message");
        assert_eq!(message_id, "1180000000000000900");

        let request = mock.only_request();
        let content_type = request.content_type.clone().expect("content type");
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("multipart content type");
        let body = String::from_utf8_lossy(&request.body).into_owned();
        assert!(body.contains(&format!("--{boundary}\r\n")));
        let marker_at = body
            .find("name=\"payload_json\"")
            .expect("payload_json part");
        let json_start = body[marker_at..]
            .find("\r\n\r\n")
            .expect("payload part headers")
            + marker_at
            + 4;
        let json_end = body[json_start..]
            .find("\r\n")
            .expect("payload part terminator")
            + json_start;
        let payload: serde_json::Value =
            serde_json::from_str(&body[json_start..json_end]).expect("payload_json JSON");
        assert_eq!(payload["attachments"][0]["filename"], "chart.png");
        assert_eq!(payload["attachments"][0]["id"], "0");
        assert!(body.contains("name=\"files[0]\"; filename=\"chart.png\""));
        assert!(body.ends_with(&format!("--{boundary}--\r\n")));
        std::fs::remove_file(&path).expect("remove the fixture image");
    }

    #[test]
    fn thread_chats_target_the_thread_channel() {
        assert_eq!(target_channel_id(&thread()), "1180000000000000400");
        assert_eq!(target_channel_id(&channel()), "1180000000000000200");
    }

    #[test]
    fn seconds_are_rounded_up_to_milliseconds() {
        assert_eq!(seconds_to_ms(0.0), 0);
        assert_eq!(seconds_to_ms(1.0001), 1001);
        assert_eq!(seconds_to_ms(f64::NAN), 0);
    }

    #[test]
    fn attachment_downloads_only_use_discord_cdn_hosts() {
        assert!(validate_download_url("https://cdn.discordapp.com/attachments/1/2/x.png").is_ok());
        assert!(
            validate_download_url("https://media.discordapp.net/attachments/1/2/x.png").is_ok()
        );
        assert!(validate_download_url("http://127.0.0.1:8080/x.png").is_ok());
        assert!(validate_download_url("https://evil.example/x.png").is_err());
        assert!(validate_download_url("http://cdn.discordapp.com/x.png").is_err());
    }
}
