//! Built-in text messaging. Pairing and ordinary sessions use the same account.

mod discord;
mod feishu;
mod telegram;
#[cfg(test)]
mod tests;
mod wecom;

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder};
use serde_json::Value;
use tokio::{sync::mpsc, task::JoinSet};

use super::channel::{
    ActionError, ActionReply, AdapterRecord, BridgeRecord, Capabilities, ChatKind, ChatRef, Hello,
    LengthUnit, MessageEvent, PROTOCOL_VERSION, Sender, error_code,
};
use super::{config::GroupConfig, setup, supervisor::ConnectionState};

type Status = tokio::sync::watch::Sender<ConnectionState>;

enum Account {
    Telegram(telegram::Telegram),
    Discord(discord::Discord),
    Feishu(feishu::Feishu),
    Wecom(wecom::Wecom),
}

/// The receiver and pending sends belong to the connection. Dropping it also stops
/// long polling or releases the callback listener when leaving the pairing wizard.
pub(super) struct Session {
    pub hello: Hello,
    account: Arc<Account>,
    messages: mpsc::Receiver<MessageEvent>,
    pending: Option<mpsc::Sender<MessageEvent>>,
    tasks: JoinSet<Result<ActionReply>>,
}

impl Session {
    pub fn open(id: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        Self::open_with_groups(id, lookup, &[])
    }

    pub(super) fn open_with_groups(
        id: &str,
        lookup: impl Fn(&str) -> Option<String>,
        groups: &[GroupConfig],
    ) -> Result<Self> {
        let platform = setup::platform(id).context("unsupported chat platform")?;
        let lookup = |key: &str| {
            lookup(key)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let instance = lookup(platform.instance_env).unwrap_or_else(|| id.to_owned());
        // A connection kept from before a network change can swallow a post, and
        // then nobody knows whether it arrived. A new one fails to connect
        // instead, so the post can be sent again.
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(25))
            .user_agent(concat!("Vanora/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let (account, limit, unit) = match id {
            "telegram" => (
                Account::Telegram(telegram::Telegram::new(client, lookup, &instance, groups)?),
                4096,
                LengthUnit::Utf16,
            ),
            "discord" => (
                Account::Discord(discord::Discord::new(client, lookup)?),
                2000,
                LengthUnit::Utf16,
            ),
            "feishu" => (
                Account::Feishu(feishu::Feishu::new(client, lookup)?),
                3000,
                LengthUnit::Bytes,
            ),
            "wecom" => (
                Account::Wecom(wecom::Wecom::new(client, lookup)?),
                2048,
                LengthUnit::Bytes,
            ),
            _ => bail!("unknown built-in channel {id:?}"),
        };
        let account = Arc::new(account);
        let mut capabilities = Capabilities::minimal(limit);
        capabilities.text.length_unit = unit;
        capabilities.addressing.post_returns_id = false;
        let hello = Hello {
            protocol: PROTOCOL_VERSION,
            channel: id.to_owned(),
            instance,
            account: None,
            capabilities,
        };
        let (tx, messages) = mpsc::channel(64);
        let tasks = JoinSet::new();
        Ok(Self {
            hello,
            account,
            messages,
            pending: Some(tx),
            tasks,
        })
    }

    /// Start receiving only after the supervisor has claimed the account. Bind callback
    /// ports before advertising readiness so setup reports a port conflict immediately.
    pub fn start(&mut self) -> Result<()> {
        self.start_with_status(Status::default())
    }

    pub(super) fn start_with_status(&mut self, status: Status) -> Result<()> {
        let tx = self.pending.take().context("account already started")?;
        let account = self.account.clone();
        let receive = match account.as_ref() {
            Account::Feishu(bot) => bot.listen(tx.clone())?,
            Account::Wecom(bot) => bot.listen(tx.clone())?,
            _ => {
                self.tasks.spawn(async move {
                    match account.as_ref() {
                        Account::Telegram(bot) => bot.receive(tx, status).await?,
                        Account::Discord(bot) => bot.receive(tx, status).await?,
                        _ => unreachable!(),
                    }
                    bail!("chat connection closed")
                });
                return Ok(());
            }
        };
        status.send_replace(ConnectionState::Connected);
        self.tasks.spawn(async move {
            let (listener, router) = receive;
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { tx.closed().await })
                .await?;
            bail!("callback listener closed")
        });
        Ok(())
    }

