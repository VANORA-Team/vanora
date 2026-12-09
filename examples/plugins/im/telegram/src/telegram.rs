//! Telegram Bot API client and wire types.
//!
//! The client owns error mapping: every failure becomes an [`ApiError`] with a
//! protocol [`error_code`] so the bridge can decide whether to retry. Request
//! URLs carry the bot token, so no error message ever includes one.

use std::{
    error::Error as _,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use reqwest::{Client, RequestBuilder, StatusCode, header::CONTENT_TYPE};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::time::Instant;
use vanora_plugin_sdk::channel::{
    ActionError, AttachmentKind, Button, ChatRef, DeleteAction, EditAction, OutboundAttachment,
    PostAction, TypingAction, error_code,
};

use crate::markdown::markdown_to_html;

/// Telegram drops a long poll connection after this many seconds.
const LONG_POLL_TIMEOUT_SECS: u64 = 30;
/// The long poll request itself, which outlasts the poll by a margin.
const POLL_REQUEST_TIMEOUT: Duration = Duration::from_secs(LONG_POLL_TIMEOUT_SECS + 15);
/// One regular Bot API request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Everything one bridge action does, including every request it makes. The
/// bridge stops waiting for a reply after 30 seconds.
pub const ACTION_BUDGET: Duration = Duration::from_secs(22);
/// A request is not started with less of its budget left than this.
const MIN_REQUEST_TIME: Duration = Duration::from_secs(1);
/// Downloading one inbound attachment of up to 20 MB.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MULTIPART_BOUNDARY_PREFIX: &str = "vanora-telegram-";
const REDACTED: &str = "<redacted>";

/// `sendPhoto` accepts photos up to 10 MB.
pub const MAX_PHOTO_BYTES: u64 = 10 * 1024 * 1024;

/// The bot account behind the token.
#[derive(Clone, Debug, Deserialize)]
pub struct BotUser {
    pub id: i64,
    #[serde(default)]
    pub username: Option<String>,
}

/// One entry of `getUpdates`.
#[derive(Clone, Debug, Deserialize)]
pub struct Update {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub callback_query: Option<CallbackQuery>,
}

/// A Telegram message, reduced to the fields the adapter reads.
#[derive(Clone, Debug, Deserialize)]
pub struct Message {
    pub message_id: i64,
    #[serde(default)]
    pub date: i64,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub from: Option<User>,
    pub chat: Chat,
    #[serde(default)]
    pub message_thread_id: Option<i64>,
    #[serde(default)]
    pub reply_to_message: Option<Box<Message>>,
    #[serde(default)]
    pub photo: Vec<PhotoSize>,
    #[serde(default)]
    pub document: Option<MessageDocument>,
}

/// A Telegram chat.
#[derive(Clone, Debug, Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

/// A Telegram user.
#[derive(Clone, Debug, Deserialize)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub first_name: Option<String>,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

/// One size of a photo attachment.
#[derive(Clone, Debug, Deserialize)]
pub struct PhotoSize {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub file_size: Option<u64>,
}

/// A document attachment.
#[derive(Clone, Debug, Deserialize)]
pub struct MessageDocument {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}

/// A button press delivered by Telegram.
#[derive(Clone, Debug, Deserialize)]
pub struct CallbackQuery {
    pub id: String,
    pub from: User,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub data: Option<String>,
}

/// A failed Bot API call, already mapped onto a protocol error code.
#[derive(Clone, Debug)]
pub struct ApiError {
    pub code: &'static str,
    pub message: String,
    pub retry_after_ms: Option<u64>,
    pub permanent: bool,
    /// The Bot API `error_code`, or the HTTP status, when Telegram answered.
    pub status: Option<u64>,
    /// The request may have reached Telegram before it failed, so whether it
    /// took effect is unknown.
    pub outcome_unknown: bool,
}

impl ApiError {
    fn new(
        code: &'static str,
        message: impl Into<String>,
        retry_after_ms: Option<u64>,
        permanent: bool,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after_ms,
            permanent,
            status: None,
            outcome_unknown: false,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(error_code::INVALID_REQUEST, message, None, true)
    }

    /// A transport failure. The URL, which holds the token, is left out.
    fn transport(error: reqwest::Error) -> Self {
        let outcome_unknown = !(error.is_connect() || error.is_builder());
        let error = error.without_url();
        let mut message = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            source = cause.source();
        }
        Self {
            outcome_unknown,
            ..Self::new(error_code::TRANSIENT, message, None, false)
        }
    }

    fn out_of_time() -> Self {
        Self::new(
            error_code::TRANSIENT,
            "the action ran out of time before this telegram request",
            None,
            false,
        )
    }

    fn from_body(status: StatusCode, body: &Value, raw: &str) -> Self {
        let description = body
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if raw.is_empty() {
                    format!("telegram returned HTTP {}", status.as_u16())
                } else {
                    raw.chars().take(200).collect()
                }
            });
        let code = body
            .get("error_code")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(status.as_u16()));
        let retry_after_ms = body
            .pointer("/parameters/retry_after")
            .and_then(Value::as_u64)
            .map(|seconds| seconds.saturating_mul(1000));
        let error = match code {
            429 => ApiError::new(error_code::RATE_LIMITED, description, retry_after_ms, false),
            401 | 403 => ApiError::new(error_code::PERMISSION_DENIED, description, None, true),
            // 404 means the token or method is wrong; 413 an upload too large.
            400 | 404 | 413 => ApiError::new(error_code::INVALID_REQUEST, description, None, true),
            _ => ApiError::new(error_code::TRANSIENT, description, retry_after_ms, false),
        };
        Self {
            status: Some(code),
            ..error
        }
    }

    /// Whether Telegram rejected the bot token. No request can succeed after
    /// that: 401 is a revoked token and 404 one Telegram does not know.
    pub fn is_token_rejected(&self) -> bool {
        matches!(self.status, Some(401 | 404))
    }

    /// Mark a failed first send of a post as final when it may have been
    /// delivered: a retry by the bridge would publish it twice.
    fn settle_post(self) -> Self {
        if !self.outcome_unknown {
            return self;
        }
        Self {
            message: format!(
                "{}; the message may have been delivered, so it is not retried",
                self.message
            ),
            permanent: true,
            ..self
        }
    }

    fn lower(&self) -> String {
        self.message.to_lowercase()
    }

    fn is_message_not_modified(&self) -> bool {
        self.code == error_code::INVALID_REQUEST && self.lower().contains("message is not modified")
    }

    fn has_no_text(&self) -> bool {
        self.code == error_code::INVALID_REQUEST
            && self
                .lower()
                .contains("there is no text in the message to edit")
    }

    fn is_not_editable(&self) -> bool {
        if self.code != error_code::INVALID_REQUEST {
            return false;
        }
        let message = self.lower();
        message.contains("message can't be edited")
            || message.contains("message to edit not found")
            || message.contains("there is no text in the message to edit")
    }

    fn is_stale_callback(&self) -> bool {
        if self.code != error_code::INVALID_REQUEST {
            return false;
        }
        let message = self.lower();
        message.contains("query is too old") || message.contains("query id is invalid")
    }

    /// The protocol record reported to the bridge for this failure.
    pub fn into_action_error(self) -> ActionError {
        ActionError {
            code: self.code.to_owned(),
            message: self.message,
            retry_after_ms: self.retry_after_ms,
            permanent: self.permanent,
        }
    }
}

