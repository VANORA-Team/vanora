//! Discord channel adapter for the Vanora IM bridge.
//!
//! The adapter speaks the channel protocol on standard input and output, reads
//! Discord events from the gateway, and performs outbound actions over REST.

mod api;
mod capabilities;
mod config;
mod gateway;
mod normalize;

use std::{future::Future, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use tokio::{
    io::{BufReader, stdin, stdout},
    sync::mpsc,
    time::Instant,
};
use vanora_channel::{
    ActionError, AdapterSession, BridgeRecord, error_code,
    sdk::{self, InboundFilter, Performed, Platform, ServeOptions},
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
    let session = AdapterSession::start(
        BufReader::new(stdin()),
        stdout(),
        capabilities::hello(&config.instance),
    )
    .await?;
    let gateway_config = GatewayConfig {
        url: config.gateway_url.clone(),
        token: config.token.clone(),
        spool_dir: session.hello_ok().spool_dir.clone(),
        filter: InboundFilter::new(&config.instance, session.hello_ok()),
    };
    let (records, inbox) = mpsc::channel(RECORD_QUEUE);
    let mut gateway = tokio::spawn(Gateway::new(api.clone(), gateway_config, records).run());
    // The bridge sends one action per chat at a time, so actions for
    // different chats run side by side without reordering.
    tokio::select! {
        result = &mut gateway => result.context("join the discord gateway task")?,
        result = sdk::serve(session, Arc::new(api), inbox, serve_options()) => result,
    }
}

fn serve_options() -> ServeOptions {
    ServeOptions::new("discord").with_deadline(ACTION_TIMEOUT)
}

impl Platform for DiscordApi {
    fn perform(
        &self,
        action: BridgeRecord,
        _deadline: Instant,
    ) -> impl Future<Output = Performed> + Send {
        perform_action(self, action)
    }
}

/// Perform one action and report the message id.
async fn perform_action(api: &DiscordApi, action: BridgeRecord) -> Performed {
    let result: ApiResult<Option<String>> = match &action {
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
    };
    Performed::from(result)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tokio::io::{DuplexStream, ReadHalf, WriteHalf, duplex, split};
    use vanora_channel::{
        ActionOptions, ActionReply, AdapterRecord, AnswerAction, ChatKind, ChatRef, Document,
        EditAction, HelloOk, MAX_RECORD_BYTES, PROTOCOL_VERSION, PostAction, RecordReader,
        write_record,
    };

    use super::*;

    type BridgeReader = RecordReader<BufReader<ReadHalf<DuplexStream>>>;

    /// Serve `api` over an in-memory channel and return the bridge's ends.
    async fn serve_api(
        api: DiscordApi,
        deadline: Duration,
    ) -> (BridgeReader, WriteHalf<DuplexStream>) {
        let (adapter_side, bridge_side) = duplex(1 << 16);
        let (adapter_read, adapter_write) = split(adapter_side);
        let (bridge_read, mut bridge_write) = split(bridge_side);
        let mut reader = RecordReader::new(BufReader::new(bridge_read), MAX_RECORD_BYTES);
        let (_records, inbox) = mpsc::channel::<AdapterRecord>(1);
        tokio::spawn(async move {
            let session = AdapterSession::start(
                BufReader::new(adapter_read),
                adapter_write,
                capabilities::hello("discord"),
            )
            .await?;
            let options = serve_options().with_deadline(deadline);
            sdk::serve(session, Arc::new(api), inbox, options).await
        });
        let hello: AdapterRecord = reader
            .next_json()
            .await
            .expect("read the hello")
            .expect("a hello");
        assert!(matches!(hello, AdapterRecord::Hello(_)));
        write_record(
            &mut bridge_write,
            &BridgeRecord::HelloOk(HelloOk {
                protocol: PROTOCOL_VERSION,
                durable_inbound: false,
                bridge: "test".to_owned(),
                spool_dir: std::env::temp_dir(),
                locale: "en".to_owned(),
                allowed_senders: None,
            }),
        )
        .await
        .expect("write the hello_ok");
        (reader, bridge_write)
    }

    async fn next_reply(reader: &mut BridgeReader) -> ActionReply {
        let record: AdapterRecord =
            tokio::time::timeout(Duration::from_secs(5), reader.next_json())
                .await
                .expect("a reply in time")
                .expect("read a reply")
                .expect("the adapter keeps the channel open");
        match record {
            AdapterRecord::Reply(reply) => reply,
            other => panic!("expected a reply, got {other:?}"),
        }
    }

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
        let (mut reader, mut writer) = serve_api(api, Duration::from_millis(200)).await;
        let started = Instant::now();
        write_record(&mut writer, &post("post-1"))
            .await
            .expect("send the post");
        write_record(&mut writer, &edit("edit-1"))
            .await
            .expect("send the edit");
        let mut replies = HashMap::new();
        for _ in 0..2 {
            let reply = next_reply(&mut reader).await;
            replies.insert(reply.reply_to.clone(), reply);
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "both stalled actions are answered concurrently and in time"
        );

        let posted = &replies["post-1"];
        assert!(!posted.ok);
        let error = posted.error.clone().expect("post error");
        assert_eq!(error.code, error_code::OUTCOME_UNKNOWN);
        assert!(error.permanent, "an unanswered post must not be repeated");

        let edited = &replies["edit-1"];
        assert!(!edited.ok);
        let error = edited.error.clone().expect("edit error");
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(!error.permanent, "an edit is idempotent and may be retried");
    }

    #[tokio::test]
    async fn undecodable_actions_are_answered_instead_of_stopping_the_adapter() {
        let api = silent_api().await;
        let (mut reader, mut writer) = serve_api(api, Duration::from_secs(5)).await;
        tokio::io::AsyncWriteExt::write_all(&mut writer, b"{\"type\":\"react\",\"id\":\"r1\"}\n")
            .await
            .expect("send an unknown action");
        let reply = next_reply(&mut reader).await;
        assert_eq!(reply.reply_to, "r1");
        assert_eq!(
            reply.error.expect("error").code,
            error_code::INVALID_REQUEST
        );
        write_record(
            &mut writer,
            &BridgeRecord::AnswerAction(AnswerAction {
                id: "answer-1".to_owned(),
                action_id: "1180000000000000600".to_owned(),
                text: None,
                alert: false,
            }),
        )
        .await
        .expect("send an answer");
        assert!(next_reply(&mut reader).await.ok, "the adapter still serves");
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
        let deadline = Instant::now() + Duration::from_secs(5);
        let performed = tokio::time::timeout_at(deadline, api.perform(answer, deadline))
            .await
            .expect("an answer needs no Discord call");
        assert_eq!(performed.result, Ok(None));
    }
}
