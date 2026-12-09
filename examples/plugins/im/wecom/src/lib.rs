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

use std::{future::Future, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader, stdin, stdout},
    net::TcpListener,
    sync::mpsc,
    time::Instant,
};
use vanora_plugin_sdk::channel::{
    ActionError, AdapterSession, BridgeRecord, Capabilities, Hello, LengthUnit, MessageEvent,
    PROTOCOL_VERSION, error_code,
    sdk::{self, Performed, Platform, ServeOptions},
};

use crate::{client::WecomClient, config::Config, crypto::Crypto, server::AppState};

const MAX_TEXT_BYTES: usize = 2048;
const INBOUND_QUEUE: usize = 256;
/// The bridge waits 30 seconds for a reply, so every send, retries and the
/// wait for a send slot included, gives up well before that.
const SEND_DEADLINE: Duration = Duration::from_secs(25);
/// Time between a send's own deadline and the runner's reply, so a send that
/// used its whole budget still reports its own result.
const REPLY_MARGIN: Duration = Duration::from_secs(2);
/// WeCom limits concurrent calls to one API, so cap the sends in flight.
const MAX_CONCURRENT_SENDS: usize = 8;

/// Run the adapter on standard input and output, configured from the
/// environment, until the bridge closes the channel. Both the standalone
pub async fn run() -> Result<()> {
    run_with_config(Config::from_env()?).await
}

async fn run_with_config(config: Config) -> Result<()> {
    if !is_loopback_listen(&config.listen) && std::env::var_os("WECOM_ALLOW_PLAINTEXT").is_none() {
        bail!(
            "refusing to bind the WeCom callback on {} without TLS; set WECOM_ALLOW_PLAINTEXT=1 only behind a TLS reverse proxy",
            config.listen
        );
    }
    let crypto = Crypto::new(&config.token, &config.encoding_aes_key, &config.corp_id)?;
    let client = Arc::new(WecomClient::new(&config));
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
    let mut server =
        tokio::spawn(async move { axum::serve(listener, server::router(state)).await });
    let session = run_session(
        client,
        hello(&config.instance),
        BufReader::new(stdin()),
        stdout(),
        inbound_rx,
    );
    // Without the callback server no message can arrive, so the adapter stops
    // and the bridge restarts it.
    let result = tokio::select! {
        served = &mut server => match served {
            Ok(Ok(())) => Err(anyhow!("the WeCom callback server stopped")),
            Ok(Err(error)) => {
                Err(anyhow::Error::new(error).context("the WeCom callback server stopped"))
            }
            Err(error) => Err(anyhow!("the WeCom callback server failed: {error}")),
        },
        result = session => result,
    };
    server.abort();
    result
}

/// Exchange records with the bridge until it closes stdin.
///
/// Posts run as tasks, so a slow WeCom call holds up neither inbound messages
/// nor actions for other chats. Every action gets exactly one reply: after
/// stdin closes, the session still waits for the posts in flight.
async fn run_session<R, W>(
    client: Arc<WecomClient>,
    hello: Hello,
    reader: R,
    writer: W,
    inbound_rx: mpsc::Receiver<MessageEvent>,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let session = AdapterSession::start(reader, writer, hello).await?;
    sdk::serve(session, client, inbound_rx, serve_options()).await
}

fn serve_options() -> ServeOptions {
    ServeOptions::new("WeCom")
        .with_deadline(SEND_DEADLINE + REPLY_MARGIN)
        .with_concurrency(MAX_CONCURRENT_SENDS)
}

impl Platform for WecomClient {
    fn perform(
        &self,
        action: BridgeRecord,
        deadline: Instant,
    ) -> impl Future<Output = Performed> + Send {
        perform_action(self, action, deadline)
    }
}

/// Run one action for the SDK runner, which replies on its own at `deadline`.
async fn perform_action(
    client: &WecomClient,
    action: BridgeRecord,
    deadline: Instant,
) -> Performed {
    match action {
        BridgeRecord::Post(post) => {
            // The wait for a send slot already counts against the deadline,
            // as it did before the runner took over.
            let send_deadline = deadline.checked_sub(REPLY_MARGIN).unwrap_or(deadline);
            match client
                .send_message(&post.chat.id, &post.document.markdown, send_deadline)
                .await
            {
                Ok(message_id) => Performed::ok(message_id),
                Err(failure) => Performed::failed(failure.action_error()),
            }
        }
        BridgeRecord::Edit(_) => Performed::failed(unsupported("message edits")),
        BridgeRecord::Delete(_) => Performed::failed(unsupported("message deletes")),
        BridgeRecord::Typing(_) => Performed::failed(unsupported("typing indicators")),
        BridgeRecord::AnswerAction(_) => Performed::failed(unsupported("button acknowledgements")),
        // `serve` answers the handshake itself.
        BridgeRecord::HelloOk(_) => Performed::failed(unsupported("hello_ok actions")),
    }
}

