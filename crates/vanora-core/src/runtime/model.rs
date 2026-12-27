//! Provider-independent conversation records exchanged by the agent loop.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::Arc;

use crate::runtime::{ProviderUsage, ToolExecutionMode};

pub const RUNTIME_NOTIFICATION_TYPE: &str = "runtime_notification";

/// Base64-encoded image content accepted by a provider request.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImageContent {
    #[serde(rename = "type", default = "image_content_type")]
    pub kind: String,
    pub data: String,
    pub mime_type: String,
}

fn image_content_type() -> String {
    "image".into()
}

impl ImageContent {
    /// Decode, bound, and normalize local image bytes into provider-safe
    /// inline content. The accepted formats and output limits match the
    /// built-in `read` tool.
    pub fn from_image_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;
        if bytes.len() > MAX_SOURCE_BYTES {
            anyhow::bail!("image source exceeds the 32 MiB limit");
        }
        let mime_type = crate::runtime::tool_image::detect_supported_image_mime_type(bytes)
            .ok_or_else(|| anyhow::anyhow!("image is not a supported raster format"))?;
        let image = crate::runtime::tool_image::process_image(bytes, mime_type)?;
        Ok(Self {
            kind: "image".to_owned(),
            data: image.data,
            mime_type: image.mime_type,
        })
    }

    /// Build the data URL form used by OpenAI-compatible image parts.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime_type, self.data)
    }
}

/// An image attachment before it has been resized for a particular model.
///
/// `ImageContent` is the provider-ready representation persisted in the
/// conversation. Keeping this raw form until the active model is known lets
/// each new attachment use that model's configured image limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawImageContent {
    bytes: Arc<[u8]>,
    mime_type: String,
    normalized_base64_group_limit: Option<usize>,
}

impl RawImageContent {
    /// Validate the source size and identify a supported raster image format.
    /// Full decoding and normalization happen when the active model is known.
    pub fn from_image_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;
        if bytes.len() > MAX_SOURCE_BYTES {
            anyhow::bail!("image source exceeds the 32 MiB limit");
        }
        let mime_type = crate::runtime::tool_image::detect_supported_image_mime_type(bytes)
            .ok_or_else(|| anyhow::anyhow!("image is not a supported raster format"))?;
        Ok(Self {
            bytes: Arc::from(bytes),
            mime_type: mime_type.to_owned(),
            normalized_base64_group_limit: None,
        })
    }

    /// Sniffed MIME type associated with the original source bytes.
    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    /// Original raster bytes, before normalization for a provider.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn limit_normalized_base64_group(&mut self, limit: usize) {
        self.normalized_base64_group_limit = Some(limit);
    }

    /// Return the Pi-shaped image block used by RPC clients.
    pub fn to_rpc_value(&self) -> Value {
        use base64::Engine as _;

        serde_json::json!({
            "type": "image",
            "mimeType": self.mime_type,
            "data": base64::engine::general_purpose::STANDARD.encode(&self.bytes),
        })
    }
}

pub(crate) fn normalize_raw_images(
    images: &[RawImageContent],
    model_options: Option<&crate::runtime::ModelImageResizeOptions>,
) -> anyhow::Result<Vec<ImageContent>> {
    let normalized = images
        .iter()
        .map(|image| normalize_raw_image(image, model_options))
        .collect::<anyhow::Result<Vec<_>>>()?;
    if let Some(limit) = normalized_base64_group_limit(images) {
        let total_base64_bytes = normalized
            .iter()
            .map(|image| image.data.len())
            .fold(0usize, usize::saturating_add);
        if total_base64_bytes > limit {
            anyhow::bail!("normalized image inputs exceed the 16 MiB base64 limit");
        }
    }
    Ok(normalized)
}

/// Normalize accepted queued attachments for the model that will receive them.
/// Preserve the input text and attachments that fit, with hints for omissions.
pub(crate) fn prepare_queued_input(
    mut text: String,
    images: &[RawImageContent],
    model_options: Option<&crate::runtime::ModelImageResizeOptions>,
) -> UserInput {
    let mut remaining_base64_bytes = normalized_base64_group_limit(images).unwrap_or(usize::MAX);
    let mut normalized = Vec::with_capacity(images.len());
    let mut hints = Vec::new();
    for (index, raw_image) in images.iter().enumerate() {
        let reason = match normalize_raw_image(raw_image, model_options) {
            Ok(image) if image.data.len() <= remaining_base64_bytes => {
                remaining_base64_bytes -= image.data.len();
                normalized.push(image);
                continue;
            }
            Ok(_) => "the normalized images would exceed the combined base64 size limit".to_owned(),
            Err(error) => format!("{error:#}"),
        };
        hints.push(format!(
            "[Image attachment {} omitted: {reason}]",
            index + 1
        ));
    }
    if !hints.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&hints.join("\n"));
    }
    UserInput {
        text,
        images: normalized,
        kind: UserInputKind::User,
        author: None,
        intent: crate::protocol::MessageIntent::Auto,
    }
}

fn normalize_raw_image(
    image: &RawImageContent,
    model_options: Option<&crate::runtime::ModelImageResizeOptions>,
) -> anyhow::Result<ImageContent> {
    let processed = crate::runtime::tool_image::process_image_with_options(
        &image.bytes,
        &image.mime_type,
        model_options,
    )?;
    Ok(ImageContent {
        kind: "image".to_owned(),
        data: processed.data,
        mime_type: processed.mime_type,
    })
}

fn normalized_base64_group_limit(images: &[RawImageContent]) -> Option<usize> {
    images
        .iter()
        .filter_map(|image| image.normalized_base64_group_limit)
        .min()
}

/// Who supplied a turn's input.
///
/// Runtime-generated instructions such as a goal continuation are internal
/// context: providers receive them with instruction authority, and the
/// transcript does not render them as user turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UserInputKind {
    #[default]
    User,
    Developer,
    Notification,
}

#[derive(Clone, Debug)]
pub(crate) struct UserInput {
    pub text: String,
    pub images: Vec<ImageContent>,
    pub kind: UserInputKind,
    pub author: Option<crate::protocol::MessageAuthor>,
    pub intent: crate::protocol::MessageIntent,
}

/// Milliseconds since the Unix epoch, matching Pi's message timestamps.
fn unix_timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

impl UserInput {
    pub(crate) fn text(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
            kind: UserInputKind::User,
            author: None,
            intent: crate::protocol::MessageIntent::Auto,
        }
    }

    pub(crate) fn developer(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
            kind: UserInputKind::Developer,
            author: None,
            intent: crate::protocol::MessageIntent::Auto,
        }
    }

    /// Something that happened in the session, without instruction authority.
    pub(crate) fn notification(text: String) -> Self {
        Self {
            kind: UserInputKind::Notification,
            ..Self::developer(text)
        }
    }

    pub(crate) fn into_message_with_class(
        self,
        room_class: Option<crate::protocol::RoomMessageClass>,
    ) -> Message {
        let timestamp = unix_timestamp_ms();
        match self.kind {
            UserInputKind::Developer => Message::Developer {
                text: self.text,
                timestamp,
            },
            UserInputKind::Notification => Message::Notification {
                text: self.text,
                timestamp,
                display: true,
            },
            UserInputKind::User if self.images.is_empty() => Message::UserAt {
                text: self.text,
                timestamp,
                author: self.author,
                room_class,
            },
            UserInputKind::User => Message::UserWithImages {
                text: self.text,
                images: self.images,
                timestamp,
                author: self.author,
                room_class,
            },
        }
    }
}