/// What a post delivered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Posted {
    /// The message later edits address: the text, or the first image when the
    /// post has no text.
    pub message_id: String,
    /// Why some images were not delivered after the first message went out.
    pub undelivered: Option<String>,
}

/// An outbound image, read and checked before anything is sent.
struct Photo {
    name: String,
    content_type: String,
    bytes: Vec<u8>,
}

/// A Bot API client bound to one token and API base.
#[derive(Clone)]
pub struct TelegramClient {
    http: Client,
    polling: Client,
    api_base: String,
    token: String,
}

impl TelegramClient {
    /// Build a client for `api_base`, which may point at a local mock server.
    pub fn new(api_base: &str, token: &str) -> Result<Self> {
        validate_api_base(api_base)?;
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        let polling = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(POLL_REQUEST_TIMEOUT)
            .build()?;
        Ok(Self {
            http,
            polling,
            api_base: api_base.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
        })
    }

    fn method_url(&self, method: &str) -> String {
        format!("{}/bot{}/{}", self.api_base, self.token, method)
    }

    /// Remove the token from text that may echo a request URL.
    fn redact(&self, mut error: ApiError) -> ApiError {
        if !self.token.is_empty() {
            error.message = error.message.replace(&self.token, REDACTED);
        }
        error
    }

    async fn execute(&self, request: RequestBuilder) -> Result<Value, ApiError> {
        let result = match request.send().await {
            Ok(response) => decode(response).await,
            Err(error) => Err(ApiError::transport(error)),
        };
        result.map_err(|error| self.redact(error))
    }

    /// Call `method`, finishing by `deadline`.
    async fn call(
        &self,
        method: &str,
        params: &Value,
        deadline: Instant,
    ) -> Result<Value, ApiError> {
        let request = self
            .http
            .post(self.method_url(method))
            .json(params)
            .timeout(request_timeout(deadline)?);
        self.execute(request).await
    }

    /// The bot account behind the token.
    pub async fn get_me(&self) -> Result<BotUser, ApiError> {
        let result = self
            .call("getMe", &json!({}), Instant::now() + REQUEST_TIMEOUT)
            .await?;
        decode_value(result, "getMe")
    }

    /// Fetch updates after `offset`, waiting up to the long-poll timeout.
    pub async fn get_updates(&self, offset: i64) -> Result<Vec<Update>, ApiError> {
        let params = json!({
            "offset": offset,
            "timeout": LONG_POLL_TIMEOUT_SECS,
            "allowed_updates": ["message", "callback_query"],
        });
        let request = self
            .polling
            .post(self.method_url("getUpdates"))
            .json(&params);
        let result = self.execute(request).await?;
        decode_value(result, "getUpdates")
    }

