//! WeCom (企业微信) channel adapter.
//!
//! Inbound callbacks arrive over HTTP on `WECOM_LISTEN`; outbound messages use
//! the WeCom REST API. The adapter speaks the channel protocol on stdin/stdout
//! like every other adapter.

mod client;
mod config;
mod crypto;
mod inbound;
mod outbound;
mod server;
mod xml;

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader, stdin, stdout},
    net::TcpListener,
    sync::mpsc,
};
use vanora_channel::{
    ActionError, ActionReply, AdapterRecord, BridgeRecord, Capabilities, Hello, LengthUnit,
    MAX_RECORD_BYTES, MessageEvent, PROTOCOL_VERSION, error_code, read_record, validate_hello,
    write_record,
};

use crate::{client::WecomClient, config::Config, crypto::Crypto, server::AppState};

const MAX_TEXT_BYTES: usize = 2048;
const INBOUND_QUEUE: usize = 256;
const ACTION_QUEUE: usize = 64;

#[tokio::main]
async fn main() -> Result<()> {
    run(Config::from_env()?).await
}

async fn run(config: Config) -> Result<()> {
    if !is_loopback_listen(&config.listen) && std::env::var_os("WECOM_ALLOW_PLAINTEXT").is_none() {
        bail!(
            "refusing to bind the WeCom callback on {} without TLS; set WECOM_ALLOW_PLAINTEXT=1 only behind a TLS reverse proxy",
            config.listen
        );
    }
    let crypto = Crypto::new(&config.token, &config.encoding_aes_key)?;
    let client = WecomClient::new(&config);
    let (inbound, inbound_rx) = mpsc::channel(INBOUND_QUEUE);
    let state = Arc::new(AppState {
        crypto,
        inbound,
        corp_id: config.corp_id.clone(),
        agent_id: config.agent_id,
    });
    let listener = TcpListener::bind(&config.listen)
        .await
        .with_context(|| format!("bind WeCom callback listener {}", config.listen))?;
    eprintln!(
        "vanora wecom: callback listening on {}",
        listener.local_addr()?
    );
    let server = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, server::router(state)).await {
            eprintln!("vanora wecom: callback server stopped: {error}");
        }
    });
    let result = run_session(&client, BufReader::new(stdin()), stdout(), inbound_rx).await;
    server.abort();
    result
}

async fn run_session<R, W>(
    client: &WecomClient,
    mut reader: R,
    mut writer: W,
    mut inbound_rx: mpsc::Receiver<MessageEvent>,
) -> Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    handshake(&mut reader, &mut writer).await?;
    // Inbound callbacks and bridge actions arrive independently. Reading in a
    // separate task keeps a cancelled `read_record` from losing a partially
    // buffered line while the writer handles an inbound message.
    let (actions, mut action_rx) = mpsc::channel(ACTION_QUEUE);
    let reader_task = tokio::spawn(async move {
        if let Err(error) = read_actions(reader, actions).await {
            eprintln!("vanora wecom: channel reader stopped: {error:#}");
        }
    });
    let result = loop {
        tokio::select! {
            action = action_rx.recv() => {
                let Some(action) = action else {
                    break Ok(());
                };
                if let Err(error) = handle_action(&mut writer, client, action).await {
                    break Err(error);
                }
            }
            message = inbound_rx.recv() => {
                let Some(message) = message else {
                    break Ok(());
                };
                let record = AdapterRecord::Message(Box::new(message));
                if let Err(error) = write_record(&mut writer, &record).await {
                    break Err(error);
                }
            }
        }
    };
    reader_task.abort();
    result
}

async fn handshake<R, W>(reader: &mut R, writer: &mut W) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let hello = hello();
    validate_hello(&hello)?;
    write_record(writer, &AdapterRecord::Hello(hello)).await?;
    let line = read_record(reader, MAX_RECORD_BYTES)
        .await?
        .ok_or_else(|| anyhow!("bridge closed the channel before the handshake"))?;
    let record: BridgeRecord =
        serde_json::from_slice(&line).context("decode the bridge handshake")?;
    let BridgeRecord::HelloOk(hello_ok) = record else {
        bail!("bridge sent {record:?} instead of a hello_ok handshake");
    };
    if hello_ok.protocol != PROTOCOL_VERSION {
        bail!(
            "bridge protocol version {} is not supported by this adapter (expected {PROTOCOL_VERSION})",
            hello_ok.protocol
        );
    }
    Ok(())
}