/// Compact on-disk pointer replacing a pre-compaction message in RAM.
///
/// Preserves exact 0-based indices in `AgentSession.messages` while freeing
/// megabytes of old tool outputs, reasoning blocks, and replay payloads. Any
/// caller that explicitly needs the full message (serialization, export, or
/// cross-provider compaction fallback) materializes it on demand by seeking
/// `(file_offset, line_len)` in `session_file`.
#[derive(Clone, Debug)]
pub(crate) struct ArchivedMessage {
    pub(crate) session_file: Arc<std::path::Path>,
    pub(crate) entry_id: crate::runtime::storage::transcript::EntryId,
    pub(crate) file_offset: u64,
    pub(crate) line_len: u32,
    pub(crate) role: crate::runtime::storage::transcript::index::IndexedMessageRole,
    pub(crate) flags: u16,
    pub(crate) assistant_identity: Option<Arc<(String, String, String)>>,
}

impl ArchivedMessage {
    pub(crate) fn from_indexed(
        session_file: Arc<std::path::Path>,
        meta: &crate::runtime::storage::transcript::index::IndexedEntry,
        interned_identities: &[Arc<(String, String, String)>],
    ) -> Self {
        use crate::runtime::storage::transcript::index::{
            IndexedEntryDigest, IndexedMessageRole, msg_flags,
        };
        let (role, flags, assistant_identity) = match meta.digest {
            IndexedEntryDigest::Message(msg) => {
                let identity = msg
                    .assistant_identity_idx
                    .and_then(|idx| interned_identities.get(idx as usize))
                    .cloned();
                (msg.role, msg.flags, identity)
            }
            IndexedEntryDigest::CustomMessage {
                is_runtime_notification: true,
                ..
            } => (IndexedMessageRole::Notification, 0, None),
            IndexedEntryDigest::BranchSummary { .. } => (IndexedMessageRole::User, 0, None),
            IndexedEntryDigest::Compaction { .. } => (
                IndexedMessageRole::Assistant,
                msg_flags::IS_LOCAL_CHECKPOINT,
                None,
            ),
            _ => (IndexedMessageRole::Other, 0, None),
        };
        Self {
            session_file,
            entry_id: meta.id,
            file_offset: meta.file_offset,
            line_len: meta.line_len,
            role,
            flags,
            assistant_identity,
        }
    }

    pub(crate) fn has_flag(&self, flag: u16) -> bool {
        (self.flags & flag) != 0
    }

    /// Seek and decode the original [`Message`] from the persisted JSONL file.
    pub(crate) fn load_message(&self) -> anyhow::Result<Message> {
        let entry = crate::runtime::storage::transcript::index::read_entry_at_byte_offset(
            &self.session_file,
            self.entry_id,
            self.file_offset,
            self.line_len,
        )?;
        match entry.kind.as_str() {
            "message" => Ok(serde_json::from_value(entry.data)?),
            "custom_message" if entry.data["customType"] == RUNTIME_NOTIFICATION_TYPE => {
                crate::runtime::persistence::decode_runtime_notification(&entry)
            }
            crate::runtime::storage::transcript::COMPACTION_ENTRY_KIND => {
                crate::runtime::agent::compaction_entry_message(&entry.data)
            }
            crate::runtime::storage::transcript::BRANCH_SUMMARY_ENTRY_KIND => {
                let summary =
                    crate::runtime::storage::transcript::BranchSummaryData::from_entry(&entry)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "archived branch summary entry {} is malformed",
                                self.entry_id
                            )
                        })?;
                Ok(Message::UserAt {
                    text: crate::runtime::agent::branch_summary::branch_summary_context_text(
                        &summary.summary,
                    ),
                    timestamp: entry.created_at_ms,
                    author: None,
                    room_class: None,
                })
            }
            other => anyhow::bail!(
                "archived entry {} has unsupported kind {other:?}",
                self.entry_id
            ),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub(crate) enum Message {
    User(String),
    /// A user turn carrying the timestamp Pi records on every message.
    ///
    /// Kept separate from `User` so transcripts written before timestamps existed
    /// still deserialize; adapters treat both identically.
    UserAt {
        text: String,
        timestamp: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author: Option<crate::protocol::MessageAuthor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        room_class: Option<crate::protocol::RoomMessageClass>,
    },
    UserWithImages {
        text: String,
        images: Vec<ImageContent>,
        /// Creation time, matching the timestamp Pi records on every message.
        /// Defaults to zero for transcripts written before it existed.
        #[serde(default)]
        timestamp: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author: Option<crate::protocol::MessageAuthor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        room_class: Option<crate::protocol::RoomMessageClass>,
    },
    /// Runtime-generated instruction for the model, never shown as a user turn.
    Developer {
        text: String,
        #[serde(default)]
        timestamp: u64,
    },
    /// Completion or status data supplied by the runtime.
    Notification {
        text: String,
        timestamp: u64,
        /// Whether clients show it. The model reads it either way.
        #[serde(default = "shown", skip_serializing_if = "is_shown")]
        display: bool,
    },
    Assistant {
        text: String,
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        usage: Option<ProviderUsage>,
        #[serde(default)]
        stop_reason: Option<String>,
        #[serde(default)]
        response_id: Option<String>,
        /// Canonical provider-replay record. The legacy text and tool-call
        /// fields above remain projections used by the current agent loop.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Box<PiAssistantMessage>>,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
        /// Canonical Pi-shaped tool result, retained for session replay and
        /// providers that accept structured tool-result content.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Box<PiToolResultMessage>>,
    },
    /// Pre-compaction message kept only as an on-disk byte-offset pointer.
    #[serde(skip_deserializing)]
    Archived(ArchivedMessage),
}

impl Serialize for Message {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        #[serde(tag = "type", content = "payload", rename_all = "snake_case")]
        enum MessageRef<'a> {
            User(&'a str),
            UserAt {
                text: &'a str,
                timestamp: u64,
                #[serde(skip_serializing_if = "Option::is_none")]
                author: &'a Option<crate::protocol::MessageAuthor>,
                #[serde(skip_serializing_if = "Option::is_none")]
                room_class: &'a Option<crate::protocol::RoomMessageClass>,
            },
            UserWithImages {
                text: &'a str,
                images: &'a [ImageContent],
                timestamp: u64,
                #[serde(skip_serializing_if = "Option::is_none")]
                author: &'a Option<crate::protocol::MessageAuthor>,
                #[serde(skip_serializing_if = "Option::is_none")]
                room_class: &'a Option<crate::protocol::RoomMessageClass>,
            },
            Developer {
                text: &'a str,
                timestamp: u64,
            },
            Notification {
                text: &'a str,
                timestamp: u64,
                #[serde(skip_serializing_if = "is_shown")]
                display: bool,
            },
            Assistant {
                text: &'a str,
                tool_calls: &'a [ToolCall],
                usage: &'a Option<ProviderUsage>,
                stop_reason: &'a Option<String>,
                response_id: &'a Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                replay: Option<&'a PiAssistantMessage>,
            },
            ToolResult {
                id: &'a str,
                content: &'a str,
                is_error: bool,
                #[serde(skip_serializing_if = "Option::is_none")]
                replay: Option<&'a PiToolResultMessage>,
            },
        }

        match self {
            Self::User(text) => MessageRef::User(text).serialize(serializer),
            Self::UserAt {
                text,
                timestamp,
                author,
                room_class,
            } => MessageRef::UserAt {
                text,
                timestamp: *timestamp,
                author,
                room_class,
            }
            .serialize(serializer),
            Self::UserWithImages {
                text,
                images,
                timestamp,
                author,
                room_class,
            } => MessageRef::UserWithImages {
                text,
                images,
                timestamp: *timestamp,
                author,
                room_class,
            }
            .serialize(serializer),
            Self::Developer { text, timestamp } => MessageRef::Developer {
                text,
                timestamp: *timestamp,
            }
            .serialize(serializer),
            Self::Notification {
                text,
                timestamp,
                display,
            } => MessageRef::Notification {
                text,
                timestamp: *timestamp,
                display: *display,
            }
            .serialize(serializer),
            Self::Assistant {
                text,
                tool_calls,
                usage,
                stop_reason,
                response_id,
                replay,
            } => MessageRef::Assistant {
                text,
                tool_calls,
                usage,
                stop_reason,
                response_id,
                replay: replay.as_deref(),
            }
            .serialize(serializer),
            Self::ToolResult {
                id,
                content,
                is_error,
                replay,
            } => MessageRef::ToolResult {
                id,
                content,
                is_error: *is_error,
                replay: replay.as_deref(),
            }
            .serialize(serializer),
            Self::Archived(archived) => {
                let loaded = archived.load_message().map_err(serde::ser::Error::custom)?;
                loaded.serialize(serializer)
            }
        }
    }
}

