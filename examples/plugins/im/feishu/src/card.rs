//! Feishu message payloads built from protocol documents.
//!
//! Every bridge document becomes an interactive card with `update_multi`
//! enabled, because Feishu only lets a bot replace the content of a card
//! (`PATCH /open-apis/im/v1/messages/{message_id}`); text messages cannot be
//! updated that way, and the bridge streams answers by editing them.

use std::{borrow::Cow, fmt};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vanora_plugin_sdk::channel::{ButtonStyle, ChatRef, Document};

/// Message type Feishu uses for interactive cards.
pub const CARD_MESSAGE: &str = "interactive";
/// Message type Feishu uses for a single image.
pub const IMAGE_MESSAGE: &str = "image";
/// Largest serialized card Feishu accepts, for a new message and an update.
pub const CARD_MAX_BYTES: usize = 30 * 1024;
/// Length of the deduplication key sent as `uuid`; Feishu accepts up to 50.
const DEDUP_KEY_LEN: usize = 40;

/// One outbound message, before the adapter talks to Feishu.
#[derive(Clone, Debug, PartialEq)]
pub struct SendRequest {
    pub receive_id_type: &'static str,
    pub receive_id: String,
    /// Set when the message belongs to a thread rooted at this message.
    pub reply_to_message_id: Option<String>,
    pub msg_type: &'static str,
    /// The JSON document Feishu expects in the `content` field.
    pub content: String,
    /// Feishu sends at most one message per `uuid` within an hour, so a
    /// retried action cannot publish the same part twice.
    pub uuid: Option<String>,
}

impl SendRequest {
    /// Whether Feishu renders this message as an interactive card.
    pub fn is_card(&self) -> bool {
        self.msg_type == CARD_MESSAGE
    }

    /// Attach a deduplication key.
    pub fn with_uuid(mut self, uuid: String) -> Self {
        self.uuid = Some(uuid);
        self
    }
}

/// A card whose serialized form exceeds what Feishu accepts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CardTooLarge {
    pub bytes: usize,
}

impl fmt::Display for CardTooLarge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the Feishu card is {} bytes once serialized; Feishu accepts at most {CARD_MAX_BYTES}",
            self.bytes
        )
    }
}

impl std::error::Error for CardTooLarge {}

/// Serialize a card for the `content` field, checking Feishu's size limit.
pub fn encode(card: &Value) -> Result<String, CardTooLarge> {
    let content = card.to_string();
    if content.len() > CARD_MAX_BYTES {
        return Err(CardTooLarge {
            bytes: content.len(),
        });
    }
    Ok(content)
}

/// Build the message that publishes an encoded card.
pub fn send_request(chat: &ChatRef, content: String) -> SendRequest {
    SendRequest {
        receive_id_type: "chat_id",
        receive_id: chat.id.clone(),
        reply_to_message_id: chat.thread_id.clone(),
        msg_type: CARD_MESSAGE,
        content,
        uuid: None,
    }
}

/// Build the message that publishes one uploaded image.
pub fn image_request(chat: &ChatRef, image_key: &str) -> SendRequest {
    SendRequest {
        receive_id_type: "chat_id",
        receive_id: chat.id.clone(),
        reply_to_message_id: chat.thread_id.clone(),
        msg_type: IMAGE_MESSAGE,
        content: json!({ "image_key": image_key }).to_string(),
        uuid: None,
    }
}

/// A stable Feishu `uuid` for one part of one bridge action.
pub fn dedup_key(action_id: &str, part: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(action_id.as_bytes());
    hasher.update([0]);
    hasher.update(part.as_bytes());
    let mut key = crate::crypto::to_hex(&hasher.finalize());
    key.truncate(DEDUP_KEY_LEN);
    key
}

/// Build the interactive card for a document.
///
/// `update_multi` is always enabled so the card can be replaced with
/// `PATCH /open-apis/im/v1/messages/{message_id}`.
pub fn card(document: &Document) -> Value {
    card_for_chat(document, None)
}

/// Build the interactive card for a document, encoding `thread_id` into button
/// callback payloads so card action webhooks inside a reply thread route back
/// to the thread's binding actor.
pub fn card_for_chat(document: &Document, thread_id: Option<&str>) -> Value {
    let thread_id = thread_id.filter(|id| !id.is_empty());
    let mut elements = Vec::new();
    if !document.markdown.trim().is_empty() {
        elements.push(json!({
            "tag": "markdown",
            "content": neutralize_mentions(&document.markdown),
        }));
    }
    for row in &document.buttons {
        let actions = row
            .iter()
            .map(|button| {
                let mut value = serde_json::Map::new();
                value.insert("value".to_owned(), Value::String(button.value.clone()));
                if let Some(thread_id) = thread_id {
                    value.insert("thread_id".to_owned(), Value::String(thread_id.to_owned()));
                }
                json!({
                    "tag": "button",
                    "text": { "tag": "plain_text", "content": button.text },
                    "type": button_type(button.style),
                    "value": Value::Object(value),
                })
            })
            .collect::<Vec<_>>();
        elements.push(json!({ "tag": "action", "actions": actions }));
    }
    json!({
        "config": { "wide_screen_mode": true, "update_multi": true },
        "elements": elements,
    })
}

