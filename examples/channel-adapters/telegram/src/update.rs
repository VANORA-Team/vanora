//! Normalization of Telegram updates into channel protocol records.
//!
//! Normalization is pure: media that still needs downloading is returned as a
//! [`MediaRequest`] so the caller can fetch it into the spool directory.

use serde::{Deserialize, Serialize};
use vanora_plugin_sdk::channel::{
    ActionEvent, AttachmentKind, ChatKind, ChatRef, MessageEvent, Sender,
};

use crate::telegram::{BotUser, CallbackQuery, Message, MessageDocument, PhotoSize, User};

/// Telegram refuses bot downloads of files larger than this.
pub const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;
/// Longest sanitized file name kept, so the spool name stays a valid path
/// component on every platform.
const MAX_FILE_NAME_LEN: usize = 100;
/// Longest extension kept when a file name is shortened.
const MAX_EXTENSION_LEN: usize = 16;

/// A file the adapter must download before publishing the message.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct MediaRequest {
    pub file_id: String,
    pub kind: AttachmentKind,
    /// The sanitized original name, reported to the bridge.
    pub name: String,
    /// The spool file name: unique to this update and attachment, and a
    /// single path component.
    pub stored_name: String,
    pub mime: Option<String>,
    pub size: u64,
}

impl MediaRequest {
    /// Whether the platform reports the file above [`MAX_ATTACHMENT_BYTES`].
    pub fn too_large(&self) -> bool {
        self.size > MAX_ATTACHMENT_BYTES
    }
}

/// Build a message event and the media it references.
pub fn message_event(
    update_id: i64,
    message: &Message,
    bot: &BotUser,
) -> (MessageEvent, Vec<MediaRequest>) {
    let text = message
        .text
        .clone()
        .or_else(|| message.caption.clone())
        .unwrap_or_default();
    let mut media = Vec::new();
    if let Some(photo) = largest_photo(&message.photo) {
        media.push(MediaRequest {
            file_id: photo.file_id.clone(),
            kind: AttachmentKind::Image,
            name: photo_name(photo),
            stored_name: String::new(),
            mime: Some("image/jpeg".into()),
            size: photo.file_size.unwrap_or_default(),
        });
    }
    if let Some(document) = &message.document {
        media.push(MediaRequest {
            file_id: document.file_id.clone(),
            kind: AttachmentKind::File,
            name: document_name(document),
            stored_name: String::new(),
            mime: document.mime_type.clone(),
            size: document.file_size.unwrap_or_default(),
        });
    }
    // Sanitized names collide (two `report.pdf`, or every non-ASCII name of
    // one length); the update id is unique per bot.
    for (index, request) in media.iter_mut().enumerate() {
        request.stored_name = format!("{update_id}-{index}-{}", request.name);
    }
    let event = MessageEvent {
        event_id: update_id.to_string(),
        chat: chat_ref(message),
        sender: sender(message.from.as_ref()),
        message_id: Some(message.message_id.to_string()),
        text,
        attachments: Vec::new(),
        reply_to: message
            .reply_to_message
            .as_ref()
            .map(|reply| reply.message_id.to_string()),
        mention: is_mention(message, bot),
        timestamp_ms: message.date.saturating_mul(1000),
        chat_capabilities: None,
    };
    (event, media)
}

/// Build an action event for a button press.
///
/// Telegram also delivers callback queries without a message (inline mode) and
/// without data; those carry no chat to answer into, so they are skipped.
///
/// `action_id` is the callback query id, which `answerCallbackQuery` needs;
/// the button's data travels in `value`.
pub fn action_event(query: &CallbackQuery) -> Option<ActionEvent> {
    let message = query.message.as_ref()?;
    let data = query.data.as_deref().filter(|data| !data.is_empty())?;
    Some(ActionEvent {
        event_id: query.id.clone(),
        action_id: query.id.clone(),
        chat: chat_ref(message),
        sender: sender(Some(&query.from)),
        message_id: Some(message.message_id.to_string()),
        value: data.to_owned(),
        timestamp_ms: message.date.saturating_mul(1000),
    })
}