    /// Resolve a `file_id` to the server-side path used for downloads.
    pub async fn get_file_path(&self, file_id: &str) -> Result<String, ApiError> {
        let result = self
            .call(
                "getFile",
                &json!({ "file_id": file_id }),
                Instant::now() + REQUEST_TIMEOUT,
            )
            .await?;
        result
            .get("file_path")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| ApiError::invalid("getFile returned no file_path"))
    }

    /// Download a file previously resolved through [`Self::get_file_path`].
    ///
    /// Reads in chunks so a lying `Content-Length` cannot allocate an unbounded
    /// buffer, and rejects paths that could escape the Bot API file root.
    pub async fn download(&self, file_path: &str, max_bytes: u64) -> Result<Vec<u8>, ApiError> {
        if file_path.trim().is_empty()
            || file_path.starts_with('/')
            || file_path.split('/').any(|part| part == "..")
            || file_path.contains("://")
        {
            return Err(ApiError::invalid("Bot API returned an unsafe file path"));
        }
        self.fetch_file(file_path, max_bytes)
            .await
            .map_err(|error| self.redact(error))
    }

    async fn fetch_file(&self, file_path: &str, max_bytes: u64) -> Result<Vec<u8>, ApiError> {
        let mut response = self
            .http
            .get(format!(
                "{}/file/bot{}/{}",
                self.api_base, self.token, file_path
            ))
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(ApiError::transport)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.map_err(ApiError::transport)?;
            return Err(ApiError::from_body(status, &Value::Null, &body));
        }
        if let Some(length) = response.content_length()
            && length > max_bytes
        {
            return Err(ApiError::invalid(format!(
                "attachment is {length} bytes; the limit is {max_bytes}"
            )));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(ApiError::transport)? {
            if body.len() as u64 + chunk.len() as u64 > max_bytes {
                return Err(ApiError::invalid(format!(
                    "attachment exceeds the {max_bytes} byte limit"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// Publish a post.
    ///
    /// The text goes first so the returned id stays editable with
    /// `editMessageText`; images follow. Every image is read and checked before
    /// anything is sent, so a post that cannot be delivered fails without side
    /// effects. Once the first message is out the post counts as delivered: a
    /// retry would send that message again, so a later image failure is
    /// reported in [`Posted::undelivered`] instead of as an error.
    pub async fn post(&self, action: &PostAction) -> Result<Posted, ApiError> {
        let deadline = Instant::now() + ACTION_BUDGET;
        let document = &action.document;
        let has_text = !document.markdown.trim().is_empty();
        if !has_text && document.attachments.is_empty() {
            return Err(ApiError::invalid("a telegram post needs text or an image"));
        }
        let mut photos = Vec::with_capacity(document.attachments.len());
        for attachment in &document.attachments {
            photos.push(load_photo(attachment).await?);
        }
        // Without text, the buttons ride on the first image.
        let keyboard = inline_keyboard(&document.buttons);
        let (first, rest) = if has_text {
            (
                self.send_text(action, keyboard, deadline).await,
                &photos[..],
            )
        } else {
            (
                self.send_photo(action, &photos[0], keyboard, deadline)
                    .await,
                &photos[1..],
            )
        };
        let message_id = first.map_err(ApiError::settle_post)?;
        let mut undelivered = None;
        for (index, photo) in rest.iter().enumerate() {
            if let Err(error) = self.send_photo(action, photo, None, deadline).await {
                undelivered = Some(format!(
                    "{} of {} images in the post were not delivered; {} failed: {}",
                    rest.len() - index,
                    photos.len(),
                    photo.name,
                    error.message
                ));
                break;
            }
        }
        Ok(Posted {
            message_id: message_id.to_string(),
            undelivered,
        })
    }

    async fn send_text(
        &self,
        action: &PostAction,
        keyboard: Option<Value>,
        deadline: Instant,
    ) -> Result<i64, ApiError> {
        let mut params = serde_json::Map::new();
        for (name, value) in delivery_fields(action) {
            params.insert(name.to_owned(), value);
        }
        params.insert(
            "text".into(),
            json!(markdown_to_html(&action.document.markdown)),
        );
        params.insert("parse_mode".into(), json!("HTML"));
        if let Some(keyboard) = keyboard {
            params.insert("reply_markup".into(), keyboard);
        }
        let sent = self
            .call("sendMessage", &Value::Object(params), deadline)
            .await?;
        sent_message_id(&sent, "sendMessage")
    }

    async fn send_photo(
        &self,
        action: &PostAction,
        photo: &Photo,
        keyboard: Option<Value>,
        deadline: Instant,
    ) -> Result<i64, ApiError> {
        let mut fields: Vec<(&str, String)> = delivery_fields(action)
            .into_iter()
            .map(|(name, value)| (name, form_value(value)))
            .collect();
        if let Some(keyboard) = keyboard {
            fields.push(("reply_markup", keyboard.to_string()));
        }
        let (boundary, body) = multipart_body(&fields, photo);
        let request = self
            .http
            .post(self.method_url("sendPhoto"))
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .timeout(request_timeout(deadline)?);
        let sent = self.execute(request).await?;
        sent_message_id(&sent, "sendPhoto")
    }

    /// Replace the text and buttons of a message this adapter published.
    ///
    /// A post without text is an image whose caption holds the text, so an
    /// edit falls back to `editMessageCaption` for it.
    pub async fn edit(&self, action: &EditAction) -> Result<(), ApiError> {
        if !action.document.attachments.is_empty() {
            return Err(ApiError::new(
                error_code::UNSUPPORTED,
                "telegram edits cannot change the attachments of a message",
                None,
                true,
            ));
        }
        let message_id = action
            .message_id
            .parse::<i64>()
            .map_err(|_| ApiError::invalid("edit message_id must be a telegram message id"))?;
        let deadline = Instant::now() + ACTION_BUDGET;
        let text = markdown_to_html(&action.document.markdown);
        let markup = edit_keyboard(&action.document.buttons);
        let result = if action.document.markdown.trim().is_empty() {
            // A text message cannot become empty; an image's caption can.
            self.edit_caption(action, message_id, None, &markup, deadline)
                .await
        } else {
            let params = json!({
                "chat_id": action.chat.id,
                "message_id": message_id,
                "text": text,
                "parse_mode": "HTML",
                "reply_markup": markup,
            });
            match self.call("editMessageText", &params, deadline).await {
                Err(error) if error.has_no_text() => {
                    self.edit_caption(action, message_id, Some(&text), &markup, deadline)
                        .await
                }
                result => result.map(|_| ()),
            }
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) if error.is_message_not_modified() => Ok(()),
            Err(error) if error.is_not_editable() => Err(ApiError {
                code: error_code::EDIT_WINDOW_EXPIRED,
                ..error
            }),
            Err(error) => Err(error),
        }
    }

    async fn edit_caption(
        &self,
        action: &EditAction,
        message_id: i64,
        caption: Option<&str>,
        markup: &Value,
        deadline: Instant,
    ) -> Result<(), ApiError> {
        let mut params = json!({
            "chat_id": action.chat.id,
            "message_id": message_id,
            "reply_markup": markup,
        });
        if let Some(caption) = caption {
            params["caption"] = json!(caption);
            params["parse_mode"] = json!("HTML");
        }
        self.call("editMessageCaption", &params, deadline)
            .await
            .map(|_| ())
    }

    /// Remove a message this adapter published.
    pub async fn delete(&self, action: &DeleteAction) -> Result<(), ApiError> {
        let message_id = action
            .message_id
            .parse::<i64>()
            .map_err(|_| ApiError::invalid("delete message_id must be a telegram message id"))?;
        self.call(
            "deleteMessage",
            &json!({ "chat_id": action.chat.id, "message_id": message_id }),
            Instant::now() + ACTION_BUDGET,
        )
        .await
        .map(|_| ())
    }

    /// Show the typing indicator.
    pub async fn typing(&self, action: &TypingAction) -> Result<(), ApiError> {
        let mut params = json!({ "chat_id": action.chat.id, "action": "typing" });
        if let Some(thread) = thread_id(&action.chat) {
            params["message_thread_id"] = json!(thread);
        }
        self.call("sendChatAction", &params, Instant::now() + ACTION_BUDGET)
            .await
            .map(|_| ())
    }

    /// Acknowledge a callback query, optionally with text.
    pub async fn answer_callback_query(
        &self,
        query_id: &str,
        text: Option<&str>,
        alert: bool,
    ) -> Result<(), ApiError> {
        let mut params = json!({ "callback_query_id": query_id });
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            params["text"] = json!(text);
        }
        if alert {
            params["show_alert"] = json!(true);
        }
        match self
            .call(
                "answerCallbackQuery",
                &params,
                Instant::now() + ACTION_BUDGET,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.is_stale_callback() => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// The timeout for a request that must finish by `deadline`.
fn request_timeout(deadline: Instant) -> Result<Duration, ApiError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining < MIN_REQUEST_TIME {
        return Err(ApiError::out_of_time());
    }
    Ok(remaining.min(REQUEST_TIMEOUT))
}

fn decode_value<T: DeserializeOwned>(value: Value, method: &str) -> Result<T, ApiError> {
    serde_json::from_value(value)
        .map_err(|error| ApiError::invalid(format!("decode {method} result: {error}")))
}

async fn decode(response: reqwest::Response) -> Result<Value, ApiError> {
    let status = response.status();
    let raw = response.text().await.map_err(ApiError::transport)?;
    let body: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    if body.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(body.get("result").cloned().unwrap_or(Value::Null));
    }
    Err(ApiError::from_body(status, &body, &raw))
}

fn sent_message_id(sent: &Value, method: &str) -> Result<i64, ApiError> {
    // The message is out even without an id, so this must not be retried.
    sent.get("message_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| ApiError::invalid(format!("{method} returned no message_id")))
}

async fn load_photo(attachment: &OutboundAttachment) -> Result<Photo, ApiError> {
    if attachment.kind != AttachmentKind::Image {
        return Err(ApiError::invalid(
            "telegram outbound attachments support images only",
        ));
    }
    let unreadable = |error: std::io::Error| {
        ApiError::invalid(format!(
            "read outbound attachment {}: {error}",
            attachment.path.display()
        ))
    };
    let too_large = |size: u64| {
        ApiError::invalid(format!(
            "image {} is {size} bytes; telegram accepts photos up to {MAX_PHOTO_BYTES} bytes",
            attachment.name
        ))
    };
    let size = tokio::fs::metadata(&attachment.path)
        .await
        .map_err(unreadable)?
        .len();
    if size > MAX_PHOTO_BYTES {
        return Err(too_large(size));
    }
    let bytes = tokio::fs::read(&attachment.path)
        .await
        .map_err(unreadable)?;
    if bytes.len() as u64 > MAX_PHOTO_BYTES {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(Photo {
        name: attachment.name.clone(),
        content_type: content_type(attachment.mime.as_deref()).to_owned(),
        bytes,
    })
}

fn message_id_value(reply_to: &str) -> Option<i64> {
    reply_to.parse().ok()
}

fn thread_id(chat: &ChatRef) -> Option<i64> {
    chat.thread_id.as_deref().and_then(|id| id.parse().ok())
}

fn reply_parameters(message_id: i64) -> Value {
    json!({ "message_id": message_id, "allow_sending_without_reply": true })
}

/// Where and how a post's messages are delivered.
fn delivery_fields(action: &PostAction) -> Vec<(&'static str, Value)> {
    let mut fields = vec![("chat_id", json!(action.chat.id))];
    if let Some(thread) = thread_id(&action.chat) {
        fields.push(("message_thread_id", json!(thread)));
    }
    if action.options.silent {
        fields.push(("disable_notification", json!(true)));
    }
    if let Some(reply_to) = action.reply_to.as_deref().and_then(message_id_value) {
        fields.push(("reply_parameters", reply_parameters(reply_to)));
    }
    fields
}

/// A JSON parameter as a multipart form value.
fn form_value(value: Value) -> String {
    match value {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

fn inline_keyboard(buttons: &[Vec<Button>]) -> Option<Value> {
    if buttons.is_empty() {
        return None;
    }
    Some(json!({ "inline_keyboard": keyboard_rows(buttons) }))
}

/// An edit always carries `reply_markup` so buttons the previous edit added are
/// removed; an omitted field would keep the old keyboard on Telegram.
fn edit_keyboard(buttons: &[Vec<Button>]) -> Value {
    json!({ "inline_keyboard": keyboard_rows(buttons) })
}

fn keyboard_rows(buttons: &[Vec<Button>]) -> Vec<Vec<Value>> {
    buttons
        .iter()
        .map(|row| {
            row.iter()
                .map(|button| json!({ "text": button.text, "callback_data": button.value }))
                .collect()
        })
        .collect()
}

/// Build a `multipart/form-data` body of `fields` and `photo`.
fn multipart_body(fields: &[(&str, String)], photo: &Photo) -> (String, Vec<u8>) {
    let file_name = header_parameter(&photo.name);
    let mut parts: Vec<&[u8]> = fields.iter().map(|(_, value)| value.as_bytes()).collect();
    parts.push(file_name.as_bytes());
    parts.push(&photo.bytes);
    let boundary = multipart_boundary(&parts);
    let mut body = Vec::with_capacity(photo.bytes.len() + 1024);
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"{file_name}\"\r\nContent-Type: {}\r\n\r\n",
            photo.content_type
        )
        .as_bytes(),
    );
    body.extend_from_slice(&photo.bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

/// A boundary that occurs in none of `parts`, so no value can end its part.
fn multipart_boundary(parts: &[&[u8]]) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    boundary_avoiding(nanos, parts)
}

fn boundary_avoiding(seed: u128, parts: &[&[u8]]) -> String {
    (0u64..)
        .map(|attempt| format!("{MULTIPART_BOUNDARY_PREFIX}{seed:x}-{attempt:x}"))
        .find(|boundary| !parts.iter().any(|part| contains(part, boundary.as_bytes())))
        .expect("an unused boundary exists")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Escape a quoted header parameter the way browsers encode form file names:
/// a quote, CR or LF could otherwise end the parameter or the header.
fn header_parameter(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("%22"),
            '\r' => escaped.push_str("%0D"),
            '\n' => escaped.push_str("%0A"),
            character if character.is_control() => escaped.push('_'),
            character => escaped.push(character),
        }
    }
    escaped
}

/// `mime` when it is a plain `type/subtype`, otherwise a generic type.
fn content_type(mime: Option<&str>) -> &str {
    fn token(part: &str) -> bool {
        !part.is_empty()
            && part.len() <= 127
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte))
    }
    mime.map(str::trim)
        .filter(|mime| {
            mime.split_once('/')
                .is_some_and(|(kind, subtype)| token(kind) && token(subtype))
        })
        .unwrap_or("application/octet-stream")
}

fn validate_api_base(api_base: &str) -> Result<()> {
    let url = reqwest::Url::parse(api_base).context("parse the Telegram API base")?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if url.host_str().is_some_and(is_loopback_host) => Ok(()),
        "http" => bail!("the Telegram API base must use https for a non-loopback host"),
        scheme => bail!("the Telegram API base must use http or https, not {scheme:?}"),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use vanora_plugin_sdk::channel::{
        ActionOptions, Button, ButtonStyle, ChatKind, ChatRef, Document, EditAction,
    };

    use super::*;
    use crate::test_support::{MockTelegram, TempFile, image};

    const TOKEN: &str = "TEST:TOKEN";

    async fn mock(status: StatusCode, body: Value) -> (MockTelegram, TelegramClient) {
        let mock = MockTelegram::start(status, body).await;
        let client = TelegramClient::new(&mock.base, TOKEN).expect("client");
        (mock, client)
    }

    fn chat() -> ChatRef {
        ChatRef {
            id: "7".into(),
            thread_id: None,
            kind: ChatKind::Dm,
            title: None,
        }
    }

    fn post_action() -> PostAction {
        PostAction {
            id: "a1".into(),
            chat: ChatRef {
                thread_id: Some("99".into()),
                ..chat()
            },
            document: Document {
                markdown: "**hi** <x>".into(),
                buttons: vec![vec![Button {
                    text: "Go".into(),
                    value: "v1".into(),
                    style: ButtonStyle::Primary,
                }]],
                attachments: Vec::new(),
            },
            reply_to: Some("11".into()),
            options: ActionOptions {
                ephemeral: false,
                silent: true,
            },
        }
    }

    fn edit_action(buttons: Vec<Vec<Button>>) -> EditAction {
        EditAction {
            id: "a2".into(),
            chat: chat(),
            message_id: "42".into(),
            document: Document {
                markdown: "*done*".into(),
                buttons,
                attachments: Vec::new(),
            },
            options: ActionOptions::default(),
        }
    }

    fn sent(message_id: i64) -> Value {
        json!({ "ok": true, "result": { "message_id": message_id, "date": 0 } })
    }

    #[tokio::test]
    async fn post_sends_html_text_with_thread_reply_and_keyboard() {
        let (mock, client) = mock(StatusCode::OK, sent(42)).await;
        let posted = client.post(&post_action()).await.expect("post");
        assert_eq!(posted.message_id, "42");
        assert_eq!(posted.undelivered, None);

        let calls = mock.calls();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.path, "/botTEST:TOKEN/sendMessage");
        let body = &call.body;
        assert_eq!(body["chat_id"], "7");
        assert_eq!(body["message_thread_id"], 99);
        assert_eq!(body["parse_mode"], "HTML");
        assert_eq!(body["text"], "<b>hi</b> &lt;x&gt;");
        assert_eq!(body["disable_notification"], true);
        assert_eq!(body["reply_parameters"]["message_id"], 11);
        assert_eq!(
            body["reply_parameters"]["allow_sending_without_reply"],
            true
        );
        assert_eq!(body["reply_markup"]["inline_keyboard"][0][0]["text"], "Go");
        assert_eq!(
            body["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
            "v1"
        );
    }

    #[tokio::test]
    async fn an_image_failure_after_the_text_is_reported_not_raised() {
        let (mock, client) = mock(StatusCode::OK, sent(42)).await;
        mock.on(
            "sendPhoto",
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error_code": 500, "description": "Internal Server Error" }),
        );
        let first = TempFile::new("partial-1.png", b"one");
        let second = TempFile::new("partial-2.png", b"two");
        let mut action = post_action();
        action.document.attachments = vec![image(&first, "one.png"), image(&second, "two.png")];

        let posted = client.post(&action).await.expect("the text was delivered");
        assert_eq!(posted.message_id, "42");
        let undelivered = posted.undelivered.expect("the image failure is reported");
        assert!(undelivered.contains("2 of 2 images"), "{undelivered}");
        assert!(undelivered.contains("one.png"), "{undelivered}");
        assert_eq!(
            mock.calls_to("sendPhoto").len(),
            1,
            "the remaining images are not attempted after a failure"
        );
    }

    #[tokio::test]
    async fn a_post_without_text_puts_the_buttons_on_its_first_image() {
        let (mock, client) = mock(StatusCode::OK, sent(43)).await;
        let file = TempFile::new("buttons.png", b"png bytes");
        let mut action = post_action();
        action.document.markdown = String::new();
        action.document.attachments = vec![image(&file, "chart.png")];

        let posted = client.post(&action).await.expect("post");
        assert_eq!(posted.message_id, "43");
        let calls = mock.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "sendPhoto");
        let raw = String::from_utf8_lossy(&calls[0].raw);
        assert!(raw.contains("name=\"reply_markup\""), "{raw}");
        assert!(raw.contains("\"callback_data\":\"v1\""), "{raw}");
        assert!(
            raw.contains("name=\"message_thread_id\"\r\n\r\n99\r\n"),
            "{raw}"
        );
        assert!(raw.contains("png bytes"), "{raw}");
    }

    #[tokio::test]
    async fn an_unusable_image_fails_the_post_before_anything_is_sent() {
        let (mock, client) = mock(StatusCode::OK, sent(42)).await;
        let mut action = post_action();
        action.document.attachments = vec![OutboundAttachment {
            kind: AttachmentKind::Image,
            path: std::env::temp_dir().join("vanora-telegram-missing-image.png"),
            name: "missing.png".into(),
            mime: None,
        }];
        let error = client.post(&action).await.expect_err("missing image");
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert!(error.permanent);
        assert!(mock.calls().is_empty(), "nothing is sent");

        action.document.attachments.clear();
        action.document.markdown = "  ".into();
        let error = client.post(&action).await.expect_err("nothing to post");
        assert!(error.permanent);
        assert!(mock.calls().is_empty());
    }

    #[test]
    fn multipart_headers_cannot_be_injected() {
        let photo = Photo {
            name: "a\"b\r\nContent-Type: text/html\r\n\r\nx.png".into(),
            content_type: content_type(Some("image/png\r\nX-Evil: 1")).to_owned(),
            bytes: b"data".to_vec(),
        };
        let (boundary, body) = multipart_body(&[("chat_id", "7".into())], &photo);
        let body = String::from_utf8(body).expect("utf-8 body");
        assert!(
            body.contains(
                "filename=\"a%22b%0D%0AContent-Type: text/html%0D%0A%0D%0Ax.png\"\r\nContent-Type: application/octet-stream\r\n"
            ),
            "{body}"
        );
        assert_eq!(body.matches("Content-Disposition").count(), 2);
        assert_eq!(body.matches(&format!("--{boundary}")).count(), 3);
        assert_eq!(content_type(Some("image/png")), "image/png");
        assert_eq!(
            content_type(Some("image/png; x=\"")),
            "application/octet-stream"
        );
    }

    #[test]
    fn the_boundary_never_occurs_in_the_payload() {
        assert_eq!(boundary_avoiding(0x1f, &[]), "vanora-telegram-1f-0");
        let payload = b"before vanora-telegram-1f-0 after".as_slice();
        assert_eq!(
            boundary_avoiding(0x1f, &[b"x".as_slice(), payload]),
            "vanora-telegram-1f-1"
        );
    }

    #[tokio::test]
    async fn edit_sends_text_and_clears_the_keyboard() {
        let (mock, client) = mock(StatusCode::OK, sent(42)).await;
        client.edit(&edit_action(Vec::new())).await.expect("edit");

        let calls = mock.calls();
        let call = &calls[0];
        assert_eq!(call.path, "/botTEST:TOKEN/editMessageText");
        assert_eq!(call.body["chat_id"], "7");
        assert_eq!(call.body["message_id"], 42);
        assert_eq!(call.body["text"], "<i>done</i>");
        assert_eq!(call.body["parse_mode"], "HTML");
        assert_eq!(call.body["reply_markup"], json!({ "inline_keyboard": [] }));
    }

    #[tokio::test]
    async fn edit_replaces_the_keyboard_when_buttons_are_present() {
        let (mock, client) = mock(StatusCode::OK, sent(42)).await;
        client
            .edit(&edit_action(vec![vec![Button {
                text: "Again".into(),
                value: "v2".into(),
                style: ButtonStyle::Default,
            }]]))
            .await
            .expect("edit");

        let calls = mock.calls();
        assert_eq!(
            calls[0].body["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
            "v2"
        );
    }

    #[tokio::test]
    async fn an_image_post_is_edited_through_its_caption() {
        let (mock, client) = mock(StatusCode::OK, sent(42)).await;
        mock.on(
            "editMessageText",
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: there is no text in the message to edit"
            }),
        );
        client.edit(&edit_action(Vec::new())).await.expect("edit");
        let calls = mock.calls_to("editMessageCaption");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].body["caption"], "<i>done</i>");
        assert_eq!(
            calls[0].body["reply_markup"],
            json!({ "inline_keyboard": [] })
        );
    }

    #[tokio::test]
    async fn an_edit_cannot_change_attachments() {
        let (mock, client) = mock(StatusCode::OK, sent(42)).await;
        let file = TempFile::new("edit.png", b"png");
        let mut action = edit_action(Vec::new());
        action.document.attachments = vec![image(&file, "edit.png")];
        let error = client.edit(&action).await.expect_err("attachments");
        assert_eq!(error.code, error_code::UNSUPPORTED);
        assert!(error.permanent);
        assert!(mock.calls().is_empty());
    }

    #[tokio::test]
    async fn a_rate_limited_call_reports_retry_after() {
        let (_mock, client) = mock(
            StatusCode::TOO_MANY_REQUESTS,
            json!({
                "ok": false,
                "error_code": 429,
                "description": "Too Many Requests: retry after 3",
                "parameters": { "retry_after": 3 }
            }),
        )
        .await;
        let error = client.post(&post_action()).await.expect_err("rate limited");
        assert_eq!(error.code, error_code::RATE_LIMITED);
        assert_eq!(error.retry_after_ms, Some(3000));
        assert!(!error.permanent);
        let action_error = error.into_action_error();
        assert_eq!(action_error.code, "rate_limited");
        assert_eq!(action_error.retry_after_ms, Some(3000));
    }

    #[tokio::test]
    async fn an_oversized_upload_is_permanent() {
        let (_mock, client) = mock(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "ok": false, "error_code": 413, "description": "Request Entity Too Large" }),
        )
        .await;
        let error = client.post(&post_action()).await.expect_err("too large");
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert!(error.permanent);
    }

    #[tokio::test]
    async fn an_unchanged_edit_is_not_an_error() {
        let (_mock, client) = mock(
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: message is not modified: specified new message content and reply markup are exactly the same"
            }),
        )
        .await;
        client.edit(&edit_action(Vec::new())).await.expect("ok");
    }

    #[tokio::test]
    async fn a_closed_edit_window_is_reported_as_expired() {
        let (_mock, client) = mock(
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: message can't be edited"
            }),
        )
        .await;
        let error = client
            .edit(&edit_action(Vec::new()))
            .await
            .expect_err("edit");
        assert_eq!(error.code, error_code::EDIT_WINDOW_EXPIRED);
    }

    #[tokio::test]
    async fn a_forbidden_call_reports_permission_denied() {
        let (_mock, client) = mock(
            StatusCode::FORBIDDEN,
            json!({
                "ok": false,
                "error_code": 403,
                "description": "Forbidden: bot was blocked by the user"
            }),
        )
        .await;
        let error = client
            .delete(&DeleteAction {
                id: "a3".into(),
                chat: chat(),
                message_id: "42".into(),
            })
            .await
            .expect_err("forbidden");
        assert_eq!(error.code, error_code::PERMISSION_DENIED);
        assert!(error.permanent);
        assert!(!error.is_token_rejected());
    }

    #[tokio::test]
    async fn get_updates_long_polls_the_expected_update_kinds() {
        let (mock, client) = mock(
            StatusCode::OK,
            json!({ "ok": true, "result": [ { "update_id": 9 } ] }),
        )
        .await;
        let updates = client.get_updates(8).await.expect("updates");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].update_id, 9);

        let calls = mock.calls();
        let call = &calls[0];
        assert_eq!(call.path, "/botTEST:TOKEN/getUpdates");
        assert_eq!(call.body["offset"], 8);
        assert_eq!(call.body["timeout"], 30);
        assert_eq!(
            call.body["allowed_updates"],
            json!(["message", "callback_query"])
        );
    }

    #[tokio::test]
    async fn a_rejected_token_is_recognized() {
        for (status, code) in [
            (StatusCode::UNAUTHORIZED, 401),
            (StatusCode::NOT_FOUND, 404),
        ] {
            let (_mock, client) = mock(
                status,
                json!({ "ok": false, "error_code": code, "description": "Unauthorized" }),
            )
            .await;
            let error = client.get_updates(0).await.expect_err("rejected");
            assert!(error.is_token_rejected(), "{code}");
            assert!(error.permanent);
        }
    }

    #[tokio::test]
    async fn typing_and_delete_use_the_expected_methods() {
        let (mock, client) = mock(StatusCode::OK, json!({ "ok": true, "result": true })).await;
        client
            .typing(&TypingAction {
                id: "a4".into(),
                chat: chat(),
            })
            .await
            .expect("typing");
        client
            .delete(&DeleteAction {
                id: "a5".into(),
                chat: chat(),
                message_id: "42".into(),
            })
            .await
            .expect("delete");

        let calls = mock.calls();
        assert_eq!(calls[0].path, "/botTEST:TOKEN/sendChatAction");
        assert_eq!(calls[0].body["action"], "typing");
        assert_eq!(calls[1].path, "/botTEST:TOKEN/deleteMessage");
        assert_eq!(calls[1].body["message_id"], 42);
    }

    #[tokio::test]
    async fn answering_a_callback_tolerates_a_stale_query() {
        let (mock, client) = mock(
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: query is too old and response timeout expired or query ID is invalid"
            }),
        )
        .await;
        client
            .answer_callback_query("cb-1", None, false)
            .await
            .expect("stale callback is not an error");
        let calls = mock.calls();
        assert_eq!(calls[0].body["callback_query_id"], "cb-1");
    }

    #[tokio::test]
    async fn transport_errors_never_include_the_token() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let client =
            TelegramClient::new(&format!("http://{address}"), "SECRET:TOKEN").expect("client");
        let error = client.get_me().await.expect_err("nothing listens");
        assert!(!error.message.contains("SECRET"), "{}", error.message);
        assert!(!error.message.contains("for url"), "{}", error.message);
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(!error.outcome_unknown, "a refused connection sent nothing");
    }

    #[tokio::test]
    async fn echoed_urls_in_error_bodies_are_redacted() {
        let mock = MockTelegram::start(
            StatusCode::BAD_GATEWAY,
            json!("upstream failed for /botSECRET:TOKEN/getMe"),
        )
        .await;
        let client = TelegramClient::new(&mock.base, "SECRET:TOKEN").expect("client");
        let error = client.get_me().await.expect_err("bad gateway");
        assert!(!error.message.contains("SECRET:TOKEN"), "{}", error.message);
        assert!(error.message.contains(REDACTED), "{}", error.message);
    }

    #[test]
    fn a_post_that_may_have_been_delivered_is_not_retried() {
        let unknown = ApiError {
            outcome_unknown: true,
            ..ApiError::new(error_code::TRANSIENT, "operation timed out", None, false)
        };
        let settled = unknown.settle_post();
        assert!(settled.permanent);
        assert!(settled.message.contains("not retried"));

        let refused = ApiError::new(error_code::TRANSIENT, "connection refused", None, false);
        assert!(!refused.settle_post().permanent);
    }

    #[test]
    fn every_action_fits_in_the_bridge_wait() {
        assert!(REQUEST_TIMEOUT <= ACTION_BUDGET);
        assert!(ACTION_BUDGET < Duration::from_secs(25));
        assert!(POLL_REQUEST_TIMEOUT > Duration::from_secs(LONG_POLL_TIMEOUT_SECS));
    }

    #[test]
    fn plaintext_remote_api_bases_are_rejected() {
        let error = validate_api_base("http://example.com").expect_err("plaintext remote API");
        assert!(error.to_string().contains("https"));
        validate_api_base("http://127.0.0.1:8081").expect("loopback http");
    }

    #[tokio::test]
    async fn unsafe_file_paths_are_rejected_before_any_request() {
        let client = TelegramClient::new("http://127.0.0.1:1", "token").expect("client");
        for path in ["", "/etc/passwd", "../secret", "https://evil.example/x"] {
            let error = client.download(path, 1024).await.expect_err("unsafe path");
            assert!(
                error.message.contains("unsafe"),
                "unexpected error for {path:?}: {}",
                error.message
            );
        }
    }
}
