//! The Feishu/Lark channel adapter process.
//!
//! [`run`] speaks the channel protocol on standard input and output and
//! receives Feishu callbacks on the address in `FEISHU_LISTEN`. Both the
//! standalone `vanora-channel-feishu` binary calls it.

use std::{future::Future, sync::Arc, time::Duration};

use crate::{
    FeishuAdapter, FeishuApi, FeishuConfig, Webhook, adapter::ACTION_DEADLINE, channel_hello,
    server,
};
use anyhow::{Context, Result};
use tokio::{
    io::{BufReader, stdin, stdout},
    sync::mpsc,
    time::Instant,
};
use vanora_plugin_sdk::channel::{
    ActionError, AdapterRecord, AdapterSession, BridgeRecord, HelloOk, error_code,
    sdk::{
        self, DURABLE_INBOUND, InboundFilter, InboundJournal, Performed, Platform, ServeOptions,
    },
};

/// Adapter records waiting for the writer.
const RECORD_CAPACITY: usize = 64;
/// Actions executed at the same time. The bridge sends one action per chat
/// at a time, so this bounds how many chats are served in parallel.
const MAX_CONCURRENT_ACTIONS: usize = 16;
/// Time between an action's own Feishu deadline and the runner's reply, so
/// the action normally reports its own result. The reply still comes well
/// before the bridge stops waiting after 30 seconds.
const REPLY_MARGIN: Duration = Duration::from_secs(2);
/// First wait before asking Feishu for the bot identity again.
const BOT_INFO_RETRY: Duration = Duration::from_secs(5);
/// Longest wait between bot identity lookups.
const BOT_INFO_MAX_RETRY: Duration = Duration::from_secs(300);

/// Run the adapter, configured from the environment, until the bridge closes
/// the channel.
pub async fn run() -> Result<()> {
    let config = FeishuConfig::from_env()?;
    let mut hello = channel_hello(&config);
    hello
        .capabilities
        .extensions
        .insert(DURABLE_INBOUND.into(), true.into());
    let session = AdapterSession::start(BufReader::new(stdin()), stdout(), hello).await?;
    let hello_ok = session.hello_ok().clone();

    let api = FeishuApi::new(&config)?;
    let filter = InboundFilter::new(&config.instance, &hello_ok);
    let adapter = Arc::new(FeishuAdapter::new(api, hello_ok.spool_dir.clone()).with_filter(filter));
    match config.bot_open_id.clone() {
        Some(open_id) => adapter.set_bot_open_id(open_id),
        None => {
            tokio::spawn(resolve_bot_identity(Arc::clone(&adapter)));
        }
    }
    let (records, inbox) = mpsc::channel(RECORD_CAPACITY);
    let (webhook, durable_inbound) =
        build_webhook(config, Arc::clone(&adapter), records, &hello_ok)?;

    tokio::select! {
        result = async {
            if durable_inbound {
                webhook.recover().await.context("recover Feishu callbacks")?;
            }
            server::serve(webhook).await
        } => result,
        result = sdk::serve(session, adapter, inbox, serve_options()) => result,
    }
}

fn build_webhook(
    config: FeishuConfig,
    adapter: Arc<FeishuAdapter>,
    records: mpsc::Sender<AdapterRecord>,
    hello_ok: &HelloOk,
) -> Result<(Arc<Webhook>, bool)> {
    if hello_ok.durable_inbound {
        let journal = InboundJournal::open(&hello_ok.spool_dir, &config.instance)?;
        Ok((Webhook::durable(config, adapter, records, journal), true))
    } else {
        Ok((Webhook::new(config, adapter, records), false))
    }
}

fn serve_options() -> ServeOptions {
    ServeOptions::new("feishu")
        .with_deadline(ACTION_DEADLINE + REPLY_MARGIN)
        .with_concurrency(MAX_CONCURRENT_ACTIONS)
}

impl Platform for FeishuAdapter {
    fn perform(
        &self,
        action: BridgeRecord,
        deadline: Instant,
    ) -> impl Future<Output = Performed> + Send {
        self.perform_until(action, deadline)
    }

    /// Every published part carries a Feishu `uuid` derived from the action
    /// id, so a repeated post cannot publish a part twice.
    fn repeatable(&self, _action: &BridgeRecord) -> bool {
        true
    }
}

