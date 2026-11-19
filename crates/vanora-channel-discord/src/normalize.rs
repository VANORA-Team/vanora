//! Normalization of Discord gateway payloads into channel protocol records.
//!
//! Canonical markdown from the bridge is already Discord markdown, so text is
//! forwarded verbatim in both directions.

use std::collections::HashSet;

use serde::Deserialize;
use vanora_channel::{
    ActionEvent, Attachment, AttachmentKind, ChatKind, ChatRef, MessageEvent, Sender,
};

/// Discord's snowflake epoch in Unix milliseconds.
const SNOWFLAKE_EPOCH_MS: i64 = 1_420_070_400_000;
/// Gateway interaction type for a component (button) press.
const INTERACTION_MESSAGE_COMPONENT: u8 = 3;

/// A Discord user as it appears in message, member, and interaction payloads.
#[derive(Clone, Debug, Deserialize)]
pub struct RawUser {
    pub id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub global_name: Option<String>,
    #[serde(default)]
    pub bot: bool,
}

/// The guild member wrapper used by interaction payloads.
#[derive(Clone, Debug, Deserialize)]
pub struct RawMember {
    pub user: RawUser,
}

/// One attachment uploaded with a message.
#[derive(Clone, Debug, Deserialize)]
pub struct RawAttachment {
    pub id: String,
    pub filename: String,
    #[serde(default)]
    pub size: u64,
    pub url: String,
    #[serde(default)]
    pub content_type: Option<String>,
}

/// The thread a message started.
#[derive(Clone, Debug, Deserialize)]
pub struct RawThread {
    pub id: String,
}

/// The subset of a `MESSAGE_CREATE` payload the adapter uses.
#[derive(Clone, Debug, Deserialize)]
pub struct RawMessage {
    pub id: String,
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub author: RawUser,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<RawAttachment>,
    #[serde(default)]
    pub referenced_message: Option<Box<RawMessage>>,
    #[serde(default)]
    pub thread: Option<RawThread>,
}

/// Interaction data carrying the pressed button's opaque value.
#[derive(Clone, Debug, Deserialize)]
pub struct RawInteractionData {
    #[serde(default)]
    pub custom_id: Option<String>,
}

/// The subset of an `INTERACTION_CREATE` payload the adapter uses.
#[derive(Clone, Debug, Deserialize)]
pub struct RawInteraction {
    pub id: String,
    #[serde(default, rename = "type")]
    pub kind: u8,
    #[serde(default)]
    pub data: Option<RawInteractionData>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub member: Option<RawMember>,
    #[serde(default)]
    pub user: Option<RawUser>,
    #[serde(default)]
    pub message: Option<RawMessage>,
}

/// An attachment the adapter still has to download into the spool directory.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingAttachment {
    pub id: String,
    pub attachment: Attachment,
    pub url: String,
}

/// A normalized message and the attachments that still need fetching.
#[derive(Clone, Debug, PartialEq)]
pub struct NormalizedMessage {
    pub event: MessageEvent,
    pub pending: Vec<PendingAttachment>,
}

/// A normalized button press and the token needed to answer it.
#[derive(Clone, Debug, PartialEq)]
pub struct NormalizedAction {
    pub event: ActionEvent,
    pub token: Option<String>,
}

/// Stateful normalization.
///
/// Discord identifies a thread only by its channel id and the message payload
/// does not name the parent channel, so the adapter remembers which channel ids
/// are threads and reports them as both the chat and its thread id.
#[derive(Debug, Default)]
pub struct Normalizer {
    bot_id: Option<String>,
    threads: HashSet<String>,
}

