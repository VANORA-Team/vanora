//! Protocol records shared by the bridge and channel adapters.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Version of the adapter protocol. The bridge rejects other versions.
pub const PROTOCOL_VERSION: u32 = 1;

/// Stable error codes an adapter may report for an outbound action.
pub mod error_code {
    /// The platform rate limit rejected the action.
    pub const RATE_LIMITED: &str = "rate_limited";
    /// The action is not supported by this platform or chat.
    pub const UNSUPPORTED: &str = "unsupported";
    /// The message can no longer be edited.
    pub const EDIT_WINDOW_EXPIRED: &str = "edit_window_expired";
    /// The bot lacks permission for the chat.
    pub const PERMISSION_DENIED: &str = "permission_denied";
    /// A temporary transport or platform failure.
    pub const TRANSIENT: &str = "transient";
    /// The adapter rejected the record before contacting the platform.
    pub const INVALID_REQUEST: &str = "invalid_request";
    /// The request may have reached the platform but its result is unknown.
    /// Report it as permanent: sending a post again could publish it twice.
    pub const OUTCOME_UNKNOWN: &str = "outcome_unknown";
}

/// A record written by a channel adapter to the bridge.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AdapterRecord {
    Hello(Hello),
    Message(Box<MessageEvent>),
    Action(ActionEvent),
    Notice(AdapterNotice),
    Reply(ActionReply),
}

/// The first record an adapter writes. It declares where it runs and what the
/// platform can do; absent capabilities mean unsupported.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    /// Platform family, for example `matrix`. Only used for diagnostics and
    /// binding keys; the bridge never branches on it.
    pub channel: String,
    /// Adapter instance, unique within one bridge process.
    pub instance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub capabilities: Capabilities,
}

/// Everything the bridge is allowed to assume about a platform.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub text: TextCapability,
    #[serde(default)]
    pub edit: EditCapability,
    #[serde(default)]
    pub streaming: StreamingCapability,
    #[serde(default)]
    pub buttons: ButtonsCapability,
    #[serde(default)]
    pub threads: ThreadsCapability,
    #[serde(default)]
    pub inbound: InboundCapability,
    #[serde(default)]
    pub outbound: OutboundCapability,
    #[serde(default)]
    pub typing: bool,
    #[serde(default)]
    pub reply: bool,
    #[serde(default)]
    pub ephemeral: bool,
    #[serde(default)]
    pub delete: DeleteCapability,
    /// Whether the adapter can send a message after acknowledging an inbound
    /// event. When false, `sync_reply_deadline_ms` bounds the synchronous path.
    #[serde(default = "default_true")]
    pub async_send: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_reply_deadline_ms: Option<u64>,
    #[serde(default)]
    pub addressing: AddressingCapability,
    #[serde(default)]
    pub limits: Limits,
    /// Platform-specific declarations. The bridge ignores unknown keys.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, Value>,
}

/// Text limits and the unit the platform counts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextCapability {
    pub max_len: usize,
    #[serde(default)]
    pub length_unit: LengthUnit,
}

/// The unit a platform uses for its text limit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LengthUnit {
    /// Unicode scalar values.
    #[default]
    Chars,
    /// UTF-16 code units, as used by Telegram.
    Utf16,
    /// UTF-8 bytes.
    Bytes,
}

/// Message editing, including the platform's edit window and pacing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EditCapability {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub min_interval_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
    /// Whether an edit produces another notification for chat members.
    #[serde(default)]
    pub notifies: bool,
}

/// Native streaming support, such as a draft message API.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamingCapability {
    #[serde(default)]
    pub native_draft: bool,
}

/// Inline button support and the platform's callback payload limit.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ButtonsCapability {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub max_rows: usize,
    #[serde(default)]
    pub max_per_row: usize,
    #[serde(default)]
    pub callback_data_max_bytes: usize,
}

/// Thread and topic support.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ThreadsCapability {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub kinds: Vec<ThreadKind>,
    #[serde(default)]
    pub max_depth: u32,
}

/// How a platform represents a thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadKind {
    /// A topic or forum channel.
    Topic,
    /// A reply chain rooted at one message.
    ReplyChain,
}

