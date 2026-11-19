//! Bridge actions executed against the Feishu API.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};

use serde_json::Value;
use vanora_channel::{
    ActionError, ActionEvent, ActionReply, AdapterRecord, AttachmentKind, BridgeRecord, EditAction,
    PostAction, error_code, protocol::AnswerAction,
};

use crate::{api::FeishuApi, card, event::NormalizedMessage};

/// How many sent cards and pressed buttons the adapter keeps for later updates.
const RECENT_LIMIT: usize = 128;

/// A Feishu adapter instance: the API client, the spool directory, and the
/// small amount of state an answer needs to find the message it belongs to.
pub struct FeishuAdapter {
    api: FeishuApi,
    spool: PathBuf,
    state: Mutex<AdapterState>,
}

#[derive(Default)]
struct AdapterState {
    /// The card last written to each message, so an answer can keep its buttons.
    cards: Recent<Value>,
    /// The message behind each recently pressed button token.
    buttons: Recent<String>,
}

impl FeishuAdapter {
    /// Build an adapter that spools downloaded images into `spool`.
    pub fn new(api: FeishuApi, spool: PathBuf) -> Self {
        Self {
            api,
            spool,
            state: Mutex::new(AdapterState::default()),
        }
    }

    /// Download the images of an inbound message and turn it into a record.
    ///
    /// Images that cannot be downloaded are dropped from the event instead of
    /// announcing a path the bridge cannot read.
    pub async fn emit_message(&self, mut message: NormalizedMessage) -> AdapterRecord {
        let downloads = std::mem::take(&mut message.downloads);
        for download in downloads {
            let Some(attachment) = message.event.attachments.get_mut(download.attachment) else {
                continue;
            };
            let path = self.spool.join(&attachment.name);
            match self
                .api
                .download_image(&download.message_id, &download.file_key)
                .await
            {
                Ok(bytes) => match tokio::fs::write(&path, &bytes).await {
                    Ok(()) => {
                        attachment.size = bytes.len() as u64;
                        attachment.path = Some(path);
                    }
                    Err(error) => eprintln!("feishu: write image {}: {error}", path.display()),
                },
                Err(error) => eprintln!(
                    "feishu: download image {} of message {}: {error:#}",
                    download.file_key, download.message_id
                ),
            }
        }
        message.event.attachments.retain(|attachment| {
            attachment.path.is_some() || attachment.data.is_some() || attachment.size > 0
        });
        AdapterRecord::Message(Box::new(message.event))
    }

    /// Turn a card button press into a record and remember its message.
    pub fn emit_action(&self, event: ActionEvent) -> AdapterRecord {
        if let Some(message_id) = &event.message_id {
            self.state()
                .buttons
                .insert(event.action_id.clone(), message_id.clone());
        }
        AdapterRecord::Action(event)
    }

    /// Execute one outbound action. Actions without an id, and the handshake
    /// record, have nothing to reply to.
    pub async fn handle(&self, record: BridgeRecord) -> Option<ActionReply> {
        let id = record.action_id()?.to_owned();
        let result = match record {
            BridgeRecord::Post(action) => self.post(&action).await,
            BridgeRecord::Edit(action) => self.edit(&action).await,
            BridgeRecord::Delete(_) => Err(unsupported(
                "the Feishu bot API cannot delete messages through this adapter",
            )),
            BridgeRecord::Typing(_) => Ok(None),
            BridgeRecord::AnswerAction(action) => self.answer(&action).await,
            BridgeRecord::HelloOk(_) => Ok(None),
        };
        Some(match result {
            Ok(message_id) => ActionReply {
                reply_to: id,
                ok: true,
                message_id,
                error: None,
            },
            Err(error) => ActionReply {
                reply_to: id,
                ok: false,
                message_id: None,
                error: Some(error),
            },
        })
    }

    async fn post(&self, action: &PostAction) -> Result<Option<String>, ActionError> {
        let mut message_id = None;
        if !action.document.markdown.trim().is_empty() || !action.document.buttons.is_empty() {
            let request = card::send_request(&action.chat, &action.document);
            let is_card = request.is_card();
            let sent = self.api.send(&request).await?;
            if is_card {
                self.remember_card(sent.clone(), card::card(&action.document));
            }
            message_id = Some(sent);
        }
        for attachment in &action.document.attachments {
            if attachment.kind != AttachmentKind::Image {
                return Err(unsupported(
                    "the Feishu adapter only publishes image attachments",
                ));
            }
            let image_key = self
                .api
                .upload_image(&attachment.path)
                .await
                .map_err(|error| ActionError {
                    code: error_code::TRANSIENT.into(),
                    message: format!("upload {}: {error:#}", attachment.path.display()),
                    retry_after_ms: None,
                    permanent: false,
                })?;
            let sent = self
                .api
                .send(&card::image_request(&action.chat, &image_key))
                .await?;
            message_id.get_or_insert(sent);
        }
        Ok(message_id)
    }

    async fn edit(&self, action: &EditAction) -> Result<Option<String>, ActionError> {
        let card = card::card(&action.document);
        self.api.patch_message(&action.message_id, &card).await?;
        self.remember_card(action.message_id.clone(), card);
        Ok(Some(action.message_id.clone()))
    }