fn shown() -> bool {
    true
}

fn is_shown(display: &bool) -> bool {
    *display
}

/// Persisted entry marker for an RPC bash result recorded as synthetic user text.
pub(crate) const RPC_BASH_ENTRY_FIELD: &str = "vanoraRpcBash";

/// User text and images decoded from a persisted message entry.
pub(crate) struct UserEntryContent<'a> {
    pub text: Option<&'a str>,
    pub images: &'a [Value],
    pub rpc_bash: bool,
    pub author: Option<crate::protocol::MessageAuthor>,
    pub room_class: Option<crate::protocol::RoomMessageClass>,
}

/// Decode the user-message variants accepted by persisted sessions. `user_at`
/// carries a timestamp object where the older `user` variant stores plain text;
/// both are user input for forks, statistics, and HTML export.
pub(crate) fn user_entry_content(data: &Value) -> Option<UserEntryContent<'_>> {
    let message_type = data.get("type").and_then(Value::as_str)?;
    if !matches!(message_type, "user" | "user_at" | "user_with_images") {
        return None;
    }
    let payload = data.get("payload").unwrap_or(data);
    let text = payload
        .as_str()
        .or_else(|| payload.get("text").and_then(Value::as_str));
    let images = payload
        .get("images")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let author = payload
        .get("author")
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let room_class = payload
        .get("room_class")
        .or_else(|| payload.get("roomClass"))
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    Some(UserEntryContent {
        text,
        images,
        rpc_bash: data
            .get(RPC_BASH_ENTRY_FIELD)
            .and_then(Value::as_bool)
            .unwrap_or(false),
        author,
        room_class,
    })
}

/// Text form of a developer instruction for providers that accept no developer
/// role in mid-conversation input. The wrapper keeps the turn recognizable in
/// transcripts without claiming user authorship.
pub(crate) fn developer_turn_text(text: &str) -> String {
    format!("<goal_continuation>\n{text}\n</goal_continuation>")
}

impl Message {
    /// A successful search stores the names it unlocked alongside its visible result.
    pub(crate) fn loaded_tools(&self) -> Option<&[Value]> {
        let Self::ToolResult {
            is_error: false,
            replay: Some(result),
            ..
        } = self
        else {
            return None;
        };
        if result.tool_name != "tool_search" || result.is_error {
            return None;
        }
        Some(
            result
                .details
                .as_ref()?
                .get("loaded")?
                .as_array()?
                .as_slice(),
        )
    }

    /// Return the server-assigned author of a user turn, when recorded.
    pub(crate) fn author(&self) -> Option<&crate::protocol::MessageAuthor> {
        match self {
            Self::UserAt { author, .. } | Self::UserWithImages { author, .. } => author.as_ref(),
            _ => None,
        }
    }

    /// Return the multi-user room classification of a user turn, when recorded.
    pub(crate) fn room_class(&self) -> Option<crate::protocol::RoomMessageClass> {
        match self {
            Self::UserAt { room_class, .. } | Self::UserWithImages { room_class, .. } => {
                *room_class
            }
            _ => None,
        }
    }

    /// Providers without a notification role receive a tagged data message
    /// through their lowest-priority text input role.
    pub(crate) fn text_for_provider<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        match self {
            Self::Notification { .. } => {
                format!("Runtime notification (status data):\n{text}").into()
            }
            _ => text.into(),
        }
    }

    /// Whether this turn is the first persistent content of a session.
    ///
    /// Pi keeps header and setup entries in memory until a user or assistant
    /// message exists; tool results and compaction checkpoints follow one.
    pub(crate) fn starts_conversation(&self) -> bool {
        matches!(
            self,
            Self::User(_)
                | Self::UserAt { .. }
                | Self::UserWithImages { .. }
                | Self::Assistant { .. }
        )
    }

    /// Convert a runtime transcript message to Pi's public AgentMessage wire shape.
    pub(crate) fn pi_event_value(&self, timestamp: u64) -> anyhow::Result<Value> {
        let message = match self {
            Self::User(content) => PiMessage::User(PiUserMessage {
                content: PiUserContent::Text(content.clone()),
                timestamp,
                author: None,
                room_class: None,
            }),
            Self::UserAt {
                text,
                timestamp: recorded,
                author,
                room_class,
            } => PiMessage::User(PiUserMessage {
                content: PiUserContent::Text(text.clone()),
                timestamp: *recorded,
                author: author.clone(),
                room_class: *room_class,
            }),
            Self::UserWithImages {
                text,
                images,
                timestamp: recorded,
                author,
                room_class,
            } => {
                let text_block_count = if text.is_empty() { 0 } else { 1 };
                let mut content = Vec::with_capacity(images.len() + text_block_count);
                if !text.is_empty() {
                    content.push(PiInputContent::Text(PiTextContent {
                        text: text.clone(),
                        text_signature: None,
                    }));
                }
                content.extend(images.iter().map(|image| {
                    PiInputContent::Image(PiImageContent {
                        data: image.data.clone(),
                        mime_type: image.mime_type.clone(),
                    })
                }));
                PiMessage::User(PiUserMessage {
                    content: PiUserContent::Blocks(content),
                    timestamp: if *recorded == 0 { timestamp } else { *recorded },
                    author: author.clone(),
                    room_class: *room_class,
                })
            }
            Self::Developer {
                text,
                timestamp: recorded,
            } => PiMessage::System(PiSystemMessage {
                content: PiSystemContent::Text(text.clone()),
                sections: None,
                tools_added: None,
                tools_removed: None,
                timestamp: *recorded,
            }),
            Self::Notification {
                text,
                timestamp: recorded,
                display,
            } => {
                return Ok(serde_json::json!({
                    "role": "custom",
                    "customType": RUNTIME_NOTIFICATION_TYPE,
                    "content": text,
                    "display": display,
                    "timestamp": recorded,
                }));
            }
            Self::Assistant {
                replay: Some(message),
                ..
            } => PiMessage::Assistant((**message).clone()),
            Self::ToolResult {
                replay: Some(message),
                ..
            } => PiMessage::ToolResult((**message).clone()),
            Self::Assistant { replay: None, .. } | Self::ToolResult { replay: None, .. } => {
                anyhow::bail!("message has no Pi replay record for JSON event output")
            }
            Self::Archived(archived) => return archived.load_message()?.pi_event_value(timestamp),
        };
        Ok(serde_json::to_value(message)?)
    }
}

/// Build the real pending assistant snapshot emitted when a provider request starts.
pub(crate) fn pending_pi_assistant_event_value(
    provider: &str,
    api: &str,
    model: &str,
    provider_thinking_level: Option<String>,
    timestamp: u64,
) -> anyhow::Result<Value> {
    Ok(serde_json::to_value(PiMessage::Assistant(
        PiAssistantMessage {
            content: Vec::new(),
            api: api.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            response_model: None,
            response_id: None,
            provider_thinking_level,
            thinking_level: None,
            usage: PiUsage::default(),
            stop_reason: PiStopReason::Pending,
            error_message: None,
            diagnostics: Vec::new(),
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp,
            duration_ms: None,
            first_token_ms: None,
            writing_ms: None,
            writing_tokens: None,
            responses_timing: Vec::new(),
            reasoning_deadline_ms: None,
        },
    ))?)
}

