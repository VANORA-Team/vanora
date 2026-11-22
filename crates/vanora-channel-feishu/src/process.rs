//! The Feishu/Lark channel adapter process.
//!
//! [`run`] speaks the channel protocol on standard input and output and
//! receives Feishu callbacks on the address in `FEISHU_LISTEN`. Both the
//! standalone `vanora-channel-feishu` binary and `vanora channel feishu` call it.

use std::{sync::Arc, time::Duration};

use crate::{
    FeishuAdapter, FeishuApi, FeishuConfig, Webhook, adapter::error_reply, channel_hello, server,
};
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use tokio::{
    io::{BufReader, Stdin, stdin, stdout},
    sync::{Semaphore, mpsc},
};
use vanora_channel::{
    ActionError, AdapterRecord, BridgeRecord, HelloOk, MAX_RECORD_BYTES, PROTOCOL_VERSION,
    RecordReader, codec::write_record, error_code,
};

/// Adapter records waiting for the writer task.
const RECORD_CAPACITY: usize = 64;
/// Actions executed at the same time. The bridge sends one action per chat
/// at a time, so this bounds how many chats are served in parallel.
const MAX_CONCURRENT_ACTIONS: usize = 16;
/// First wait before asking Feishu for the bot identity again.
const BOT_INFO_RETRY: Duration = Duration::from_secs(5);
/// Longest wait between bot identity lookups.
const BOT_INFO_MAX_RETRY: Duration = Duration::from_secs(300);

type BridgeReader = RecordReader<BufReader<Stdin>>;

/// Run the adapter, configured from the environment, until the bridge closes
/// the channel.
pub async fn run() -> Result<()> {
    let config = FeishuConfig::from_env()?;
    let mut bridge_out = stdout();
    write_record(
        &mut bridge_out,
        &AdapterRecord::Hello(channel_hello(&config)),
    )
    .await?;
    let mut bridge_in = RecordReader::new(BufReader::new(stdin()), MAX_RECORD_BYTES);
    let hello_ok = read_hello_ok(&mut bridge_in).await?;
    std::fs::create_dir_all(&hello_ok.spool_dir).with_context(|| {
        format!(
            "create the bridge spool directory {}",
            hello_ok.spool_dir.display()
        )
    })?;

    let api = FeishuApi::new(&config)?;
    let adapter = Arc::new(FeishuAdapter::new(api, hello_ok.spool_dir));
    match config.bot_open_id.clone() {
        Some(open_id) => adapter.set_bot_open_id(open_id),
        None => {
            tokio::spawn(resolve_bot_identity(Arc::clone(&adapter)));
        }
    }
    let (records, mut pending) = mpsc::channel(RECORD_CAPACITY);
    let webhook = Webhook::new(config, Arc::clone(&adapter), records.clone());

    let writer = tokio::spawn(async move {
        while let Some(record) = pending.recv().await {
            if let Err(error) = write_record(&mut bridge_out, &record).await {
                eprintln!("feishu: write a bridge record: {error:#}");
                break;
            }
        }
    });

    tokio::select! {
        result = server::serve(webhook) => result?,
        result = forward_actions(bridge_in, adapter, records) => result?,
    }
    writer.abort();
    Ok(())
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

/// Read bridge actions and run each in its own task, at most
/// [`MAX_CONCURRENT_ACTIONS`] at a time, so one slow chat cannot hold up the
/// replies of others. Every action gets exactly one reply, including records
/// the adapter cannot decode.
async fn forward_actions(
    mut bridge_in: BridgeReader,
    adapter: Arc<FeishuAdapter>,
    records: mpsc::Sender<AdapterRecord>,
) -> Result<()> {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_ACTIONS));
    loop {
        let Some(line) = bridge_in.next_record().await? else {
            return Ok(());
        };
        let record = match serde_json::from_slice::<BridgeRecord>(&line) {
            Ok(BridgeRecord::HelloOk(_)) => {
                eprintln!("feishu: ignoring a second hello_ok from the bridge");
                continue;
            }
            Ok(record) => record,
            Err(error) => {
                match rejected_record(&line, &error) {
                    Some(reply) => records
                        .send(reply)
                        .await
                        .map_err(|_| anyhow!("the bridge stopped accepting records"))?,
                    None => eprintln!("feishu: ignoring an undecodable bridge record: {error}"),
                }
                continue;
            }
        };
        let permit = Arc::clone(&permits)
            .acquire_owned()
            .await
            .context("the action limiter closed")?;
        let adapter = Arc::clone(&adapter);
        let records = records.clone();
        tokio::spawn(async move {
            let _permit = permit;
            run_action(adapter, record, records).await;
        });
    }
}

