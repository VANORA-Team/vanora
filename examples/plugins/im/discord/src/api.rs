//! Discord REST calls used for inbound downloads and outbound actions.

use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use reqwest::Method;
use serde_json::{Value, json};
use vanora_plugin_sdk::channel::{
    ActionError, Button, ButtonStyle, ChatRef, Document, OutboundAttachment, error_code,
};

/// Discord rejects requests that arrive without a descriptive user agent.
const USER_AGENT: &str = "VanoraDiscordAdapter (https://github.com/vanora, 0.1.0)";
/// One REST call. The bridge waits 30 s for an action reply, so a call has to
/// fail well before that; the action loop adds a 25 s cap on top.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// One inbound attachment download, which no bridge deadline bounds.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Discord interaction callback type for a deferred component update.
const DEFERRED_UPDATE_MESSAGE: u8 = 6;
/// Discord message flag that makes an interaction followup visible only to the
/// user who pressed the button.
const EPHEMERAL_MESSAGE_FLAG: u32 = 1 << 6;
/// Maximum number of recent button interactions remembered for followup answers.
const RECENT_INTERACTION_LIMIT: usize = 128;

/// Result of one Discord call, reported back to the bridge on failure.
pub type ApiResult<T> = std::result::Result<T, ActionError>;

#[derive(Clone, Debug)]
struct InteractionContext {
    application_id: Option<String>,
    token: Option<String>,
    chat: ChatRef,
}

#[derive(Debug, Default)]
struct RecentInteractions {
    entries: HashMap<String, InteractionContext>,
    order: VecDeque<String>,
}

impl RecentInteractions {
    fn insert(&mut self, action_id: String, context: InteractionContext) {
        if let Some(existing) = self.entries.get_mut(&action_id) {
            *existing = context;
            return;
        }
        if self.entries.len() >= RECENT_INTERACTION_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(action_id.clone(), context);
        self.order.push_back(action_id);
    }

    fn remove(&mut self, action_id: &str) -> Option<InteractionContext> {
        let context = self.entries.remove(action_id)?;
        self.order.retain(|id| id != action_id);
        Some(context)
    }
}

