//! The capability declaration this adapter hands to the bridge.

use std::time::Duration;

use vanora_plugin_sdk::channel::{
    AttachmentCapability, AttachmentKind, ButtonsCapability, Capabilities, DeleteCapability,
    DeliveryMode, EditCapability, Hello, InboundCapability, LengthUnit, OutboundCapability,
    PROTOCOL_VERSION, TextCapability, ThreadKind, ThreadsCapability,
};

use crate::config::FeishuConfig;

/// Markdown bytes the adapter accepts in one document.
///
/// Every document is sent as a card, and Feishu limits the serialized card
/// (`card::CARD_MAX_BYTES`, 30 KiB) rather than the text. JSON escaping, the
/// card structure, buttons, and an answer note all add to the markdown, so the
/// declared limit leaves room for them; a card that still ends up too large is
/// rejected as a permanent `invalid_request`.
pub const TEXT_MAX_BYTES: usize = 20_000;
/// Feishu stops accepting card updates this long after a message is sent.
pub const EDIT_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Largest inbound image the adapter downloads into the spool.
pub const IMAGE_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// Feishu's image upload API rejects files larger than 10 MiB.
pub const OUTBOUND_IMAGE_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Rows of buttons a Feishu card can hold.
pub const BUTTON_ROWS: usize = 6;
/// Buttons per row a Feishu card can hold.
pub const BUTTONS_PER_ROW: usize = 4;
/// Bytes of a button callback value the adapter accepts. Kept well below what
/// Feishu carries so a full set of buttons still fits the card size limit.
pub const BUTTON_VALUE_MAX_BYTES: usize = 256;

/// The hello record for a Feishu adapter instance.
pub fn channel_hello(config: &FeishuConfig) -> Hello {
    Hello {
        protocol: PROTOCOL_VERSION,
        channel: "feishu".into(),
        instance: config.instance.clone(),
        account: Some(config.app_id.clone()),
        capabilities: capabilities(),
    }
}

/// What this adapter supports.
///
/// Unset capabilities are deliberate: Feishu has no typing indicator, no
/// out-of-band replies, and no message deletion through the bot API.
pub fn capabilities() -> Capabilities {
    Capabilities {
        text: TextCapability {
            max_len: TEXT_MAX_BYTES,
            length_unit: LengthUnit::Bytes,
        },
        edit: EditCapability {
            supported: true,
            min_interval_ms: 0,
            max_age_ms: Some(EDIT_MAX_AGE.as_millis() as u64),
            notifies: false,
        },
        streaming: Default::default(),
        buttons: ButtonsCapability {
            supported: true,
            max_rows: BUTTON_ROWS,
            max_per_row: BUTTONS_PER_ROW,
            callback_data_max_bytes: BUTTON_VALUE_MAX_BYTES,
        },
        threads: ThreadsCapability {
            supported: true,
            kinds: vec![ThreadKind::ReplyChain],
            max_depth: 1,
        },
        inbound: InboundCapability {
            attachments: attachments(IMAGE_MAX_BYTES),
        },
        outbound: OutboundCapability {
            attachments: attachments(OUTBOUND_IMAGE_MAX_BYTES),
        },
        typing: false,
        reply: false,
        ephemeral: false,
        delete: DeleteCapability::default(),
        async_send: true,
        sync_reply_deadline_ms: None,
        addressing: Default::default(),
        limits: Default::default(),
        extensions: Default::default(),
    }
}

/// Attachment kinds Feishu exchanges with a bot, as spool files.
fn attachments(max_bytes: u64) -> AttachmentCapability {
    AttachmentCapability {
        kinds: vec![AttachmentKind::Image],
        max_bytes,
        delivery: vec![DeliveryMode::LocalPath],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanora_plugin_sdk::channel::validate_hello;

    fn config() -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_1".into(),
            app_secret: "secret".into(),
            verification_token: None,
            encrypt_key: None,
            listen: "127.0.0.1:8090".parse().expect("address"),
            api_base: "https://open.feishu.cn".into(),
            instance: "feishu".into(),
            bot_open_id: None,
        }
    }

    #[test]
    fn the_hello_record_is_valid_and_identifies_the_adapter() {
        let hello = channel_hello(&config());
        validate_hello(&hello).expect("valid hello");
        assert_eq!(hello.channel, "feishu");
        assert_eq!(hello.instance, "feishu");
        assert_eq!(hello.account.as_deref(), Some("cli_1"));
        assert_eq!(hello.protocol, PROTOCOL_VERSION);

        let mut renamed = config();
        renamed.instance = "lark-eu".into();
        assert_eq!(channel_hello(&renamed).instance, "lark-eu");
    }

    #[test]
    fn declared_capabilities_match_feishu() {
        let capabilities = capabilities();
        assert_eq!(capabilities.text.max_len, TEXT_MAX_BYTES);
        const { assert!(TEXT_MAX_BYTES < crate::card::CARD_MAX_BYTES) };
        assert_eq!(capabilities.text.length_unit, LengthUnit::Bytes);
        assert!(capabilities.edit.supported);
        assert_eq!(capabilities.edit.max_age_ms, Some(14 * 24 * 60 * 60 * 1000));
        assert!(!capabilities.edit.notifies);
        assert!(capabilities.buttons.supported);
        assert_eq!(capabilities.buttons.max_rows, 6);
        assert_eq!(capabilities.buttons.max_per_row, 4);
        assert_eq!(capabilities.buttons.callback_data_max_bytes, 256);
        assert!(capabilities.threads.supported);
        assert_eq!(capabilities.threads.kinds, vec![ThreadKind::ReplyChain]);
        assert_eq!(capabilities.threads.max_depth, 1);
        assert_eq!(
            capabilities.inbound.attachments.kinds,
            vec![AttachmentKind::Image]
        );
        assert_eq!(capabilities.inbound.attachments.max_bytes, 20 * 1024 * 1024);
        assert_eq!(
            capabilities.inbound.attachments.delivery,
            vec![DeliveryMode::LocalPath]
        );
        assert_eq!(
            capabilities.outbound.attachments.max_bytes,
            10 * 1024 * 1024
        );
        assert_eq!(
            capabilities.outbound.attachments.kinds,
            capabilities.inbound.attachments.kinds
        );
        assert!(!capabilities.typing);
        assert!(!capabilities.reply);
        assert!(!capabilities.ephemeral);
        assert!(!capabilities.delete.supported);
        assert!(capabilities.async_send);
        assert!(capabilities.addressing.post_returns_id);
        assert!(capabilities.addressing.stable_event_ids);
    }

    #[test]
    fn a_document_at_the_declared_limits_fits_a_card() {
        use vanora_plugin_sdk::channel::{Button, ButtonStyle, Document};

        let line = format!("{}\n", "a".repeat(79));
        let markdown = line.repeat(TEXT_MAX_BYTES / line.len());
        assert!(markdown.len() <= TEXT_MAX_BYTES);
        let row = (0..BUTTONS_PER_ROW)
            .map(|index| Button {
                text: format!("Choice {index}"),
                value: "v".repeat(BUTTON_VALUE_MAX_BYTES),
                style: ButtonStyle::Default,
            })
            .collect::<Vec<_>>();
        let document = Document {
            markdown,
            buttons: vec![row; BUTTON_ROWS],
            attachments: Vec::new(),
        };
        let card = crate::card::card_with_note(&crate::card::card(&document), "resolved");
        crate::card::encode(&card).expect("a full document fits");
    }
}