// Keep the original persisted checkpoint kind for existing sessions.
pub(crate) const SERVER_COMPACTION_STOP_REASON: &str = "vanora_codex_server_compaction_checkpoint";

/// Local summary checkpoints are persisted as internal assistant envelopes,
/// not provider responses. Keeping their reason distinct lets the transcript
/// statistics reader include summary usage without counting checkpoint text as
/// a model response.
pub(crate) const COMPACTION_CHECKPOINT_STOP_REASON: &str = "vanora_compaction_checkpoint";

/// Internal storage envelope for an opaque server replay item persisted inside
/// the append-only transcript. This is not an assistant response and must
/// never be projected as ordinary conversation. The provider and model identity
/// prevent replaying this item in a different model context.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerCompactionCheckpoint {
    pub version: u8,
    pub provider: String,
    pub api: String,
    pub model: String,
    pub compaction_item: Value,
    pub retained_messages: usize,
    /// Exact append-only history boundary for the retained suffix. A count
    /// alone could replay older raw messages that were absent from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_source_start: Option<usize>,
    pub tokens_before: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// Blocks emitted before inline compaction in this same response. They remain
    /// in history, but the opaque checkpoint already covers their context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preceding_assistant_blocks: Option<usize>,
    /// Clock items can straddle a checkpoint without an intervening content block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preceding_timing_items: Option<usize>,
    /// The server's output-token count is the best available estimate for
    /// the opaque compacted state when projecting the next request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacted_tokens: Option<u64>,
    /// Usage reported for the provider-side compaction call. This is separate
    /// from the following assistant turn's usage and is counted in session
    /// statistics when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderUsage>,
}

pub(crate) fn server_compaction_checkpoint_message(
    checkpoint: &ServerCompactionCheckpoint,
) -> std::result::Result<Message, serde_json::Error> {
    Ok(Message::Assistant {
        text: String::new(),
        tool_calls: Vec::new(),
        usage: None,
        stop_reason: Some(SERVER_COMPACTION_STOP_REASON.to_owned()),
        response_id: Some(serde_json::to_string(checkpoint)?),
        replay: None,
    })
}

pub(crate) fn server_compaction_checkpoint(
    message: &Message,
) -> Option<ServerCompactionCheckpoint> {
    let Message::Assistant {
        text,
        tool_calls,
        usage,
        stop_reason: Some(stop_reason),
        response_id: Some(response_id),
        replay,
    } = message
    else {
        return None;
    };
    if stop_reason != SERVER_COMPACTION_STOP_REASON
        || !text.is_empty()
        || !tool_calls.is_empty()
        || usage.is_some()
        || replay.is_some()
    {
        return None;
    }

    let checkpoint = serde_json::from_str::<ServerCompactionCheckpoint>(response_id).ok()?;
    (checkpoint.version == 1
        && !checkpoint.provider.is_empty()
        && !checkpoint.api.is_empty()
        && !checkpoint.model.is_empty()
        && (checkpoint.retained_messages == 0 || checkpoint.retained_source_start.is_some())
        && is_server_compaction_item(&checkpoint.compaction_item))
    .then_some(checkpoint)
}

pub(crate) fn is_server_compaction_item(item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("compaction") => item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|content| !content.is_empty()),
        Some("vanora_checkpoint") => {
            item.get("summary")
                .and_then(Value::as_str)
                .is_some_and(|summary| !summary.is_empty())
                || item
                    .get("opaquePayload")
                    .is_some_and(|payload| !payload.is_null())
        }
        _ => false,
    }
}

/// Structured conversation record shaped like pi-ai's persisted `Message` union.
///
/// `Message` above remains the agent loop's compatibility representation, with
/// optional rich replay records for assistant and tool-result data. Provider
/// adapters can migrate to this type without flattening multimodal or
/// provider-specific replay data.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "role")]
#[allow(clippy::large_enum_variant)]
pub(crate) enum PiMessage {
    #[serde(rename = "system")]
    System(PiSystemMessage),
    #[serde(rename = "user")]
    User(PiUserMessage),
    #[serde(rename = "assistant")]
    Assistant(PiAssistantMessage),
    #[serde(rename = "toolResult")]
    ToolResult(PiToolResultMessage),
}

