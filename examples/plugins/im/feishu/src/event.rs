//! Inbound Feishu callbacks normalized into channel protocol records.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vanora_plugin_sdk::channel::{
    ActionEvent, Attachment, AttachmentKind, ChatKind, ChatRef, MessageEvent, Sender,
};

use crate::crypto;

/// Event type of an inbound chat message.
const MESSAGE_EVENT: &str = "im.message.receive_v1";
/// Event type of a card button press.
const CARD_ACTION_EVENT: &str = "card.action.trigger";
/// Feishu timestamps below this are seconds rather than milliseconds.
const MILLISECOND_THRESHOLD: i64 = 100_000_000_000;
/// Longest spool file name derived from callback ids.
const MAX_FILE_NAME_BYTES: usize = 128;

/// One callback decoded from a request body.
#[derive(Clone, Debug, PartialEq)]
pub enum Callback {
    /// A `url_verification` request; its challenge is answered verbatim.
    Challenge(String),
    Message(Box<NormalizedMessage>),
    Action(Box<ActionEvent>),
    /// A callback the adapter acknowledges without forwarding.
    Ignored(&'static str),
}

/// An inbound message plus the images the adapter still has to download.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct NormalizedMessage {
    pub event: MessageEvent,
    /// Image attachments, in `event.attachments` order, waiting for bytes.
    pub downloads: Vec<ImageDownload>,
}

/// One image the adapter fetches into the bridge spool directory.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct ImageDownload {
    /// Index of the matching entry in [`NormalizedMessage::event`] attachments.
    pub attachment: usize,
    pub message_id: String,
    pub file_key: String,
}

/// A mention entry Feishu embeds in a message.
#[derive(Clone, Debug, PartialEq)]
pub struct Mention {
    /// The placeholder Feishu left in the message text, for example `@_user_1`.
    pub key: String,
    pub name: String,
    pub open_id: Option<String>,
}

/// Decode and interpret a callback body; see [`decode`] and [`interpret`].
///
/// `bot_open_id` is the bot's own open_id. A message counts as mentioning the
/// bot only when one of its mentions carries that id, so without it no
/// message is marked as a mention.
pub fn parse(
    body: &[u8],
    encrypt_key: Option<&str>,
    verification_token: Option<&str>,
    bot_open_id: Option<&str>,
) -> Result<Callback> {
    let payload = decode(body, encrypt_key)?;
    interpret(&payload, verification_token, bot_open_id)
}

/// Decode a callback body, decrypting it when `FEISHU_ENCRYPT_KEY` is set.
///
/// When `encrypt_key` is configured, unencrypted plaintext bodies (including
/// plaintext `url_verification`) are always rejected.
pub fn decode(body: &[u8], encrypt_key: Option<&str>) -> Result<Value> {
    let payload: Value = serde_json::from_slice(body).context("decode the Feishu callback body")?;
    match (encrypt_key, payload.get("encrypt")) {
        (Some(encrypt_key), Some(Value::String(encrypted))) => {
            let plaintext = crypto::decrypt(encrypt_key, encrypted)?;
            serde_json::from_slice(&plaintext).context("decode the decrypted Feishu callback body")
        }
        (Some(_), _) => {
            bail!("FEISHU_ENCRYPT_KEY is set, so unencrypted Feishu callbacks are rejected")
        }
        (None, Some(_)) => {
            bail!("Feishu sent an encrypted callback but FEISHU_ENCRYPT_KEY is not set")
        }
        (None, None) => Ok(payload),
    }
}

/// Whether a decoded payload is Feishu's `url_verification` request, which
/// Feishu sends without signature headers.
pub fn is_url_verification(payload: &Value) -> bool {
    payload.get("type").and_then(Value::as_str) == Some("url_verification")
}