/// Whether a group message is a command for another bot, such as
/// `/status@other_bot`. The bots of a group can all see it.
pub fn names_another_bot(event: &MessageEvent, bot: &BotUser) -> bool {
    let is_name = |name: &str| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    let addressee = event
        .text
        .trim()
        .strip_prefix('/')
        .and_then(|command| command.split(char::is_whitespace).next())
        .and_then(|command| command.split_once('@'));
    match (addressee, bot.username.as_deref()) {
        (Some((command, name)), Some(username)) if event.chat.kind != ChatKind::Dm => {
            is_name(command) && is_name(name) && !name.eq_ignore_ascii_case(username)
        }
        _ => false,
    }
}

fn chat_ref(message: &Message) -> ChatRef {
    let chat = &message.chat;
    ChatRef {
        id: chat.id.to_string(),
        thread_id: message
            .message_thread_id
            .filter(|_| message.is_topic_message)
            .map(|id| id.to_string()),
        kind: chat_kind(&chat.kind),
        title: chat
            .title
            .clone()
            .or_else(|| chat.first_name.clone())
            .or_else(|| chat.username.clone()),
    }
}

fn chat_kind(kind: &str) -> ChatKind {
    match kind {
        "private" => ChatKind::Dm,
        "group" | "supergroup" => ChatKind::Group,
        "channel" => ChatKind::Channel,
        _ => ChatKind::Unknown,
    }
}

fn sender(user: Option<&User>) -> Sender {
    let Some(user) = user else {
        return Sender {
            id: "unknown".into(),
            name: None,
            is_bot: false,
            dm_chat: None,
        };
    };
    Sender {
        id: user.id.to_string(),
        name: display_name(user),
        is_bot: user.is_bot,
        dm_chat: None,
    }
}

fn display_name(user: &User) -> Option<String> {
    let name = [user.first_name.as_deref(), user.last_name.as_deref()]
        .into_iter()
        .flatten()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if name.is_empty() {
        user.username.clone()
    } else {
        Some(name)
    }
}

fn is_mention(message: &Message, bot: &BotUser) -> bool {
    if message.chat.kind == "private" {
        return true;
    }
    let replies_to_bot = message
        .reply_to_message
        .as_ref()
        .and_then(|reply| reply.from.as_ref())
        .is_some_and(|from| from.id == bot.id);
    if replies_to_bot {
        return true;
    }
    let text = message
        .text
        .as_deref()
        .or(message.caption.as_deref())
        .unwrap_or_default();
    match bot.username.as_deref().filter(|name| !name.is_empty()) {
        Some(username) => mentions_username(text, username),
        None => false,
    }
}

fn mentions_username(text: &str, username: &str) -> bool {
    let needle = format!("@{}", username.to_lowercase());
    text.to_lowercase()
        .split(|character: char| {
            !(character.is_alphanumeric() || character == '_' || character == '@')
        })
        .any(|token| token == needle)
}

fn largest_photo(photos: &[PhotoSize]) -> Option<&PhotoSize> {
    photos.iter().max_by_key(|photo| {
        (
            u64::from(photo.width) * u64::from(photo.height),
            photo.file_size.unwrap_or_default(),
        )
    })
}

fn photo_name(photo: &PhotoSize) -> String {
    format!(
        "photo-{}.jpg",
        file_key(photo.file_unique_id.as_str(), &photo.file_id)
    )
}

fn document_name(document: &MessageDocument) -> String {
    match document.file_name.as_deref() {
        Some(name) => sanitize_file_name(name),
        None => format!(
            "document-{}",
            file_key(document.file_unique_id.as_str(), &document.file_id)
        ),
    }
}

fn file_key(unique_id: &str, file_id: &str) -> String {
    let source = if unique_id.is_empty() {
        file_id
    } else {
        unique_id
    };
    sanitize_file_name(source)
}

fn sanitize_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    match cleaned.as_str() {
        "" | "." | ".." => "attachment".into(),
        _ => shorten_file_name(cleaned),
    }
}