/// Attachments accepted from platform users.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InboundCapability {
    #[serde(default)]
    pub attachments: AttachmentCapability,
}

/// Attachments the platform can publish.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OutboundCapability {
    #[serde(default)]
    pub attachments: AttachmentCapability,
}

/// Attachment kinds, size limits, and how the adapter hands bytes to the bridge.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AttachmentCapability {
    #[serde(default)]
    pub kinds: Vec<AttachmentKind>,
    #[serde(default)]
    pub max_bytes: u64,
    #[serde(default)]
    pub delivery: Vec<DeliveryMode>,
}

/// A kind of chat attachment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    File,
    Audio,
    Video,
}

/// How attachment bytes reach the bridge.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    /// The adapter writes the bytes below the spool directory and sends a path.
    LocalPath,
    /// The adapter sends base64 bytes in the record.
    Inline,
}

/// Message deletion support.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeleteCapability {
    #[serde(default)]
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
}

/// Message identity guarantees.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AddressingCapability {
    /// Whether `post` returns a message ID that can be edited later.
    #[serde(default = "default_true")]
    pub post_returns_id: bool,
    /// Whether the adapter reports the same `event_id` when the platform
    /// redelivers an event.
    #[serde(default = "default_true")]
    pub stable_event_ids: bool,
}

impl Default for AddressingCapability {
    fn default() -> Self {
        Self {
            post_returns_id: true,
            stable_event_ids: true,
        }
    }
}

/// Per-adapter rate limits the bridge should respect.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    #[serde(default = "one")]
    pub post_per_sec: f64,
    #[serde(default = "one")]
    pub edit_per_sec_per_message: f64,
    #[serde(default = "sixty")]
    pub edit_per_min_per_chat: f64,
    #[serde(default = "thirty")]
    pub global_per_sec: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            post_per_sec: 1.0,
            edit_per_sec_per_message: 1.0,
            edit_per_min_per_chat: 60.0,
            global_per_sec: 30.0,
        }
    }
}

/// A chat, thread, or direct conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatRef {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub kind: ChatKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The kind of conversation a [`ChatRef`] names.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    #[default]
    Unknown,
    Dm,
    Group,
    Channel,
    Thread,
}

/// The platform user who sent a message or pressed a button.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sender {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub is_bot: bool,
    /// A direct chat with this sender, when the adapter can resolve one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dm_chat: Option<ChatRef>,
}

/// An inbound chat message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageEvent {
    /// Stable across platform redelivery.
    pub event_id: String,
    pub chat: ChatRef,
    pub sender: Sender,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub mention: bool,
    #[serde(default)]
    pub timestamp_ms: i64,
    /// Capabilities that apply only to this chat, when they differ from the
    /// instance declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_capabilities: Option<Capabilities>,
}

/// One attachment received from a platform user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attachment {
    pub kind: AttachmentKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    pub size: u64,
    /// A path below the bridge spool directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// Base64 bytes when the adapter declared inline delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// A button press delivered by the platform.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionEvent {
    pub event_id: String,
    pub action_id: String,
    pub chat: ChatRef,
    pub sender: Sender,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub value: String,
    #[serde(default)]
    pub timestamp_ms: i64,
}

/// Adapter diagnostics. The bridge logs these and may surface them in chat.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdapterNotice {
    #[serde(default)]
    pub level: NoticeLevel,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ChatRef>,
}

/// Severity of an [`AdapterNotice`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    #[default]
    Info,
    Warn,
    Error,
}

/// A record written by the bridge to an adapter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BridgeRecord {
    HelloOk(HelloOk),
    Post(Box<PostAction>),
    Edit(Box<EditAction>),
    Delete(DeleteAction),
    Typing(TypingAction),
    AnswerAction(AnswerAction),
}