    /// Close the gateway or drain callback connections before replacing credentials.
    pub async fn close(&mut self) {
        self.messages.close();
        if !matches!(&*self.account, Account::Telegram(_)) {
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                while self.tasks.join_next().await.is_some() {}
            })
            .await;
        }
        // Wait for the listener to drop before a replacement account binds its port.
        self.tasks.shutdown().await;
    }

    pub async fn next(&mut self) -> Result<Option<AdapterRecord>> {
        tokio::select! {
            Some(message) = self.messages.recv() => Ok(Some(AdapterRecord::Message(Box::new(message)))),
            Some(task) = self.tasks.join_next() => {
                let reply = task.context("chat task failed")??;
                Ok(Some(AdapterRecord::Reply(reply)))
            },
        }
    }

    /// The next post that finished, once the account receives nothing any more.
    pub async fn next_reply(&mut self) -> Option<ActionReply> {
        loop {
            if let Ok(Ok(reply)) = self.tasks.join_next().await? {
                return Some(reply);
            }
        }
    }

    pub fn send(&mut self, record: BridgeRecord) {
        let id = record.action_id().unwrap_or_default().to_owned();
        if let Err(error) = self.post(record) {
            // The account itself is fine, so only this action fails.
            self.tasks.spawn(async move {
                Ok(ActionReply {
                    reply_to: id,
                    message_id: None,
                    ok: false,
                    error: Some(ActionError {
                        code: error_code::INVALID_REQUEST.into(),
                        message: error.to_string(),
                        permanent: true,
                        retry_after_ms: None,
                    }),
                })
            });
        }
    }

    fn post(&mut self, record: BridgeRecord) -> Result<()> {
        let BridgeRecord::Post(post) = record else {
            bail!("basic chat supports text posts only")
        };
        let telegram_thread = if let Account::Telegram(bot) = self.account.as_ref() {
            bot.validate_destination(&post.chat)?
        } else {
            ensure!(
                post.chat.kind == ChatKind::Dm && post.chat.thread_id.is_none(),
                "basic chat requires a direct message"
            );
            None
        };
        ensure!(
            post.document.attachments.is_empty() && post.document.buttons.is_empty(),
            "basic chat requires plain text"
        );
        let account = self.account.clone();
        self.tasks.spawn(async move {
            let chat = &post.chat.id;
            let text = &post.document.markdown;
            let result = match account.as_ref() {
                Account::Telegram(bot) => bot.post(chat, telegram_thread, text).await,
                Account::Discord(bot) => bot.post(chat, text).await,
                Account::Feishu(bot) => bot.post(chat, text).await,
                Account::Wecom(bot) => bot.post(chat, text).await,
            };
            Ok(ActionReply {
                reply_to: post.id,
                message_id: None,
                ok: result.is_ok(),
                error: result.err().map(|err| {
                    // Retrying an ambiguous POST could publish the reply twice.
                    let retry = err.downcast_ref::<reqwest::Error>().is_some_and(|e| {
                        e.is_connect() || e.status() == Some(reqwest::StatusCode::TOO_MANY_REQUESTS)
                    });
                    ActionError {
                        code: if retry {
                            error_code::TRANSIENT
                        } else {
                            error_code::OUTCOME_UNKNOWN
                        }
                        .into(),
                        message: err.to_string(),
                        permanent: !retry,
                        retry_after_ms: None,
                    }
                }),
            })
        });
        Ok(())
    }
}

pub(super) fn supported(id: &str) -> bool {
    setup::PLATFORMS
        .iter()
        .any(|platform| platform.adapter == id)
}

fn required(value: Option<String>, key: &str) -> Result<String> {
    value
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("{key} is required"))
}

fn api_base(value: Option<String>, default: &str) -> Result<String> {
    let base = value
        .as_deref()
        .unwrap_or(default)
        .trim()
        .trim_end_matches('/');
    ensure!(
        setup::is_acceptable_api_base(base),
        "API origin requires HTTPS or loopback HTTP"
    );
    Ok(base.to_owned())
}

async fn http(request: RequestBuilder) -> Result<Value> {
    // Telegram and WeCom carry credentials in the URL.
    let response = request
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)?;
    Ok(response.json().await.map_err(reqwest::Error::without_url)?)
}

fn dm(event_id: String, chat: String, sender: String, text: String) -> MessageEvent {
    MessageEvent {
        message_id: Some(event_id.clone()),
        event_id,
        chat: ChatRef {
            id: chat,
            kind: ChatKind::Dm,
            thread_id: None,
            title: None,
        },
        sender: Sender {
            id: sender,
            name: None,
            is_bot: false,
            dm_chat: None,
        },
        text,
        attachments: Vec::new(),
        reply_to: None,
        mention: false,
        timestamp_ms: 0,
        chat_capabilities: None,
    }
}

/// Each app shares its short-lived access token across concurrently active chats.
#[derive(Default)]
struct TokenCache(tokio::sync::Mutex<Option<(String, tokio::time::Instant)>>);

impl TokenCache {
    async fn get(&self, fetch: impl Future<Output = Result<(String, u64)>>) -> Result<String> {
        let mut cache = self.0.lock().await;
        if let Some((token, expiry)) = cache.as_ref()
            && *expiry > tokio::time::Instant::now()
        {
            return Ok(token.clone());
        }
        let (token, lifetime) = fetch.await?;
        let ttl = Duration::from_secs(lifetime.min(7200).saturating_sub(60));
        *cache = Some((token.clone(), tokio::time::Instant::now() + ttl));
        Ok(token)
    }
}

type Listener = (tokio::net::TcpListener, axum::Router);

fn callback_listener(addr: std::net::SocketAddr, router: axum::Router) -> Result<Listener> {
    let socket = std::net::TcpListener::bind(addr)
        .with_context(|| format!("bind callback listener on {addr}"))?;
    socket.set_nonblocking(true)?;
    Ok((tokio::net::TcpListener::from_std(socket)?, router))
}

fn callback_address(value: Option<String>, port: u16) -> Result<std::net::SocketAddr> {
    let addr: std::net::SocketAddr = value
        .unwrap_or_else(|| format!("127.0.0.1:{port}"))
        .parse()?;
    ensure!(
        addr.ip().is_loopback(),
        "forward HTTPS callbacks to a loopback address"
    );
    Ok(addr)
}

fn fresh(timestamp: &str) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    timestamp
        .parse::<u64>()
        .is_ok_and(|t| t.abs_diff(now) <= 300)
}

fn matches_secret(a: &str, b: &str) -> bool {
    super::setup::constant_time_eq(a.as_bytes(), b.as_bytes())
}
