//! Normalization of Discord gateway payloads into channel protocol records.
//!
//! Canonical markdown from the bridge is already Discord markdown, so text is
//! forwarded verbatim in both directions.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use vanora_plugin_sdk::channel::{
    ActionEvent, Attachment, AttachmentKind, ChatKind, ChatRef, MessageEvent, Sender,
};

/// Discord's snowflake epoch in Unix milliseconds.
const SNOWFLAKE_EPOCH_MS: i64 = 1_420_070_400_000;
/// Gateway interaction type for a component (button) press.
const INTERACTION_MESSAGE_COMPONENT: u8 = 3;
/// Channel types of announcement, public, and private threads.
const THREAD_CHANNEL_TYPES: [u8; 3] = [10, 11, 12];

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
    #[serde(default)]
    pub owner_id: Option<String>,
}

/// A channel object from `GUILD_CREATE` or a thread event.
#[derive(Clone, Debug, Deserialize)]
pub struct RawChannel {
    pub id: String,
    #[serde(default, rename = "type")]
    pub kind: u8,
    #[serde(default)]
    pub owner_id: Option<String>,
}

/// Role tags; `bot_id` marks the role Discord manages for a bot.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RawRoleTags {
    #[serde(default)]
    pub bot_id: Option<String>,
}

/// A guild role.
#[derive(Clone, Debug, Deserialize)]
pub struct RawRole {
    pub id: String,
    #[serde(default)]
    pub tags: Option<RawRoleTags>,
}

/// The subset of a `GUILD_CREATE` payload the adapter uses.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RawGuild {
    #[serde(default)]
    pub roles: Vec<RawRole>,
    /// Active threads the bot can see.
    #[serde(default)]
    pub threads: Vec<RawChannel>,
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
    /// Ids of the roles the message mentions.
    #[serde(default)]
    pub mention_roles: Vec<String>,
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
    #[serde(default)]
    pub application_id: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: u8,
    #[serde(default)]
    pub data: Option<RawInteractionData>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub channel: Option<RawChannel>,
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
    pub application_id: Option<String>,
    pub token: Option<String>,
}

/// Stateful normalization.
///
/// Discord identifies a thread only by its channel id and the message payload
/// does not name the parent channel, so the adapter remembers which channel ids
/// are threads and reports them as both the chat and its thread id. Threads
/// are learned from `GUILD_CREATE`, thread events, and thread-starting
/// messages. Guild threads still require an explicit mention unless the bot
/// itself owns the thread, so general team chatter never wakes the agent.
#[derive(Debug, Default)]
pub struct Normalizer {
    bot_id: Option<String>,
    threads: HashSet<String>,
    /// Owner user ID for threads whose creator was announced by Discord.
    thread_owners: HashMap<String, String>,
    /// Roles Discord manages for this bot; mentioning one addresses the bot.
    bot_roles: HashSet<String>,
}