/// The bridge's handshake response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HelloOk {
    pub protocol: u32,
    pub bridge: String,
    /// The bridge can settle entries in the adapter's inbound spool journal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub durable_inbound: bool,
    /// Directory where the adapter may write downloaded attachments.
    pub spool_dir: PathBuf,
    pub locale: String,
    /// Sender IDs on this adapter's instance whose messages the bridge acts
    /// on.
    ///
    /// An adapter may drop messages from other senders before it downloads
    /// their attachments; [`crate::channel::sdk::InboundFilter`] does that. `None`
    /// means the bridge did not say, as older bridges and the setup wizard
    /// do, and the adapter forwards every message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_senders: Option<Vec<String>>,
}

/// Publish a new message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PostAction {
    pub id: String,
    pub chat: ChatRef,
    pub document: Document,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub options: ActionOptions,
}

/// Replace the content of a message the adapter published.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EditAction {
    pub id: String,
    pub chat: ChatRef,
    pub message_id: String,
    pub document: Document,
    #[serde(default)]
    pub options: ActionOptions,
}

/// Remove a message the adapter published.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeleteAction {
    pub id: String,
    pub chat: ChatRef,
    pub message_id: String,
}

/// Show a typing indicator.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TypingAction {
    pub id: String,
    pub chat: ChatRef,
}

/// Acknowledge a button press on the platform.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnswerAction {
    pub id: String,
    pub action_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default)]
    pub alert: bool,
}

/// Platform-neutral message content.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Document {
    /// Canonical CommonMark source. Adapters convert it to their dialect.
    #[serde(default)]
    pub markdown: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buttons: Vec<Vec<Button>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<OutboundAttachment>,
}

/// One button. `value` is an opaque token generated by the bridge and returned
/// unchanged in [`ActionEvent::value`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Button {
    pub text: String,
    pub value: String,
    #[serde(default)]
    pub style: ButtonStyle,
}

/// Visual emphasis requested for a button.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ButtonStyle {
    #[default]
    Default,
    Primary,
    Danger,
}

/// Per-message delivery options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ActionOptions {
    #[serde(default)]
    pub ephemeral: bool,
    #[serde(default)]
    pub silent: bool,
}

/// A file the bridge wants the adapter to publish.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutboundAttachment {
    pub kind: AttachmentKind,
    pub path: PathBuf,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

/// The adapter's result for one outbound action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionReply {
    pub reply_to: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ActionError>,
}

/// A structured failure reported by an adapter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default)]
    pub permanent: bool,
}

impl BridgeRecord {
    /// The correlation ID of an action record.
    pub fn action_id(&self) -> Option<&str> {
        match self {
            Self::Post(action) => Some(&action.id),
            Self::Edit(action) => Some(&action.id),
            Self::Delete(action) => Some(&action.id),
            Self::Typing(action) => Some(&action.id),
            Self::AnswerAction(action) => Some(&action.id),
            Self::HelloOk(_) => None,
        }
    }
}

impl Capabilities {
    /// A text-only declaration with every optional capability absent.
    pub fn minimal(max_len: usize) -> Self {
        Self {
            text: TextCapability {
                max_len,
                length_unit: LengthUnit::Chars,
            },
            edit: EditCapability::default(),
            streaming: StreamingCapability::default(),
            buttons: ButtonsCapability::default(),
            threads: ThreadsCapability::default(),
            inbound: InboundCapability::default(),
            outbound: OutboundCapability::default(),
            typing: false,
            reply: false,
            ephemeral: false,
            delete: DeleteCapability::default(),
            async_send: true,
            sync_reply_deadline_ms: None,
            addressing: AddressingCapability::default(),
            limits: Limits::default(),
            extensions: BTreeMap::new(),
        }
    }

    /// Largest number of buttons a single message may carry.
    pub fn button_capacity(&self) -> usize {
        if !self.buttons.supported {
            return 0;
        }
        self.buttons
            .max_rows
            .saturating_mul(self.buttons.max_per_row)
    }

    /// Whether the platform can receive an attachment of `kind`.
    pub fn accepts_outbound(&self, kind: AttachmentKind) -> bool {
        self.outbound.attachments.kinds.contains(&kind)
    }
}

/// Count text in the unit a platform uses for its limit.
pub fn measure_text(text: &str, unit: LengthUnit) -> usize {
    match unit {
        LengthUnit::Chars => text.chars().count(),
        LengthUnit::Utf16 => text.encode_utf16().count(),
        LengthUnit::Bytes => text.len(),
    }
}

