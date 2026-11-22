//! Discord channel adapter for the Vanora IM bridge.
//!
//! The adapter speaks the channel protocol on standard input and output, reads
//! Discord events from the gateway, and performs outbound actions over REST.

mod api;
mod capabilities;
mod config;
mod gateway;
mod normalize;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::{
    io::{BufReader, Stdin, stdin, stdout},
    sync::mpsc,
};
use vanora_channel::{
    ActionError, ActionReply, AdapterRecord, BridgeRecord, Hello, HelloOk, MAX_RECORD_BYTES,
    PROTOCOL_VERSION, RecordReader, codec::write_record, error_code, validate_hello,
};

use crate::{
    api::{ApiResult, DiscordApi},
    config::DiscordConfig,
    gateway::{Gateway, GatewayConfig},
};

/// How many adapter records may wait for the bridge.
const RECORD_QUEUE: usize = 64;
/// Upper bound on one action. The bridge waits 30 s for a reply and then
/// treats the outcome as unknown, so the adapter answers before that.
const ACTION_TIMEOUT: Duration = Duration::from_secs(25);

/// Run the adapter on standard input and output, configured from the
/// environment, until the bridge closes the channel. Both the standalone
/// `vanora-channel-discord` binary and `vanora channel discord` call this.
pub async fn run() -> Result<()> {
    let config = DiscordConfig::from_env()?;
    let api = DiscordApi::new(&config.api_base, &config.token)?;
    run_with(config, api).await
}

async fn run_with(config: DiscordConfig, api: DiscordApi) -> Result<()> {
    // The bridge waits only briefly for the handshake, so it comes before any
    // Discord call; the gateway task looks up its URL afterwards.
    let (hello_ok, mut bridge) = connect_bridge(capabilities::hello(&config.instance)).await?;
    let gateway_config = GatewayConfig {
        url: config.gateway_url.clone(),
        token: config.token.clone(),
        spool_dir: hello_ok.spool_dir.clone(),
    };
    let mut gateway =
        tokio::spawn(Gateway::new(api.clone(), gateway_config, bridge.records.clone()).run());

    loop {
        tokio::select! {
            result = &mut gateway => {
                return result.context("join the discord gateway task")?;
            }
            // Cancel safe: a record half read when another branch wins is kept.
            record = bridge.reader.next_record() => {
                let Some(record) = record? else {
                    return Ok(());
                };
                let action: BridgeRecord =
                    serde_json::from_slice(&record).context("decode a bridge record")?;
                if matches!(action, BridgeRecord::HelloOk(_)) {
                    bail!("the bridge sent a second hello_ok handshake");
                }
                // The bridge sends one action per chat at a time, so actions
                // for different chats run side by side without reordering.
                let api = api.clone();
                let records = bridge.records.clone();
                tokio::spawn(async move {
                    let reply = execute(&api, action, ACTION_TIMEOUT).await;
                    let _ = records.send(AdapterRecord::Reply(reply)).await;
                });
            }
        }
    }
}

/// The bridge connection after the handshake.
struct Bridge {
    reader: RecordReader<BufReader<Stdin>>,
    records: mpsc::Sender<AdapterRecord>,
}

/// Perform the channel handshake and start the record writer.
async fn connect_bridge(hello: Hello) -> Result<(HelloOk, Bridge)> {
    validate_hello(&hello)?;
    let mut writer = stdout();
    write_record(&mut writer, &AdapterRecord::Hello(hello)).await?;
    let mut reader = RecordReader::new(BufReader::new(stdin()), MAX_RECORD_BYTES);
    let record = reader
        .next_record()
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

/// Execute one outbound action within `limit` and build its only reply.
///
/// The action runs in its own task, so a panic or a stalled request still
/// produces a reply.
async fn execute(api: &DiscordApi, action: BridgeRecord, limit: Duration) -> ActionReply {
    let reply_to = action.action_id().unwrap_or_default().to_owned();
    let repeatable = !matches!(action, BridgeRecord::Post(_));
    let api = api.clone();
    let mut task = tokio::spawn(async move { perform(&api, &action).await });
    let outcome = match tokio::time::timeout(limit, &mut task).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => Err(unknown_outcome(
            repeatable,
            format!("the discord action failed: {error}"),
        )),
        Err(_) => {
            task.abort();
            Err(unknown_outcome(
                repeatable,
                format!(
                    "the discord action did not finish within {} s",
                    limit.as_secs_f32()
                ),
            ))
        }
    };
    match outcome {
        Ok(message_id) => ActionReply {
            reply_to,
            ok: true,
            message_id,
            error: None,
        },
        Err(error) => ActionReply {
            reply_to,
            ok: false,
            message_id: None,
            error: Some(error),
        },
    }
}

