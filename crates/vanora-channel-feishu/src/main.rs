//! Feishu/Lark channel adapter process.
//!
//! Speaks the channel protocol on standard input and output and receives
//! Feishu callbacks on the address in `FEISHU_LISTEN`.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use tokio::{
    io::{BufReader, Stdin, stdin, stdout},
    sync::mpsc,
};
use vanora_channel::{
    AdapterRecord, BridgeRecord, HelloOk, MAX_RECORD_BYTES, PROTOCOL_VERSION,
    codec::{read_record, write_record},
};
use vanora_channel_feishu::{
    FeishuAdapter, FeishuApi, FeishuConfig, Webhook, channel_hello, server,
};

/// Adapter records waiting for the writer task.
const RECORD_CAPACITY: usize = 64;

#[tokio::main]
async fn main() -> Result<()> {
    let config = FeishuConfig::from_env()?;
    let mut bridge_out = stdout();
    write_record(
        &mut bridge_out,
        &AdapterRecord::Hello(channel_hello(&config)),
    )
    .await?;
    let mut bridge_in = BufReader::new(stdin());
    let hello_ok = read_hello_ok(&mut bridge_in).await?;
    std::fs::create_dir_all(&hello_ok.spool_dir).with_context(|| {
        format!(
            "create the bridge spool directory {}",
            hello_ok.spool_dir.display()
        )
    })?;

    let api = FeishuApi::new(&config)?;
    let adapter = Arc::new(FeishuAdapter::new(api, hello_ok.spool_dir));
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

/// Read bridge actions and answer them one at a time, so replies keep the
/// order the bridge asked in.
async fn forward_actions(
    mut bridge_in: BufReader<Stdin>,
    adapter: Arc<FeishuAdapter>,
    records: mpsc::Sender<AdapterRecord>,
) -> Result<()> {
    loop {
        let Some(line) = read_record(&mut bridge_in, MAX_RECORD_BYTES).await? else {
            return Ok(());
        };
        let record: BridgeRecord =
            serde_json::from_slice(&line).context("decode a bridge record")?;
        if let Some(reply) = adapter.handle(record).await {
            records
                .send(AdapterRecord::Reply(reply))
                .await
                .map_err(|_| anyhow!("the bridge stopped accepting records"))?;
        }
    }
}

async fn read_hello_ok(bridge_in: &mut BufReader<tokio::io::Stdin>) -> Result<HelloOk> {
    let Some(line) = read_record(bridge_in, MAX_RECORD_BYTES).await? else {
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