impl Normalizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the bot's own user id, which is only known after `READY`.
    pub fn set_bot_id(&mut self, id: impl Into<String>) {
        self.bot_id = Some(id.into());
    }

    /// Learn active threads and the bot's managed role from `GUILD_CREATE`.
    pub fn observe_guild(&mut self, guild: &RawGuild) {
        for role in &guild.roles {
            self.observe_role(role);
        }
        for thread in &guild.threads {
            self.observe_channel(thread);
        }
    }

    /// Track a role from `GUILD_CREATE`, `GUILD_ROLE_CREATE`, or
    /// `GUILD_ROLE_UPDATE`.
    pub fn observe_role(&mut self, role: &RawRole) {
        let managed_for = role.tags.as_ref().and_then(|tags| tags.bot_id.as_deref());
        if managed_for.is_some() && managed_for == self.bot_id.as_deref() {
            self.bot_roles.insert(role.id.clone());
        } else {
            self.bot_roles.remove(&role.id);
        }
    }

    /// Forget a role after `GUILD_ROLE_DELETE`.
    pub fn forget_role(&mut self, role_id: &str) {
        self.bot_roles.remove(role_id);
    }

    /// Remember `channel` when it is a thread, as announced by
    /// `THREAD_CREATE`, `THREAD_UPDATE`, or `THREAD_LIST_SYNC`.
    pub fn observe_channel(&mut self, channel: &RawChannel) {
        if THREAD_CHANNEL_TYPES.contains(&channel.kind) {
            self.threads.insert(channel.id.clone());
            if let Some(owner_id) = channel.owner_id.as_deref().filter(|id| !id.is_empty()) {
                self.thread_owners
                    .insert(channel.id.clone(), owner_id.to_owned());
            }
        }
    }

    /// Whether `channel_id` was observed as a thread channel.
    pub fn is_thread(&self, channel_id: &str) -> bool {
        self.threads.contains(channel_id)
    }

    /// Whether `channel_id` is a thread created by this bot.
    fn is_bot_owned_thread(&self, channel_id: &str) -> bool {
        self.bot_id.as_deref().is_some_and(|bot_id| {
            self.thread_owners.get(channel_id).map(String::as_str) == Some(bot_id)
        })
    }

    /// Normalize one `MESSAGE_CREATE` payload, or `None` when it carries nothing
    /// the bridge could act on.
    pub fn message(&mut self, raw: &RawMessage) -> Option<NormalizedMessage> {
        if Some(raw.author.id.as_str()) == self.bot_id.as_deref() {
            return None;
        }
        if let Some(thread) = &raw.thread {
            self.threads.insert(thread.id.clone());
            if let Some(owner_id) = thread.owner_id.as_deref().filter(|id| !id.is_empty()) {
                self.thread_owners
                    .insert(thread.id.clone(), owner_id.to_owned());
            }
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
        if let Some(channel) = &raw.channel {
            self.observe_channel(channel);
        }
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
            application_id: raw.application_id.clone().or_else(|| self.bot_id.clone()),
            token: raw.token.clone(),
        })
    }

    fn chat(&self, channel_id: &str, guild_id: Option<&str>) -> ChatRef {
        let thread_id = self.is_thread(channel_id).then(|| channel_id.to_owned());
        let kind = match (guild_id, &thread_id) {
            (None, _) => ChatKind::Dm,
            // Only threads explicitly owned by the bot receive mention-free
            // messages; general guild threads behave as groups so normal team
            // chatter does not wake the bot without an @mention or reply.
            (Some(_), Some(_)) if self.is_bot_owned_thread(channel_id) => ChatKind::Thread,
            (Some(_), _) => ChatKind::Group,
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
                .mention_roles
                .iter()
                .map(String::as_str)
                .chain(role_mentions(&raw.content))
                .any(|role| self.bot_roles.contains(role))
            || raw
                .referenced_message
                .as_ref()
                .is_some_and(|message| message.author.id == bot)
    }
}