impl Normalizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the bot's own user id, which is only known after `READY`.
    pub fn set_bot_id(&mut self, id: impl Into<String>) {
        self.bot_id = Some(id.into());
    }

    /// Whether `channel_id` was observed as a thread channel.
    pub fn is_thread(&self, channel_id: &str) -> bool {
        self.threads.contains(channel_id)
    }

    /// Normalize one `MESSAGE_CREATE` payload, or `None` when it carries nothing
    /// the bridge could act on.
    pub fn message(&mut self, raw: &RawMessage) -> Option<NormalizedMessage> {
        if Some(raw.author.id.as_str()) == self.bot_id.as_deref() {
            return None;
        }
        if let Some(thread) = &raw.thread {
            self.threads.insert(thread.id.clone());
        }
        if raw.content.trim().is_empty() && raw.attachments.is_empty() {
            return None;
        }
        let pending = raw.attachments.iter().map(pending_attachment).collect();
        Some(NormalizedMessage {
            event: MessageEvent {
                event_id: raw.id.clone(),
                chat: self.chat(&raw.channel_id, raw.guild_id.as_deref()),
                sender: sender(&raw.author),
                message_id: Some(raw.id.clone()),
                text: raw.content.clone(),
                attachments: Vec::new(),
                reply_to: raw
                    .referenced_message
                    .as_ref()
                    .map(|message| message.id.clone()),
                mention: self.mentions_bot(raw),
                timestamp_ms: snowflake_timestamp_ms(&raw.id).unwrap_or_default(),
                chat_capabilities: None,
            },
            pending,
        })
    }

    /// Normalize one `INTERACTION_CREATE` payload for a button press.
    pub fn interaction(&mut self, raw: &RawInteraction) -> Option<NormalizedAction> {
        if raw.kind != INTERACTION_MESSAGE_COMPONENT {
            return None;
        }
        let value = raw.data.as_ref()?.custom_id.clone()?;
        let channel_id = raw.channel_id.clone()?;
        let author = raw
            .member
            .as_ref()
            .map(|member| &member.user)
            .or(raw.user.as_ref())?;
        Some(NormalizedAction {
            event: ActionEvent {
                event_id: raw.id.clone(),
                action_id: raw.id.clone(),
                chat: self.chat(&channel_id, raw.guild_id.as_deref()),
                sender: sender(author),
                message_id: raw.message.as_ref().map(|message| message.id.clone()),
                value,
                timestamp_ms: snowflake_timestamp_ms(&raw.id).unwrap_or_default(),
            },
            token: raw.token.clone(),
        })
    }

    fn chat(&self, channel_id: &str, guild_id: Option<&str>) -> ChatRef {
        let thread_id = self.is_thread(channel_id).then(|| channel_id.to_owned());
        let kind = match (guild_id, &thread_id) {
            (None, _) => ChatKind::Dm,
            (Some(_), Some(_)) => ChatKind::Thread,
            (Some(_), None) => ChatKind::Group,
        };
        ChatRef {
            id: channel_id.to_owned(),
            thread_id,
            kind,
            title: None,
        }
    }

    fn mentions_bot(&self, raw: &RawMessage) -> bool {
        let Some(bot) = self.bot_id.as_deref() else {
            return false;
        };
        if raw.guild_id.is_none() {
            return true;
        }
        raw.content.contains(&format!("<@{bot}>"))
            || raw.content.contains(&format!("<@!{bot}>"))
            || raw
                .referenced_message
                .as_ref()
                .is_some_and(|message| message.author.id == bot)
    }
}

fn pending_attachment(raw: &RawAttachment) -> PendingAttachment {
    PendingAttachment {
        id: raw.id.clone(),
        attachment: Attachment {
            kind: attachment_kind(&raw.filename, raw.content_type.as_deref()),
            name: raw.filename.clone(),
            mime: raw.content_type.clone(),
            size: raw.size,
            path: None,
            data: None,
        },
        url: raw.url.clone(),
    }
}

fn sender(user: &RawUser) -> Sender {
    let name = user
        .global_name
        .clone()
        .unwrap_or_else(|| user.username.clone());
    Sender {
        id: user.id.clone(),
        name: Some(name).filter(|name| !name.is_empty()),
        is_bot: user.bot,
        dm_chat: None,
    }
}

/// Classify an inbound attachment by MIME type, falling back to its extension.
pub fn attachment_kind(name: &str, mime: Option<&str>) -> AttachmentKind {
    let image = match mime {
        Some(mime) => mime.starts_with("image/"),
        None => {
            let extension = name
                .rsplit_once('.')
                .map(|(_, extension)| extension.to_ascii_lowercase())
                .unwrap_or_default();
            matches!(
                extension.as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
            )
        }
    };
    if image {
        AttachmentKind::Image
    } else {
        AttachmentKind::File
    }
}

