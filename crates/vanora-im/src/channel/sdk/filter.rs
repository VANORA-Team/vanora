//! Dropping inbound messages the bridge would ignore, before any download.

use std::{collections::HashSet, sync::Arc};

use crate::channel::protocol::{ChatKind, HelloOk, MessageEvent, Sender};

/// Decides whether the bridge acts on an inbound message, so an adapter can
/// drop the message before it downloads the attachments.
///
/// It mirrors the bridge: messages from bots and from senders outside
/// [`HelloOk::allowed_senders`] are ignored, and so are group and channel
/// messages that neither mention the bot nor start with `/`. A bridge that
/// sends no `allowed_senders` keeps every decision to itself, and the filter
/// passes everything. The bridge still checks every message it receives.
#[derive(Clone, Debug, Default)]
pub struct InboundFilter {
    /// Names the instance in the log line for an ignored sender.
    instance: String,
    /// `None` passes every message.
    allowed: Option<Arc<HashSet<String>>>,
}

impl InboundFilter {
    /// The filter the bridge handshake asks for on `instance`.
    pub fn new(instance: impl Into<String>, hello_ok: &HelloOk) -> Self {
        Self {
            instance: instance.into(),
            allowed: hello_ok
                .allowed_senders
                .as_ref()
                .map(|senders| Arc::new(senders.iter().cloned().collect())),
        }
    }

    /// A filter that passes every message, as for a bridge that sends no
    /// `allowed_senders`.
    pub fn pass_all() -> Self {
        Self::default()
    }

    /// Whether the bridge acts on a message from `sender` in a chat of `kind`.
    pub fn admits(&self, sender: &Sender, kind: ChatKind, mention: bool, text: &str) -> bool {
        let Some(allowed) = &self.allowed else {
            return true;
        };
        if sender.is_bot {
            return false;
        }
        // Checked before the sender, so the chatter of a busy group does not
        // flood the log with senders who never addressed the bot.
        if matches!(kind, ChatKind::Group | ChatKind::Channel)
            && !mention
            && !text.trim_start().starts_with('/')
        {
            return false;
        }
        if !allowed.contains(&sender.id) {
            // The line tells a new user which sender ID to add to `owners`.
            eprintln!(
                "vanora channel: ignoring message from {} on {}: not an owner",
                sender.id, self.instance
            );
            return false;
        }
        true
    }

    /// [`Self::admits`] for a normalized message.
    pub fn admits_message(&self, message: &MessageEvent) -> bool {
        self.admits(
            &message.sender,
            message.chat.kind,
            message.mention,
            &message.text,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello_ok(allowed_senders: Option<Vec<String>>) -> HelloOk {
        HelloOk {
            protocol: crate::channel::PROTOCOL_VERSION,
            durable_inbound: false,
            bridge: "test".into(),
            spool_dir: "/tmp".into(),
            locale: "en".into(),
            allowed_senders,
        }
    }

    fn sender(id: &str, is_bot: bool) -> Sender {
        Sender {
            id: id.into(),
            name: None,
            is_bot,
            dm_chat: None,
        }
    }

    #[test]
    fn a_bridge_without_a_list_gets_every_message() {
        let filter = InboundFilter::new("telegram", &hello_ok(None));
        assert!(filter.admits(&sender("stranger", false), ChatKind::Group, false, "hi"));
        assert!(filter.admits(&sender("bot", true), ChatKind::Dm, true, "hi"));
        assert!(InboundFilter::pass_all().admits(
            &sender("stranger", false),
            ChatKind::Channel,
            false,
            "hi"
        ));
    }

    #[test]
    fn only_owners_and_addressed_group_messages_pass() {
        let filter = InboundFilter::new("telegram", &hello_ok(Some(vec!["42".into()])));
        let owner = sender("42", false);
        assert!(filter.admits(&owner, ChatKind::Dm, true, "hi"));
        assert!(filter.admits(&owner, ChatKind::Group, true, "hi"));
        assert!(filter.admits(&owner, ChatKind::Group, false, "  /status"));
        assert!(
            filter.admits(&owner, ChatKind::Thread, false, "hi"),
            "the bridge needs no mention inside a thread"
        );
        assert!(!filter.admits(&owner, ChatKind::Group, false, "hi"));
        assert!(!filter.admits(&owner, ChatKind::Channel, false, "hi"));

        assert!(!filter.admits(&sender("7", false), ChatKind::Dm, true, "hi"));
        assert!(!filter.admits(&sender("42", true), ChatKind::Dm, true, "hi"));
    }

    #[test]
    fn an_empty_list_drops_every_message() {
        let filter = InboundFilter::new("telegram", &hello_ok(Some(Vec::new())));
        assert!(!filter.admits(&sender("42", false), ChatKind::Dm, true, "hi"));
    }
}
