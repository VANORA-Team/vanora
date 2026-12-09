//! Bridge actions executed against the Feishu API.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError, RwLock},
    time::Duration,
};

use serde_json::Value;
use tokio::time::{Instant, timeout_at};
use vanora_plugin_sdk::channel::{
    ActionError, ActionEvent, ActionReply, AdapterNotice, AdapterRecord, AttachmentKind,
    BridgeRecord, ChatRef, EditAction, MessageEvent, NoticeLevel, OutboundAttachment, PostAction,
    error_code,
    protocol::AnswerAction,
    sdk::{InboundFilter, Performed},
};

use crate::{
    api::{FeishuApi, invalid},
    card,
    event::{NormalizedMessage, sanitize_file_name},
    hello::IMAGE_MAX_BYTES,
};

/// How many sent cards and pressed buttons the adapter keeps for later updates.
const RECENT_LIMIT: usize = 128;
/// Time one action may spend on Feishu calls. The bridge stops waiting for a
/// reply after 30 seconds, so every action answers well before that.
pub const ACTION_DEADLINE: Duration = Duration::from_secs(25);
/// Added to an inbound message for each image that could not be fetched.
const IMAGE_UNAVAILABLE: &str = "[image could not be downloaded]";

/// A Feishu adapter instance: the API client, the spool directory, and the
/// small amount of state an answer needs to find the message it belongs to.
pub struct FeishuAdapter {
    api: FeishuApi,
    spool: PathBuf,
    state: Mutex<AdapterState>,
    /// The bot's own open_id, which tells a mention of the bot from others.
    bot_open_id: RwLock<Option<String>>,
    /// Which inbound messages the bridge acts on.
    filter: InboundFilter,
}

#[derive(Default)]
struct AdapterState {
    /// The card last written to each message, so an answer can keep its buttons.
    cards: Recent<Value>,
    /// The message behind each recently pressed button token.
    buttons: Recent<String>,
}

/// Everything the adapter reports for one action: exactly one reply, plus
/// notices about parts that failed after something was already published.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionOutcome {
    pub reply: ActionReply,
    pub notices: Vec<AdapterNotice>,
}

impl ActionOutcome {
    /// The records to write to the bridge, the reply first.
    pub fn into_records(self) -> Vec<AdapterRecord> {
        let mut records = vec![AdapterRecord::Reply(self.reply)];
        records.extend(self.notices.into_iter().map(AdapterRecord::Notice));
        records
    }

    /// The outcome as the SDK runner reports it.
    pub fn into_performed(self) -> Performed {
        let result = match self.reply {
            ActionReply {
                ok: true,
                message_id,
                ..
            } => Ok(message_id),
            ActionReply { error, .. } => Err(error.unwrap_or_else(|| ActionError {
                code: error_code::TRANSIENT.into(),
                message: "the Feishu action failed without an error".into(),
                retry_after_ms: None,
                permanent: false,
            })),
        };
        Performed {
            result,
            notices: self.notices,
        }
    }
}

impl FeishuAdapter {
    /// Build an adapter that spools downloaded images into `spool` and
    /// forwards every inbound message.
    pub fn new(api: FeishuApi, spool: PathBuf) -> Self {
        Self {
            api,
            spool,
            state: Mutex::new(AdapterState::default()),
            bot_open_id: RwLock::new(None),
            filter: InboundFilter::pass_all(),
        }
    }

    /// Drop the inbound messages `filter` rejects.
    pub fn with_filter(mut self, filter: InboundFilter) -> Self {
        self.filter = filter;
        self
    }

    /// Whether the bridge acts on `message`, decided before any download.
    pub fn admits(&self, message: &MessageEvent) -> bool {
        self.filter.admits_message(message)
    }