/// Validate the adapter handshake.
pub fn validate_hello(hello: &Hello) -> Result<()> {
    if hello.protocol != PROTOCOL_VERSION {
        bail!(
            "channel protocol version {} is not supported by the bridge (expected {PROTOCOL_VERSION})",
            hello.protocol
        );
    }
    if hello.channel.trim().is_empty() {
        bail!("adapter channel must not be empty");
    }
    if hello.instance.trim().is_empty() {
        bail!("adapter instance must not be empty");
    }
    hello.capabilities.validate()
}

impl Capabilities {
    /// Validate capability declarations that the bridge relies on.
    pub fn validate(&self) -> Result<()> {
        if self.text.max_len == 0 {
            bail!("text.max_len must be positive");
        }
        if self.buttons.supported
            && (self.buttons.max_rows == 0
                || self.buttons.max_per_row == 0
                || self.buttons.callback_data_max_bytes == 0)
        {
            bail!("button limits must be positive when buttons are supported");
        }
        if self.threads.supported && (self.threads.max_depth == 0 || self.threads.kinds.is_empty())
        {
            bail!("thread kinds and depth must be set when threads are supported");
        }
        if !self.async_send && self.sync_reply_deadline_ms.is_none() {
            bail!("sync_reply_deadline_ms is required when async_send is false");
        }
        for (name, value) in [
            ("post_per_sec", self.limits.post_per_sec),
            (
                "edit_per_sec_per_message",
                self.limits.edit_per_sec_per_message,
            ),
            ("edit_per_min_per_chat", self.limits.edit_per_min_per_chat),
            ("global_per_sec", self.limits.global_per_sec),
        ] {
            if !value.is_finite() || value <= 0.0 {
                bail!("limits.{name} must be a positive finite number");
            }
        }
        Ok(())
    }
}

/// Validate one outbound record against the capabilities the adapter declared.
pub fn validate_record(record: &BridgeRecord, capabilities: &Capabilities) -> Result<()> {
    match record {
        BridgeRecord::HelloOk(_) => Ok(()),
        BridgeRecord::Post(action) => {
            if action.id.trim().is_empty() {
                bail!("post action id must not be empty");
            }
            validate_document(&action.document, capabilities)?;
            if action.options.ephemeral && !capabilities.ephemeral {
                bail!("ephemeral messages are not supported by this adapter");
            }
            Ok(())
        }
        BridgeRecord::Edit(action) => {
            if !capabilities.edit.supported {
                bail!("edits are not supported by this adapter");
            }
            if action.id.trim().is_empty() || action.message_id.trim().is_empty() {
                bail!("edit action id and message_id must not be empty");
            }
            validate_document(&action.document, capabilities)?;
            if action.options.ephemeral && !capabilities.ephemeral {
                bail!("ephemeral messages are not supported by this adapter");
            }
            Ok(())
        }
        BridgeRecord::Delete(action) => {
            if !capabilities.delete.supported {
                bail!("deletes are not supported by this adapter");
            }
            if action.id.trim().is_empty() || action.message_id.trim().is_empty() {
                bail!("delete action id and message_id must not be empty");
            }
            Ok(())
        }
        BridgeRecord::Typing(action) => {
            if !capabilities.typing {
                bail!("typing indicators are not supported by this adapter");
            }
            if action.id.trim().is_empty() {
                bail!("typing action id must not be empty");
            }
            Ok(())
        }
        BridgeRecord::AnswerAction(action) => {
            if action.id.trim().is_empty() || action.action_id.trim().is_empty() {
                bail!("answer action id and action_id must not be empty");
            }
            Ok(())
        }
    }
}