/// Role ids written as `<@&id>` in message text.
fn role_mentions(content: &str) -> impl Iterator<Item = &str> {
    content.split("<@&").skip(1).filter_map(|rest| {
        let (id, _) = rest.split_once('>')?;
        (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then_some(id)
    })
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
    fn thread_messages_report_the_thread_id_and_require_mention_unless_bot_owned() {
        let mut normalizer = normalizer();
        let mut fixture = guild_message("starting a thread");
        fixture["thread"] = json!({ "id": THREAD_ID, "owner_id": VERIFIED_USER_ID });
        fixture["channel_id"] = json!(THREAD_ID);
        let normalized = normalizer.message(&message(fixture)).expect("message");
        assert_eq!(normalized.event.chat.id, THREAD_ID);
        assert_eq!(normalized.event.chat.thread_id.as_deref(), Some(THREAD_ID));
        assert_eq!(normalized.event.chat.kind, ChatKind::Group);
        assert!(!normalized.event.mention);

        let mut follow_up = guild_message("inside the thread");
        follow_up["channel_id"] = json!(THREAD_ID);
        let normalized = normalizer.message(&message(follow_up)).expect("message");
        assert_eq!(normalized.event.chat.thread_id.as_deref(), Some(THREAD_ID));
        assert_eq!(normalized.event.chat.kind, ChatKind::Group);
        assert!(!normalized.event.mention);

        let mut addressed = guild_message(&format!("<@{BOT_ID}> help in thread"));
        addressed["channel_id"] = json!(THREAD_ID);
        let normalized = normalizer.message(&message(addressed)).expect("message");
        assert_eq!(normalized.event.chat.thread_id.as_deref(), Some(THREAD_ID));
        assert_eq!(normalized.event.chat.kind, ChatKind::Group);
        assert!(normalized.event.mention);
    }

    #[test]
    fn a_mention_of_the_bots_managed_role_addresses_the_bot() {
        const BOT_ROLE: &str = "1180000000000000910";
        const OTHER_BOT_ROLE: &str = "1180000000000000911";
        const PLAIN_ROLE: &str = "1180000000000000912";
        let mut normalizer = normalizer();
        let guild: RawGuild = serde_json::from_value(json!({
            "id": GUILD_ID,
            "roles": [
                { "id": BOT_ROLE, "name": "vanora", "managed": true, "tags": { "bot_id": BOT_ID } },
                { "id": OTHER_BOT_ROLE, "managed": true, "tags": { "bot_id": "1180000000000000099" } },
                { "id": PLAIN_ROLE, "name": "ops" }
            ]
        }))
        .expect("decode guild fixture");
        normalizer.observe_guild(&guild);

        let addressed = normalizer
            .message(&message(guild_message(&format!("<@&{BOT_ROLE}> status?"))))
            .expect("message");
        assert!(addressed.event.mention);

        let mut by_field = guild_message("status?");
        by_field["mention_roles"] = json!([BOT_ROLE]);
        let addressed = normalizer.message(&message(by_field)).expect("message");
        assert!(addressed.event.mention);

        for role in [OTHER_BOT_ROLE, PLAIN_ROLE] {
            let mut fixture = guild_message(&format!("<@&{role}> status?"));
            fixture["mention_roles"] = json!([role]);
            let normalized = normalizer.message(&message(fixture)).expect("message");
            assert!(!normalized.event.mention, "role {role} is not the bot's");
        }

        normalizer.forget_role(BOT_ROLE);
        let forgotten = normalizer
            .message(&message(guild_message(&format!("<@&{BOT_ROLE}> status?"))))
            .expect("message");
        assert!(!forgotten.event.mention);
    }

    #[test]
    fn role_mentions_are_parsed_from_the_text() {
        let found: Vec<&str> = role_mentions("<@&12> hi <@&x> <@&34><@&>").collect();
        assert_eq!(found, vec!["12", "34"]);
    }

    #[test]
    fn threads_announced_by_the_gateway_require_mention_unless_owned_by_the_bot() {
        const BOT_OWNED_THREAD: &str = "1180000000000000401";
        const TEXT_CHANNEL: &str = "1180000000000000402";
        let mut normalizer = normalizer();
        let guild: RawGuild = serde_json::from_value(json!({
            "id": GUILD_ID,
            "threads": [{
                "id": THREAD_ID,
                "type": 11,
                "parent_id": CHANNEL_ID,
                "owner_id": VERIFIED_USER_ID
            }]
        }))
        .expect("decode guild fixture");
        normalizer.observe_guild(&guild);
        let bot_thread: RawChannel = serde_json::from_value(json!({
            "id": BOT_OWNED_THREAD,
            "type": 12,
            "owner_id": BOT_ID
        }))
        .expect("bot thread");
        normalizer.observe_channel(&bot_thread);
        let text_channel: RawChannel =
            serde_json::from_value(json!({ "id": TEXT_CHANNEL, "type": 0 })).expect("channel");
        normalizer.observe_channel(&text_channel);

        let filter = vanora_plugin_sdk::channel::sdk::InboundFilter::new(
            "discord",
            &vanora_plugin_sdk::channel::HelloOk {
                protocol: vanora_plugin_sdk::channel::PROTOCOL_VERSION,
                durable_inbound: false,
                bridge: "test".into(),
                spool_dir: std::path::PathBuf::from("."),
                locale: "en".into(),
                allowed_senders: Some(vec![VERIFIED_USER_ID.into()]),
            },
        );

        let mut chatter = guild_message("team chatter in public thread");
        chatter["channel_id"] = json!(THREAD_ID);
        let normalized = normalizer.message(&message(chatter)).expect("message");
        assert_eq!(normalized.event.chat.kind, ChatKind::Group);
        assert_eq!(normalized.event.chat.thread_id.as_deref(), Some(THREAD_ID));
        assert!(
            !filter.admits_message(&normalized.event),
            "unmentioned chatter in a public guild thread must not wake the bot"
        );

        let mut bot_owned = guild_message("follow-up in bot thread");
        bot_owned["channel_id"] = json!(BOT_OWNED_THREAD);
        let normalized = normalizer.message(&message(bot_owned)).expect("message");
        assert_eq!(normalized.event.chat.kind, ChatKind::Thread);
        assert_eq!(
            normalized.event.chat.thread_id.as_deref(),
            Some(BOT_OWNED_THREAD)
        );
        assert!(filter.admits_message(&normalized.event));

        let mut fixture = guild_message("in a plain channel");
        fixture["channel_id"] = json!(TEXT_CHANNEL);
        let normalized = normalizer.message(&message(fixture)).expect("message");
        assert_eq!(normalized.event.chat.kind, ChatKind::Group);
        assert_eq!(normalized.event.chat.thread_id, None);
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

    #[test]
    fn interaction_observes_embedded_thread_channel_metadata() {
        let mut normalizer = normalizer();
        let fixture = json!({
            "id": "1180000000000000601",
            "type": 3,
            "channel_id": THREAD_ID,
            "guild_id": GUILD_ID,
            "channel": {
                "id": THREAD_ID,
                "type": 11,
                "owner_id": BOT_ID
            },
            "data": { "custom_id": "allow-8" },
            "member": {
                "user": {
                    "id": VERIFIED_USER_ID,
                    "username": "alice",
                    "global_name": "Alice",
                    "bot": false
                }
            }
        });
        let normalized = normalizer
            .interaction(&interaction(fixture))
            .expect("thread interaction");
        assert_eq!(normalized.event.chat.thread_id.as_deref(), Some(THREAD_ID));
        assert_eq!(normalized.event.chat.kind, ChatKind::Thread);
    }
}