/// Execute one action and send its records. A panicking action still gets a
/// failed reply.
async fn run_action(
    adapter: Arc<FeishuAdapter>,
    record: BridgeRecord,
    records: mpsc::Sender<AdapterRecord>,
) {
    let id = record.action_id().map(str::to_owned);
    let outcome = tokio::spawn(async move { adapter.execute(record).await }).await;
    let replies = match outcome {
        Ok(Some(outcome)) => outcome.into_records(),
        Ok(None) => Vec::new(),
        Err(error) => {
            eprintln!("feishu: an action task failed: {error}");
            id.map(|id| {
                vec![AdapterRecord::Reply(error_reply(
                    id,
                    ActionError {
                        code: error_code::TRANSIENT.into(),
                        message: "the Feishu adapter failed while running the action".into(),
                        retry_after_ms: None,
                        permanent: false,
                    },
                ))]
            })
            .unwrap_or_default()
        }
    };
    for reply in replies {
        if records.send(reply).await.is_err() {
            return;
        }
    }
}

/// The reply to a record the adapter cannot decode, when it names an id.
fn rejected_record(line: &[u8], error: &serde_json::Error) -> Option<AdapterRecord> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())?;
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("untyped");
    Some(AdapterRecord::Reply(error_reply(
        id.to_owned(),
        ActionError {
            code: error_code::INVALID_REQUEST.into(),
            message: format!("the Feishu adapter cannot decode this {kind} record: {error}"),
            retry_after_ms: None,
            permanent: true,
        },
    )))
}

async fn read_hello_ok(bridge_in: &mut BridgeReader) -> Result<HelloOk> {
    let Some(line) = bridge_in.next_record().await? else {
        return Err(anyhow!(
            "the bridge closed the channel before the handshake"
        ));
    };
    let record: BridgeRecord =
        serde_json::from_slice(&line).context("decode the bridge handshake")?;
    let BridgeRecord::HelloOk(hello_ok) = record else {
        return Err(anyhow!(
            "the bridge sent {record:?} instead of a hello_ok handshake"
        ));
    };
    if hello_ok.protocol != PROTOCOL_VERSION {
        return Err(anyhow!(
            "the bridge speaks protocol {} but this adapter speaks {PROTOCOL_VERSION}",
            hello_ok.protocol
        ));
    }
    Ok(hello_ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_error(line: &[u8]) -> serde_json::Error {
        serde_json::from_slice::<BridgeRecord>(line).expect_err("undecodable")
    }

    #[test]
    fn unknown_records_with_an_id_are_rejected() {
        let line = br#"{"type":"react","id":"a1","emoji":"+1"}"#;
        let Some(AdapterRecord::Reply(reply)) = rejected_record(line, &decode_error(line)) else {
            panic!("expected a reply");
        };
        assert_eq!(reply.reply_to, "a1");
        assert!(!reply.ok);
        let error = reply.error.expect("error");
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert!(error.permanent);
        assert!(error.message.contains("react"));
    }

    #[test]
    fn malformed_actions_with_an_id_are_rejected() {
        let line = br#"{"type":"post","id":"a2","chat":"not-a-chat"}"#;
        let Some(AdapterRecord::Reply(reply)) = rejected_record(line, &decode_error(line)) else {
            panic!("expected a reply");
        };
        assert_eq!(reply.reply_to, "a2");
    }

    #[test]
    fn records_without_an_id_are_only_logged() {
        for line in [
            &b"not json"[..],
            br#"{"type":"post"}"#,
            br#"{"type":"post","id":"  "}"#,
            br#"[1,2]"#,
        ] {
            assert!(rejected_record(line, &decode_error(line)).is_none());
        }
    }
}