fn validate_document(document: &Document, capabilities: &Capabilities) -> Result<()> {
    let units = measure_text(&document.markdown, capabilities.text.length_unit);
    if units > capabilities.text.max_len {
        bail!(
            "document has {units} text units; adapter limit is {}",
            capabilities.text.max_len
        );
    }
    if !document.buttons.is_empty() && !capabilities.buttons.supported {
        bail!("buttons are not supported by this adapter");
    }
    if document.buttons.len() > capabilities.buttons.max_rows {
        bail!(
            "document has {} button rows; adapter limit is {}",
            document.buttons.len(),
            capabilities.buttons.max_rows
        );
    }
    for row in &document.buttons {
        if row.len() > capabilities.buttons.max_per_row {
            bail!(
                "button row has {} entries; adapter limit is {}",
                row.len(),
                capabilities.buttons.max_per_row
            );
        }
        for button in row {
            if button.text.trim().is_empty() {
                bail!("button text must not be empty");
            }
            if button.value.is_empty() {
                bail!("button value must not be empty");
            }
            if button.value.len() > capabilities.buttons.callback_data_max_bytes {
                bail!(
                    "button value is {} bytes; adapter limit is {}",
                    button.value.len(),
                    capabilities.buttons.callback_data_max_bytes
                );
            }
        }
    }
    for attachment in &document.attachments {
        if !capabilities.accepts_outbound(attachment.kind) {
            bail!(
                "adapter does not accept outbound {:?} attachments",
                attachment.kind
            );
        }
        if attachment.path.as_os_str().is_empty() {
            bail!("outbound attachment path must not be empty");
        }
    }
    Ok(())
}

fn default_true() -> bool {
    true
}

fn one() -> f64 {
    1.0
}

fn sixty() -> f64 {
    60.0
}

