//! Discord channel adapter for the Vanora IM bridge.
//!
//! The adapter speaks the channel protocol on standard input and output, reads
//! Discord events from the gateway, and performs outbound actions over REST.

mod api;
mod capabilities;
mod config;
mod gateway;
mod normalize;

use anyhow::{Context, Result, bail};
use tokio::{
    io::{BufReader, Stdin, stdin, stdout},
    sync::mpsc,
};
use vanora_channel::{
    ActionError, ActionReply, AdapterRecord, BridgeRecord, Hello, HelloOk, MAX_RECORD_BYTES,
    PROTOCOL_VERSION,
    codec::{read_record, write_record},
    validate_hello,
};

use crate::{
    api::DiscordApi,
    config::DiscordConfig,
    gateway::{Gateway, GatewayConfig},
};

/// How many adapter records may wait for the bridge.
const RECORD_QUEUE: usize = 64;

#[tokio::main]
async fn main() -> Result<()> {
    let config = DiscordConfig::from_env()?;
    let api = DiscordApi::new(&config.api_base, &config.token)?;
    let gateway_url = match &config.gateway_url {
        Some(url) => url.clone(),
        None => api.gateway_url().await?,
    };
    run(config, api, gateway_url).await
}

async fn run(config: DiscordConfig, api: DiscordApi, gateway_url: String) -> Result<()> {
    let (hello_ok, mut bridge) = connect_bridge(capabilities::hello(&config.instance)).await?;
    let (records, mut inbound) = mpsc::channel(RECORD_QUEUE);
    let gateway_config = GatewayConfig {
        url: gateway_url,
        token: config.token.clone(),
        spool_dir: hello_ok.spool_dir.clone(),
    };
    let mut gateway = tokio::spawn(Gateway::new(api.clone(), gateway_config, records).run());

    loop {
        tokio::select! {
            result = &mut gateway => {
                return result.context("join the discord gateway task")?;
            }
            Some(record) = inbound.recv() => {
                bridge.records.send(record).await.context("forward an adapter record")?;
            }
            record = read_record(&mut bridge.reader, MAX_RECORD_BYTES) => {
                let Some(record) = record? else {
                    return Ok(());
                };
                let action: BridgeRecord =
                    serde_json::from_slice(&record).context("decode a bridge record")?;
                let reply = handle_action(&api, action).await?;
                bridge.records.send(AdapterRecord::Reply(reply)).await.context("send an action reply")?;
            }
        }
    }
}

/// The bridge connection after the handshake.
struct Bridge {
    reader: BufReader<Stdin>,
    records: mpsc::Sender<AdapterRecord>,
}

/// Perform the channel handshake and start the record writer.
async fn connect_bridge(hello: Hello) -> Result<(HelloOk, Bridge)> {
    validate_hello(&hello)?;
    let mut writer = stdout();
    write_record(&mut writer, &AdapterRecord::Hello(hello)).await?;
    let mut reader = BufReader::new(stdin());
    let record = read_record(&mut reader, MAX_RECORD_BYTES)
        .await?
        .context("the bridge closed the channel before the handshake")?;
    let handshake: BridgeRecord =
        serde_json::from_slice(&record).context("decode the bridge handshake")?;
    let BridgeRecord::HelloOk(hello_ok) = handshake else {
        bail!("the bridge did not answer with a hello_ok handshake");
    };
    if hello_ok.protocol != PROTOCOL_VERSION {
        bail!(
            "bridge protocol version {} is not supported by this adapter (expected {PROTOCOL_VERSION})",
            hello_ok.protocol
        );
    }
    let (records, mut queue) = mpsc::channel(RECORD_QUEUE);
    tokio::spawn(async move {
        while let Some(record) = queue.recv().await {
            if let Err(error) = write_record(&mut writer, &record).await {
                eprintln!("vanora-channel-discord: write a bridge record: {error:#}");
                return;
            }
        }
    });
    Ok((hello_ok, Bridge { reader, records }))
}

/// Execute one outbound action and build its correlation reply.
async fn handle_action(api: &DiscordApi, action: BridgeRecord) -> Result<ActionReply> {
    let reply = match action {
        BridgeRecord::Post(post) => {
            let reply_to = post.id.clone();
            match api
                .post_message(&post.chat, &post.document, post.reply_to.as_deref())
                .await
            {
                Ok(message_id) => ActionReply {
                    reply_to,
                    ok: true,
                    message_id: Some(message_id),
                    error: None,
                },
                Err(error) => failure(reply_to, error),
            }
        }
        BridgeRecord::Edit(edit) => {
            let reply_to = edit.id.clone();
            match api
                .edit_message(&edit.chat, &edit.message_id, &edit.document)
                .await
            {
                Ok(()) => ActionReply {
                    reply_to,
                    ok: true,
                    message_id: Some(edit.message_id),
                    error: None,
                },
                Err(error) => failure(reply_to, error),
            }
        }
        BridgeRecord::Delete(delete) => {
            let reply_to = delete.id.clone();
            match api.delete_message(&delete.chat, &delete.message_id).await {
                Ok(()) => ActionReply {
                    reply_to,
                    ok: true,
                    message_id: None,
                    error: None,
                },
                Err(error) => failure(reply_to, error),
            }
        }
        BridgeRecord::Typing(typing) => {
            let reply_to = typing.id.clone();
            match api.trigger_typing(&typing.chat).await {
                Ok(()) => ActionReply {
                    reply_to,
                    ok: true,
                    message_id: None,
                    error: None,
                },
                Err(error) => failure(reply_to, error),
            }
        }
        // The deferred component callback was already posted when the press
        // arrived and Discord's type-6 callback carries no body, so answering
        // only correlates the action.
        BridgeRecord::AnswerAction(answer) => ActionReply {
            reply_to: answer.id,
            ok: true,
            message_id: None,
            error: None,
        },
        BridgeRecord::HelloOk(_) => bail!("the bridge sent a second hello_ok handshake"),
    };
    Ok(reply)
}

fn failure(reply_to: String, error: ActionError) -> ActionReply {
    ActionReply {
        reply_to,
        ok: false,
        message_id: None,
        error: Some(error),
    }
}