    /// The bot's own open_id, once known.
    pub fn bot_open_id(&self) -> Option<String> {
        self.bot_open_id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Record the bot's own open_id, from configuration or the bot info API.
    pub fn set_bot_open_id(&self, open_id: String) {
        *self
            .bot_open_id
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(open_id);
    }

    /// Look up the bot's open_id through the Feishu API and remember it.
    pub async fn resolve_bot_open_id(&self) -> Result<String, ActionError> {
        let open_id = self.api.bot_open_id().await?;
        self.set_bot_open_id(open_id.clone());
        Ok(open_id)
    }

    /// Download the images of an inbound message and turn it into a record.
    ///
    /// Images that cannot be downloaded are dropped from the event instead of
    /// announcing a path the bridge cannot read, and the text says so.
    pub async fn emit_message(&self, mut message: NormalizedMessage) -> AdapterRecord {
        let downloads = std::mem::take(&mut message.downloads);
        let mut unavailable = 0usize;
        for download in downloads {
            let Some(attachment) = message.event.attachments.get_mut(download.attachment) else {
                continue;
            };
            let path = self.spool.join(sanitize_file_name(&attachment.name));
            match self
                .api
                .download_image(&download.message_id, &download.file_key, IMAGE_MAX_BYTES)
                .await
            {
                Ok(bytes) => match tokio::fs::write(&path, &bytes).await {
                    Ok(()) => {
                        attachment.size = bytes.len() as u64;
                        attachment.path = Some(path);
                    }
                    Err(error) => {
                        eprintln!("feishu: write image {}: {error}", path.display());
                        unavailable += 1;
                    }
                },
                Err(error) => {
                    eprintln!(
                        "feishu: download image {} of message {}: {error:#}",
                        download.file_key, download.message_id
                    );
                    unavailable += 1;
                }
            }
        }
        message.event.attachments.retain(|attachment| {
            attachment.path.is_some() || attachment.data.is_some() || attachment.size > 0
        });
        let text = &mut message.event.text;
        for _ in 0..unavailable {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(IMAGE_UNAVAILABLE);
        }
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

    /// Execute one outbound action and return its reply. Actions without an
    /// id, and the handshake record, have nothing to reply to.
    pub async fn handle(&self, record: BridgeRecord) -> Option<ActionReply> {
        self.execute(record).await.map(|outcome| outcome.reply)
    }

    /// Execute one outbound action, finishing within [`ACTION_DEADLINE`].
    pub async fn execute(&self, record: BridgeRecord) -> Option<ActionOutcome> {
        self.execute_until(record, Instant::now() + ACTION_DEADLINE)
            .await
    }

    /// Execute one outbound action, failing every Feishu call still running
    /// at `deadline`.
    pub async fn execute_until(
        &self,
        record: BridgeRecord,
        deadline: Instant,
    ) -> Option<ActionOutcome> {
        let id = record.action_id()?.to_owned();
        let mut notices = Vec::new();
        let result = match record {
            BridgeRecord::Post(action) => self.post(&action, deadline, &mut notices).await,
            BridgeRecord::Edit(action) => self.edit(&action, deadline).await,
            BridgeRecord::Delete(_) => Err(unsupported(
                "the Feishu bot API cannot delete messages through this adapter",
            )),
            BridgeRecord::Typing(_) => Ok(None),
            BridgeRecord::AnswerAction(action) => self.answer(&action, deadline).await,
            BridgeRecord::HelloOk(_) => return None,
        };
        let reply = match result {
            Ok(message_id) => ActionReply {
                reply_to: id,
                ok: true,
                message_id,
                error: None,
            },
            Err(error) => error_reply(id, error),
        };
        Some(ActionOutcome { reply, notices })
    }

    /// Publish the document's card, then its images.
    ///
    /// Once any part is published the action succeeds with that part's
    /// message id, and later failures become a warning notice: a failed reply
    /// would make the bridge post the published part again. Every part also
    /// carries a Feishu `uuid` derived from the action id, so a retried action
    /// cannot publish a part twice.
    async fn post(
        &self,
        action: &PostAction,
        deadline: Instant,
        notices: &mut Vec<AdapterNotice>,
    ) -> Result<Option<String>, ActionError> {
        let document = &action.document;
        if document
            .attachments
            .iter()
            .any(|attachment| attachment.kind != AttachmentKind::Image)
        {
            return Err(unsupported(
                "the Feishu adapter only publishes image attachments",
            ));
        }
        let mut delivered = None;
        if !document.markdown.trim().is_empty() || !document.buttons.is_empty() {
            let card = card::card_for_chat(document, action.chat.thread_id.as_deref());
            let content = card::encode(&card).map_err(|error| invalid(error.to_string()))?;
            let request = card::send_request(&action.chat, content)
                .with_uuid(card::dedup_key(&action.id, "card"));
            let sent = within(deadline, self.api.send(&request)).await?;
            self.remember_card(sent.clone(), card);
            delivered = Some(sent);
        }
        let mut failures = Vec::new();
        for (index, attachment) in document.attachments.iter().enumerate() {
            let uuid = card::dedup_key(&action.id, &format!("image-{index}"));
            match within(deadline, self.send_image(&action.chat, attachment, uuid)).await {
                Ok(sent) => {
                    delivered.get_or_insert(sent);
                }
                // Nothing is published yet, so the bridge may safely retry.
                Err(error) if delivered.is_none() => return Err(error),
                Err(error) => failures.push(format!("{}: {}", attachment.name, error.message)),
            }
        }
        if !failures.is_empty() {
            notices.push(AdapterNotice {
                level: NoticeLevel::Warn,
                message: format!(
                    "Feishu published the message, but {} of its {} image(s) failed: {}",
                    failures.len(),
                    document.attachments.len(),
                    failures.join("; ")
                ),
                chat: Some(action.chat.clone()),
            });
        }
        Ok(delivered)
    }

    async fn send_image(
        &self,
        chat: &ChatRef,
        attachment: &OutboundAttachment,
        uuid: String,
    ) -> Result<String, ActionError> {
        let image_key = self.api.upload_image(&attachment.path).await?;
        self.api
            .send(&card::image_request(chat, &image_key).with_uuid(uuid))
            .await
    }

    async fn edit(
        &self,
        action: &EditAction,
        deadline: Instant,
    ) -> Result<Option<String>, ActionError> {
        let card = card::card_for_chat(&action.document, action.chat.thread_id.as_deref());
        let content = card::encode(&card).map_err(|error| invalid(error.to_string()))?;
        within(
            deadline,
            self.api.patch_message(&action.message_id, &content),
        )
        .await?;
        self.remember_card(action.message_id.clone(), card);
        Ok(Some(action.message_id.clone()))
    }

    /// Acknowledge a button press by appending a note to the card it belongs to.
    ///
    /// Feishu has no out-of-band toast for a callback answered after the fact,
    /// so the note is the visible acknowledgment; `alert` has no equivalent.
    async fn answer(
        &self,
        action: &AnswerAction,
        deadline: Instant,
    ) -> Result<Option<String>, ActionError> {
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
            // The card was sent before a restart; its content is unknown.
            return Ok(None);
        };
        let updated = card::card_with_note(&existing, note);
        let content = card::encode(&updated).map_err(|error| invalid(error.to_string()))?;
        within(deadline, self.api.patch_message(&message_id, &content)).await?;
        self.remember_card(message_id.clone(), updated);
        Ok(Some(message_id))
    }

    fn remember_card(&self, message_id: String, card: Value) {
        self.state().cards.insert(message_id, card);
    }

    fn state(&self) -> MutexGuard<'_, AdapterState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A failed reply to the action `reply_to`.
pub fn error_reply(reply_to: String, error: ActionError) -> ActionReply {
    ActionReply {
        reply_to,
        ok: false,
        message_id: None,
        error: Some(error),
    }
}

/// Run one Feishu step, failing it once the action deadline passes.
async fn within<T>(
    deadline: Instant,
    step: impl Future<Output = Result<T, ActionError>>,
) -> Result<T, ActionError> {
    timeout_at(deadline, step).await.unwrap_or_else(|_| {
        Err(ActionError {
            code: error_code::TRANSIENT.into(),
            message: format!(
                "Feishu did not answer within the {}-second action deadline",
                ACTION_DEADLINE.as_secs()
            ),
            retry_after_ms: None,
            permanent: false,
        })
    })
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
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = value;
            return;
        }
        if self.entries.len() >= RECENT_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(key.clone(), value);
        self.order.push_back(key);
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
    use vanora_plugin_sdk::channel::{
        Button, ButtonStyle, ChatKind, ChatRef, Document, Sender, TypingAction,
        protocol::{ActionOptions, AnswerAction},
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
            instance: "feishu".into(),
            bot_open_id: None,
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

    #[test]
    fn replacing_a_key_in_a_full_map_evicts_nothing() {
        let mut recent = Recent::default();
        for index in 0..RECENT_LIMIT {
            recent.insert(format!("k{index}"), index);
        }
        recent.insert(format!("k{}", RECENT_LIMIT - 1), 0);
        assert_eq!(recent.get("k0"), Some(&0));
        assert_eq!(recent.entries.len(), RECENT_LIMIT);
        assert_eq!(recent.order.len(), RECENT_LIMIT);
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
            .handle(BridgeRecord::Delete(
                vanora_plugin_sdk::channel::DeleteAction {
                    id: "a2".into(),
                    chat: chat(),
                    message_id: "om_1".into(),
                },
            ))
            .await
            .expect("reply");
        assert!(!reply.ok);
        let error = reply.error.expect("error");
        assert_eq!(error.code, error_code::UNSUPPORTED.to_owned());
        assert!(error.permanent);
    }

    #[tokio::test]
    async fn actions_without_an_id_have_no_reply() {
        assert!(
            adapter()
                .handle(BridgeRecord::HelloOk(vanora_plugin_sdk::channel::HelloOk {
                    protocol: vanora_plugin_sdk::channel::PROTOCOL_VERSION,
                    durable_inbound: false,
                    bridge: "test".into(),
                    spool_dir: PathBuf::from("/tmp"),
                    locale: "en".into(),
                    allowed_senders: None,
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

    #[tokio::test]
    async fn oversized_cards_fail_permanently_before_any_request() {
        // The API base is unreachable, so reaching Feishu would be transient.
        let reply = adapter()
            .handle(BridgeRecord::Edit(Box::new(EditAction {
                id: "a4".into(),
                chat: chat(),
                message_id: "om_1".into(),
                document: Document {
                    markdown: "\"".repeat(card::CARD_MAX_BYTES),
                    buttons: Vec::new(),
                    attachments: Vec::new(),
                },
                options: ActionOptions::default(),
            })))
            .await
            .expect("reply");
        let error = reply.error.expect("error");
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert!(error.permanent);
    }

    #[tokio::test]
    async fn the_bot_identity_is_remembered() {
        let adapter = adapter();
        assert_eq!(adapter.bot_open_id(), None);
        adapter.set_bot_open_id("ou_bot".into());
        assert_eq!(adapter.bot_open_id().as_deref(), Some("ou_bot"));
    }

    #[test]
    fn outcomes_reply_before_their_notices() {
        let outcome = ActionOutcome {
            reply: ActionReply {
                reply_to: "a1".into(),
                ok: true,
                message_id: Some("om_1".into()),
                error: None,
            },
            notices: vec![AdapterNotice {
                level: NoticeLevel::Warn,
                message: "image failed".into(),
                chat: None,
            }],
        };
        let records = outcome.clone().into_records();
        assert!(matches!(records[0], AdapterRecord::Reply(_)));
        assert!(matches!(records[1], AdapterRecord::Notice(_)));

        let performed = outcome.into_performed();
        assert_eq!(performed.result, Ok(Some("om_1".into())));
        assert_eq!(performed.notices.len(), 1);
    }

    #[test]
    fn failed_outcomes_keep_their_error() {
        let error = ActionError {
            code: error_code::UNSUPPORTED.into(),
            message: "no".into(),
            retry_after_ms: None,
            permanent: true,
        };
        let outcome = ActionOutcome {
            reply: error_reply("a1".into(), error.clone()),
            notices: Vec::new(),
        };
        assert_eq!(outcome.into_performed().result, Err(error));
    }

    #[test]
    fn the_filter_decides_which_messages_are_forwarded() {
        let message = MessageEvent {
            event_id: "ev_1".into(),
            chat: chat(),
            sender: Sender {
                id: "ou_stranger".into(),
                name: None,
                is_bot: false,
                dm_chat: None,
            },
            message_id: None,
            text: "hi".into(),
            attachments: Vec::new(),
            reply_to: None,
            mention: true,
            timestamp_ms: 0,
            chat_capabilities: None,
        };
        assert!(adapter().admits(&message), "no list forwards everything");
        let filter = InboundFilter::new(
            "feishu",
            &vanora_plugin_sdk::channel::HelloOk {
                protocol: vanora_plugin_sdk::channel::PROTOCOL_VERSION,
                durable_inbound: false,
                bridge: "test".into(),
                spool_dir: PathBuf::from("/tmp"),
                locale: "en".into(),
                allowed_senders: Some(vec!["ou_owner".into()]),
            },
        );
        assert!(!adapter().with_filter(filter).admits(&message));
    }
}
