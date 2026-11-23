//! Transport-neutral protocol between the Vanora IM bridge and channel adapters.
//!
//! The bridge never names a chat platform. An adapter process speaks this
//! protocol over its standard input and output, declaring what its platform can
//! do in [`Hello`]. The bridge picks a rendering and delivery strategy from the
//! declared [`Capabilities`] and degrades when a capability is absent.
//!
//! One record occupies one JSON line. Adapter records flow towards the bridge;
//! [`BridgeRecord`] values flow towards the adapter. Every outbound action
//! carries an `id` and receives an [`ActionReply`] with a matching `reply_to`.

pub mod codec;
pub mod protocol;
pub mod sdk;

pub use codec::{MAX_RECORD_BYTES, RecordReader, read_record, write_record};
pub use protocol::{
    ActionError, ActionEvent, ActionOptions, ActionReply, AdapterNotice, AdapterRecord,
    AddressingCapability, AnswerAction, Attachment, AttachmentCapability, AttachmentKind,
    BridgeRecord, Button, ButtonStyle, ButtonsCapability, Capabilities, ChatKind, ChatRef,
    DeleteAction, DeleteCapability, DeliveryMode, Document, EditAction, EditCapability, Hello,
    HelloOk, InboundCapability, LengthUnit, Limits, MessageEvent, NoticeLevel, OutboundAttachment,
    OutboundCapability, PROTOCOL_VERSION, PostAction, Sender, StreamingCapability, TextCapability,
    ThreadKind, ThreadsCapability, TypingAction, error_code, measure_text, validate_hello,
    validate_record,
};
pub use sdk::{AdapterSession, InboundFilter};
