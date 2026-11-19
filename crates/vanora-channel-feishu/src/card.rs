//! Feishu message payloads built from protocol documents.

use serde_json::{Value, json};
use vanora_channel::{ButtonStyle, ChatRef, Document};

/// Message type Feishu uses for plain text.
pub const TEXT_MESSAGE: &str = "text";
/// Message type Feishu uses for interactive cards.
pub const CARD_MESSAGE: &str = "interactive";
/// Message type Feishu uses for a single image.
pub const IMAGE_MESSAGE: &str = "image";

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
}

impl SendRequest {
    /// Whether Feishu renders this message as an interactive card.
    pub fn is_card(&self) -> bool {
        self.msg_type == CARD_MESSAGE
    }
}

/// The `content` field of a plain text message.
pub fn text_content(text: &str) -> String {
    json!({ "text": text }).to_string()
}

/// Build the message for a document: a card when it has buttons, text
/// otherwise.
pub fn send_request(chat: &ChatRef, document: &Document) -> SendRequest {
    let (msg_type, content) = if document.buttons.is_empty() {
        (TEXT_MESSAGE, text_content(&document.markdown))
    } else {
        (CARD_MESSAGE, card(document).to_string())
    };
    SendRequest {
        receive_id_type: "chat_id",
        receive_id: chat.id.clone(),
        reply_to_message_id: chat.thread_id.clone(),
        msg_type,
        content,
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
    }
}

/// Build the interactive card for a document.
///
/// `update_multi` is always enabled so the card can be replaced with
/// `PATCH /open-apis/im/v1/messages/{message_id}`.
pub fn card(document: &Document) -> Value {
    let mut elements = Vec::new();
    if !document.markdown.trim().is_empty() {
        elements.push(json!({ "tag": "markdown", "content": document.markdown }));
    }
    for row in &document.buttons {
        let actions = row
            .iter()
            .map(|button| {
                json!({
                    "tag": "button",
                    "text": { "tag": "plain_text", "content": button.text },
                    "type": button_type(button.style),
                    "value": { "value": button.value },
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

/// Build the body of `PATCH /open-apis/im/v1/messages/{message_id}`.
pub fn patch_body(card: &Value) -> Value {
    json!({ "content": card.to_string() })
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
    use vanora_channel::Button;

    fn chat() -> ChatRef {
        ChatRef {
            id: "oc_chat".into(),
            thread_id: None,
            kind: vanora_channel::ChatKind::Group,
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
    fn text_documents_become_plain_text_messages() {
        let document = Document {
            markdown: "hello".into(),
            buttons: Vec::new(),
            attachments: Vec::new(),
        };
        let request = send_request(&chat(), &document);
        assert_eq!(request.msg_type, TEXT_MESSAGE);
        assert!(!request.is_card());
        assert_eq!(request.receive_id, "oc_chat");
        assert_eq!(request.receive_id_type, "chat_id");
        assert_eq!(request.reply_to_message_id, None);
        assert_eq!(request.content, r#"{"text":"hello"}"#);
    }

    #[test]
    fn documents_with_buttons_become_cards() {
        let request = send_request(&chat(), &document());
        assert_eq!(request.msg_type, CARD_MESSAGE);
        assert!(request.is_card());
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
        let request = send_request(&chat, &document());
        assert_eq!(request.reply_to_message_id.as_deref(), Some("om_root"));
        assert_eq!(request.receive_id_type, "chat_id");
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
        let body = patch_body(&card);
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
}
