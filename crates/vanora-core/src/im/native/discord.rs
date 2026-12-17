//! Discord direct messages over the gateway and REST API.

use super::{ConnectionState, MessageEvent, Status, api_base, dm, http, required};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{sync::mpsc, time};
use tokio_tungstenite::{connect_async, tungstenite::Message};

pub(super) struct Discord {
    client: Client,
    api: String,
    gateway: Option<String>,
    token: String,
}

impl Discord {
    pub(super) fn new(client: Client, lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        Ok(Self {
            client,
            api: api_base(lookup("DISCORD_API_BASE"), "https://discord.com/api/v10")?,
            gateway: lookup("DISCORD_GATEWAY_URL"),
            token: required(lookup("DISCORD_BOT_TOKEN"), "DISCORD_BOT_TOKEN")?,
        })
    }

    pub(super) async fn receive(
        &self,
        tx: mpsc::Sender<MessageEvent>,
        status: Status,
    ) -> Result<()> {
        let endpoint = match &self.gateway {
            Some(url) => url.clone(),
            None => {
                let info = http(
                    self.client
                        .get(format!("{}/gateway/bot", self.api))
                        .header("Authorization", format!("Bot {}", self.token)),
                )
                .await?;
                info["url"]
                    .as_str()
                    .context("missing Discord gateway URL")?
                    .to_owned()
            }
        };
        let mut url = url::Url::parse(&endpoint)?;
        ensure!(
            url.scheme() == "wss"
                || (url.scheme() == "ws"
                    && super::setup::is_acceptable_api_base(&endpoint.replacen("ws:", "http:", 1))),
            "Discord gateway requires WSS or loopback WS"
        );
        url.query_pairs_mut()
            .append_pair("v", "10")
            .append_pair("encoding", "json");
        let (mut socket, _) =
            time::timeout(Duration::from_secs(15), connect_async(url.as_str())).await??;
        let hello = time::timeout(Duration::from_secs(15), socket.next())
            .await?
            .context("Discord closed before hello")??;
        let hello: Value = serde_json::from_slice(&hello.into_data())?;
        let period = hello["d"]["heartbeat_interval"]
            .as_u64()
            .context("missing Discord heartbeat")?;
        ensure!(
            hello["op"] == 10 && (1..=120_000).contains(&period),
            "invalid Discord hello"
        );
        // DIRECT_MESSAGES is sufficient for text addressed directly to the bot.
        let identify = json!({"op": 2, "d": {"token": self.token, "intents": 1 << 12,
            "properties": {"os":std::env::consts::OS, "browser":"vanora", "device":"vanora"}}});
        socket
            .send(Message::Text(identify.to_string().into()))
            .await?;
        let mut heartbeat = time::interval(Duration::from_millis(period));
        let mut sequence = None;
        let mut waiting = false;
        loop {
            tokio::select! {
                _ = tx.closed() => {
                    socket.close(None).await?;
                    return Ok(());
                }
                _ = heartbeat.tick() => ensure!(!waiting, "Discord heartbeat timed out"),
                frame = socket.next() => {
                    let text = match frame.context("Discord disconnected")?? {
                        Message::Text(text) => text,
                        Message::Close(Some(close)) => bail!("Discord closed the connection ({})", u16::from(close.code)),
                        Message::Close(None) => bail!("Discord disconnected"),
                        _ => continue,
                    };
                    let event: Value = serde_json::from_str(&text)?;
                    sequence = event["s"].as_i64().or(sequence);
                    match event["op"].as_u64() {
                        Some(0) if event["t"] == "READY" => {
                            status.send_replace(ConnectionState::Connected);
                            continue;
                        }
                        Some(0) if event["t"] == "MESSAGE_CREATE" => {
                            if let Some(message) = direct_message(&event["d"]) {
                                tx.send(message).await.context("Discord receiver closed")?;
                            }
                            continue;
                        }
                        Some(7 | 9) => bail!("Discord requested a new session"),
                        Some(11) => { waiting = false; continue; }
                        Some(1) => {},
                        _ => continue,
                    }
                }
            }
            let pulse = json!({"op":1,"d":sequence});
            socket.send(Message::Text(pulse.to_string().into())).await?;
            waiting = true;
        }
    }

    pub(super) async fn post(&self, chat: &str, text: &str) -> Result<()> {
        ensure!(
            !chat.is_empty() && chat.bytes().all(|b| b.is_ascii_digit()),
            "invalid Discord channel"
        );
        http(
            self.client
                .post(format!("{}/channels/{chat}/messages", self.api))
                .header("Authorization", format!("Bot {}", self.token))
                .json(&json!({"content":text, "allowed_mentions":{"parse":[]}})),
        )
        .await?;
        Ok(())
    }
}

fn direct_message(message: &Value) -> Option<MessageEvent> {
    if !message["guild_id"].is_null()
        || message["author"]["bot"] == true
        || !message["webhook_id"].is_null()
    {
        return None;
    }
    let text = message["content"]
        .as_str()
        .filter(|text| !text.trim().is_empty())?;
    Some(dm(
        message["id"].as_str()?.to_owned(),
        message["channel_id"].as_str()?.to_owned(),
        message["author"]["id"].as_str()?.to_owned(),
        text.to_owned(),
    ))
}