/// A minimal Discord REST client.
#[derive(Clone, Debug)]
pub struct DiscordApi {
    http: reqwest::Client,
    base: String,
    token: String,
    interactions: Arc<Mutex<RecentInteractions>>,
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
            interactions: Arc::new(Mutex::new(RecentInteractions::default())),
        }
    }

    /// Remember an interaction so a later [`Self::answer_interaction`] with
    /// feedback text can post an ephemeral followup message.
    pub fn remember_interaction(
        &self,
        action_id: String,
        application_id: Option<String>,
        token: Option<String>,
        chat: ChatRef,
    ) {
        self.interactions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                action_id,
                InteractionContext {
                    application_id,
                    token,
                    chat,
                },
            );
    }

    /// Resolve the gateway websocket URL from `GET /gateway/bot`.
    pub async fn gateway_url(&self) -> Result<String> {
        let response = self
            .request(Method::GET, "/gateway/bot")
            .send()
            .await
            .map_err(|error| anyhow!(describe(error)))
            .context("request the discord gateway url")?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| anyhow!(describe(error)))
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
        let allow_loopback_ws = reqwest::Url::parse(&self.base)
            .ok()
            .and_then(|base| base.host_str().map(is_loopback_host))
            .unwrap_or(false);
        validate_gateway_url(url, allow_loopback_ws)
    }

    /// Publish a message and return its id.
    ///
    /// Text and files travel in one request, so a post either fully succeeds
    /// or fully fails.
    pub async fn post_message(
        &self,
        chat: &ChatRef,
        document: &Document,
        reply_to: Option<&str>,
    ) -> ApiResult<String> {
        let path = format!("/channels/{}/messages", target_channel_id(chat));
        // A post that may have reached Discord must not be repeated by the
        // bridge, or the message would appear twice.
        let response = self
            .send(
                Method::POST,
                &path,
                document_payload(document, PayloadKind::Post { reply_to }),
                document,
                Retry::Unsafe,
            )
            .await?;
        let body = complete(response, Retry::Unsafe).await?;
        body.get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| ActionError {
                code: error_code::INVALID_REQUEST.to_owned(),
                message: "discord accepted the message but returned no message id".to_owned(),
                retry_after_ms: None,
                permanent: true,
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
                document_payload(document, PayloadKind::Edit),
                document,
                Retry::Safe,
            )
            .await?;
        complete(response, Retry::Safe).await.map(|_| ())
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
            .map_err(|error| transport_error(error, Retry::Safe))?;
        complete(response, Retry::Safe).await.map(|_| ())
    }

    /// Show the typing indicator in a channel.
    pub async fn trigger_typing(&self, chat: &ChatRef) -> ApiResult<()> {
        let path = format!("/channels/{}/typing", target_channel_id(chat));
        let response = self
            .request(Method::POST, &path)
            .send()
            .await
            .map_err(|error| transport_error(error, Retry::Safe))?;
        complete(response, Retry::Safe).await.map(|_| ())
    }

    /// Acknowledge a button press with Discord's deferred update callback.
    ///
    /// The callback URL carries the interaction token, so failures are
    /// reported without the URL.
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
            .map_err(|error| transport_error(error, Retry::Safe))?;
        complete(response, Retry::Safe).await.map(|_| ())
    }

    /// Deliver optional feedback text for a previously deferred button press
    /// (such as `"This request is no longer active."` on expired buttons) via
    /// an ephemeral Discord interaction followup message.
    pub async fn answer_interaction(
        &self,
        action_id: &str,
        text: Option<&str>,
    ) -> ApiResult<Option<String>> {
        let context = self
            .interactions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(action_id);
        let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) else {
            return Ok(None);
        };
        let Some(context) = context else {
            return Ok(None);
        };
        if let (Some(application_id), Some(token)) = (
            context
                .application_id
                .as_deref()
                .filter(|id| !id.is_empty()),
            context.token.as_deref().filter(|tok| !tok.is_empty()),
        ) {
            return self
                .create_interaction_followup(application_id, token, text)
                .await;
        }
        let document = Document {
            markdown: text.to_owned(),
            buttons: Vec::new(),
            attachments: Vec::new(),
        };
        self.post_message(&context.chat, &document, None)
            .await
            .map(Some)
    }

    /// Post an ephemeral followup message on an already-deferred interaction.
    ///
    /// The webhook path carries `interaction_token`, so failures omit the URL.
    pub async fn create_interaction_followup(
        &self,
        application_id: &str,
        interaction_token: &str,
        text: &str,
    ) -> ApiResult<Option<String>> {
        let url = format!(
            "{}/webhooks/{application_id}/{interaction_token}",
            self.base
        );
        let payload = json!({
            "content": text,
            "flags": EPHEMERAL_MESSAGE_FLAG,
            "allowed_mentions": { "parse": [] },
        });
        let response = self
            .http
            .post(url)
            .json(&payload)
            .send()
            .await
            .map_err(|error| transport_error(error, Retry::Unsafe))?;
        let body = complete(response, Retry::Unsafe).await?;
        Ok(body.get("id").and_then(Value::as_str).map(str::to_owned))
    }

    /// Download an attachment into the spool directory and report its size.
    ///
    /// The body is read in chunks and abandoned as soon as it passes
    /// `max_bytes`, whether or not the server sent a `Content-Length`. CDN
    /// URLs carry signed query parameters, so failures omit the URL.
    pub async fn download_attachment(&self, url: &str, path: &Path, max_bytes: u64) -> Result<u64> {
        let url = validate_download_url(url)?;
        let mut response = self
            .http
            .get(url)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow!(describe(error)))
            .context("download the attachment")?;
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
        let capacity = response.content_length().unwrap_or(0).min(max_bytes);
        let mut bytes = Vec::with_capacity(usize::try_from(capacity).unwrap_or(0));
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| anyhow!(describe(error)))
            .context("read the attachment body")?
        {
            if (bytes.len() + chunk.len()) as u64 > max_bytes {
                return Err(anyhow!(
                    "the attachment is larger than the adapter limit of {max_bytes} bytes"
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let size = bytes.len() as u64;
        write_spool_file(path, bytes).await?;
        Ok(size)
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
        retry: Retry,
    ) -> ApiResult<reqwest::Response> {
        let request = self.request(method, path);
        if document.attachments.is_empty() {
            return request
                .json(&payload)
                .send()
                .await
                .map_err(|error| transport_error(error, retry));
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
            .map_err(|error| transport_error(error, retry))
    }
}

/// Whether the bridge may repeat a request whose outcome is unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Retry {
    /// Repeating the request has the same effect as sending it once.
    Safe,
    /// Repeating the request could duplicate its effect, as with a post.
    Unsafe,
}

/// Which REST call a message payload is built for.
#[derive(Clone, Copy, Debug)]
enum PayloadKind<'a> {
    Post {
        reply_to: Option<&'a str>,
    },
    /// An edit replaces the whole message, so it always names the content and
    /// the components: a PATCH that omits a field keeps the old value.
    Edit,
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

/// Validate a gateway URL returned by Discord before connecting and sending
/// the bot token over it. Only `wss://` is accepted (or `ws://` to loopback
/// when talking to a local test server).
pub fn validate_gateway_url(url: &str, allow_loopback_ws: bool) -> Result<String> {
    let parsed = reqwest::Url::parse(url).context("parse the discord gateway url")?;
    let host = parsed
        .host_str()
        .context("the discord gateway url has no host")?;
    match parsed.scheme() {
        "wss" => Ok(gateway_connect_url(url)),
        "ws" if allow_loopback_ws && is_loopback_host(host) => Ok(gateway_connect_url(url)),
        scheme => Err(anyhow!(
            "refusing insecure discord gateway url scheme {scheme:?}"
        )),
    }
}

fn document_payload(document: &Document, kind: PayloadKind<'_>) -> Value {
    let edit = matches!(kind, PayloadKind::Edit);
    let mut payload = serde_json::Map::new();
    if edit || !document.markdown.is_empty() {
        payload.insert("content".to_owned(), json!(document.markdown));
    }
    if edit || !document.buttons.is_empty() {
        payload.insert("components".to_owned(), components(&document.buttons));
    }
    // Agent output must never ping @everyone, @here, roles, or users.
    payload.insert(
        "allowed_mentions".to_owned(),
        json!({ "parse": [], "replied_user": false }),
    );
    if let PayloadKind::Post {
        reply_to: Some(reply_to),
    } = kind
    {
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
    if !["content", "components", "attachments"]
        .iter()
        .any(|key| payload.contains_key(*key))
    {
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

async fn complete(response: reqwest::Response, retry: Retry) -> ApiResult<Value> {
    let status = response.status();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response
        .bytes()
        .await
        .map_err(|error| transport_error(error, retry))?;
    if status.is_success() {
        if body.is_empty() {
            return Ok(Value::Null);
        }
        return Ok(serde_json::from_slice(&body).unwrap_or(Value::Null));
    }
    Err(map_error(status.as_u16(), retry_after.as_deref(), &body))
}

/// A transport failure. Only a failed connection proves the request never
/// reached Discord; after any later failure the outcome is unknown, so a
/// request that must not run twice is reported as permanent.
fn transport_error(error: reqwest::Error, retry: Retry) -> ActionError {
    let maybe_delivered = !error.is_connect();
    let permanent = maybe_delivered && retry == Retry::Unsafe;
    let mut message = format!("the discord request failed: {}", describe(error));
    if permanent {
        message.push_str(" (it may have been delivered, so it is not retried)");
    }
    ActionError {
        code: error_code::TRANSIENT.to_owned(),
        message,
        retry_after_ms: None,
        permanent,
    }
}

/// Render a `reqwest` failure and its causes without the request URL, which
/// can carry an interaction token or signed CDN parameters.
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

/// Whether `host` names the local machine.
pub fn is_loopback_host(host: &str) -> bool {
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
        body::{Body, Bytes},
        http::{Request, Response, StatusCode},
    };
    use serde_json::json;
    use vanora_plugin_sdk::channel::{AttachmentKind, ChatKind};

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
            let base = serve(app).await;
            Self { base, state }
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

    /// Serve `app` on a loopback port and return its base URL.
    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the mock server");
        let address = listener.local_addr().expect("mock server address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}")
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

    fn unique_temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "vanora-discord-{}-{}-{name}",
            std::process::id(),
            boundary_seed()
        ))
    }

    /// A loopback port with nothing listening on it.
    async fn closed_port_base() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a probe port");
        let address = listener.local_addr().expect("probe address");
        drop(listener);
        format!("http://{address}")
    }

    /// A server that accepts connections and never answers.
    async fn silent_server_base() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the silent server");
        let address = listener.local_addr().expect("silent server address");
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        format!("http://{address}")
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
    async fn an_edit_without_buttons_clears_the_old_components() {
        let mock =
            MockDiscord::start(200, &json!({ "id": "1180000000000000800" }).to_string()).await;
        let document = Document {
            buttons: Vec::new(),
            ..document()
        };
        mock.api()
            .edit_message(&channel(), "1180000000000000800", &document)
            .await
            .expect("edit the message");
        let body: Value = serde_json::from_slice(&mock.only_request().body).expect("json body");
        assert_eq!(body["components"], json!([]));
        assert_eq!(body["content"], "**deploy?** markdown stays verbatim");
    }

    #[tokio::test]
    async fn an_edit_always_replaces_the_text_and_a_post_omits_what_is_empty() {
        let mock =
            MockDiscord::start(200, &json!({ "id": "1180000000000000800" }).to_string()).await;
        let empty = Document {
            markdown: String::new(),
            buttons: Vec::new(),
            attachments: Vec::new(),
        };
        mock.api()
            .edit_message(&channel(), "1180000000000000800", &empty)
            .await
            .expect("edit");
        mock.api()
            .post_message(&channel(), &empty, None)
            .await
            .expect("post");
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let edit: Value = serde_json::from_slice(&requests[0].body).expect("json body");
        assert_eq!(edit["content"], "");
        assert_eq!(edit["components"], json!([]));
        let post: Value = serde_json::from_slice(&requests[1].body).expect("json body");
        assert_eq!(post["content"], "");
        assert!(post.get("components").is_none());
    }

    #[tokio::test]
    async fn posts_and_edits_never_ping_anyone() {
        let mock =
            MockDiscord::start(200, &json!({ "id": "1180000000000000800" }).to_string()).await;
        let api = mock.api();
        let document = Document {
            markdown: "@everyone @here <@&1180000000000000900> <@1180000000000000030>".to_owned(),
            ..document()
        };
        api.post_message(&channel(), &document, Some("1180000000000000001"))
            .await
            .expect("post");
        api.edit_message(&channel(), "1180000000000000800", &document)
            .await
            .expect("edit");
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        for request in requests {
            let body: Value = serde_json::from_slice(&request.body).expect("json body");
            assert_eq!(
                body["allowed_mentions"],
                json!({ "parse": [], "replied_user": false }),
                "{} must restrict mentions",
                request.method
            );
        }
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
    async fn transport_failures_never_reveal_the_interaction_token() {
        let api = DiscordApi::from_client(
            reqwest::Client::new(),
            &closed_port_base().await,
            "bot-token",
        );
        let error = api
            .defer_interaction("1180000000000000600", "secret-interaction-token")
            .await
            .expect_err("nothing listens on the port");
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(!error.permanent, "a refused connection is safe to retry");
        assert!(
            !error.message.contains("secret-interaction-token"),
            "the token leaked: {}",
            error.message
        );
        assert!(!error.message.contains("bot-token"));
        assert!(!error.message.contains("/interactions/"));
    }

    #[tokio::test]
    async fn a_post_with_an_unknown_outcome_is_not_retried() {
        let base = silent_server_base().await;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .expect("client");
        let api = DiscordApi::from_client(http, &base, "bot-token");
        let post = api
            .post_message(&channel(), &document(), None)
            .await
            .expect_err("the server never answers");
        assert_eq!(post.code, error_code::TRANSIENT);
        assert!(post.permanent, "a repeated post could duplicate the text");
        let edit = api
            .edit_message(&channel(), "1180000000000000800", &document())
            .await
            .expect_err("the server never answers");
        assert!(!edit.permanent, "edits are idempotent and may be retried");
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
    async fn gateway_url_lookup_enforces_wss_scheme() {
        assert!(validate_gateway_url("ws://gateway.discord.gg", false).is_err());
        assert!(validate_gateway_url("ws://gateway.discord.gg", true).is_err());
        assert!(validate_gateway_url("ws://127.0.0.1:9000", false).is_err());
        assert!(validate_gateway_url("ws://127.0.0.1:9000", true).is_ok());
        assert!(validate_gateway_url("https://gateway.discord.gg", false).is_err());

        let insecure_mock = MockDiscord::start(
            200,
            &json!({ "url": "ws://gateway.discord.gg" }).to_string(),
        )
        .await;
        insecure_mock
            .api()
            .gateway_url()
            .await
            .expect_err("non-wss gateway url must be rejected");

        let secure_mock = MockDiscord::start(
            200,
            &json!({ "url": "wss://gateway.discord.gg" }).to_string(),
        )
        .await;
        assert_eq!(
            secure_mock.api().gateway_url().await.expect("wss gateway"),
            "wss://gateway.discord.gg?v=10&encoding=json"
        );
    }

    #[tokio::test]
    async fn answer_interaction_sends_ephemeral_followup_when_text_is_present() {
        let mock =
            MockDiscord::start(200, &json!({ "id": "1180000000000000999" }).to_string()).await;
        let api = mock.api();
        api.remember_interaction(
            "1180000000000000600".into(),
            Some("1180000000000000100".into()),
            Some("secret-interaction-token".into()),
            channel(),
        );
        let id = api
            .answer_interaction(
                "1180000000000000600",
                Some("This request is no longer active."),
            )
            .await
            .expect("followup");
        assert_eq!(id.as_deref(), Some("1180000000000000999"));
        let request = mock.only_request();
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/webhooks/1180000000000000100/secret-interaction-token"
        );
        let body: Value = serde_json::from_slice(&request.body).expect("json body");
        assert_eq!(body["content"], "This request is no longer active.");
        assert_eq!(body["flags"], EPHEMERAL_MESSAGE_FLAG);
        assert_eq!(body["allowed_mentions"], json!({ "parse": [] }));
    }

    #[tokio::test]
    async fn multipart_posts_include_attachment_metadata() {
        let path = unique_temp_path("chart.png");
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
        assert_eq!(payload["allowed_mentions"]["parse"], json!([]));
        assert!(body.contains("name=\"files[0]\"; filename=\"chart.png\""));
        assert!(body.ends_with(&format!("--{boundary}--\r\n")));
        std::fs::remove_file(&path).expect("remove the fixture image");
    }

    /// Serve `chunks` of 1 KiB as a chunked body without a `Content-Length`.
    async fn chunked_download_base(chunks: usize) -> String {
        let app = Router::new().fallback(move || async move {
            let parts = (0..chunks).map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![7u8; 1024])));
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::from_stream(futures_util::stream::iter(parts)))
                .expect("chunked response")
        });
        serve(app).await
    }

    #[tokio::test]
    async fn downloads_without_a_length_stop_at_the_size_limit() {
        let base = chunked_download_base(8).await;
        let api = DiscordApi::from_client(reqwest::Client::new(), &base, "bot-token");
        let path = unique_temp_path("too-big.bin");
        let error = api
            .download_attachment(&format!("{base}/too-big.bin"), &path, 4 * 1024)
            .await
            .expect_err("8 KiB exceeds a 4 KiB limit");
        assert!(format!("{error:#}").contains("limit"), "{error:#}");
        assert!(!path.exists(), "an oversized download must not be spooled");

        let size = api
            .download_attachment(&format!("{base}/fits.bin"), &path, 8 * 1024)
            .await
            .expect("8 KiB fits an 8 KiB limit");
        assert_eq!(size, 8 * 1024);
        assert_eq!(std::fs::read(&path).expect("spooled file").len(), 8 * 1024);
        std::fs::remove_file(&path).expect("remove the spooled file");
    }

    #[tokio::test]
    async fn attachment_downloads_only_use_discord_cdn_hosts() {
        let mock = MockDiscord::start(200, "DATA").await;
        let api = mock.api();
        let path = unique_temp_path("allowed.bin");
        let size = api
            .download_attachment(&format!("{}/x.bin", mock.base), &path, 1024)
            .await
            .expect("a loopback URL is allowed");
        assert_eq!(size, 4);
        assert_eq!(std::fs::read(&path).expect("spooled file"), b"DATA");
        std::fs::remove_file(&path).expect("remove the spooled file");

        for url in [
            "https://evil.example/x.bin",
            "http://cdn.discordapp.com/x.bin",
        ] {
            api.download_attachment(url, &path, 1024)
                .await
                .expect_err("only https CDN hosts and loopback are allowed");
        }
        assert_eq!(
            mock.requests().len(),
            1,
            "a refused URL must not make a request"
        );

        // A CDN URL passes validation: route it through a local proxy so the
        // tunnel request is observable without reaching Discord.
        let tunneled = Arc::new(Mutex::new(Vec::new()));
        let seen = tunneled.clone();
        let proxy = Router::new().fallback(move |request: Request<Body>| {
            let seen = seen.clone();
            async move {
                seen.lock()
                    .expect("proxy requests")
                    .push(request.uri().to_string());
                Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(Body::empty())
                    .expect("proxy response")
            }
        });
        let proxy_base = serve(proxy).await;
        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::https(&proxy_base).expect("https proxy"))
            .build()
            .expect("proxied client");
        let api = DiscordApi::from_client(client, "https://discord.com/api/v10", "bot-token");
        api.download_attachment(
            "https://cdn.discordapp.com/attachments/1/2/x.bin",
            &path,
            1024,
        )
        .await
        .expect_err("the proxy refuses the tunnel");
        let tunneled = tunneled.lock().expect("proxy requests");
        assert_eq!(tunneled.as_slice(), ["cdn.discordapp.com:443".to_owned()]);
    }
}