/// Escape every `<at …>` tag so bridge text cannot mention people.
///
/// Card markdown turns `<at id=all></at>`, `<at ids=…>`, `<at email=…>` and
/// similar tags into real mentions, including @all. The `<` of such a tag is
/// replaced with the `&#60;` entity Feishu documents for a literal `<`.
pub fn neutralize_mentions(markdown: &str) -> Cow<'_, str> {
    let bytes = markdown.as_bytes();
    let is_tag = |index: usize| {
        bytes[index] == b'<'
            && bytes
                .get(index + 1..index + 3)
                .is_some_and(|name| name.eq_ignore_ascii_case(b"at"))
            && bytes.get(index + 3).is_none_or(|next| {
                !(next.is_ascii_alphanumeric() || *next == b'_' || *next == b'-')
            })
    };
    if !(0..bytes.len()).any(is_tag) {
        return Cow::Borrowed(markdown);
    }
    let mut escaped = String::with_capacity(markdown.len() + 16);
    let mut start = 0;
    for index in 0..bytes.len() {
        if is_tag(index) {
            escaped.push_str(&markdown[start..index]);
            escaped.push_str("&#60;");
            start = index + 1;
        }
    }
    escaped.push_str(&markdown[start..]);
    Cow::Owned(escaped)
}

/// Append an answer note to a card so a button press can update it in place.
pub fn card_with_note(card: &Value, note: &str) -> Value {
    let mut updated = card.clone();
    let elements = updated
        .as_object_mut()
        .map(|card| card.entry("elements").or_insert_with(|| json!([])));
    if let Some(Value::Array(elements)) = elements {
        elements.push(json!({
            "tag": "note",
            "elements": [{ "tag": "plain_text", "content": note }],
        }));
    }
    updated
}

/// Build the body of `PATCH /open-apis/im/v1/messages/{message_id}` from an
/// encoded card.
pub fn patch_body(content: &str) -> Value {
    json!({ "content": content })
}