    /// Acknowledge a button press by appending a note to the card it belongs to.
    ///
    /// Feishu has no out-of-band toast for a callback answered after the fact,
    /// so the note is the visible acknowledgment; `alert` has no equivalent.
    async fn answer(&self, action: &AnswerAction) -> Result<Option<String>, ActionError> {
        let Some(note) = action
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            return Ok(None);
        };
        let Some(message_id) = self.state().buttons.get(&action.action_id).cloned() else {
            return Ok(None);
        };
        let Some(existing) = self.state().cards.get(&message_id).cloned() else {
            // Plain text messages cannot be replaced through the message API.
            return Ok(None);
        };
        let updated = card::card_with_note(&existing, note);
        self.api.patch_message(&message_id, &updated).await?;
        self.remember_card(message_id.clone(), updated);
        Ok(Some(message_id))
    }

    fn remember_card(&self, message_id: String, card: Value) {
        self.state().cards.insert(message_id, card);
    }

    fn state(&self) -> MutexGuard<'_, AdapterState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A bounded map that forgets the oldest entries first.
struct Recent<T> {
    entries: HashMap<String, T>,
    order: VecDeque<String>,
}

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<T> Recent<T> {
    fn insert(&mut self, key: String, value: T) {
        if self.entries.len() >= RECENT_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        if self.entries.insert(key.clone(), value).is_none() {
            self.order.push_back(key);
        }
    }

    fn get(&self, key: &str) -> Option<&T> {
        self.entries.get(key)
    }
}

fn unsupported(message: &str) -> ActionError {
    ActionError {
        code: error_code::UNSUPPORTED.into(),
        message: message.to_owned(),
        retry_after_ms: None,
        permanent: true,
    }
}

#[cfg(test)]
mod tests {
    use vanora_channel::{
        Button, ButtonStyle, ChatKind, ChatRef, Document, Sender, TypingAction,
        protocol::AnswerAction,
    };

    use super::*;
    use crate::config::FeishuConfig;

    fn config() -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_1".into(),
            app_secret: "secret".into(),
            verification_token: None,
            encrypt_key: None,
            listen: "127.0.0.1:8090".parse().expect("address"),
            api_base: "http://127.0.0.1:1".into(),
        }
    }

    fn adapter() -> FeishuAdapter {
        FeishuAdapter::new(
            FeishuApi::new(&config()).expect("api"),
            PathBuf::from("/tmp/feishu-spool"),
        )
    }

    fn chat() -> ChatRef {
        ChatRef {
            id: "oc_chat".into(),
            thread_id: None,
            kind: ChatKind::Group,
            title: None,
        }
    }

    #[test]
    fn recent_maps_forget_the_oldest_entry() {
        let mut recent = Recent::default();
        for index in 0..RECENT_LIMIT + 1 {
            recent.insert(format!("k{index}"), index);
        }
        assert_eq!(recent.get("k0"), None);
        assert_eq!(recent.get("k1"), Some(&1));
        assert_eq!(recent.get(&format!("k{RECENT_LIMIT}")), Some(&RECENT_LIMIT));
    }

    #[test]
    fn replacing_a_key_keeps_its_place_in_line() {
        let mut recent = Recent::default();
        recent.insert("k".into(), 1);
        recent.insert("k".into(), 2);
        assert_eq!(recent.get("k"), Some(&2));
        assert_eq!(recent.order.len(), 1);
    }

    #[tokio::test]
    async fn typing_is_acknowledged_without_a_message() {
        let reply = adapter()
            .handle(BridgeRecord::Typing(TypingAction {
                id: "a1".into(),
                chat: chat(),
            }))
            .await
            .expect("reply");
        assert!(reply.ok);
        assert_eq!(reply.reply_to, "a1");
        assert_eq!(reply.message_id, None);
    }

    #[tokio::test]
    async fn deletes_are_reported_as_unsupported() {
        let reply = adapter()
            .handle(BridgeRecord::Delete(vanora_channel::DeleteAction {
                id: "a2".into(),
                chat: chat(),
                message_id: "om_1".into(),
            }))
            .await
            .expect("reply");
        assert!(!reply.ok);
        assert_eq!(
            reply.error.expect("error").code,
            error_code::UNSUPPORTED.to_owned()
        );
    }

    #[tokio::test]
    async fn actions_without_an_id_have_no_reply() {
        assert!(
            adapter()
                .handle(BridgeRecord::HelloOk(vanora_channel::HelloOk {
                    protocol: vanora_channel::PROTOCOL_VERSION,
                    bridge: "test".into(),
                    spool_dir: PathBuf::from("/tmp"),
                    locale: "en".into(),
                }))
                .await
                .is_none()
        );
    }

    #[test]
    fn button_presses_remember_their_message() {
        let adapter = adapter();
        adapter.emit_action(ActionEvent {
            event_id: "ev_1".into(),
            action_id: "token".into(),
            chat: chat(),
            sender: Sender {
                id: "ou_sender".into(),
                name: None,
                is_bot: false,
                dm_chat: None,
            },
            message_id: Some("om_card".into()),
            value: "token".into(),
            timestamp_ms: 1,
        });
        assert_eq!(
            adapter.state().buttons.get("token").map(String::as_str),
            Some("om_card")
        );
    }

    #[tokio::test]
    async fn answers_without_a_known_card_are_no_ops() {
        let reply = adapter()
            .handle(BridgeRecord::AnswerAction(AnswerAction {
                id: "a3".into(),
                action_id: "token".into(),
                text: Some("done".into()),
                alert: false,
            }))
            .await
            .expect("reply");
        assert!(reply.ok);
        assert_eq!(reply.message_id, None);
    }

    #[test]
    fn card_documents_carry_their_buttons() {
        let document = Document {
            markdown: "pick".into(),
            buttons: vec![vec![Button {
                text: "Yes".into(),
                value: "token".into(),
                style: ButtonStyle::Primary,
            }]],
            attachments: Vec::new(),
        };
        let card = card::card(&document);
        assert_eq!(card["config"]["update_multi"], Value::Bool(true));
        assert_eq!(
            card["elements"][1]["actions"][0]["value"]["value"],
            Value::String("token".into())
        );
    }
}