/// Check the verification token of a decoded payload and turn it into a
/// callback.
pub fn interpret(
    payload: &Value,
    verification_token: Option<&str>,
    bot_open_id: Option<&str>,
) -> Result<Callback> {
    verify_token(payload, verification_token)?;

    if is_url_verification(payload) {
        let challenge = payload
            .get("challenge")
            .and_then(Value::as_str)
            .context("Feishu url_verification callback has no challenge")?;
        return Ok(Callback::Challenge(challenge.to_owned()));
    }

    let header = payload
        .get("header")
        .context("Feishu callback has no event header")?;
    let event_id = required_str(header, "event_id")?;
    let event = payload
        .get("event")
        .context("Feishu callback has no event body")?;
    let (event_type, timestamp) = (
        header.get("event_type").and_then(Value::as_str),
        timestamp_ms(header.get("create_time")),
    );
    match event_type {
        Some(MESSAGE_EVENT) => Ok(Callback::Message(Box::new(normalize_message(
            event,
            event_id,
            bot_open_id,
        )?))),
        Some(CARD_ACTION_EVENT) => normalize_card_action(event, event_id, timestamp),
        Some(_) => Ok(Callback::Ignored("Feishu event type is not bridged")),
        None => Ok(Callback::Ignored("Feishu callback has no event type")),
    }
}

