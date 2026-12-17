//! Telegram private text messages via the Bot API.

use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{MessageEvent, api_base, dm, http, required};

pub(super) struct Telegram {
    client: Client,
    endpoint: String,
}

impl Telegram {
    pub(super) fn new(client: Client, lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let base = api_base(lookup("TELEGRAM_API_BASE"), "https://api.telegram.org")?;
        let token = required(lookup("TELEGRAM_BOT_TOKEN"), "TELEGRAM_BOT_TOKEN")?;
        Ok(Self {
            client,
            endpoint: format!("{base}/bot{token}"),
        })
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        let response = http(
            self.client
                .post(format!("{}/{method}", self.endpoint))
                .json(&body),
        )
        .await?;
        ensure!(response["ok"] == true, "Telegram rejected {method}");
        Ok(response)
    }

    pub(super) async fn receive(&self, tx: mpsc::Sender<MessageEvent>) -> Result<()> {
        let mut offset = 0;
        loop {
            let response = self
                .call(
                    "getUpdates",
                    json!({
                        "offset": offset, "timeout": 15, "allowed_updates": ["message"]
                    }),
                )
                .await?;
            for update in response["result"]
                .as_array()
                .context("invalid Telegram update list")?
            {
                let id = update["update_id"]
                    .as_i64()
                    .context("missing Telegram update ID")?;
                let message = &update["message"];
                if message["chat"]["type"] == "private"
                    && message["from"]["is_bot"] != true
                    && let (Some(chat), Some(sender), Some(text)) = (
                        message["chat"]["id"].as_i64(),
                        message["from"]["id"].as_i64(),
                        message["text"].as_str(),
                    )
                    && !text.trim().is_empty()
                {
                    let mut event = dm(
                        id.to_string(),
                        chat.to_string(),
                        sender.to_string(),
                        text.to_owned(),
                    );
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

    pub(super) async fn post(&self, chat: &str, text: &str) -> Result<()> {
        self.call("sendMessage", json!({"chat_id": chat, "text": text}))
            .await?;
        Ok(())
    }
}