/// Perform one action and return the message id to report.
async fn perform(api: &DiscordApi, action: &BridgeRecord) -> ApiResult<Option<String>> {
    match action {
        BridgeRecord::Post(post) => api
            .post_message(&post.chat, &post.document, post.reply_to.as_deref())
            .await
            .map(Some),
        BridgeRecord::Edit(edit) => api
            .edit_message(&edit.chat, &edit.message_id, &edit.document)
            .await
            .map(|()| Some(edit.message_id.clone())),
        BridgeRecord::Delete(delete) => api
            .delete_message(&delete.chat, &delete.message_id)
            .await
            .map(|()| None),
        BridgeRecord::Typing(typing) => api.trigger_typing(&typing.chat).await.map(|()| None),
        // The deferred component callback was already posted when the press
        // arrived and Discord's type-6 callback carries no body, so answering
        // only correlates the action.
        BridgeRecord::AnswerAction(_) => Ok(None),
        BridgeRecord::HelloOk(_) => Err(ActionError {
            code: error_code::INVALID_REQUEST.to_owned(),
            message: "hello_ok is not an action".to_owned(),
            retry_after_ms: None,
            permanent: true,
        }),
    }
}

/// A failure after which Discord may or may not have applied the action. The
/// bridge must not repeat a post, or the message could appear twice.
fn unknown_outcome(repeatable: bool, message: String) -> ActionError {
    ActionError {
        code: error_code::TRANSIENT.to_owned(),
        message,
        retry_after_ms: None,
        permanent: !repeatable,
    }
}

#[cfg(test)]
mod tests {
    use vanora_channel::{
        ActionOptions, AnswerAction, ChatKind, ChatRef, Document, EditAction, PostAction,
    };

    use super::*;

    fn chat() -> ChatRef {
        ChatRef {
            id: "1180000000000000200".to_owned(),
            thread_id: None,
            kind: ChatKind::Group,
            title: None,
        }
    }

    fn document() -> Document {
        Document {
            markdown: "hello".to_owned(),
            buttons: Vec::new(),
            attachments: Vec::new(),
        }
    }

    fn post(id: &str) -> BridgeRecord {
        BridgeRecord::Post(Box::new(PostAction {
            id: id.to_owned(),
            chat: chat(),
            document: document(),
            reply_to: None,
            options: ActionOptions::default(),
        }))
    }

    fn edit(id: &str) -> BridgeRecord {
        BridgeRecord::Edit(Box::new(EditAction {
            id: id.to_owned(),
            chat: chat(),
            message_id: "1180000000000000800".to_owned(),
            document: document(),
            options: ActionOptions::default(),
        }))
    }

    /// A Discord stand-in that accepts connections and never answers.
    async fn silent_api() -> DiscordApi {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the silent server");
        let address = listener.local_addr().expect("silent server address");
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        DiscordApi::from_client(
            reqwest::Client::new(),
            &format!("http://{address}"),
            "bot-token",
        )
    }

    #[tokio::test]
    async fn a_stalled_action_still_gets_one_reply_before_the_deadline() {
        let api = silent_api().await;
        let limit = Duration::from_millis(200);
        let started = tokio::time::Instant::now();
        let (posted, edited) = tokio::join!(
            execute(&api, post("post-1"), limit),
            execute(&api, edit("edit-1"), limit)
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "both stalled actions are answered concurrently and in time"
        );

        assert_eq!(posted.reply_to, "post-1");
        assert!(!posted.ok);
        let error = posted.error.expect("post error");
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(error.permanent, "an unanswered post must not be repeated");

        assert_eq!(edited.reply_to, "edit-1");
        assert!(!edited.ok);
        assert!(
            !edited.error.expect("edit error").permanent,
            "an edit is idempotent and may be retried"
        );
    }

    #[tokio::test]
    async fn answers_reply_without_calling_discord() {
        let api = silent_api().await;
        let answer = BridgeRecord::AnswerAction(AnswerAction {
            id: "answer-1".to_owned(),
            action_id: "1180000000000000600".to_owned(),
            text: None,
            alert: false,
        });
        let reply = execute(&api, answer, Duration::from_secs(5)).await;
        assert_eq!(reply.reply_to, "answer-1");
        assert!(reply.ok);
        assert_eq!(reply.message_id, None);
    }
}