/// The mention entries of an inbound message.
pub fn mentions(message: &Value) -> Vec<Mention> {
    let Some(entries) = message.get("mentions").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .map(|entry| Mention {
            key: entry
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            name: entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            open_id: entry
                .get("id")
                .and_then(|id| id.get("open_id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
        .collect()
}

/// Whether any mention names the bot itself.
pub fn mentions_bot(mentions: &[Mention], bot_open_id: Option<&str>) -> bool {
    let Some(bot_open_id) = bot_open_id.filter(|id| !id.is_empty()) else {
        return false;
    };
    mentions
        .iter()
        .any(|mention| mention.open_id.as_deref() == Some(bot_open_id))
}

/// Replace Feishu mention placeholders with the names they stand for.
///
/// The text is scanned once, so a key is never matched inside a longer one
/// (`@_user_1` inside `@_user_10`) and a substituted name is never rescanned.
pub fn apply_mentions(text: &str, mentions: &[Mention]) -> String {
    let mut keys = mentions
        .iter()
        .filter(|mention| !mention.key.is_empty() && !mention.name.is_empty())
        .collect::<Vec<_>>();
    // Prefer the longest key when one key is a prefix of another.
    keys.sort_by_key(|mention| std::cmp::Reverse(mention.key.len()));
    let mut resolved = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(next) = rest.chars().next() {
        let matched = keys.iter().find(|mention| {
            rest.starts_with(mention.key.as_str())
                && !continues_key(&mention.key, &rest[mention.key.len()..])
        });
        match matched {
            Some(mention) => {
                resolved.push('@');
                resolved.push_str(&mention.name);
                rest = &rest[mention.key.len()..];
            }
            None => {
                resolved.push(next);
                rest = &rest[next.len_utf8()..];
            }
        }
    }
    resolved
}

/// Whether `after` extends a numbered key such as `@_user_1` into another.
fn continues_key(key: &str, after: &str) -> bool {
    key.ends_with(|c: char| c.is_ascii_digit()) && after.starts_with(|c: char| c.is_ascii_digit())
}

/// The text of a message body, in the dialect the message type uses.
///
/// Message types the bridge cannot receive are described in a short note, so
/// the bridge never sees an empty message.
pub fn message_text(message_type: &str, content: &Value) -> String {
    let named = |kind: &str| match content
        .get("file_name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
    {
        Some(name) => format!("[{kind} \"{name}\" was not forwarded]"),
        None => format!("[{kind} was not forwarded]"),
    };
    match message_type {
        "text" => content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        "post" => post_text(content),
        // The image itself travels as an attachment.
        "image" => String::new(),
        "file" => named("file"),
        "media" => named("video"),
        "audio" => "[audio message was not forwarded]".to_owned(),
        "sticker" => "[sticker]".to_owned(),
        "" => "[message was not forwarded]".to_owned(),
        other => format!("[{other} message was not forwarded]"),
    }
}

/// A spool file name built from callback ids: only ASCII letters, digits,
/// `-`, `_` and `.`, never starting with a dot, and bounded in length.
pub fn sanitize_file_name(name: &str) -> String {
    let sanitized = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    let mut sanitized = sanitized.trim_start_matches('.').to_owned();
    sanitized.truncate(MAX_FILE_NAME_BYTES);
    if sanitized.is_empty() {
        sanitized.push_str("attachment");
    }
    sanitized
}

/// Convert a Feishu timestamp field into milliseconds since the Unix epoch.
pub fn timestamp_ms(value: Option<&Value>) -> i64 {
    let raw = match value {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    match raw {
        Some(value) if value > 0 && value < MILLISECOND_THRESHOLD => value.saturating_mul(1000),
        Some(value) => value,
        None => 0,
    }
}

/// The opaque button token a card action carries.
pub fn action_value(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Object(fields) if !fields.is_empty() => ["value", "action_id", "token"]
            .iter()
            .find_map(|key| {
                fields
                    .get(*key)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| Some(Value::Object(fields.clone()).to_string())),
        _ => None,
    }
}

/// The thread root ID carried inside a card button's action value payload,
/// if the card was posted inside a reply thread.
pub fn action_thread_id(value: Option<&Value>) -> Option<String> {
    let Value::Object(fields) = value? else {
        return None;
    };
    ["thread_id", "root_id"].iter().find_map(|key| {
        fields
            .get(*key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    })
}

fn verify_token(payload: &Value, expected: Option<&str>) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let token = payload
        .get("header")
        .and_then(|header| header.get("token"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("token").and_then(Value::as_str));
    match token {
        Some(token) if crypto::constant_time_eq(token.as_bytes(), expected.as_bytes()) => Ok(()),
        Some(_) => bail!("Feishu callback verification token does not match"),
        None => bail!("Feishu callback carries no verification token"),
    }
}

fn normalize_message(
    event: &Value,
    event_id: &str,
    bot_open_id: Option<&str>,
) -> Result<NormalizedMessage> {
    let message = event
        .get("message")
        .context("Feishu message event has no message body")?;
    let message_id = required_str(message, "message_id")?;
    let chat_id = required_str(message, "chat_id")?;
    let message_type = message
        .get("message_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let content = message_content(message)?;
    let mentions = mentions(message);
    let mut text = message_text(message_type, &content);
    if !mentions.is_empty() {
        text = apply_mentions(&text, &mentions);
    }

    let mut attachments = Vec::new();
    let mut downloads = Vec::new();
    for file_key in image_keys(message_type, &content) {
        let attachment = attachments.len();
        attachments.push(Attachment {
            kind: AttachmentKind::Image,
            name: sanitize_file_name(&format!("{message_id}-{file_key}")),
            mime: None,
            size: 0,
            path: None,
            data: None,
        });
        downloads.push(ImageDownload {
            attachment,
            message_id: message_id.to_owned(),
            file_key: file_key.to_owned(),
        });
    }

    let thread_id = optional_str(message, "root_id").or_else(|| optional_str(message, "parent_id"));
    Ok(NormalizedMessage {
        event: MessageEvent {
            event_id: event_id.to_owned(),
            chat: ChatRef {
                id: chat_id.to_owned(),
                thread_id,
                kind: chat_kind(message.get("chat_type").and_then(Value::as_str)),
                title: None,
            },
            sender: normalize_sender(event.get("sender")),
            message_id: Some(message_id.to_owned()),
            text,
            attachments,
            reply_to: optional_str(message, "parent_id"),
            mention: mentions_bot(&mentions, bot_open_id),
            timestamp_ms: timestamp_ms(message.get("create_time")),
            chat_capabilities: None,
        },
        downloads,
    })
}

fn normalize_card_action(event: &Value, event_id: &str, timestamp_ms: i64) -> Result<Callback> {
    let context = event
        .get("context")
        .context("Feishu card action has no context")?;
    let Some(chat_id) = optional_str(context, "open_chat_id") else {
        return Ok(Callback::Ignored(
            "Feishu card action is outside a chat message",
        ));
    };
    let action = event
        .get("action")
        .context("Feishu card action has no action body")?;
    let Some(value) = action_value(action.get("value")) else {
        return Ok(Callback::Ignored("Feishu card action carries no value"));
    };
    let thread_id = action_thread_id(action.get("value"))
        .or_else(|| optional_str(context, "thread_id"))
        .or_else(|| optional_str(context, "root_id"));
    Ok(Callback::Action(Box::new(ActionEvent {
        event_id: event_id.to_owned(),
        action_id: value.clone(),
        chat: ChatRef {
            id: chat_id,
            thread_id,
            kind: ChatKind::Unknown,
            title: None,
        },
        sender: normalize_sender(event.get("operator")),
        message_id: optional_str(context, "open_message_id"),
        value,
        timestamp_ms,
    })))
}

fn normalize_sender(value: Option<&Value>) -> Sender {
    let id = value
        .and_then(|value| value.get("sender_id").or(Some(value)))
        .and_then(|ids| {
            ["open_id", "user_id", "union_id"]
                .iter()
                .find_map(|key| ids.get(*key).and_then(Value::as_str))
        })
        .unwrap_or("unknown")
        .to_owned();
    let is_bot = value
        .and_then(|value| value.get("sender_type").or_else(|| value.get("type")))
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "user");
    Sender {
        id,
        name: None,
        is_bot,
        dm_chat: None,
    }
}

fn message_content(message: &Value) -> Result<Value> {
    let content = message
        .get("content")
        .and_then(Value::as_str)
        .context("Feishu message has no content")?;
    serde_json::from_str(content).context("decode the Feishu message content")
}

fn image_keys<'a>(message_type: &str, content: &'a Value) -> Vec<&'a str> {
    match message_type {
        "image" => content
            .get("image_key")
            .and_then(Value::as_str)
            .into_iter()
            .collect(),
        "post" => post_elements(unwrap_locale(content))
            .filter(|element| element.get("tag").and_then(Value::as_str) == Some("img"))
            .filter_map(|element| element.get("image_key").and_then(Value::as_str))
            .collect(),
        _ => Vec::new(),
    }
}

fn post_text(content: &Value) -> String {
    let content = unwrap_locale(content);
    let mut lines = Vec::new();
    if let Some(title) = content
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.trim().is_empty())
    {
        lines.push(title.to_owned());
    }
    let Some(rows) = content.get("content").and_then(Value::as_array) else {
        return lines.join("\n");
    };
    for row in rows {
        let mut line = String::new();
        for element in row.as_array().into_iter().flatten() {
            match element.get("tag").and_then(Value::as_str) {
                Some("text") => line.push_str(
                    element
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ),
                Some("at") => {
                    let name = element
                        .get("user_name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    line.push('@');
                    line.push_str(name);
                }
                Some("a") => line.push_str(
                    element
                        .get("text")
                        .and_then(Value::as_str)
                        .or_else(|| element.get("href").and_then(Value::as_str))
                        .unwrap_or_default(),
                ),
                _ => {}
            }
        }
        lines.push(line);
    }
    lines.join("\n").trim_end().to_owned()
}

/// A post body may be wrapped in a locale, for example `{"zh_cn": {...}}`.
fn unwrap_locale(content: &Value) -> &Value {
    if content.get("content").is_some() {
        return content;
    }
    content
        .as_object()
        .and_then(|locales| locales.values().next())
        .unwrap_or(content)
}

fn post_elements(content: &Value) -> impl Iterator<Item = &Value> {
    content
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
}

fn chat_kind(chat_type: Option<&str>) -> ChatKind {
    match chat_type {
        Some("p2p") => ChatKind::Dm,
        Some("group") => ChatKind::Group,
        _ => ChatKind::Unknown,
    }
}

fn optional_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .with_context(|| format!("Feishu callback is missing {key}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message_event() -> Value {
        json!({
            "schema": "2.0",
            "header": {
                "event_id": "ev_1",
                "event_type": "im.message.receive_v1",
                "create_time": "1700000000000",
                "token": "verify-token",
                "app_id": "cli_1"
            },
            "event": {
                "sender": {
                    "sender_id": { "union_id": "on_u", "user_id": "uid", "open_id": "ou_sender" },
                    "sender_type": "user"
                },
                "message": {
                    "message_id": "om_1",
                    "root_id": "om_root",
                    "parent_id": "om_parent",
                    "create_time": "1700000000123",
                    "chat_id": "oc_chat",
                    "chat_type": "group",
                    "message_type": "text",
                    "content": "{\"text\":\"@_user_1 ping\"}",
                    "mentions": [
                        { "key": "@_user_1", "id": { "open_id": "ou_bot" }, "name": "Vanora" }
                    ]
                }
            }
        })
    }

    fn card_action_event() -> Value {
        json!({
            "schema": "2.0",
            "header": {
                "event_id": "ev_card",
                "event_type": "card.action.trigger",
                "create_time": "1700000000",
                "token": "verify-token"
            },
            "event": {
                "operator": { "open_id": "ou_clicker" },
                "token": "c_token",
                "action": { "value": { "value": "button-token" }, "tag": "button" },
                "host": "im_message",
                "context": { "open_message_id": "om_card", "open_chat_id": "oc_chat" }
            }
        })
    }

    /// The bot's own open_id in these fixtures.
    const BOT: &str = "ou_bot";

    fn parse_value(value: Value) -> Result<Callback> {
        parse(
            &serde_json::to_vec(&value).expect("json"),
            None,
            None,
            Some(BOT),
        )
    }

    fn mention(key: &str, name: &str, open_id: &str) -> Mention {
        Mention {
            key: key.into(),
            name: name.into(),
            open_id: Some(open_id.into()),
        }
    }

    #[test]
    fn text_messages_are_normalized() {
        let Callback::Message(message) = parse_value(message_event()).expect("parse") else {
            panic!("expected a message callback");
        };
        let event = message.event;
        assert_eq!(event.event_id, "ev_1");
        assert_eq!(event.chat.id, "oc_chat");
        assert_eq!(event.chat.thread_id.as_deref(), Some("om_root"));
        assert_eq!(event.chat.kind, ChatKind::Group);
        assert_eq!(event.sender.id, "ou_sender");
        assert!(!event.sender.is_bot);
        assert_eq!(event.message_id.as_deref(), Some("om_1"));
        assert_eq!(event.text, "@Vanora ping");
        assert!(event.mention);
        assert_eq!(event.reply_to.as_deref(), Some("om_parent"));
        assert_eq!(event.timestamp_ms, 1_700_000_000_123);
        assert_eq!(event.attachments, Vec::new());
        assert!(message.downloads.is_empty());
    }

    #[test]
    fn reply_chains_fall_back_to_the_parent_message() {
        let mut value = message_event();
        value["event"]["message"]
            .as_object_mut()
            .expect("message")
            .remove("root_id");
        let Callback::Message(message) = parse_value(value).expect("parse") else {
            panic!("expected a message callback");
        };
        assert_eq!(message.event.chat.thread_id.as_deref(), Some("om_parent"));
    }

    #[test]
    fn direct_messages_are_normalized() {
        let mut value = message_event();
        value["event"]["message"]["chat_type"] = json!("p2p");
        value["event"]["message"]["mentions"] = json!([]);
        let Callback::Message(message) = parse_value(value).expect("parse") else {
            panic!("expected a message callback");
        };
        assert_eq!(message.event.chat.kind, ChatKind::Dm);
        assert_eq!(message.event.text, "@_user_1 ping");
        assert!(!message.event.mention);
    }

    #[test]
    fn image_messages_carry_a_download() {
        let mut value = message_event();
        value["event"]["message"]["message_type"] = json!("image");
        value["event"]["message"]["content"] = json!(r#"{"image_key":"img_v2_1"}"#);
        value["event"]["message"]["mentions"] = json!([]);
        let Callback::Message(message) = parse_value(value).expect("parse") else {
            panic!("expected a message callback");
        };
        assert_eq!(message.event.text, "");
        assert_eq!(message.event.attachments.len(), 1);
        let attachment = &message.event.attachments[0];
        assert_eq!(attachment.kind, AttachmentKind::Image);
        assert_eq!(attachment.name, "om_1-img_v2_1");
        assert!(attachment.path.is_none());
        assert_eq!(
            message.downloads,
            vec![ImageDownload {
                attachment: 0,
                message_id: "om_1".into(),
                file_key: "img_v2_1".into(),
            }]
        );
    }

    #[test]
    fn post_messages_flatten_text_and_collect_images() {
        let mut value = message_event();
        value["event"]["message"]["message_type"] = json!("post");
        value["event"]["message"]["content"] = json!(
            serde_json::to_string(&json!({
                "title": "Release",
                "content": [[
                    { "tag": "text", "text": "shipped " },
                    { "tag": "at", "user_id": "@_user_1", "user_name": "Vanora" },
                    { "tag": "img", "image_key": "img_v2_post" }
                ], [ { "tag": "a", "text": "notes", "href": "https://example.com" } ]]
            }))
            .expect("content")
        );
        let Callback::Message(message) = parse_value(value).expect("parse") else {
            panic!("expected a message callback");
        };
        assert_eq!(message.event.text, "Release\nshipped @Vanora\nnotes");
        assert_eq!(message.event.attachments.len(), 1);
        assert_eq!(message.downloads[0].file_key, "img_v2_post");
    }

    #[test]
    fn locale_wrapped_posts_are_unwrapped() {
        let content = json!({
            "zh_cn": {
                "title": "",
                "content": [[{ "tag": "text", "text": "你好" }]]
            }
        });
        assert_eq!(post_text(&content), "你好");
    }

    #[test]
    fn card_actions_are_normalized() {
        let Callback::Action(action) = parse_value(card_action_event()).expect("parse") else {
            panic!("expected an action callback");
        };
        assert_eq!(action.event_id, "ev_card");
        assert_eq!(action.action_id, "button-token");
        assert_eq!(action.value, "button-token");
        assert_eq!(action.chat.id, "oc_chat");
        assert_eq!(action.chat.thread_id, None);
        assert_eq!(action.chat.kind, ChatKind::Unknown);
        assert_eq!(action.sender.id, "ou_clicker");
        assert_eq!(action.message_id.as_deref(), Some("om_card"));
        assert_eq!(action.timestamp_ms, 1_700_000_000_000);
    }

    #[test]
    fn card_actions_preserve_encoded_thread_id() {
        let mut value = card_action_event();
        value["event"]["action"]["value"] = json!({
            "value": "button-token",
            "thread_id": "om_root"
        });
        let Callback::Action(action) = parse_value(value).expect("parse") else {
            panic!("expected an action callback");
        };
        assert_eq!(action.value, "button-token");
        assert_eq!(action.action_id, "button-token");
        assert_eq!(action.chat.id, "oc_chat");
        assert_eq!(action.chat.thread_id.as_deref(), Some("om_root"));
    }

    #[test]
    fn unencrypted_callbacks_are_rejected_when_encrypt_key_is_set() {
        let plaintext_challenge = serde_json::to_vec(&json!({
            "type": "url_verification",
            "challenge": "plain",
            "token": "verify-token"
        }))
        .expect("json");
        let error = decode(&plaintext_challenge, Some("app-encrypt-key"))
            .expect_err("plaintext challenge must be rejected");
        assert!(error.to_string().contains("unencrypted"), "{error:#}");

        let plaintext_msg = serde_json::to_vec(&message_event()).expect("json");
        let error = decode(&plaintext_msg, Some("app-encrypt-key"))
            .expect_err("plaintext message must be rejected");
        assert!(error.to_string().contains("unencrypted"), "{error:#}");
    }

    #[test]
    fn plain_string_action_values_are_accepted() {
        let mut value = card_action_event();
        value["event"]["action"]["value"] = json!("plain-token");
        let Callback::Action(action) = parse_value(value).expect("parse") else {
            panic!("expected an action callback");
        };
        assert_eq!(action.value, "plain-token");
    }

    #[test]
    fn card_actions_without_a_chat_are_ignored() {
        let mut value = card_action_event();
        value["event"]["context"] = json!({ "open_message_id": "om_card" });
        assert_eq!(
            parse_value(value).expect("parse"),
            Callback::Ignored("Feishu card action is outside a chat message")
        );
    }

    #[test]
    fn card_actions_without_a_value_are_ignored() {
        let mut value = card_action_event();
        value["event"]["action"] = json!({ "tag": "button" });
        assert_eq!(
            parse_value(value).expect("parse"),
            Callback::Ignored("Feishu card action carries no value")
        );
    }

    #[test]
    fn unbridged_event_types_are_ignored() {
        let mut value = message_event();
        value["header"]["event_type"] = json!("im.chat.updated_v1");
        assert_eq!(
            parse_value(value).expect("parse"),
            Callback::Ignored("Feishu event type is not bridged")
        );
    }

    #[test]
    fn url_verification_returns_its_challenge() {
        let payload = json!({
            "type": "url_verification",
            "challenge": "challenge-value",
            "token": "verify-token"
        });
        assert_eq!(
            parse(
                &serde_json::to_vec(&payload).expect("json"),
                None,
                None,
                None
            )
            .expect("parse"),
            Callback::Challenge("challenge-value".into())
        );
    }

    #[test]
    fn encrypted_url_verification_is_decoded_and_checked() {
        let key = "encrypt-key";
        let inner = serde_json::to_vec(&json!({
            "type": "url_verification",
            "challenge": "enc-challenge",
            "token": "verify-token"
        }))
        .expect("json");
        let body = serde_json::to_vec(&json!({
            "encrypt": crypto::encrypt(key, &[1u8; 16], &inner)
        }))
        .expect("json");
        let payload = decode(&body, Some(key)).expect("decode");
        assert!(is_url_verification(&payload));
        assert_eq!(
            interpret(&payload, Some("verify-token"), None).expect("challenge"),
            Callback::Challenge("enc-challenge".into())
        );
        let error = interpret(&payload, Some("other-token"), None).expect_err("token");
        assert!(error.to_string().contains("verification token"));
    }

    #[test]
    fn encrypted_callbacks_are_decrypted_before_parsing() {
        let key = "app-encrypt-key";
        let inner = serde_json::to_vec(&json!({
            "schema": "2.0",
            "header": { "event_id": "ev_enc", "event_type": "im.message.receive_v1" },
            "event": message_event()["event"].clone()
        }))
        .expect("json");
        let envelope = crypto::encrypt(key, &[3u8; 16], &inner);
        let body = serde_json::to_vec(&json!({ "encrypt": envelope })).expect("json");
        let Callback::Message(message) = parse(&body, Some(key), None, None).expect("parse") else {
            panic!("expected a message callback");
        };
        assert_eq!(message.event.event_id, "ev_enc");
    }

    #[test]
    fn encrypted_callbacks_require_the_key() {
        let body = serde_json::to_vec(&json!({ "encrypt": "AAAA" })).expect("json");
        let error = parse(&body, None, None, None).expect_err("missing key");
        assert!(error.to_string().contains("FEISHU_ENCRYPT_KEY"));
    }

    #[test]
    fn verification_tokens_are_enforced() {
        let body = serde_json::to_vec(&message_event()).expect("json");
        parse(&body, None, Some("verify-token"), None).expect("matching token");

        let error = parse(&body, None, Some("other-token"), None).expect_err("mismatch");
        assert!(error.to_string().contains("verification token"));

        let mut missing = message_event();
        missing["header"]
            .as_object_mut()
            .expect("header")
            .remove("token");
        let body = serde_json::to_vec(&missing).expect("json");
        let error = parse(&body, None, Some("verify-token"), None).expect_err("missing");
        assert!(error.to_string().contains("no verification token"));
    }

    #[test]
    fn missing_event_ids_are_rejected() {
        let mut value = message_event();
        value["header"]
            .as_object_mut()
            .expect("header")
            .remove("event_id");
        let error = parse_value(value).expect_err("event id");
        assert!(error.to_string().contains("event_id"));
    }

    #[test]
    fn timestamps_scale_seconds_to_milliseconds() {
        assert_eq!(timestamp_ms(Some(&json!("1700000000"))), 1_700_000_000_000);
        assert_eq!(
            timestamp_ms(Some(&json!("1700000000123"))),
            1_700_000_000_123
        );
        assert_eq!(
            timestamp_ms(Some(&json!(1_700_000_000i64))),
            1_700_000_000_000
        );
        assert_eq!(timestamp_ms(None), 0);
        assert_eq!(timestamp_ms(Some(&json!("not-a-number"))), 0);
    }

    #[test]
    fn post_images_and_text_run_through_the_helpers() {
        let content = json!({ "image_key": "img_v2_single" });
        assert_eq!(image_keys("image", &content), vec!["img_v2_single"]);
        assert!(image_keys("file", &content).is_empty());
        assert_eq!(message_text("image", &content), "");
    }

    #[test]
    fn only_mentions_of_the_bot_count() {
        let mut value = message_event();
        value["event"]["message"]["mentions"] = json!([
            { "key": "@_user_1", "id": { "open_id": "ou_someone" }, "name": "Someone" }
        ]);
        let Callback::Message(message) = parse_value(value.clone()).expect("parse") else {
            panic!("expected a message callback");
        };
        assert!(!message.event.mention);
        assert_eq!(message.event.text, "@Someone ping");

        // Without the bot's identity nothing counts as a mention.
        let body = serde_json::to_vec(&message_event()).expect("json");
        let Callback::Message(message) = parse(&body, None, None, None).expect("parse") else {
            panic!("expected a message callback");
        };
        assert!(!message.event.mention);

        assert!(mentions_bot(
            &[mention("@_user_1", "Vanora", BOT)],
            Some(BOT)
        ));
        assert!(!mentions_bot(
            &[mention("@_user_1", "Vanora", BOT)],
            Some("")
        ));
    }

    #[test]
    fn mention_keys_do_not_match_inside_longer_keys() {
        let mentions = (1..=10)
            .map(|index| mention(&format!("@_user_{index}"), &format!("u{index}"), "ou"))
            .collect::<Vec<_>>();
        assert_eq!(
            apply_mentions("@_user_1 @_user_10 @_user_2!", &mentions),
            "@u1 @u10 @u2!"
        );
        // A key with no entry is left alone even when a shorter key prefixes it.
        assert_eq!(apply_mentions("@_user_12", &mentions[..1]), "@_user_12");
        // Substituted names are not scanned again.
        let tricky = [
            mention("@_user_1", "@_user_2", "ou_1"),
            mention("@_user_2", "two", "ou_2"),
        ];
        assert_eq!(apply_mentions("@_user_1", &tricky), "@@_user_2");
        assert_eq!(apply_mentions("你好 @_user_2", &tricky), "你好 @two");
    }

    #[test]
    fn unsupported_message_types_carry_a_note() {
        assert_eq!(
            message_text(
                "file",
                &json!({ "file_key": "f", "file_name": "report.pdf" })
            ),
            "[file \"report.pdf\" was not forwarded]"
        );
        assert_eq!(
            message_text("media", &json!({ "file_key": "f" })),
            "[video was not forwarded]"
        );
        assert_eq!(
            message_text("audio", &json!({ "file_key": "f" })),
            "[audio message was not forwarded]"
        );
        assert_eq!(message_text("sticker", &json!({})), "[sticker]");
        assert_eq!(
            message_text("share_chat", &json!({})),
            "[share_chat message was not forwarded]"
        );

        let mut value = message_event();
        value["event"]["message"]["message_type"] = json!("file");
        value["event"]["message"]["content"] =
            json!(r#"{"file_key":"file_v2_1","file_name":"notes.txt"}"#);
        let Callback::Message(message) = parse_value(value).expect("parse") else {
            panic!("expected a message callback");
        };
        assert_eq!(message.event.text, "[file \"notes.txt\" was not forwarded]");
        assert!(message.event.attachments.is_empty());
    }

    #[test]
    fn spool_names_are_sanitized() {
        assert_eq!(sanitize_file_name("om_1-img_v2_1"), "om_1-img_v2_1");
        assert_eq!(sanitize_file_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(sanitize_file_name("..\\x:y"), "_x_y");
        assert_eq!(sanitize_file_name("..."), "attachment");
        assert_eq!(sanitize_file_name(&"a".repeat(500)).len(), 128);

        let mut value = message_event();
        value["event"]["message"]["message_id"] = json!("om_1/../../x");
        value["event"]["message"]["message_type"] = json!("image");
        value["event"]["message"]["content"] = json!(r#"{"image_key":"img/../../y"}"#);
        let Callback::Message(message) = parse_value(value).expect("parse") else {
            panic!("expected a message callback");
        };
        assert_eq!(
            message.event.attachments[0].name,
            "om_1_.._.._x-img_.._.._y"
        );
        // The download still names the resource by its real ids.
        assert_eq!(message.downloads[0].file_key, "img/../../y");
    }
}