/// Cut a sanitized (ASCII) name to [`MAX_FILE_NAME_LEN`], keeping a short
/// extension.
fn shorten_file_name(name: String) -> String {
    if name.len() <= MAX_FILE_NAME_LEN {
        return name;
    }
    let extension = name
        .rfind('.')
        .map(|dot| &name[dot..])
        .filter(|extension| extension.len() <= MAX_EXTENSION_LEN)
        .unwrap_or_default();
    format!(
        "{}{extension}",
        &name[..MAX_FILE_NAME_LEN - extension.len()]
    )
}

#[cfg(test)]
mod tests {
    use vanora_plugin_sdk::channel::ChatKind;

    use super::*;
    use crate::telegram::Update;

    fn bot() -> BotUser {
        BotUser {
            id: 500,
            username: Some("vanorabot".into()),
        }
    }

    fn update(fixture: serde_json::Value) -> Update {
        serde_json::from_value(fixture).expect("fixture decodes")
    }

    fn text_update() -> Update {
        update(serde_json::json!({
            "update_id": 1001,
            "message": {
                "message_id": 55,
                "date": 1_700_000_000,
                "text": "hello there",
                "from": { "id": 77, "is_bot": false, "first_name": "Ada", "last_name": "Lovelace", "username": "ada" },
                "chat": { "id": 77, "type": "private", "first_name": "Ada" }
            }
        }))
    }

    #[test]
    fn private_text_message_is_a_mention_in_a_dm() {
        let update = text_update();
        let message = update.message.as_ref().expect("message");
        let (event, media) = message_event(update.update_id, message, &bot());
        assert_eq!(event.event_id, "1001");
        assert_eq!(event.message_id.as_deref(), Some("55"));
        assert_eq!(event.chat.id, "77");
        assert_eq!(event.chat.kind, ChatKind::Dm);
        assert_eq!(event.chat.thread_id, None);
        assert_eq!(event.chat.title.as_deref(), Some("Ada"));
        assert_eq!(event.sender.id, "77");
        assert_eq!(event.sender.name.as_deref(), Some("Ada Lovelace"));
        assert!(!event.sender.is_bot);
        assert_eq!(event.text, "hello there");
        assert!(
            event.mention,
            "a direct message is always addressed to the bot"
        );
        assert_eq!(event.reply_to, None);
        assert_eq!(event.timestamp_ms, 1_700_000_000_000);
        assert!(media.is_empty());
    }

    fn group_message(text: &str) -> Update {
        update(serde_json::json!({
            "update_id": 5,
            "message": {
                "message_id": 56,
                "date": 1_700_000_001,
                "text": text,
                "from": { "id": 77, "first_name": "Ada" },
                "chat": { "id": -42, "type": "supergroup", "title": "Team" }
            }
        }))
    }

    #[test]
    fn group_messages_are_mentions_only_when_addressed() {
        let update = group_message("hello there");
        let message = update.message.as_ref().expect("message");
        let (event, _) = message_event(update.update_id, message, &bot());
        assert_eq!(event.chat.kind, ChatKind::Group);
        assert_eq!(event.sender.id, "77");
        assert!(!event.mention);

        let update = group_message("hey @VanoraBot please");
        let message = update.message.as_ref().expect("message");
        let (event, _) = message_event(update.update_id, message, &bot());
        assert!(
            event.mention,
            "username mention is detected case-insensitively"
        );

        let update = group_message("@vanorabot2 is another bot");
        let message = update.message.as_ref().expect("message");
        let (event, _) = message_event(update.update_id, message, &bot());
        assert!(!event.mention, "a longer username is a different mention");
    }

    #[test]
    fn a_reply_to_the_bot_is_a_mention() {
        let fixture = serde_json::json!({
            "update_id": 7,
            "message": {
                "message_id": 60,
                "date": 10,
                "text": "what about this",
                "chat": { "id": -42, "type": "group", "title": "Team" },
                "reply_to_message": {
                    "message_id": 59,
                    "date": 9,
                    "chat": { "id": -42, "type": "group" },
                    "from": { "id": 500, "is_bot": true, "username": "vanorabot" }
                }
            }
        });
        let update = update(fixture);
        let message = update.message.as_ref().expect("message");
        let (event, _) = message_event(update.update_id, message, &bot());
        assert!(event.mention);
        assert_eq!(event.reply_to.as_deref(), Some("59"));
    }

