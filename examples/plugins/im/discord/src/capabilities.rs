//! The capability declaration this adapter publishes to the bridge.

use std::collections::BTreeMap;

use vanora_plugin_sdk::channel::{
    AttachmentCapability, AttachmentKind, ButtonsCapability, Capabilities, DeleteCapability,
    DeliveryMode, EditCapability, Hello, InboundCapability, LengthUnit, Limits, OutboundCapability,
    PROTOCOL_VERSION, StreamingCapability, TextCapability, ThreadKind, ThreadsCapability,
    protocol::AddressingCapability,
};

/// Discord counts message text in Unicode scalar values.
pub const TEXT_MAX_CHARS: usize = 2000;
/// Discord drops edits that arrive closer together than roughly this interval.
pub const EDIT_MIN_INTERVAL_MS: u64 = 1200;
/// Discord renders at most five action rows.
pub const BUTTON_ROWS: usize = 5;
/// Discord renders at most five buttons per action row.
pub const BUTTONS_PER_ROW: usize = 5;
/// Discord rejects interaction `custom_id` values above this size.
pub const CALLBACK_MAX_BYTES: usize = 100;
/// Discord's upload limit on a standard guild before boosting.
pub const ATTACHMENT_MAX_BYTES: u64 = 25 * 1024 * 1024;

/// What this adapter can do on Discord.
pub fn capabilities() -> Capabilities {
    Capabilities {
        text: TextCapability {
            max_len: TEXT_MAX_CHARS,
            length_unit: LengthUnit::Chars,
        },
        edit: EditCapability {
            supported: true,
            min_interval_ms: EDIT_MIN_INTERVAL_MS,
            max_age_ms: None,
            notifies: false,
        },
        streaming: StreamingCapability::default(),
        buttons: ButtonsCapability {
            supported: true,
            max_rows: BUTTON_ROWS,
            max_per_row: BUTTONS_PER_ROW,
            callback_data_max_bytes: CALLBACK_MAX_BYTES,
        },
        threads: ThreadsCapability {
            supported: true,
            kinds: vec![ThreadKind::Topic],
            max_depth: 1,
        },
        inbound: InboundCapability {
            attachments: AttachmentCapability {
                kinds: vec![AttachmentKind::Image, AttachmentKind::File],
                max_bytes: ATTACHMENT_MAX_BYTES,
                delivery: vec![DeliveryMode::LocalPath],
            },
        },
        outbound: OutboundCapability {
            attachments: AttachmentCapability {
                kinds: vec![AttachmentKind::Image],
                max_bytes: ATTACHMENT_MAX_BYTES,
                delivery: vec![DeliveryMode::LocalPath],
            },
        },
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

/// The handshake record for one Discord adapter instance.
pub fn hello(instance: &str) -> Hello {
    Hello {
        protocol: PROTOCOL_VERSION,
        channel: "discord".to_owned(),
        instance: instance.to_owned(),
        account: None,
        capabilities: capabilities(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_declaration_passes_protocol_validation() {
        let hello = hello("discord-home");
        vanora_plugin_sdk::channel::validate_hello(&hello).expect("valid hello");
        assert_eq!(hello.channel, "discord");
        assert_eq!(hello.instance, "discord-home");
    }

}
