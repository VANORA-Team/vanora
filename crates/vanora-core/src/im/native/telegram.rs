//! Telegram text messages via the Bot API.

use anyhow::{Context, Result, bail, ensure};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{
    ChatKind, ChatRef, ConnectionState, MessageEvent, Status, api_base, dm, http, required,
};
use crate::im::config::{GroupConfig, group_for};

pub(super) struct Telegram {
    client: Client,
    endpoint: String,
    instance: String,
    groups: Vec<GroupConfig>,
}

impl Telegram {
    pub(super) fn new(
        client: Client,
        lookup: impl Fn(&str) -> Option<String>,
        instance: &str,
        groups: &[GroupConfig],
    ) -> Result<Self> {
        let base = api_base(lookup("TELEGRAM_API_BASE"), "https://api.telegram.org")?;
        let token = required(lookup("TELEGRAM_BOT_TOKEN"), "TELEGRAM_BOT_TOKEN")?;
        Ok(Self {
            client,
            endpoint: format!("{base}/bot{token}"),
            instance: instance.to_owned(),
            groups: groups.to_vec(),
        })
    }

    fn allows_group(&self, chat: &str, thread: Option<&str>) -> bool {
        group_for(
            &self.groups,
            &self.instance,
            chat,
            thread.unwrap_or_default(),
        )
        .is_some()
    }

    pub(super) fn validate_destination(&self, chat: &ChatRef) -> Result<Option<i64>> {
        // A negative Telegram ID names a group or channel, even if a
        // configured owner DM destination labels it as a private chat.
        let id = chat.id.parse::<i64>().context("invalid Telegram chat ID")?;
        match chat.kind {
            ChatKind::Dm if id > 0 && chat.thread_id.is_none() => Ok(None),
            ChatKind::Group if id < 0 && self.allows_group(&chat.id, chat.thread_id.as_deref()) => {
                chat.thread_id
                    .as_deref()
                    .map(|thread| {
                        thread
                            .parse::<i64>()
                            .ok()
                            .filter(|id| *id > 0)
                            .context("invalid Telegram topic ID")
                    })
                    .transpose()
            }
            _ => bail!("Telegram requires a direct message or an enabled group"),
        }
    }

    fn inbound_address(&self, message: &Value, chat: i64) -> Option<(ChatKind, Option<String>)> {
        match message["chat"]["type"].as_str()? {
            "private" if chat > 0 => Some((ChatKind::Dm, None)),
            "group" | "supergroup" if chat < 0 && message["sender_chat"].is_null() => {
                // Telegram may supply a placeholder `from` for messages sent as a chat.
                // Reply chains outside of topics have a thread ID too, but Telegram
                // refuses it as the topic of an answer. Missing or malformed topic
                // IDs must not be treated as the group root.
                let thread_id = if message["is_topic_message"] == true {
                    let id = message["message_thread_id"].as_i64();
                    Some(id.filter(|id| *id > 0)?.to_string())
                } else {
                    None
                };
                self.allows_group(&chat.to_string(), thread_id.as_deref())
                    .then_some((ChatKind::Group, thread_id))
            }
            _ => None,
        }
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        let response = http(
            self.client
                .post(format!("{}/{method}", self.endpoint))
                .json(&body),
        )
        .await?;
        ensure!(
            response["error_code"] != 401,
            "Telegram authentication failed"
        );
        ensure!(response["ok"] == true, "Telegram rejected {method}");
        Ok(response)
    }

    pub(super) async fn receive(
        &self,
        tx: mpsc::Sender<MessageEvent>,
        status: Status,
    ) -> Result<()> {
        let me = self.call("getMe", json!({})).await?;
        let username = me["result"]["username"].as_str();
        let mut offset = 0;
        // Check readiness without waiting for a message or a long poll to expire.
        let mut timeout = 0;
        loop {
            let response = self
                .call(
                    "getUpdates",
                    json!({
                        "offset": offset, "timeout": timeout, "allowed_updates": ["message"]
                    }),
                )
                .await?;
            let updates = response["result"]
                .as_array()
                .context("invalid Telegram update list")?;
            if timeout == 0 {
                status.send_replace(ConnectionState::Connected);
                timeout = 15;
            }
            for update in updates {
                let id = update["update_id"]
                    .as_i64()
                    .context("missing Telegram update ID")?;
                let message = &update["message"];
                if message["from"]["is_bot"] != true
                    && let (Some(chat), Some(sender), Some(text)) = (
                        message["chat"]["id"].as_i64(),
                        message["from"]["id"].as_i64(),
                        message["text"].as_str(),
                    )
                    && !text.trim().is_empty()
                    && let Some((kind, thread_id)) = self.inbound_address(message, chat)
                    && !(kind == ChatKind::Group
                        && username.is_some_and(|name| names_another_bot(text, name)))
                {
                    let mut event = dm(
                        id.to_string(),
                        chat.to_string(),
                        sender.to_string(),
                        text.to_owned(),
                    );
                    event.chat.kind = kind;
                    event.chat.thread_id = thread_id;
                    event.message_id = message["message_id"]
                        .as_i64()
                        .map(|value| value.to_string());
                    event.sender.name = message["from"]["first_name"].as_str().map(str::to_owned);
                    event.timestamp_ms = message["date"]
                        .as_i64()
                        .unwrap_or_default()
                        .saturating_mul(1000);
                    tx.send(event).await.context("Telegram receiver closed")?;
                }
                offset = offset.max(id.saturating_add(1));
            }
        }
    }

    pub(super) async fn post(&self, chat: &str, thread: Option<i64>, text: &str) -> Result<()> {
        let mut body = json!({"chat_id": chat, "text": text});
        if let Some(thread) = thread {
            body["message_thread_id"] = json!(thread);
        }
        self.call("sendMessage", body).await?;
        Ok(())
    }
}

/// Whether `text` is a command for a bot other than `username`, such as
/// `/status@other_bot`. The bots of a group can all see it.
fn names_another_bot(text: &str, username: &str) -> bool {
    let is_name = |name: &str| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    text.trim()
        .strip_prefix('/')
        .and_then(|command| command.split(char::is_whitespace).next())
        .and_then(|command| command.split_once('@'))
        .is_some_and(|(command, name)| {
            is_name(command) && is_name(name) && !name.eq_ignore_ascii_case(username)
        })
}