    #[test]
    fn only_topic_messages_carry_the_thread_id() {
        for topic in [true, false] {
            let fixture = serde_json::json!({
                "update_id": 11,
                "message": {
                    "message_id": 70,
                    "date": 20,
                    "text": "in a topic or a reply chain",
                    "message_thread_id": 4242,
                    "is_topic_message": topic,
                    "from": { "id": 77, "first_name": "Ada" },
                    "chat": { "id": -42, "type": "supergroup", "title": "Team" }
                }
            });
            let update = update(fixture);
            let message = update.message.as_ref().expect("message");
            let (event, _) = message_event(update.update_id, message, &bot());
            assert_eq!(event.chat.thread_id.as_deref(), topic.then_some("4242"));
            assert_eq!(event.chat.kind, ChatKind::Group);
        }
    }

    #[test]
    fn group_commands_can_name_another_bot() {
        for (text, another) in [
            ("/status", false),
            ("/status@VanoraBot now", false),
            ("/status@OtherBot now", true),
            ("/mail me@example.com", false),
            ("ask @OtherBot", false),
        ] {
            let update = group_message(text);
            let message = update.message.as_ref().expect("message");
            let (event, _) = message_event(update.update_id, message, &bot());
            assert_eq!(names_another_bot(&event, &bot()), another, "{text}");
        }
    }