/// Discord snowflakes carry a Unix millisecond timestamp in their high bits.
pub fn snowflake_timestamp_ms(id: &str) -> Option<i64> {
    let snowflake: u64 = id.parse().ok()?;
    Some((snowflake >> 22) as i64 + SNOWFLAKE_EPOCH_MS)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const BOT_ID: &str = "1180000000000000100";
    const CHANNEL_ID: &str = "1180000000000000200";
    const GUILD_ID: &str = "1180000000000000300";
    const VERIFIED_USER_ID: &str = "1180000000000000030";
    const THREAD_ID: &str = "1180000000000000400";

    fn normalizer() -> Normalizer {
        let mut normalizer = Normalizer::new();
        normalizer.set_bot_id(BOT_ID);
        normalizer
    }

    fn message(value: Value) -> RawMessage {
        serde_json::from_value(value).expect("decode message fixture")
    }

    fn interaction(value: Value) -> RawInteraction {
        serde_json::from_value(value).expect("decode interaction fixture")
    }

    fn guild_message(content: &str) -> Value {
        json!({
            "id": "1180000000000000001",
            "channel_id": CHANNEL_ID,
            "guild_id": GUILD_ID,
            "author": {
                "id": VERIFIED_USER_ID,
                "username": "alice",
                "global_name": "Alice",
                "bot": false
            },
            "content": content,
            "attachments": [],
            "timestamp": "2024-01-01T00:00:00.000000+00:00"
        })
    }

    #[test]
    fn guild_message_normalizes_into_a_group_chat() {
        let mut normalizer = normalizer();
        let normalized = normalizer
            .message(&message(guild_message("hello bridge")))
            .expect("message");

        assert_eq!(normalized.event.event_id, "1180000000000000001");
        assert_eq!(
            normalized.event.message_id.as_deref(),
            Some("1180000000000000001")
        );
        assert_eq!(normalized.event.text, "hello bridge");
        assert_eq!(normalized.event.chat.id, CHANNEL_ID);
        assert_eq!(normalized.event.chat.thread_id, None);
        assert_eq!(normalized.event.chat.kind, ChatKind::Group);
        assert_eq!(normalized.event.sender.id, VERIFIED_USER_ID);
        assert_eq!(normalized.event.sender.name.as_deref(), Some("Alice"));
        assert!(!normalized.event.sender.is_bot);
        assert!(!normalized.event.mention);
        assert_eq!(normalized.event.reply_to, None);
        assert!(normalized.event.timestamp_ms > 1_700_000_000_000);
        assert!(normalized.pending.is_empty());
    }

    #[test]
    fn a_bare_mention_marks_the_message_as_addressed_to_the_bot() {
        let mut normalizer = normalizer();
        let normalized = normalizer
            .message(&message(guild_message(&format!("<@{BOT_ID}> status?"))))
            .expect("message");
        assert!(normalized.event.mention);
    }

    #[test]
    fn a_reply_to_the_bot_marks_the_message_as_addressed_to_the_bot() {
        let mut normalizer = normalizer();
        let mut fixture = guild_message("and then?");
        fixture["referenced_message"] = json!({
            "id": "1180000000000000009",
            "channel_id": CHANNEL_ID,
            "guild_id": GUILD_ID,
            "author": { "id": BOT_ID, "username": "vanora", "bot": true },
            "content": "earlier answer",
            "attachments": []
        });
        let normalized = normalizer.message(&message(fixture)).expect("message");
        assert_eq!(
            normalized.event.reply_to.as_deref(),
            Some("1180000000000000009")
        );
        assert!(normalized.event.mention);
    }

    #[test]
    fn direct_messages_always_count_as_addressed_to_the_bot() {
        let mut normalizer = normalizer();
        let mut fixture = guild_message("private question");
        fixture.as_object_mut().expect("object").remove("guild_id");
        let normalized = normalizer.message(&message(fixture)).expect("message");
        assert_eq!(normalized.event.chat.kind, ChatKind::Dm);
        assert_eq!(normalized.event.chat.thread_id, None);
        assert!(normalized.event.mention);
    }

    #[test]
    fn thread_messages_report_the_thread_id_and_keep_it_for_later_messages() {
        let mut normalizer = normalizer();
        let mut fixture = guild_message("starting a thread");
        fixture["thread"] = json!({ "id": THREAD_ID });
        fixture["channel_id"] = json!(THREAD_ID);
        let normalized = normalizer.message(&message(fixture)).expect("message");
        assert_eq!(normalized.event.chat.id, THREAD_ID);
        assert_eq!(normalized.event.chat.thread_id.as_deref(), Some(THREAD_ID));
        assert_eq!(normalized.event.chat.kind, ChatKind::Thread);

        let mut follow_up = guild_message("inside the thread");
        follow_up["channel_id"] = json!(THREAD_ID);
        let normalized = normalizer.message(&message(follow_up)).expect("message");
        assert_eq!(normalized.event.chat.thread_id.as_deref(), Some(THREAD_ID));
        assert_eq!(normalized.event.chat.kind, ChatKind::Thread);
    }

    #[test]
    fn attachments_are_pending_downloads_with_a_kind_and_size() {
        let mut normalizer = normalizer();
        let mut fixture = guild_message("look");
        fixture["attachments"] = json!([
            {
                "id": "1180000000000000500",
                "filename": "diagram.png",
                "size": 2048,
                "url": "https://cdn.discordapp.com/attachments/1/2/diagram.png",
                "content_type": "image/png"
            },
            {
                "id": "1180000000000000501",
                "filename": "notes",
                "size": 12,
                "url": "https://cdn.discordapp.com/attachments/1/2/notes"
            }
        ]);
        let normalized = normalizer.message(&message(fixture)).expect("message");
        assert!(normalized.event.attachments.is_empty());
        assert_eq!(normalized.pending.len(), 2);
        assert_eq!(normalized.pending[0].attachment.kind, AttachmentKind::Image);
        assert_eq!(normalized.pending[0].attachment.name, "diagram.png");
        assert_eq!(
            normalized.pending[0].attachment.mime.as_deref(),
            Some("image/png")
        );
        assert_eq!(normalized.pending[0].attachment.size, 2048);
        assert_eq!(normalized.pending[0].attachment.path, None);
        assert_eq!(
            normalized.pending[0].url,
            "https://cdn.discordapp.com/attachments/1/2/diagram.png"
        );
        assert_eq!(normalized.pending[1].attachment.kind, AttachmentKind::File);
    }

    #[test]
    fn the_bot_ignores_its_own_messages_and_empty_messages() {
        let mut normalizer = normalizer();
        let mut own = guild_message("echo");
        own["author"] = json!({ "id": BOT_ID, "username": "vanora", "bot": true });
        assert!(normalizer.message(&message(own)).is_none());
        assert!(normalizer.message(&message(guild_message("   "))).is_none());
    }

    #[test]
    fn a_component_interaction_becomes_an_action_event() {
        let mut normalizer = normalizer();
        let fixture = json!({
            "id": "1180000000000000600",
            "type": 3,
            "token": "interaction-token",
            "channel_id": CHANNEL_ID,
            "guild_id": GUILD_ID,
            "data": { "custom_id": "allow-7", "component_type": 2 },
            "member": {
                "user": {
                    "id": VERIFIED_USER_ID,
                    "username": "alice",
                    "global_name": "Alice",
                    "bot": false
                }
            },
            "message": {
                "id": "1180000000000000001",
                "channel_id": CHANNEL_ID,
                "author": { "id": BOT_ID, "username": "vanora", "bot": true },
                "content": "Deploy?",
                "attachments": []
            }
        });
        let normalized = normalizer
            .interaction(&interaction(fixture))
            .expect("interaction");
        assert_eq!(normalized.event.event_id, "1180000000000000600");
        assert_eq!(normalized.event.action_id, "1180000000000000600");
        assert_eq!(normalized.event.value, "allow-7");
        assert_eq!(
            normalized.event.message_id.as_deref(),
            Some("1180000000000000001")
        );
        assert_eq!(normalized.event.sender.id, VERIFIED_USER_ID);
        assert_eq!(normalized.event.chat.id, CHANNEL_ID);
        assert_eq!(normalized.event.chat.kind, ChatKind::Group);
        assert!(normalized.event.timestamp_ms > 1_700_000_000_000);
        assert_eq!(normalized.token.as_deref(), Some("interaction-token"));
    }

    #[test]
    fn other_interaction_types_are_ignored() {
        let mut normalizer = normalizer();
        let fixture = json!({
            "id": "1180000000000000700",
            "type": 2,
            "channel_id": CHANNEL_ID,
            "data": { "custom_id": "command" }
        });
        assert!(normalizer.interaction(&interaction(fixture)).is_none());
    }

    #[test]
    fn snowflakes_carry_a_timestamp() {
        let timestamp = snowflake_timestamp_ms("1180000000000000001").expect("timestamp");
        assert!(timestamp > 1_700_000_000_000);
        assert!(snowflake_timestamp_ms("not-a-snowflake").is_none());
    }
}
