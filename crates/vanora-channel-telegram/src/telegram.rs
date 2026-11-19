//! Telegram Bot API client and wire types.
//!
//! The client owns error mapping: every failure becomes an [`ApiError`] with a
//! protocol [`error_code`] so the bridge can decide whether to retry.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode, header::CONTENT_TYPE};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use vanora_channel::{
    ActionError, AttachmentKind, Button, ChatRef, DeleteAction, EditAction, OutboundAttachment,
    PostAction, TypingAction, error_code,
};

use crate::markdown::markdown_to_html;

/// Telegram drops a long poll connection after this many seconds.
const LONG_POLL_TIMEOUT_SECS: u64 = 30;
/// Regular Bot API calls finish well within this window.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MULTIPART_BOUNDARY_PREFIX: &str = "vanora-telegram-";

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
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(error_code::INVALID_REQUEST, message, None, true)
    }

    fn transport(error: reqwest::Error) -> Self {
        Self::new(error_code::TRANSIENT, error.to_string(), None, false)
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
        match code {
            429 => ApiError::new(error_code::RATE_LIMITED, description, retry_after_ms, false),
            401 | 403 => ApiError::new(error_code::PERMISSION_DENIED, description, None, true),
            400 => ApiError::new(error_code::INVALID_REQUEST, description, None, true),
            _ => ApiError::new(error_code::TRANSIENT, description, retry_after_ms, false),
        }
    }

    fn lower(&self) -> String {
        self.message.to_lowercase()
    }

    fn is_message_not_modified(&self) -> bool {
        self.code == error_code::INVALID_REQUEST && self.lower().contains("message is not modified")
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
            .timeout(Duration::from_secs(LONG_POLL_TIMEOUT_SECS + 15))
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

    async fn request(&self, method: &str, params: &Value) -> Result<Value, ApiError> {
        let response = self
            .http
            .post(self.method_url(method))
            .json(params)
            .send()
            .await
            .map_err(ApiError::transport)?;
        decode(response).await
    }

    async fn request_polling(&self, method: &str, params: &Value) -> Result<Value, ApiError> {
        let response = self
            .polling
            .post(self.method_url(method))
            .json(params)
            .send()
            .await
            .map_err(ApiError::transport)?;
        decode(response).await
    }

    /// The bot account behind the token.
    pub async fn get_me(&self) -> Result<BotUser, ApiError> {
        let result = self.request("getMe", &json!({})).await?;
        decode_value(result, "getMe")
    }

    /// Fetch updates after `offset`, waiting up to the long-poll timeout.
    pub async fn get_updates(&self, offset: i64) -> Result<Vec<Update>, ApiError> {
        let params = json!({
            "offset": offset,
            "timeout": LONG_POLL_TIMEOUT_SECS,
            "allowed_updates": ["message", "callback_query"],
        });
        let result = self.request_polling("getUpdates", &params).await?;
        decode_value(result, "getUpdates")
    }

    /// Resolve a `file_id` to the server-side path used for downloads.
    pub async fn get_file_path(&self, file_id: &str) -> Result<String, ApiError> {
        let result = self
            .request("getFile", &json!({ "file_id": file_id }))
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
        let mut response = self
            .http
            .get(format!(
                "{}/file/bot{}/{}",
                self.api_base, self.token, file_path
            ))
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

    /// Publish a post and return the Telegram message id.
    ///
    /// Attachments are uploaded after the text message so the returned id stays
    /// editable: Telegram edits a text message with `editMessageText` but a
    /// photo message needs `editMessageCaption`.
    pub async fn post(&self, action: &PostAction) -> Result<String, ApiError> {
        let mut message_id = None;
        if !action.document.markdown.is_empty() {
            let mut params = json!({
                "chat_id": action.chat.id,
                "text": markdown_to_html(&action.document.markdown),
                "parse_mode": "HTML",
            });
            if let Some(thread) = thread_id(&action.chat) {
                params["message_thread_id"] = json!(thread);
            }
            if action.options.silent {
                params["disable_notification"] = json!(true);
            }
            if let Some(reply_to) = action.reply_to.as_deref().and_then(message_id_value) {
                params["reply_parameters"] = reply_parameters(reply_to);
            }
            if let Some(keyboard) = inline_keyboard(&action.document.buttons) {
                params["reply_markup"] = keyboard;
            }
            let sent = self.request("sendMessage", &params).await?;
            message_id = sent.get("message_id").and_then(Value::as_i64);
        }
        for attachment in &action.document.attachments {
            let sent = self.send_photo(action, attachment).await?;
            if message_id.is_none() {
                message_id = Some(sent);
            }
        }
        message_id
            .map(|id| id.to_string())
            .ok_or_else(|| ApiError::invalid("telegram returned no message_id for the post"))
    }

    async fn send_photo(
        &self,
        action: &PostAction,
        attachment: &OutboundAttachment,
    ) -> Result<i64, ApiError> {
        if attachment.kind != AttachmentKind::Image {
            return Err(ApiError::invalid(
                "telegram outbound attachments support images only",
            ));
        }
        let bytes = tokio::fs::read(&attachment.path).await.map_err(|error| {
            ApiError::invalid(format!(
                "read outbound attachment {}: {error}",
                attachment.path.display()
            ))
        })?;
        let boundary = multipart_boundary();
        let mut body = Vec::new();
        push_multipart_field(&mut body, &boundary, "chat_id", &action.chat.id);
        if let Some(thread) = thread_id(&action.chat) {
            push_multipart_field(
                &mut body,
                &boundary,
                "message_thread_id",
                &thread.to_string(),
            );
        }
        if action.options.silent {
            push_multipart_field(&mut body, &boundary, "disable_notification", "true");
        }
        if let Some(reply_to) = action.reply_to.as_deref().and_then(message_id_value) {
            push_multipart_field(
                &mut body,
                &boundary,
                "reply_parameters",
                &reply_parameters(reply_to).to_string(),
            );
        }
        push_multipart_file(&mut body, &boundary, attachment, &bytes);
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let response = self
            .http
            .post(self.method_url("sendPhoto"))
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .map_err(ApiError::transport)?;
        let sent = decode(response).await?;
        sent.get("message_id")
            .and_then(Value::as_i64)
            .ok_or_else(|| ApiError::invalid("sendPhoto returned no message_id"))
    }

    /// Replace the text and buttons of a message this adapter published.
    pub async fn edit(&self, action: &EditAction) -> Result<(), ApiError> {
        let message_id = action
            .message_id
            .parse::<i64>()
            .map_err(|_| ApiError::invalid("edit message_id must be a telegram message id"))?;
        let params = json!({
            "chat_id": action.chat.id,
            "message_id": message_id,
            "text": markdown_to_html(&action.document.markdown),
            "parse_mode": "HTML",
            "reply_markup": edit_keyboard(&action.document.buttons),
        });
        match self.request("editMessageText", &params).await {
            Ok(_) => Ok(()),
            Err(error) if error.is_message_not_modified() => Ok(()),
            Err(error) if error.is_not_editable() => Err(ApiError {
                code: error_code::EDIT_WINDOW_EXPIRED,
                ..error
            }),
            Err(error) => Err(error),
        }
    }

    /// Remove a message this adapter published.
    pub async fn delete(&self, action: &DeleteAction) -> Result<(), ApiError> {
        let message_id = action
            .message_id
            .parse::<i64>()
            .map_err(|_| ApiError::invalid("delete message_id must be a telegram message id"))?;
        self.request(
            "deleteMessage",
            &json!({ "chat_id": action.chat.id, "message_id": message_id }),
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
        self.request("sendChatAction", &params).await.map(|_| ())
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
        match self.request("answerCallbackQuery", &params).await {
            Ok(_) => Ok(()),
            Err(error) if error.is_stale_callback() => Ok(()),
            Err(error) => Err(error),
        }
    }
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

fn message_id_value(reply_to: &str) -> Option<i64> {
    reply_to.parse().ok()
}

fn thread_id(chat: &ChatRef) -> Option<i64> {
    chat.thread_id.as_deref().and_then(|id| id.parse().ok())
}

fn reply_parameters(message_id: i64) -> Value {
    json!({ "message_id": message_id, "allow_sending_without_reply": true })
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

fn multipart_boundary() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("{MULTIPART_BOUNDARY_PREFIX}{nanos:x}")
}

fn push_multipart_field(body: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(value.as_bytes());
    body.extend_from_slice(b"\r\n");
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

fn push_multipart_file(
    body: &mut Vec<u8>,
    boundary: &str,
    attachment: &OutboundAttachment,
    bytes: &[u8],
) {
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            attachment.name,
            attachment
                .mime
                .as_deref()
                .unwrap_or("application/octet-stream")
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n");
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        extract::State,
        http::{StatusCode, Uri},
        routing::post,
    };
    use serde_json::{Value, json};
    use vanora_channel::{
        ActionOptions, Button, ButtonStyle, ChatKind, ChatRef, Document, EditAction,
    };

    use super::*;

    #[derive(Clone)]
    struct MockState {
        calls: Arc<Mutex<Vec<(String, Value)>>>,
        status: StatusCode,
        body: Value,
    }

    async fn mock_handler(
        State(state): State<MockState>,
        uri: Uri,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        state
            .calls
            .lock()
            .expect("call log")
            .push((uri.path().to_owned(), body));
        (state.status, Json(state.body.clone()))
    }

    async fn mock_server(
        status: StatusCode,
        body: Value,
    ) -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let state = MockState {
            calls: Arc::clone(&calls),
            status,
            body,
        };
        let app = Router::new()
            .route("/bot{token}/{method}", post(mock_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve mock server");
        });
        (format!("http://{address}"), calls)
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

    #[tokio::test]
    async fn post_sends_html_text_with_thread_reply_and_keyboard() {
        let (base, calls) = mock_server(
            StatusCode::OK,
            json!({ "ok": true, "result": { "message_id": 42, "date": 0 } }),
        )
        .await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
        let message_id = client.post(&post_action()).await.expect("post");
        assert_eq!(message_id, "42");

        let calls = calls.lock().expect("calls");
        assert_eq!(calls.len(), 1);
        let (path, body) = &calls[0];
        assert_eq!(path, "/botTEST:TOKEN/sendMessage");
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
    async fn edit_sends_text_and_clears_the_keyboard() {
        let (base, calls) = mock_server(
            StatusCode::OK,
            json!({ "ok": true, "result": { "message_id": 42 } }),
        )
        .await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
        client.edit(&edit_action(Vec::new())).await.expect("edit");

        let calls = calls.lock().expect("calls");
        let (path, body) = &calls[0];
        assert_eq!(path, "/botTEST:TOKEN/editMessageText");
        assert_eq!(body["chat_id"], "7");
        assert_eq!(body["message_id"], 42);
        assert_eq!(body["text"], "<i>done</i>");
        assert_eq!(body["parse_mode"], "HTML");
        assert_eq!(body["reply_markup"], json!({ "inline_keyboard": [] }));
    }

    #[tokio::test]
    async fn edit_replaces_the_keyboard_when_buttons_are_present() {
        let (base, calls) = mock_server(
            StatusCode::OK,
            json!({ "ok": true, "result": { "message_id": 42 } }),
        )
        .await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
        client
            .edit(&edit_action(vec![vec![Button {
                text: "Again".into(),
                value: "v2".into(),
                style: ButtonStyle::Default,
            }]]))
            .await
            .expect("edit");

        let calls = calls.lock().expect("calls");
        let (_, body) = &calls[0];
        assert_eq!(
            body["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
            "v2"
        );
    }

    #[tokio::test]
    async fn a_rate_limited_call_reports_retry_after() {
        let (base, _calls) = mock_server(
            StatusCode::TOO_MANY_REQUESTS,
            json!({
                "ok": false,
                "error_code": 429,
                "description": "Too Many Requests: retry after 3",
                "parameters": { "retry_after": 3 }
            }),
        )
        .await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
        let error = client.post(&post_action()).await.expect_err("rate limited");
        assert_eq!(error.code, error_code::RATE_LIMITED);
        assert_eq!(error.retry_after_ms, Some(3000));
        assert!(!error.permanent);
        let action_error = error.into_action_error();
        assert_eq!(action_error.code, "rate_limited");
        assert_eq!(action_error.retry_after_ms, Some(3000));
    }

    #[tokio::test]
    async fn an_unchanged_edit_is_not_an_error() {
        let (base, _calls) = mock_server(
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: message is not modified: specified new message content and reply markup are exactly the same"
            }),
        )
        .await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
        client.edit(&edit_action(Vec::new())).await.expect("ok");
    }

    #[tokio::test]
    async fn a_closed_edit_window_is_reported_as_expired() {
        let (base, _calls) = mock_server(
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: message can't be edited"
            }),
        )
        .await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
        let error = client
            .edit(&edit_action(Vec::new()))
            .await
            .expect_err("edit");
        assert_eq!(error.code, error_code::EDIT_WINDOW_EXPIRED);
    }

    #[tokio::test]
    async fn a_forbidden_call_reports_permission_denied() {
        let (base, _calls) = mock_server(
            StatusCode::FORBIDDEN,
            json!({
                "ok": false,
                "error_code": 403,
                "description": "Forbidden: bot was blocked by the user"
            }),
        )
        .await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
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
    }

    #[tokio::test]
    async fn get_updates_long_polls_the_expected_update_kinds() {
        let (base, calls) = mock_server(
            StatusCode::OK,
            json!({ "ok": true, "result": [ { "update_id": 9 } ] }),
        )
        .await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
        let updates = client.get_updates(8).await.expect("updates");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].update_id, 9);

        let calls = calls.lock().expect("calls");
        let (path, body) = &calls[0];
        assert_eq!(path, "/botTEST:TOKEN/getUpdates");
        assert_eq!(body["offset"], 8);
        assert_eq!(body["timeout"], 30);
        assert_eq!(
            body["allowed_updates"],
            json!(["message", "callback_query"])
        );
    }

    #[tokio::test]
    async fn typing_and_delete_use_the_expected_methods() {
        let (base, calls) =
            mock_server(StatusCode::OK, json!({ "ok": true, "result": true })).await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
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

        let calls = calls.lock().expect("calls");
        assert_eq!(calls[0].0, "/botTEST:TOKEN/sendChatAction");
        assert_eq!(calls[0].1["action"], "typing");
        assert_eq!(calls[1].0, "/botTEST:TOKEN/deleteMessage");
        assert_eq!(calls[1].1["message_id"], 42);
    }

    #[tokio::test]
    async fn answering_a_callback_tolerates_a_stale_query() {
        let (base, calls) = mock_server(
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: query is too old and response timeout expired or query ID is invalid"
            }),
        )
        .await;
        let client = TelegramClient::new(&base, "TEST:TOKEN").expect("client");
        client
            .answer_callback_query("cb-1", None, false)
            .await
            .expect("stale callback is not an error");
        let calls = calls.lock().expect("calls");
        assert_eq!(calls[0].1["callback_query_id"], "cb-1");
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