    #[test]
    fn a_photo_uses_the_largest_size_and_a_local_name() {
        let fixture = serde_json::json!({
            "update_id": 12,
            "message": {
                "message_id": 71,
                "date": 21,
                "caption": "look",
                "from": { "id": 77, "first_name": "Ada" },
                "chat": { "id": 77, "type": "private" },
                "photo": [
                    { "file_id": "small", "file_unique_id": "u-small", "width": 90, "height": 90, "file_size": 1200 },
                    { "file_id": "large", "file_unique_id": "u-large", "width": 1280, "height": 720, "file_size": 90000 }
                ]
            }
        });
        let update = update(fixture);
        let message = update.message.as_ref().expect("message");
        let (event, media) = message_event(update.update_id, message, &bot());
        assert_eq!(event.text, "look", "the caption stands in for absent text");
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].file_id, "large");
        assert_eq!(media[0].kind, AttachmentKind::Image);
        assert_eq!(media[0].name, "photo-u-large.jpg");
        assert_eq!(media[0].mime.as_deref(), Some("image/jpeg"));
        assert_eq!(media[0].size, 90_000);
        assert!(!media[0].too_large());
    }

    #[test]
    fn a_document_keeps_its_name_and_mime_type() {
        let fixture = serde_json::json!({
            "update_id": 13,
            "message": {
                "message_id": 72,
                "date": 22,
                "from": { "id": 77, "first_name": "Ada" },
                "chat": { "id": 77, "type": "private" },
                "document": {
                    "file_id": "doc-1",
                    "file_unique_id": "u-doc",
                    "file_name": "report final.pdf",
                    "mime_type": "application/pdf",
                    "file_size": 4096
                }
            }
        });
        let update = update(fixture);
        let message = update.message.as_ref().expect("message");
        let (event, media) = message_event(update.update_id, message, &bot());
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].kind, AttachmentKind::File);
        assert_eq!(media[0].name, "report_final.pdf");
        assert_eq!(media[0].mime.as_deref(), Some("application/pdf"));
        assert_eq!(event.text, "");
        assert!(event.attachments.is_empty(), "media is downloaded later");
    }

    #[test]
    fn media_over_the_download_limit_is_flagged() {
        let fixture = serde_json::json!({
            "update_id": 14,
            "message": {
                "message_id": 73,
                "date": 23,
                "from": { "id": 77, "first_name": "Ada" },
                "chat": { "id": 77, "type": "private" },
                "document": { "file_id": "big", "file_unique_id": "u-big", "file_name": "big.bin", "file_size": 20 * 1024 * 1024 + 1 }
            }
        });
        let update = update(fixture);
        let message = update.message.as_ref().expect("message");
        let (_, media) = message_event(update.update_id, message, &bot());
        assert!(media[0].too_large());
    }

    #[test]
    fn document_names_cannot_escape_the_spool_directory() {
        for name in ["../../etc/passwd", ".."] {
            let sanitized = sanitize_file_name(name);
            assert!(
                !sanitized.contains('/') && !sanitized.contains('\\'),
                "{sanitized}"
            );
            assert_eq!(
                std::path::Path::new(&sanitized).components().count(),
                1,
                "{sanitized} is a single path component"
            );
            assert_ne!(sanitized, "..", "{sanitized}");
        }
    }

    fn document_update(update_id: i64, file_name: &str) -> Update {
        update(serde_json::json!({
            "update_id": update_id,
            "message": {
                "message_id": update_id + 100,
                "date": 22,
                "from": { "id": 77, "first_name": "Ada" },
                "chat": { "id": 77, "type": "private" },
                "document": { "file_id": "doc", "file_unique_id": "u-doc", "file_name": file_name }
            }
        }))
    }

    fn stored_name(update: &Update) -> String {
        let message = update.message.as_ref().expect("message");
        let (_, media) = message_event(update.update_id, message, &bot());
        media[0].stored_name.clone()
    }

    #[test]
    fn spool_names_are_unique_per_update() {
        let first = stored_name(&document_update(30, "report.pdf"));
        let second = stored_name(&document_update(31, "report.pdf"));
        assert_ne!(first, second);

        let chinese = stored_name(&document_update(32, "报告.pdf"));
        let japanese = stored_name(&document_update(33, "資料.pdf"));
        assert_ne!(chinese, japanese, "names that sanitize alike stay apart");
        for name in [first, second, chinese, japanese] {
            assert_eq!(
                std::path::Path::new(&name).components().count(),
                1,
                "{name} is a single path component"
            );
        }
    }

    #[test]
    fn long_names_are_shortened_but_keep_their_extension() {
        let name = sanitize_file_name(&format!("{}.pdf", "a".repeat(300)));
        assert_eq!(name.len(), MAX_FILE_NAME_LEN);
        assert!(name.ends_with("a.pdf"));
        let name = sanitize_file_name(&format!("x.{}", "b".repeat(300)));
        assert_eq!(name.len(), MAX_FILE_NAME_LEN);
    }

    #[test]
    fn a_callback_query_becomes_an_action_event() {
        let fixture = serde_json::json!({
            "update_id": 20,
            "callback_query": {
                "id": "cb-9",
                "from": { "id": 77, "is_bot": false, "first_name": "Ada" },
                "data": "act:1",
                "message": {
                    "message_id": 80,
                    "date": 30,
                    "chat": { "id": -42, "type": "supergroup", "title": "Team" },
                    "message_thread_id": 4242,
                    "is_topic_message": true
                }
            }
        });
        let update = update(fixture);
        let query = update.callback_query.as_ref().expect("callback");
        let event = action_event(query).expect("action");
        assert_eq!(event.event_id, "cb-9");
        assert_eq!(
            event.action_id, "cb-9",
            "the bridge answers the press by its callback query id"
        );
        assert_eq!(event.value, "act:1");
        assert_eq!(event.chat.id, "-42");
        assert_eq!(event.chat.thread_id.as_deref(), Some("4242"));
        assert_eq!(event.sender.id, "77");
        assert_eq!(event.message_id.as_deref(), Some("80"));
        assert_eq!(event.timestamp_ms, 30_000);
    }

    #[test]
    fn callbacks_without_a_message_or_data_are_skipped() {
        let fixture = serde_json::json!({
            "update_id": 21,
            "callback_query": { "id": "cb-10", "from": { "id": 77, "first_name": "Ada" } }
        });
        let update = update(fixture);
        let query = update.callback_query.as_ref().expect("callback");
        assert!(action_event(query).is_none());
    }
}
