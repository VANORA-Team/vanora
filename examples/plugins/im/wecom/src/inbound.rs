//! Normalization of decrypted WeCom callback XML into channel records.

use vanora_plugin_sdk::channel::{ChatKind, ChatRef, MessageEvent, Sender};

use crate::xml::Fields;

/// The fields of one decrypted WeCom callback message.
#[derive(Clone, Debug, PartialEq)]
pub struct InboundMessage {
    pub from_user: String,
    pub to_user: String,
    pub create_time: i64,
    pub msg_type: String,
    pub content: String,
    pub media_id: Option<String>,
    pub msg_id: Option<String>,
    pub agent_id: Option<i64>,
}

impl InboundMessage {
    /// Parse the fields the adapter understands. Non-message callbacks, such
    /// as events, still parse but produce no event. Only top-level elements
    /// count, so markup inside the user's text cannot replace a field.
    pub fn parse(xml: &str) -> Option<Self> {
        let fields = Fields::parse(xml)?;
        let from_user = non_empty(&fields, "FromUserName")?;
        let to_user = non_empty(&fields, "ToUserName")?;
        let create_time = fields.get("CreateTime")?.parse().ok()?;
        let msg_type = non_empty(&fields, "MsgType")?;
        Some(Self {
            from_user,
            to_user,
            create_time,
            msg_type,
            content: fields.get("Content").unwrap_or_default().to_owned(),
            media_id: non_empty(&fields, "MediaId"),
            msg_id: non_empty(&fields, "MsgId"),
            agent_id: fields.get("AgentID").and_then(|value| value.parse().ok()),
        })
    }

    /// Convert to a channel message, or `None` when the callback is not a kind
    /// of message the adapter forwards.
    pub fn event(&self) -> Option<MessageEvent> {
        let text = match self.msg_type.as_str() {
            "text" => self.content.clone(),
            "image" => media_hint("image", self.media_id.as_deref()),
            "voice" => media_hint("voice", self.media_id.as_deref()),
            _ => return None,
        };
        Some(MessageEvent {
            event_id: self.event_id(),
            chat: ChatRef {
                id: self.from_user.clone(),
                thread_id: None,
                kind: ChatKind::Dm,
                title: None,
            },
            sender: Sender {
                id: self.from_user.clone(),
                name: None,
                is_bot: false,
                dm_chat: None,
            },
            message_id: self.msg_id.clone(),
            text,
            attachments: Vec::new(),
            reply_to: None,
            mention: false,
            timestamp_ms: self.create_time.saturating_mul(1000),
            chat_capabilities: None,
        })
    }

    fn event_id(&self) -> String {
        self.msg_id
            .clone()
            .unwrap_or_else(|| format!("{}{}", self.from_user, self.create_time))
    }
}

fn non_empty(fields: &Fields, name: &str) -> Option<String> {
    fields
        .get(name)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn media_hint(kind: &str, media_id: Option<&str>) -> String {
    match media_id {
        Some(media_id) => format!("[{kind}] MediaId={media_id}"),
        None => format!("[{kind}]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_xml(msg_id: &str) -> String {
        format!(
            "<xml><ToUserName><![CDATA[corp]]></ToUserName>\
             <FromUserName><![CDATA[user1]]></FromUserName>\
             <CreateTime>1700000000</CreateTime>\
             <MsgType><![CDATA[text]]></MsgType>\
             <Content><![CDATA[hello agent]]></Content>\
             <MsgId>{msg_id}</MsgId><AgentID>7</AgentID></xml>"
        )
    }

    #[test]
    fn normalizes_a_text_message() {
        let message = InboundMessage::parse(&text_xml("123456789")).expect("parse");
        assert_eq!(message.to_user, "corp");
        assert_eq!(message.agent_id, Some(7));
        let event = message.event().expect("event");
        assert_eq!(event.event_id, "123456789");
        assert_eq!(event.message_id.as_deref(), Some("123456789"));
        assert_eq!(event.chat.id, "user1");
        assert_eq!(event.chat.kind, ChatKind::Dm);
        assert_eq!(event.sender.id, "user1");
        assert_eq!(event.text, "hello agent");
        assert_eq!(event.timestamp_ms, 1_700_000_000_000);
        assert!(event.attachments.is_empty());
        assert!(!event.mention);
    }

    #[test]
    fn event_id_falls_back_to_the_sender_and_time() {
        let xml = "<xml><ToUserName><![CDATA[corp]]></ToUserName>\
                   <FromUserName><![CDATA[user1]]></FromUserName>\
                   <CreateTime>1700000000</CreateTime>\
                   <MsgType><![CDATA[text]]></MsgType>\
                   <Content><![CDATA[hi]]></Content></xml>";
        let event = InboundMessage::parse(xml)
            .expect("parse")
            .event()
            .expect("event");
        assert_eq!(event.event_id, "user11700000000");
        assert_eq!(event.message_id, None);
    }

    #[test]
    fn media_messages_carry_a_text_hint_instead_of_attachments() {
        let xml = "<xml><ToUserName><![CDATA[corp]]></ToUserName>\
                   <FromUserName><![CDATA[user1]]></FromUserName>\
                   <CreateTime>1700000000</CreateTime>\
                   <MsgType><![CDATA[image]]></MsgType>\
                   <MediaId><![CDATA[media-123]]></MediaId>\
                   <MsgId>987</MsgId></xml>";
        let event = InboundMessage::parse(xml)
            .expect("parse")
            .event()
            .expect("event");
        assert!(!event.text.is_empty(), "a media message carries a hint");
        assert!(event.attachments.is_empty());
    }

    #[test]
    fn user_text_cannot_override_message_fields() {
        let content = "<MsgId>1</MsgId><AgentID>9</AgentID></Content>]]><MsgId>2</MsgId>";
        // `]]>` cannot sit inside one CDATA section, so it arrives split.
        let escaped = content.replace("]]>", "]]]]><![CDATA[>");
        let xml = format!(
            "<xml><ToUserName><![CDATA[corp]]></ToUserName>\
             <FromUserName><![CDATA[user1]]></FromUserName>\
             <CreateTime>1700000000</CreateTime>\
             <MsgType><![CDATA[text]]></MsgType>\
             <Content><![CDATA[{escaped}]]></Content>\
             <MsgId>123456789</MsgId><AgentID>7</AgentID></xml>"
        );
        let message = InboundMessage::parse(&xml).expect("parse");
        assert_eq!(message.agent_id, Some(7));
        let event = message.event().expect("event");
        assert_eq!(event.event_id, "123456789");
        assert_eq!(event.message_id.as_deref(), Some("123456789"));
        assert_eq!(event.text, content);
    }

    #[test]
    fn non_message_callbacks_are_ignored() {
        let xml = "<xml><ToUserName><![CDATA[corp]]></ToUserName>\
                   <FromUserName><![CDATA[user1]]></FromUserName>\
                   <CreateTime>1700000000</CreateTime>\
                   <MsgType><![CDATA[event]]></MsgType>\
                   <Event><![CDATA[enter_agent]]></Event></xml>";
        assert!(InboundMessage::parse(xml).expect("parse").event().is_none());
    }
}