async fn read_actions<R>(mut reader: R, actions: mpsc::Sender<BridgeRecord>) -> Result<()>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let Some(line) = read_record(&mut reader, MAX_RECORD_BYTES).await? else {
            return Ok(());
        };
        let record: BridgeRecord =
            serde_json::from_slice(&line).context("decode a bridge record")?;
        match record {
            BridgeRecord::HelloOk(_) => bail!("bridge sent a second hello_ok handshake"),
            action => {
                if actions.send(action).await.is_err() {
                    return Ok(());
                }
            }
        }
    }
}

async fn handle_action<W>(writer: &mut W, client: &WecomClient, action: BridgeRecord) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    match action {
        BridgeRecord::Post(post) => {
            let reply = match client
                .send_message(&post.chat.id, &post.document.markdown)
                .await
            {
                Ok(message_id) => ActionReply {
                    reply_to: post.id.clone(),
                    ok: true,
                    message_id,
                    error: None,
                },
                Err(failure) => ActionReply {
                    reply_to: post.id.clone(),
                    ok: false,
                    message_id: None,
                    error: Some(failure.action_error()),
                },
            };
            write_record(writer, &AdapterRecord::Reply(reply)).await?;
        }
        BridgeRecord::Edit(edit) => {
            unsupported(writer, edit.id, "message edits").await?;
        }
        BridgeRecord::Delete(delete) => {
            unsupported(writer, delete.id, "message deletes").await?;
        }
        BridgeRecord::Typing(typing) => {
            unsupported(writer, typing.id, "typing indicators").await?;
        }
        BridgeRecord::AnswerAction(answer) => {
            unsupported(writer, answer.id, "button acknowledgements").await?;
        }
        BridgeRecord::HelloOk(_) => {}
    }
    Ok(())
}

async fn unsupported<W>(writer: &mut W, action_id: String, feature: &str) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let reply = ActionReply {
        reply_to: action_id,
        ok: false,
        message_id: None,
        error: Some(ActionError {
            code: error_code::UNSUPPORTED.into(),
            message: format!("WeCom does not support {feature}"),
            retry_after_ms: None,
            permanent: true,
        }),
    };
    write_record(writer, &AdapterRecord::Reply(reply)).await
}

fn hello() -> Hello {
    Hello {
        protocol: PROTOCOL_VERSION,
        channel: "wecom".into(),
        instance: "wecom".into(),
        account: None,
        capabilities: capabilities(),
    }
}

fn is_loopback_listen(listen: &str) -> bool {
    listen
        .parse::<std::net::SocketAddr>()
        .map(|address| address.ip().is_loopback())
        .unwrap_or(false)
}

fn capabilities() -> Capabilities {
    let mut capabilities = Capabilities::minimal(MAX_TEXT_BYTES);
    capabilities.text.length_unit = LengthUnit::Bytes;
    capabilities
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_binds_are_loopback_only() {
        assert!(is_loopback_listen("127.0.0.1:8091"));
        assert!(is_loopback_listen("[::1]:8091"));
        assert!(!is_loopback_listen("0.0.0.0:8091"));
        assert!(!is_loopback_listen("localhost:8091"));
    }

    #[test]
    fn capabilities_match_the_wecom_surface() {
        let capabilities = capabilities();
        assert_eq!(capabilities.text.max_len, MAX_TEXT_BYTES);
        assert_eq!(capabilities.text.length_unit, LengthUnit::Bytes);
        assert!(!capabilities.buttons.supported);
        assert!(!capabilities.edit.supported);
        assert!(!capabilities.streaming.native_draft);
        assert!(!capabilities.threads.supported);
        assert!(!capabilities.typing);
        assert!(!capabilities.reply);
        assert!(!capabilities.delete.supported);
        assert!(capabilities.async_send);
        capabilities.validate().expect("valid capabilities");
    }
}