fn thirty() -> f64 {
    30.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_capabilities() -> Capabilities {
        Capabilities {
            text: TextCapability {
                max_len: 4096,
                length_unit: LengthUnit::Utf16,
            },
            edit: EditCapability {
                supported: true,
                min_interval_ms: 1200,
                max_age_ms: None,
                notifies: false,
            },
            streaming: StreamingCapability {
                native_draft: false,
            },
            buttons: ButtonsCapability {
                supported: true,
                max_rows: 4,
                max_per_row: 3,
                callback_data_max_bytes: 64,
            },
            threads: ThreadsCapability {
                supported: true,
                kinds: vec![ThreadKind::Topic],
                max_depth: 1,
            },
            inbound: InboundCapability::default(),
            outbound: OutboundCapability::default(),
            typing: true,
            reply: true,
            ephemeral: false,
            delete: DeleteCapability {
                supported: true,
                max_age_ms: None,
            },
            async_send: true,
            sync_reply_deadline_ms: None,
            addressing: AddressingCapability::default(),
            limits: Limits::default(),
            extensions: BTreeMap::new(),
        }
    }

    #[test]
    fn absent_capabilities_mean_unsupported() {
        let caps: Capabilities = serde_json::from_value(serde_json::json!({
            "text": { "max_len": 1000 }
        }))
        .expect("parse minimal capabilities");
        assert!(!caps.buttons.supported);
        assert!(!caps.edit.supported);
        assert!(!caps.threads.supported);
        assert!(!caps.typing);
        assert!(caps.async_send);
        assert_eq!(caps.text.length_unit, LengthUnit::Chars);
        assert!(caps.addressing.post_returns_id);
    }

    #[test]
    fn unknown_capability_fields_are_ignored() {
        let caps: Capabilities = serde_json::from_value(serde_json::json!({
            "text": { "max_len": 1000 },
            "future_platform_feature": { "enabled": true }
        }))
        .expect("forward compatible capabilities");
        assert_eq!(caps.text.max_len, 1000);
    }

    #[test]
    fn text_measurement_uses_the_declared_unit() {
        let text = "a😀b";
        assert_eq!(measure_text(text, LengthUnit::Chars), 3);
        assert_eq!(measure_text(text, LengthUnit::Utf16), 4);
        assert_eq!(measure_text(text, LengthUnit::Bytes), 6);
    }

    #[test]
    fn records_round_trip_with_the_type_tag() {
        let hello = Hello {
            protocol: PROTOCOL_VERSION,
            channel: "matrix".into(),
            instance: "matrix-home".into(),
            account: None,
            capabilities: full_capabilities(),
        };
        let value = serde_json::to_value(AdapterRecord::Hello(hello.clone())).expect("serialize");
        assert_eq!(value["type"], "hello");
        let decoded: AdapterRecord = serde_json::from_value(value).expect("deserialize");
        assert_eq!(decoded, AdapterRecord::Hello(hello));
    }

    #[test]
    fn allowed_senders_are_optional_in_both_directions() {
        // An older bridge sends no list: the adapter must not filter.
        let old: HelloOk = serde_json::from_value(serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "bridge": "vanora/0.1.0",
            "spool_dir": "/tmp/spool",
            "locale": "en"
        }))
        .expect("decode an older hello_ok");
        assert_eq!(old.allowed_senders, None);
        assert!(!old.durable_inbound);
        let value = serde_json::to_value(BridgeRecord::HelloOk(old)).expect("serialize");
        assert!(value.get("allowed_senders").is_none(), "{value}");
        assert!(value.get("durable_inbound").is_none(), "{value}");

        // An older adapter ignores the field it does not know.
        let new = HelloOk {
            protocol: PROTOCOL_VERSION,
            durable_inbound: true,
            bridge: "vanora/0.1.0".into(),
            spool_dir: "/tmp/spool".into(),
            locale: "en".into(),
            allowed_senders: Some(vec!["42".into()]),
        };
        let record = BridgeRecord::HelloOk(new.clone());
        let value = serde_json::to_value(record).expect("serialize");
        assert_eq!(value["allowed_senders"], serde_json::json!(["42"]));
        let decoded: BridgeRecord = serde_json::from_value(value).expect("deserialize");
        assert_eq!(decoded, BridgeRecord::HelloOk(new));
    }

    #[test]
    fn hello_rejects_another_protocol_version() {
        let hello = Hello {
            protocol: PROTOCOL_VERSION + 1,
            channel: "matrix".into(),
            instance: "matrix-home".into(),
            account: None,
            capabilities: full_capabilities(),
        };
        let error = validate_hello(&hello).expect_err("version must fail");
        assert!(error.to_string().contains("not supported"));
    }

    #[test]
    fn a_record_cannot_exceed_the_declared_text_limit() {
        let caps = Capabilities {
            text: TextCapability {
                max_len: 3,
                length_unit: LengthUnit::Utf16,
            },
            ..full_capabilities()
        };
        let record = BridgeRecord::Post(Box::new(PostAction {
            id: "action".into(),
            chat: ChatRef {
                id: "chat".into(),
                thread_id: None,
                kind: ChatKind::Dm,
                title: None,
            },
            document: Document {
                markdown: "a😀bc".into(),
                buttons: Vec::new(),
                attachments: Vec::new(),
            },
            reply_to: None,
            options: ActionOptions::default(),
        }));
        let error = validate_record(&record, &caps).expect_err("limit must fail");
        assert!(error.to_string().contains("text units"));
    }

    #[test]
    fn button_values_are_bounded_by_the_adapter_limit() {
        let caps = Capabilities {
            text: TextCapability {
                max_len: 4096,
                length_unit: LengthUnit::Chars,
            },
            buttons: ButtonsCapability {
                supported: true,
                max_rows: 2,
                max_per_row: 2,
                callback_data_max_bytes: 4,
            },
            ..full_capabilities()
        };
        let record = BridgeRecord::Post(Box::new(PostAction {
            id: "action".into(),
            chat: ChatRef {
                id: "chat".into(),
                thread_id: None,
                kind: ChatKind::Dm,
                title: None,
            },
            document: Document {
                markdown: "hello".into(),
                buttons: vec![vec![Button {
                    text: "Allow".into(),
                    value: "too-long".into(),
                    style: ButtonStyle::Default,
                }]],
                attachments: Vec::new(),
            },
            reply_to: None,
            options: ActionOptions::default(),
        }));
        let error = validate_record(&record, &caps).expect_err("button limit must fail");
        assert!(error.to_string().contains("button value"));
    }

    #[test]
    fn capabilities_require_a_deadline_without_async_send() {
        let caps = Capabilities {
            async_send: false,
            ..full_capabilities()
        };
        let error = caps.validate().expect_err("deadline must be required");
        assert!(error.to_string().contains("sync_reply_deadline_ms"));
    }
}