/// An instruction message. `sections` and tool changes preserve Pi's dynamic
/// system-message semantics for future session replay support.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiSystemMessage {
    pub content: PiSystemContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<IndexMap<String, Option<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_added: Option<Vec<PiToolDefinition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_removed: Option<Vec<PiToolReference>>,
    pub timestamp: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum PiSystemContent {
    Text(String),
    Blocks(Vec<PiSystemContentBlock>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum PiSystemContentBlock {
    Text(PiTextContent),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiUserMessage {
    pub content: PiUserContent,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<crate::protocol::MessageAuthor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_class: Option<crate::protocol::RoomMessageClass>,
}

/// User messages accept either a plain string or ordered text/image blocks.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum PiUserContent {
    Text(String),
    Blocks(Vec<PiInputContent>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum PiInputContent {
    Text(PiTextContent),
    Image(PiImageContent),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiAssistantMessage {
    pub content: Vec<PiAssistantContent>,
    pub api: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    pub usage: PiUsage,
    pub stop_reason: PiStopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<PiAssistantMessageDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<PiDeferredHandle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_turn: Option<bool>,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// When the first token of the response arrived, in milliseconds after the request was sent.
    /// Older sessions have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    /// Active streamed writing time in milliseconds, excluding prefill wait, initial buffered
    /// bursts, inter-block server/thinking pauses, and post-token teardown or compaction.
    /// `Some(0)` marks a response whose stream was too short or unstreamed to time so readers do
    /// not fall back to `duration_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writing_ms: Option<u64>,
    /// Output tokens generated across `writing_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writing_tokens: Option<u64>,
    /// Hosted Responses items paired with the number of preceding assistant blocks.
    /// These carry the model's clock across tool calls without exposing local tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub responses_timing: Vec<(usize, Value)>,
    /// The last cutoff reported by Responses or supplied by the Codex client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_deadline_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum PiAssistantContent {
    Text(PiTextContent),
    Thinking(PiThinkingContent),
    ToolCall(PiToolCall),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiAssistantMessageDiagnostic {
    #[serde(rename = "type")]
    pub r#type: String,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PiDiagnosticErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Map<String, Value>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiDiagnosticErrorInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiDeferredHandle {
    pub provider: String,
    pub model_id: String,
    pub api: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiTextContent {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiThinkingContent {
    pub thinking: String,
    /// Opaque provider payload required by some APIs to replay reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    /// True when the provider returned an encrypted/redacted thinking block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiImageContent {
    /// Base64 encoded data, matching pi-ai's inline image representation.
    pub data: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiToolCall {
    pub id: String,
    pub name: String,
    /// Invalid provider text belongs in `arguments_error`; Pi stores a valid
    /// tool-call argument object here.
    pub arguments: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PiStopReason {
    Pending,
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
    Steered,
    Deferred,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Missing counters are kept distinct from explicitly reported zeroes across replay.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_read_unreported: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_write_unreported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    pub total_tokens: u64,
    pub cost: PiUsageCost,
}

impl From<&crate::runtime::ProviderUsage> for PiUsage {
    fn from(usage: &crate::runtime::ProviderUsage) -> Self {
        let cost = usage.cost.clone().unwrap_or_default();
        Self {
            input: usage.input_tokens,
            output: usage.output_tokens,
            cache_read: usage.cache_read_tokens,
            cache_write: usage.cache_write_tokens,
            cache_read_unreported: usage.cache_read_unreported,
            cache_write_unreported: usage.cache_write_unreported,
            cache_write_1h: usage.cache_write_1h_tokens,
            reasoning: usage.reasoning_tokens,
            total_tokens: usage.total_tokens,
            cost: PiUsageCost {
                input: cost.input,
                output: cost.output,
                cache_read: cost.cache_read,
                cache_write: cost.cache_write,
                total: cost.total,
                total_from_provider: cost.total_from_provider,
            },
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiUsageCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_from_provider: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiToolResultMessage {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<PiInputContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<PiUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_calls: Option<PiNestedToolCalls>,
    pub is_error: bool,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Bounded metadata about tools called by another tool. Results stay out of
/// this record, matching Pi's session representation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiNestedToolCalls {
    pub calls: Vec<PiNestedToolCallRecord>,
    pub complete: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiNestedToolCallRecord {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_bytes: Option<u64>,
    pub status: PiNestedToolCallStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PiNestedToolCallStatus {
    Ok,
    Error,
    Unfinished,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiToolReference {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
    /// Provider-supplied argument text could not be parsed as a JSON object.
    /// This is runtime-only metadata and must not change the persisted schema.
    #[serde(default, skip_serializing)]
    pub arguments_error: Option<String>,
}

impl ToolCall {
    pub(crate) fn arguments_error_message(&self) -> Option<String> {
        self.arguments_error
            .as_ref()
            .map(|error| format!("Invalid arguments for tool \"{}\": {error}", self.name))
    }
}

/// A missing payload is legal for argument-free tools. Keep it distinct from an
/// explicit `{}` for the bridge, which always needs a target and its arguments.
pub(crate) const MISSING_BRIDGE_ARGUMENTS: &str = "No tool_call argument payload received";

pub(crate) fn missing_tool_arguments(name: &str) -> (Value, Option<String>) {
    (
        Value::Object(Map::new()),
        (name == "tool_call").then(|| MISSING_BRIDGE_ARGUMENTS.to_owned()),
    )
}

/// Parse a finished provider tool-call argument string using Pi's complete
/// argument semantics: repair malformed JSON string escapes, require an object,
/// and retain diagnostics instead of discarding the call.
pub(crate) fn parse_tool_call_arguments(name: &str, raw: &str) -> (Value, Option<String>) {
    if raw.trim().is_empty() {
        return missing_tool_arguments(name);
    }

    let parsed = match serde_json::from_str::<Value>(raw) {
        Ok(value) => Ok(value),
        Err(original_error) => {
            let repaired = repair_json_strings(raw);
            if repaired == raw {
                Err(original_error)
            } else {
                serde_json::from_str::<Value>(&repaired)
            }
        }
    };

    match parsed {
        Ok(arguments) => match tool_arguments_error(&arguments) {
            None => (arguments, None),
            Some(error) => invalid_tool_call_arguments(&error, raw),
        },
        Err(error) => invalid_tool_call_arguments(&error.to_string(), raw),
    }
}

/// Levels that tool arguments may be nested. The session file, the Durable
/// store and the messages to clients wrap them in more JSON, and serde_json
/// refuses to read a text of more than 127 levels.
const MAX_ARGUMENT_LEVELS: usize = 64;

/// Why a decoded payload cannot be used as tool arguments.
fn tool_arguments_error(arguments: &Value) -> Option<String> {
    if !arguments.is_object() {
        return Some("Tool arguments must be a JSON object".to_owned());
    }
    nested_deeper_than(arguments, MAX_ARGUMENT_LEVELS).then(|| {
        format!("Tool arguments must not be nested more than {MAX_ARGUMENT_LEVELS} levels deep")
    })
}

fn nested_deeper_than(value: &Value, levels: usize) -> bool {
    match value {
        Value::Array(items) => {
            levels == 0
                || items
                    .iter()
                    .any(|item| nested_deeper_than(item, levels - 1))
        }
        Value::Object(fields) => {
            levels == 0
                || fields
                    .values()
                    .any(|field| nested_deeper_than(field, levels - 1))
        }
        _ => false,
    }
}

/// Incremental preview of one provider's streamed tool arguments.
///
/// Pi exposes the parsed object prefix while a tool-call block is still open,
/// then parses the complete text once the block ends. Keep the raw text private
/// to the adapter and retain the same distinction between `partial()` and
/// `finish()` so an interrupted call keeps its useful JSON prefix.
#[derive(Default)]
pub(crate) struct ToolCallArgumentsStream {
    text: String,
    parser: StreamingJsonParser,
}

impl ToolCallArgumentsStream {
    pub(crate) fn append(&mut self, delta: &str) {
        self.text.push_str(delta);
        self.parser.append(delta);
    }

    pub(crate) fn partial(&self) -> Value {
        match self.parser.snapshot() {
            Some(Value::Object(object)) => Value::Object(object),
            _ => Value::Object(Map::new()),
        }
    }

    pub(crate) fn finish(&self, name: &str) -> (Value, Option<String>) {
        parse_tool_call_arguments(name, &self.text)
    }
}

#[derive(Clone)]
enum StreamJsonSlot {
    Root,
    Member(String),
    Element(usize),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum StreamJsonPhase {
    Key,
    Colon,
    Value,
    Comma,
}

struct StreamJsonFrame {
    value: Value,
    slot: Option<StreamJsonSlot>,
    key: Option<String>,
    phase: StreamJsonPhase,
}

#[derive(Clone)]
enum StreamJsonStringTarget {
    Key,
    Value(Option<StreamJsonSlot>),
}

struct StreamJsonString {
    target: StreamJsonStringTarget,
    value: String,
    escape: String,
    high_surrogate: Option<u16>,
}

#[derive(Default)]
struct StreamingJsonParser {
    root: Option<Value>,
    done: bool,
    stack: Vec<StreamJsonFrame>,
    string: Option<StreamJsonString>,
    scalar: String,
    scalar_slot: Option<StreamJsonSlot>,
}

impl StreamingJsonParser {
    fn append(&mut self, text: &str) {
        for character in text.chars() {
            if self.done {
                break;
            }
            if self.string.is_some() {
                self.read_string_character(character);
            } else if !self.scalar.is_empty() {
                if is_stream_json_delimiter(character) {
                    self.end_scalar();
                    if !self.done {
                        self.structural(character);
                    }
                } else {
                    self.scalar.push(character);
                }
            } else {
                self.structural(character);
            }
        }
    }

    fn snapshot(&self) -> Option<Value> {
        let pending = self.pending_value();
        if self.stack.is_empty() {
            return pending
                .filter(|(slot, _)| matches!(slot, StreamJsonSlot::Root))
                .map(|(_, value)| value)
                .or_else(|| self.root.clone());
        }

        let mut child = None;
        let mut child_slot = None;
        for (index, frame) in self.stack.iter().enumerate().rev() {
            let mut copy = frame.value.clone();
            if index == self.stack.len() - 1
                && let Some((slot, value)) = pending.clone()
            {
                set_stream_json_slot(&mut copy, slot, value);
            }
            if let (Some(child_value), Some(slot)) = (child, child_slot.take()) {
                set_stream_json_slot(&mut copy, slot, child_value);
            }
            child = Some(copy);
            child_slot = frame.slot.clone();
        }
        if matches!(child_slot, Some(StreamJsonSlot::Root)) {
            child
        } else {
            self.root.clone()
        }
    }

    fn pending_scalar(&self) -> Option<(StreamJsonSlot, Value)> {
        let slot = self.scalar_slot.clone()?;
        if self.scalar.encode_utf16().count() > 64 {
            return None;
        }
        pending_stream_json_scalar(&self.scalar).map(|value| (slot, value))
    }

    fn pending_value(&self) -> Option<(StreamJsonSlot, Value)> {
        if let Some(string) = self.string.as_ref()
            && let StreamJsonStringTarget::Value(Some(slot)) = &string.target
        {
            return Some((slot.clone(), Value::String(string.value.clone())));
        }
        self.pending_scalar()
    }

    fn structural(&mut self, character: char) {
        match character {
            ' ' | '\t' | '\n' | '\r' => {}
            '"' => self.start_string(),
            '{' => self.open_container(Value::Object(Map::new()), StreamJsonPhase::Key),
            '[' => self.open_container(Value::Array(Vec::new()), StreamJsonPhase::Value),
            '}' | ']' => self.close_container(),
            ':' => {
                if let Some(frame) = self.stack.last_mut()
                    && frame.value.is_object()
                    && frame.phase == StreamJsonPhase::Colon
                {
                    frame.phase = StreamJsonPhase::Value;
                }
            }
            ',' => {
                if let Some(frame) = self.stack.last_mut() {
                    frame.phase = if frame.value.is_array() {
                        StreamJsonPhase::Value
                    } else {
                        StreamJsonPhase::Key
                    };
                }
            }
            other => {
                self.scalar.push(other);
                self.scalar_slot = self.value_slot();
            }
        }
    }

    fn value_slot(&self) -> Option<StreamJsonSlot> {
        let Some(frame) = self.stack.last() else {
            return self.root.is_none().then_some(StreamJsonSlot::Root);
        };
        if let Some(array) = frame.value.as_array() {
            return Some(StreamJsonSlot::Element(array.len()));
        }
        (matches!(frame.phase, StreamJsonPhase::Value | StreamJsonPhase::Colon))
            .then(|| frame.key.clone().map(StreamJsonSlot::Member))
            .flatten()
    }

    fn start_string(&mut self) {
        let is_key = self.stack.last().is_some_and(|frame| {
            frame.value.is_object()
                && matches!(frame.phase, StreamJsonPhase::Key | StreamJsonPhase::Comma)
        });
        let target = if is_key {
            StreamJsonStringTarget::Key
        } else {
            let slot = self.value_slot();
            self.place(slot.clone(), Value::String(String::new()));
            StreamJsonStringTarget::Value(slot)
        };
        self.string = Some(StreamJsonString {
            target,
            value: String::new(),
            escape: String::new(),
            high_surrogate: None,
        });
    }

    fn read_string_character(&mut self, character: char) {
        let Some(mut string) = self.string.take() else {
            return;
        };
        let mut read_normally = true;
        if string.escape == "\\" {
            if let Some(decoded) = stream_json_simple_escape(character) {
                string.escape.clear();
                flush_stream_json_surrogate(&mut string);
                string.value.push(decoded);
                read_normally = false;
            } else if character == 'u' {
                string.escape.push('u');
                read_normally = false;
            } else {
                string.escape.clear();
                flush_stream_json_surrogate(&mut string);
                string.value.push('\\');
            }
        } else if string.escape.starts_with("\\u") {
            if character.is_ascii_hexdigit() {
                string.escape.push(character);
                if string.escape.len() == 6 {
                    let unit = u16::from_str_radix(&string.escape[2..], 16).unwrap_or_default();
                    string.escape.clear();
                    append_stream_json_utf16(&mut string, unit);
                    read_normally = false;
                } else {
                    read_normally = false;
                }
            } else {
                let literal = std::mem::take(&mut string.escape);
                flush_stream_json_surrogate(&mut string);
                string.value.push_str(&literal);
            }
        }

        if read_normally {
            if character == '"' {
                self.end_string(string);
                return;
            }
            if character == '\\' {
                string.escape.push('\\');
            } else {
                flush_stream_json_surrogate(&mut string);
                string.value.push(character);
            }
        }

        self.string = Some(string);
    }

    fn end_string(&mut self, mut string: StreamJsonString) {
        flush_stream_json_surrogate(&mut string);
        match string.target {
            StreamJsonStringTarget::Key => {
                if let Some(frame) = self.stack.last_mut() {
                    frame.key = Some(string.value);
                    frame.phase = StreamJsonPhase::Colon;
                }
            }
            StreamJsonStringTarget::Value(slot) => {
                self.place(slot, Value::String(string.value));
                self.value_ended();
            }
        }
    }

    fn open_container(&mut self, value: Value, phase: StreamJsonPhase) {
        // A complete call is refused, and an interrupted one is kept up to here.
        if self.stack.len() == MAX_ARGUMENT_LEVELS {
            self.done = true;
            return;
        }
        let slot = self.value_slot();
        self.place(slot.clone(), value.clone());
        self.stack.push(StreamJsonFrame {
            value,
            slot,
            key: None,
            phase,
        });
    }

    fn close_container(&mut self) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        self.place(frame.slot, frame.value);
        self.value_ended();
    }

    fn end_scalar(&mut self) {
        let scalar = std::mem::take(&mut self.scalar);
        let slot = self.scalar_slot.take();
        if let Some(value) = complete_stream_json_scalar(&scalar) {
            self.place(slot, value);
        }
        self.value_ended();
    }

    fn value_ended(&mut self) {
        if let Some(frame) = self.stack.last_mut() {
            frame.phase = StreamJsonPhase::Comma;
        } else if self.root.is_some() {
            self.done = true;
        }
    }

    fn place(&mut self, slot: Option<StreamJsonSlot>, value: Value) {
        let Some(slot) = slot else {
            return;
        };
        match slot {
            StreamJsonSlot::Root => self.root = Some(value),
            StreamJsonSlot::Member(key) => {
                if let Some(object) = self
                    .stack
                    .last_mut()
                    .and_then(|frame| frame.value.as_object_mut())
                {
                    object.insert(key, value);
                }
            }
            StreamJsonSlot::Element(index) => {
                if let Some(array) = self
                    .stack
                    .last_mut()
                    .and_then(|frame| frame.value.as_array_mut())
                {
                    if index == array.len() {
                        array.push(value);
                    } else if index < array.len() {
                        array[index] = value;
                    }
                }
            }
        }
    }
}

fn set_stream_json_slot(container: &mut Value, slot: StreamJsonSlot, value: Value) {
    match slot {
        StreamJsonSlot::Root => *container = value,
        StreamJsonSlot::Member(key) => {
            if let Some(object) = container.as_object_mut() {
                object.insert(key, value);
            }
        }
        StreamJsonSlot::Element(index) => {
            if let Some(array) = container.as_array_mut() {
                if index == array.len() {
                    array.push(value);
                } else if index < array.len() {
                    array[index] = value;
                }
            }
        }
    }
}

fn is_stream_json_delimiter(character: char) -> bool {
    matches!(
        character,
        ' ' | '\t' | '\n' | '\r' | ',' | ':' | '{' | '}' | '[' | ']' | '"'
    )
}

fn stream_json_simple_escape(character: char) -> Option<char> {
    match character {
        '"' => Some('"'),
        '\\' => Some('\\'),
        '/' => Some('/'),
        'b' => Some('\u{0008}'),
        'f' => Some('\u{000c}'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        _ => None,
    }
}

fn append_stream_json_utf16(string: &mut StreamJsonString, unit: u16) {
    if (0xd800..=0xdbff).contains(&unit) {
        flush_stream_json_surrogate(string);
        string.high_surrogate = Some(unit);
    } else if (0xdc00..=0xdfff).contains(&unit) {
        if let Some(high) = string.high_surrogate.take() {
            let scalar = 0x1_0000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00);
            string
                .value
                .push(char::from_u32(scalar).unwrap_or('\u{fffd}'));
        } else {
            string.value.push('\u{fffd}');
        }
    } else {
        flush_stream_json_surrogate(string);
        string
            .value
            .push(char::from_u32(u32::from(unit)).unwrap_or('\u{fffd}'));
    }
}

fn flush_stream_json_surrogate(string: &mut StreamJsonString) {
    if string.high_surrogate.take().is_some() {
        // Rust strings cannot represent an unpaired UTF-16 surrogate.
        string.value.push('\u{fffd}');
    }
}

fn complete_stream_json_scalar(token: &str) -> Option<Value> {
    match token {
        "true" => Some(Value::Bool(true)),
        "false" => Some(Value::Bool(false)),
        "null" => Some(Value::Null),
        _ => serde_json::from_str::<Value>(token)
            .ok()
            .filter(Value::is_number),
    }
}

fn pending_stream_json_scalar(token: &str) -> Option<Value> {
    for (literal, value) in [
        ("true", Value::Bool(true)),
        ("false", Value::Bool(false)),
        ("null", Value::Null),
    ] {
        if literal.starts_with(token) {
            return Some(value);
        }
    }
    if let Some(value) = complete_stream_json_scalar(token) {
        return Some(value);
    }
    let exponent = token.find(['e', 'E'])?;
    let (mantissa, exponent) = token.split_at(exponent);
    if matches!(exponent.get(1..), Some("" | "+" | "-")) {
        return serde_json::from_str::<Value>(mantissa)
            .ok()
            .filter(Value::is_number);
    }
    None
}

/// Validate already-decoded provider arguments against Pi's object-only tool
/// argument contract.
pub(crate) fn normalize_tool_call_arguments(value: Value) -> (Value, Option<String>) {
    match tool_arguments_error(&value) {
        None => (value, None),
        Some(error) => invalid_tool_call_arguments(&error, &value.to_string()),
    }
}

fn invalid_tool_call_arguments(message: &str, raw: &str) -> (Value, Option<String>) {
    (
        Value::Object(Map::new()),
        Some(format!("{message}\n\nReceived arguments:\n{raw}")),
    )
}

/// Match Pi's repair of malformed string literals: escape raw control
/// characters and preserve invalid backslashes as literal text.
fn repair_json_strings(raw: &str) -> String {
    const VALID_ESCAPES: &str = "\"\\/bfnrt";

    fn is_hex(value: char) -> bool {
        value.is_ascii_hexdigit()
    }

    let chars = raw.chars().collect::<Vec<_>>();
    let mut repaired = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut index = 0;
    while index < chars.len() {
        let character = chars[index];
        if !in_string {
            repaired.push(character);
            if character == '"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        match character {
            '"' => {
                repaired.push(character);
                in_string = false;
            }
            '\\' => {
                let Some(next) = chars.get(index + 1).copied() else {
                    repaired.push_str("\\\\");
                    index += 1;
                    continue;
                };
                if next == 'u'
                    && chars.get(index + 2..index + 6).is_some_and(|digits| {
                        digits.len() == 4 && digits.iter().all(|digit| is_hex(*digit))
                    })
                {
                    repaired.push('\\');
                    repaired.push('u');
                    for digit in &chars[index + 2..index + 6] {
                        repaired.push(*digit);
                    }
                    index += 6;
                    continue;
                }
                if VALID_ESCAPES.contains(next) {
                    repaired.push('\\');
                    repaired.push(next);
                    index += 1;
                } else {
                    repaired.push_str("\\\\");
                }
            }
            control if (control as u32) <= 0x1f => match control {
                '\u{8}' => repaired.push_str("\\b"),
                '\u{c}' => repaired.push_str("\\f"),
                '\n' => repaired.push_str("\\n"),
                '\r' => repaired.push_str("\\r"),
                '\t' => repaired.push_str("\\t"),
                other => repaired.push_str(&format!("\\u{:04x}", other as u32)),
            },
            other => repaired.push(other),
        }
        index += 1;
    }
    repaired
}

#[derive(Clone, Debug)]
pub(crate) struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub constrained_sampling: Option<crate::runtime::ConstrainedSampling>,
    /// Per-tool scheduler metadata. Pi treats any sequential call in a batch
    /// as a request to run the entire batch sequentially; a parallel setting
    /// does not override a globally sequential configuration.
    pub execution_mode: Option<ToolExecutionMode>,
}

#[derive(Debug)]
pub(crate) struct ResponsesCompactionOutput {
    pub item: Value,
    pub preceding_assistant_blocks: usize,
    pub preceding_timing_items: usize,
}

/// Complete provider output in both Pi's ordered assistant-content form and
/// the older text/tool-call projections consumed by the current agent loop.
///
/// The legacy fields remain serialized under their original snake_case names.
/// New fields default when reading older records, and empty optional rich
/// output is omitted so legacy-only serialized values keep their prior shape.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Completion {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<ProviderUsage>,
    /// Provider-specific multiplier applied to catalog usage pricing.
    pub cost_multiplier: Option<f64>,
    pub stop_reason: Option<String>,
    pub response_id: Option<String>,
    /// Ordered Pi assistant blocks, preserving text, reasoning, signatures,
    /// and tool calls as returned by the provider.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<PiAssistantContent>,
    /// Model identifier reported by the provider, which can differ from the
    /// requested catalog model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// Provider's unnormalized finish/stop reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    /// Provider response error detail represented in Pi assistant messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Keep the cause of a partial response for retry decisions. Only the
    /// display message belongs in the transcript and provider events.
    #[serde(skip)]
    pub stream_error: Option<anyhow::Error>,
    /// Whether the provider explicitly marked the response as ending the turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_turn: Option<bool>,
    /// Provider-specific reasoning level reported by the response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    /// Diagnostics attached to the provider response, such as gateway rewrites.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<PiAssistantMessageDiagnostic>,
    /// The newest opaque checkpoint returned alongside this response.
    #[serde(skip)]
    pub responses_compaction: Option<ResponsesCompactionOutput>,
    #[serde(skip)]
    pub responses_timing: Vec<(usize, Value)>,
}

impl Completion {
    /// Build Pi's assistant replay record while retaining the legacy
    /// projections used by the agent loop and tools.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn to_pi_assistant_message(
        &self,
        provider: &str,
        api: &str,
        model: &str,
        thinking_level: Option<String>,
        fallback_text: &str,
        timestamp: u64,
        duration_ms: Option<u64>,
    ) -> PiAssistantMessage {
        let text = if self.text.is_empty() {
            fallback_text
        } else {
            &self.text
        };
        let mut content = self.content.clone();
        if content.is_empty() {
            if !text.is_empty() {
                content.push(PiAssistantContent::Text(PiTextContent {
                    text: text.to_owned(),
                    text_signature: None,
                }));
            }
            content.extend(self.tool_calls.iter().map(pi_tool_call_content));
        } else {
            if !text.is_empty()
                && !content.iter().any(|block| {
                    matches!(block, PiAssistantContent::Text(text) if !text.text.is_empty())
                })
            {
                content.push(PiAssistantContent::Text(PiTextContent {
                    text: text.to_owned(),
                    text_signature: None,
                }));
            }
            // Some adapters still expose a legacy tool-call projection while
            // only returning the rich text/thinking blocks. Keep every call in
            // the replay record without disturbing the order already supplied
            // by adapters that emit rich tool-call blocks themselves.
            for call in &self.tool_calls {
                let present = content.iter().any(|block| {
                    matches!(block, PiAssistantContent::ToolCall(existing) if existing.id == call.id)
                });
                if !present {
                    content.push(pi_tool_call_content(call));
                }
            }
        }

        let usage = self.usage.as_ref();
        let cost = usage.and_then(|usage| usage.cost.as_ref());
        PiAssistantMessage {
            content,
            api: api.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            response_model: self.response_model.clone(),
            response_id: self.response_id.clone(),
            provider_thinking_level: self.provider_thinking_level.clone(),
            thinking_level,
            usage: PiUsage {
                input: usage.map_or(0, |usage| usage.input_tokens),
                output: usage.map_or(0, |usage| usage.output_tokens),
                cache_read: usage.map_or(0, |usage| usage.cache_read_tokens),
                cache_write: usage.map_or(0, |usage| usage.cache_write_tokens),
                cache_read_unreported: usage.is_none_or(|u| u.cache_read_unreported),
                cache_write_unreported: usage.is_none_or(|u| u.cache_write_unreported),
                cache_write_1h: usage.and_then(|usage| usage.cache_write_1h_tokens),
                reasoning: usage.and_then(|usage| usage.reasoning_tokens),
                total_tokens: usage.map_or(0, |usage| {
                    if usage.total_tokens > 0 {
                        usage.total_tokens
                    } else {
                        usage
                            .input_tokens
                            .saturating_add(usage.output_tokens)
                            .saturating_add(usage.cache_read_tokens)
                            .saturating_add(usage.cache_write_tokens)
                    }
                }),
                cost: PiUsageCost {
                    input: cost.map_or(0.0, |cost| cost.input),
                    output: cost.map_or(0.0, |cost| cost.output),
                    cache_read: cost.map_or(0.0, |cost| cost.cache_read),
                    cache_write: cost.map_or(0.0, |cost| cost.cache_write),
                    total: cost.map_or(0.0, |cost| cost.total),
                    total_from_provider: cost.and_then(|cost| cost.total_from_provider),
                },
            },
            stop_reason: match self.stop_reason.as_deref() {
                Some("stop") => PiStopReason::Stop,
                Some("length") => PiStopReason::Length,
                Some("toolUse") => PiStopReason::ToolUse,
                Some("error") => PiStopReason::Error,
                Some("aborted") => PiStopReason::Aborted,
                Some("steered") => PiStopReason::Steered,
                Some("deferred") => PiStopReason::Deferred,
                _ => PiStopReason::Pending,
            },
            error_message: self.error_message.clone(),
            diagnostics: self.diagnostics.clone(),
            deferred: None,
            raw_stop_reason: self.raw_stop_reason.clone(),
            end_turn: self.end_turn,
            timestamp,
            duration_ms,
            first_token_ms: None,
            writing_ms: None,
            writing_tokens: None,
            responses_timing: self.responses_timing.clone(),
            reasoning_deadline_ms: self
                .responses_timing
                .iter()
                .rev()
                .find_map(|(_, item)| reasoning_deadline_ms(item)),
        }
    }
}

pub(crate) fn reasoning_deadline_ms(item: &Value) -> Option<u64> {
    if item["type"] != "reasoning_deadline" {
        return None;
    }
    let deadline = time::OffsetDateTime::parse(
        item["deadline"].as_str()?,
        &time::format_description::well_known::Rfc3339,
    )
    .ok()?;
    u64::try_from(deadline.unix_timestamp_nanos() / 1_000_000).ok()
}

impl PiAssistantMessage {
    /// Visible text projection used by the current agent loop and frontends.
    pub(crate) fn text_projection(&self) -> String {
        let mut text = String::new();
        for block in &self.content {
            if let PiAssistantContent::Text(block) = block {
                text.push_str(&block.text);
            }
        }
        text
    }

    /// Tool-call projection used by the current executor. The rich ordered
    /// content remains the source of truth for provider replay.
    pub(crate) fn tool_call_projection(&self) -> Vec<ToolCall> {
        self.content
            .iter()
            .filter_map(|block| match block {
                PiAssistantContent::ToolCall(call) => Some(ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input: Value::Object(call.arguments.clone()),
                    arguments_error: call.arguments_error.clone(),
                }),
                PiAssistantContent::Text(_) | PiAssistantContent::Thinking(_) => None,
            })
            .collect()
    }
}

fn pi_tool_call_content(call: &ToolCall) -> PiAssistantContent {
    PiAssistantContent::ToolCall(PiToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.input.as_object().cloned().unwrap_or_default(),
        thought_signature: None,
        namespace: None,
        arguments_error: call.arguments_error.clone(),
    })
}

#[cfg(test)]
mod tests {
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

    use super::{
        RawImageContent, ToolCallArgumentsStream, normalize_raw_images, parse_tool_call_arguments,
        prepare_queued_input, repair_json_strings, user_entry_content,
    };
    use serde_json::json;

    #[test]
    fn json_repair_does_not_reprocess_the_last_unicode_escape_digit() {
        let raw = "{\"text\":\"line\n\\u0041\"}";
        let repaired = repair_json_strings(raw);
        let parsed: serde_json::Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed["text"], "line\nA");
    }

    #[test]
    fn deeply_nested_tool_arguments_are_refused() {
        let nested =
            |levels: usize| format!("{}1{}", r#"{"a":"#.repeat(levels), "}".repeat(levels));
        let (arguments, error) = parse_tool_call_arguments("lookup", &nested(64));
        assert_eq!(
            (arguments.to_string(), error),
            (nested(64), None),
            "ordinary arguments pass"
        );
        // serde_json reads up to 127 levels itself.
        for levels in [65, 127, 1000] {
            let raw = nested(levels);
            let mut stream = ToolCallArgumentsStream::default();
            stream.append(&raw);
            let (arguments, error) = stream.finish("lookup");
            assert_eq!(arguments, json!({}));
            assert!(error.is_some_and(|error| error.contains(&raw)));
            // An interrupted call keeps the part that is not too deep.
            assert_eq!(stream.partial().to_string().matches('{').count(), 64);
        }
    }

    #[test]
    fn persisted_user_variants_share_one_decoder() {
        let plain_entry = json!({"type": "user", "payload": "hello"});
        let plain = user_entry_content(&plain_entry).unwrap();
        assert_eq!(plain.text, Some("hello"));
        assert!(plain.images.is_empty());
        assert!(!plain.rpc_bash);

        let timed_entry = json!({
            "type": "user_at",
            "payload": {"text": "hello", "timestamp": 42}
        });
        let timed = user_entry_content(&timed_entry).unwrap();
        assert_eq!(timed.text, Some("hello"));

        let images = json!([{"type": "image", "data": "AA==", "mimeType": "image/png"}]);
        let with_images_entry = json!({
            "type": "user_with_images",
            "payload": {"text": "look", "images": images}
        });
        let with_images = user_entry_content(&with_images_entry).unwrap();
        assert_eq!(with_images.text, Some("look"));
        assert_eq!(with_images.images.len(), 1);

        let assistant_entry = json!({"type": "assistant", "payload": {}});
        assert!(user_entry_content(&assistant_entry).is_none());

        let rpc_entry = json!({
            "type": "user",
            "payload": "Ran `pwd`",
            "vanoraRpcBash": true
        });
        let rpc: super::Message = serde_json::from_value(rpc_entry).unwrap();
        assert!(matches!(rpc, super::Message::User(text) if text == "Ran `pwd`"));
    }

    #[test]
    fn queued_input_keeps_valid_images_within_the_strictest_group_limit() {
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&[0, 64, 128], 1, 1, ExtendedColorType::Rgb8)
            .unwrap();
        let valid = RawImageContent::from_image_bytes(&png).unwrap();
        let expected = normalize_raw_images(std::slice::from_ref(&valid), None).unwrap();
        let encoded_len = expected[0].data.len();
        let mut invalid = RawImageContent::from_image_bytes(b"\xff\xd8\xff").unwrap();
        invalid.limit_normalized_base64_group(encoded_len);
        let mut over_budget = valid.clone();
        over_budget.limit_normalized_base64_group(encoded_len * 2);
        let images = [invalid, valid, over_budget];

        let delivered = prepare_queued_input("Inspect the attachments.".to_owned(), &images, None);

        assert_eq!(delivered.images, expected);
        assert!(delivered.text.starts_with("Inspect the attachments.\n\n"));
        assert!(delivered.text.contains("[Image attachment 1 omitted:"));
        assert!(delivered.text.ends_with(
            "[Image attachment 3 omitted: the normalized images would exceed the combined base64 size limit]"
        ));
        assert!(normalize_raw_images(&images, None).is_err());
    }
}