fn button_type(style: ButtonStyle) -> &'static str {
    match style {
        ButtonStyle::Default => "default",
        ButtonStyle::Primary => "primary",
        ButtonStyle::Danger => "danger",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanora_plugin_sdk::channel::Button;

    fn chat() -> ChatRef {
        ChatRef {
            id: "oc_chat".into(),
            thread_id: None,
            kind: vanora_plugin_sdk::channel::ChatKind::Group,
            title: None,
        }
    }

    fn document() -> Document {
        Document {
            markdown: "**deploy** ready".into(),
            buttons: vec![
                vec![
                    Button {
                        text: "Ship".into(),
                        value: "token-ship".into(),
                        style: ButtonStyle::Primary,
                    },
                    Button {
                        text: "Drop".into(),
                        value: "token-drop".into(),
                        style: ButtonStyle::Danger,
                    },
                ],
                vec![Button {
                    text: "Later".into(),
                    value: "token-later".into(),
                    style: ButtonStyle::Default,
                }],
            ],
            attachments: Vec::new(),
        }
    }

    #[test]
    fn text_documents_become_editable_cards() {
        let document = Document {
            markdown: "hello".into(),
            buttons: Vec::new(),
            attachments: Vec::new(),
        };
        let content = encode(&card(&document)).expect("size");
        let request = send_request(&chat(), content);
        assert_eq!(request.msg_type, CARD_MESSAGE);
        assert!(request.is_card());
        assert_eq!(request.receive_id, "oc_chat");
        assert_eq!(request.receive_id_type, "chat_id");
        assert_eq!(request.reply_to_message_id, None);
        assert_eq!(request.uuid, None);
        let parsed: Value = serde_json::from_str(&request.content).expect("content JSON");
        assert_eq!(parsed["config"]["update_multi"], json!(true));
        assert_eq!(
            parsed["elements"],
            json!([{ "tag": "markdown", "content": "hello" }])
        );
    }

    #[test]
    fn documents_with_buttons_become_cards() {
        let request = send_request(&chat(), encode(&card(&document())).expect("size"));
        assert_eq!(request.msg_type, CARD_MESSAGE);
        let content: Value = serde_json::from_str(&request.content).expect("content JSON");
        assert_eq!(content["config"]["update_multi"], json!(true));
        assert_eq!(
            content["elements"][0],
            json!({ "tag": "markdown", "content": "**deploy** ready" })
        );
        assert_eq!(
            content["elements"][1],
            json!({
                "tag": "action",
                "actions": [
                    {
                        "tag": "button",
                        "text": { "tag": "plain_text", "content": "Ship" },
                        "type": "primary",
                        "value": { "value": "token-ship" },
                    },
                    {
                        "tag": "button",
                        "text": { "tag": "plain_text", "content": "Drop" },
                        "type": "danger",
                        "value": { "value": "token-drop" },
                    },
                ],
            })
        );
        assert_eq!(
            content["elements"][2]["actions"][0]["type"],
            json!("default")
        );
    }

    #[test]
    fn threads_reply_to_their_root_message() {
        let mut chat = chat();
        chat.thread_id = Some("om_root".into());
        let built = card_for_chat(&document(), chat.thread_id.as_deref());
        let request = send_request(&chat, encode(&built).expect("size"));
        assert_eq!(request.reply_to_message_id.as_deref(), Some("om_root"));
        assert_eq!(request.receive_id_type, "chat_id");
        let parsed: Value = serde_json::from_str(&request.content).expect("content JSON");
        assert_eq!(
            parsed["elements"][1]["actions"][0]["value"],
            json!({ "value": "token-ship", "thread_id": "om_root" })
        );
    }

    #[test]
    fn images_become_image_messages() {
        let request = image_request(&chat(), "img_v2_1");
        assert_eq!(request.msg_type, IMAGE_MESSAGE);
        assert_eq!(request.content, r#"{"image_key":"img_v2_1"}"#);
        assert_eq!(request.receive_id, "oc_chat");
    }

    #[test]
    fn cards_skip_blank_markdown() {
        let document = Document {
            markdown: "   ".into(),
            buttons: vec![vec![Button {
                text: "Go".into(),
                value: "token".into(),
                style: ButtonStyle::Default,
            }]],
            attachments: Vec::new(),
        };
        let content = card(&document);
        let elements = content["elements"].as_array().expect("elements");
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["tag"], json!("action"));
    }

    #[test]
    fn patch_bodies_carry_serialized_card_content() {
        let card = card(&document());
        let body = patch_body(&encode(&card).expect("size"));
        let content = body["content"].as_str().expect("content string");
        let parsed: Value = serde_json::from_str(content).expect("content JSON");
        assert_eq!(parsed, card);
    }

    #[test]
    fn notes_are_appended_to_existing_cards() {
        let card = card(&document());
        let updated = card_with_note(&card, "shipping now");
        assert_eq!(
            updated["elements"].as_array().expect("elements").len(),
            card["elements"].as_array().expect("elements").len() + 1
        );
        assert_eq!(
            updated["elements"].as_array().expect("elements").last(),
            Some(&json!({
                "tag": "note",
                "elements": [{ "tag": "plain_text", "content": "shipping now" }],
            }))
        );
        assert_eq!(updated["config"], card["config"]);
    }

    #[test]
    fn mention_tags_are_escaped() {
        assert_eq!(
            neutralize_mentions("ping <at id=all></at> and <AT user_id=\"all\">x</at>"),
            "ping &#60;at id=all></at> and &#60;AT user_id=\"all\">x</at>"
        );
        assert_eq!(neutralize_mentions("<at>"), "&#60;at>");
        assert_eq!(neutralize_mentions("<at\nids=a,b>"), "&#60;at\nids=a,b>");
        assert_eq!(neutralize_mentions("tail <at"), "tail &#60;at");
        assert!(matches!(
            neutralize_mentions("<atom> <attr> a < b, 1 <a href>"),
            Cow::Borrowed(_)
        ));
        let card = card(&Document {
            markdown: "hi <at email=boss@example.com></at>".into(),
            buttons: Vec::new(),
            attachments: Vec::new(),
        });
        assert_eq!(
            card["elements"][0]["content"],
            json!("hi &#60;at email=boss@example.com></at>")
        );
    }

    #[test]
    fn oversized_cards_are_rejected_after_serialization() {
        // Quotes double in size once escaped, so the markdown alone looks small
        // enough while the serialized card is not.
        let markdown = "\"".repeat(CARD_MAX_BYTES / 2 + 10);
        assert!(markdown.len() < CARD_MAX_BYTES);
        let card = card(&Document {
            markdown,
            buttons: Vec::new(),
            attachments: Vec::new(),
        });
        let error = encode(&card).expect_err("too large");
        assert!(error.bytes > CARD_MAX_BYTES);
        assert!(error.to_string().contains("30720"));

        let noted = card_with_note(&card, "x");
        assert!(encode(&noted).is_err());
    }

    #[test]
    fn dedup_keys_are_stable_short_and_distinct() {
        let key = dedup_key("im-1", "card");
        assert_eq!(key, dedup_key("im-1", "card"));
        assert_eq!(key.len(), 40);
        assert!(key.len() <= 50);
        assert_ne!(key, dedup_key("im-1", "image-0"));
        assert_ne!(key, dedup_key("im-2", "card"));
    }
}