fn unsupported(feature: &str) -> ActionError {
    ActionError {
        code: error_code::UNSUPPORTED.into(),
        message: format!("WeCom does not support {feature}"),
        retry_after_ms: None,
        permanent: true,
    }
}

fn hello(instance: &str) -> Hello {
    Hello {
        protocol: PROTOCOL_VERSION,
        channel: "wecom".into(),
        instance: instance.to_owned(),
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
    use axum::{
        Json, Router,
        extract::State,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use tokio::{
        io::{DuplexStream, ReadHalf, WriteHalf, duplex, split},
        sync::Notify,
        task::JoinHandle,
        time::timeout,
    };
    use vanora_plugin_sdk::channel::{
        ActionReply, AdapterRecord, ChatKind, ChatRef, HelloOk, MAX_RECORD_BYTES, PostAction,
        RecordReader, Sender, validate_hello, write_record,
    };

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

    #[test]
    fn the_hello_names_the_configured_instance() {
        let hello = hello("wecom-sales");
        assert_eq!(hello.channel, "wecom");
        assert_eq!(hello.instance, "wecom-sales");
        validate_hello(&hello).expect("valid hello");
    }

    /// The bridge's side of a running session.
    struct Bridge {
        reader: RecordReader<BufReader<ReadHalf<DuplexStream>>>,
        writer: Option<WriteHalf<DuplexStream>>,
        inbound: mpsc::Sender<MessageEvent>,
        session: JoinHandle<Result<()>>,
    }

    impl Bridge {
        async fn start(api_base: String) -> Self {
            let (adapter_side, bridge_side) = duplex(64 * 1024);
            let (adapter_read, adapter_write) = split(adapter_side);
            let (bridge_read, bridge_write) = split(bridge_side);
            let (inbound, inbound_rx) = mpsc::channel(8);
            let client = Arc::new(WecomClient::new(&Config {
                instance: "wecom".into(),
                corp_id: "corp".into(),
                corp_secret: "secret".into(),
                agent_id: 42,
                token: "callback-token".into(),
                encoding_aes_key: "k".repeat(43),
                listen: "127.0.0.1:0".into(),
                api_base,
            }));
            let session = tokio::spawn(run_session(
                client,
                hello("wecom"),
                BufReader::new(adapter_read),
                adapter_write,
                inbound_rx,
            ));
            let mut bridge = Self {
                reader: RecordReader::new(BufReader::new(bridge_read), MAX_RECORD_BYTES),
                writer: Some(bridge_write),
                inbound,
                session,
            };
            assert!(matches!(bridge.next().await, AdapterRecord::Hello(_)));
            bridge
                .send(&BridgeRecord::HelloOk(HelloOk {
                    protocol: PROTOCOL_VERSION,
                    durable_inbound: false,
                    bridge: "test".into(),
                    spool_dir: "spool".into(),
                    locale: "en".into(),
                    allowed_senders: None,
                }))
                .await;
            bridge
        }

        async fn send(&mut self, record: &impl serde::Serialize) {
            write_record(self.writer.as_mut().expect("bridge writer"), record)
                .await
                .expect("write to the adapter");
        }

        async fn send_raw(&mut self, line: &str) {
            use tokio::io::AsyncWriteExt;
            let writer = self.writer.as_mut().expect("bridge writer");
            writer.write_all(line.as_bytes()).await.expect("write");
            writer.write_all(b"\n").await.expect("write newline");
        }

        async fn next(&mut self) -> AdapterRecord {
            timeout(Duration::from_secs(5), self.reader.next_json())
                .await
                .expect("adapter record in time")
                .expect("decode adapter record")
                .expect("adapter record")
        }

        async fn next_reply(&mut self) -> ActionReply {
            match self.next().await {
                AdapterRecord::Reply(reply) => reply,
                other => panic!("expected a reply, got {other:?}"),
            }
        }
    }

    fn chat() -> ChatRef {
        ChatRef {
            id: "user1".into(),
            thread_id: None,
            kind: ChatKind::Dm,
            title: None,
        }
    }

    #[tokio::test]
    async fn undecodable_actions_are_answered_and_reading_continues() {
        let mut bridge = Bridge::start("http://127.0.0.1:9".into()).await;
        // A post with no chat or document: the id is readable.
        bridge.send_raw(r#"{"type":"post","id":"bad-1"}"#).await;
        let reply = bridge.next_reply().await;
        assert_eq!(reply.reply_to, "bad-1");
        assert!(!reply.ok);
        let error = reply.error.expect("error");
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert!(error.permanent);

        // A record from a newer bridge.
        bridge
            .send_raw(r#"{"type":"react","id":"bad-2","emoji":"+1"}"#)
            .await;
        assert_eq!(bridge.next_reply().await.reply_to, "bad-2");

        // Nothing to answer, but the session keeps reading.
        bridge.send_raw("not json").await;
        bridge.send_raw(r#"{"type":"post"}"#).await;
        bridge
            .send(&BridgeRecord::Typing(
                vanora_plugin_sdk::channel::TypingAction {
                    id: "typing-1".into(),
                    chat: chat(),
                },
            ))
            .await;
        let reply = bridge.next_reply().await;
        assert_eq!(reply.reply_to, "typing-1");
        assert_eq!(reply.error.expect("error").code, error_code::UNSUPPORTED);
        assert!(!bridge.session.is_finished());
    }

    #[derive(Clone)]
    struct SlowApi {
        release: Arc<Notify>,
    }

    async fn gettoken() -> Json<Value> {
        Json(json!({ "errcode": 0, "access_token": "token", "expires_in": 7200 }))
    }

    async fn slow_send(State(api): State<SlowApi>) -> Json<Value> {
        api.release.notified().await;
        Json(json!({ "errcode": 0, "errmsg": "ok", "msgid": "message-1" }))
    }

    async fn slow_api() -> (String, Arc<Notify>) {
        let release = Arc::new(Notify::new());
        let router = Router::new()
            .route("/cgi-bin/gettoken", get(gettoken))
            .route("/cgi-bin/message/send", post(slow_send))
            .with_state(SlowApi {
                release: release.clone(),
            });
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("mock API");
        });
        (format!("http://{address}"), release)
    }

    #[tokio::test]
    async fn inbound_messages_pass_a_post_in_flight_and_the_post_is_still_answered() {
        let (api_base, release) = slow_api().await;
        let mut bridge = Bridge::start(api_base).await;
        bridge
            .send(&BridgeRecord::Post(Box::new(PostAction {
                id: "post-1".into(),
                chat: chat(),
                document: vanora_plugin_sdk::channel::Document {
                    markdown: "hello".into(),
                    buttons: Vec::new(),
                    attachments: Vec::new(),
                },
                reply_to: None,
                options: Default::default(),
            })))
            .await;
        bridge
            .inbound
            .send(MessageEvent {
                event_id: "event-1".into(),
                chat: chat(),
                sender: Sender {
                    id: "user1".into(),
                    name: None,
                    is_bot: false,
                    dm_chat: None,
                },
                message_id: None,
                text: "hi".into(),
                attachments: Vec::new(),
                reply_to: None,
                mention: false,
                timestamp_ms: 0,
                chat_capabilities: None,
            })
            .await
            .expect("queue inbound");
        match bridge.next().await {
            AdapterRecord::Message(message) => assert_eq!(message.event_id, "event-1"),
            other => panic!("expected the inbound message first, got {other:?}"),
        }

        // Closing stdin does not drop the reply to the post in flight.
        let mut writer = bridge.writer.take().expect("bridge writer");
        tokio::io::AsyncWriteExt::shutdown(&mut writer)
            .await
            .expect("close the adapter's stdin");
        release.notify_one();
        let reply = bridge.next_reply().await;
        assert_eq!(reply.reply_to, "post-1");
        assert!(reply.ok, "{reply:?}");
        assert_eq!(reply.message_id.as_deref(), Some("message-1"));
        timeout(Duration::from_secs(5), bridge.session)
            .await
            .expect("session ends")
            .expect("session task")
            .expect("clean exit");
    }
}