impl FeishuAdapter {
    /// Run one action for the SDK runner, which replies on its own at
    /// `deadline`.
    async fn perform_until(&self, action: BridgeRecord, deadline: Instant) -> Performed {
        // An action that waited for a slot gets less than its usual time.
        let feishu_deadline = deadline
            .checked_sub(REPLY_MARGIN)
            .unwrap_or(deadline)
            .min(Instant::now() + ACTION_DEADLINE);
        match self.execute_until(action, feishu_deadline).await {
            Some(outcome) => outcome.into_performed(),
            // `serve` answers the handshake itself, and every other record
            // has an id.
            None => Performed::failed(ActionError {
                code: error_code::INVALID_REQUEST.into(),
                message: "the record is not an action".into(),
                retry_after_ms: None,
                permanent: true,
            }),
        }
    }
}

/// Look up the bot's open_id until Feishu answers. Until then no group
/// message counts as mentioning the bot.
async fn resolve_bot_identity(adapter: Arc<FeishuAdapter>) {
    let mut wait = BOT_INFO_RETRY;
    loop {
        match adapter.resolve_bot_open_id().await {
            Ok(_) => return,
            Err(error) => {
                eprintln!(
                    "feishu: look up the bot's open_id (set FEISHU_BOT_OPEN_ID to skip this): {}; retrying in {}s",
                    error.message,
                    wait.as_secs()
                );
            }
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(BOT_INFO_MAX_RETRY);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use vanora_plugin_sdk::channel::{ChatKind, ChatRef, TypingAction, protocol::ActionOptions};

    use super::*;

    fn adapter() -> FeishuAdapter {
        let config = FeishuConfig {
            app_id: "cli_1".into(),
            app_secret: "secret".into(),
            verification_token: None,
            encrypt_key: None,
            listen: "127.0.0.1:8090".parse().expect("address"),
            api_base: "http://127.0.0.1:1".into(),
            instance: "feishu".into(),
            bot_open_id: None,
        };
        FeishuAdapter::new(
            FeishuApi::new(&config).expect("api"),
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
    fn the_action_deadline_leaves_room_before_the_bridge_gives_up() {
        let options = serve_options();
        assert!(options.action_deadline > ACTION_DEADLINE);
        assert!(options.action_deadline < Duration::from_secs(30));
        assert_eq!(options.max_concurrent_actions, Some(MAX_CONCURRENT_ACTIONS));
    }

    #[test]
    fn deduplicated_posts_may_be_sent_again() {
        let post = BridgeRecord::Post(Box::new(vanora_plugin_sdk::channel::PostAction {
            id: "a1".into(),
            chat: chat(),
            document: vanora_plugin_sdk::channel::Document {
                markdown: "hello".into(),
                buttons: Vec::new(),
                attachments: Vec::new(),
            },
            reply_to: None,
            options: ActionOptions::default(),
        }));
        assert!(adapter().repeatable(&post));
    }

    #[tokio::test]
    async fn performed_actions_carry_the_adapter_outcome() {
        let typing = BridgeRecord::Typing(TypingAction {
            id: "a1".into(),
            chat: chat(),
        });
        let deadline = Instant::now() + serve_options().action_deadline;
        let performed = adapter().perform(typing, deadline).await;
        assert_eq!(performed.result, Ok(None));
        assert!(performed.notices.is_empty());
    }

    #[test]
    fn build_webhook_skips_inbound_journal_when_bridge_disables_durability() {
        let dir = std::env::temp_dir().join(format!(
            "vanora-feishu-nondurable-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("spool dir");
        let config = FeishuConfig {
            app_id: "cli_1".into(),
            app_secret: "secret".into(),
            verification_token: None,
            encrypt_key: None,
            listen: "127.0.0.1:8090".parse().expect("address"),
            api_base: "http://127.0.0.1:1".into(),
            instance: "feishu".into(),
            bot_open_id: None,
        };
        let hello_ok = HelloOk {
            protocol: vanora_plugin_sdk::channel::PROTOCOL_VERSION,
            bridge: "test".into(),
            spool_dir: dir.clone(),
            locale: "en".into(),
            allowed_senders: None,
            durable_inbound: false,
        };
        let (records, _inbox) = mpsc::channel(4);
        let (_webhook, durable) =
            build_webhook(config, Arc::new(adapter()), records, &hello_ok).expect("webhook");
        assert!(!durable);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
