//! The adapter loop shared by every adapter.

use std::{future::Future, sync::Arc, time::Duration};

use anyhow::{Result, bail};
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncWrite},
    sync::{Semaphore, mpsc},
    task::JoinSet,
    time::{Instant, timeout_at},
};

use super::AdapterSession;
use crate::channel::{
    codec::write_record,
    protocol::{
        ActionError, ActionReply, AdapterNotice, AdapterRecord, BridgeRecord, MessageEvent,
        error_code,
    },
};

/// How long an action may take by default, from its arrival to its reply.
/// The bridge stops waiting after 30 seconds and treats the outcome as
/// unknown, so the adapter answers before that.
pub const DEFAULT_ACTION_DEADLINE: Duration = Duration::from_secs(25);

/// What an adapter does with the actions [`serve`] hands it.
pub trait Platform: Send + Sync + 'static {
    /// Perform one action.
    ///
    /// [`serve`] replies on its own at `deadline`, so a platform that wants
    /// to report its own error must give up a little before it. Actions run
    /// concurrently, so the bridge's per-chat ordering is the only ordering
    /// there is. `serve` answers the handshake itself; `action` is never a
    /// `hello_ok`.
    fn perform(
        &self,
        action: BridgeRecord,
        deadline: Instant,
    ) -> impl Future<Output = Performed> + Send;

    /// Whether the bridge may send `action` again when its outcome was lost,
    /// because the action overran its deadline or panicked.
    ///
    /// A post may already be published, and sending it again would publish
    /// it twice, so by default only posts are not repeatable. A platform that
    /// deduplicates posts may say otherwise.
    fn repeatable(&self, action: &BridgeRecord) -> bool {
        !matches!(action, BridgeRecord::Post(_))
    }
}

/// The outcome of one action.
#[derive(Clone, Debug, PartialEq)]
pub struct Performed {
    /// The message ID to report, or why the action failed.
    pub result: Result<Option<String>, ActionError>,
    /// Problems with parts of an action that otherwise succeeded, written
    /// after the reply.
    pub notices: Vec<AdapterNotice>,
}

impl Performed {
    /// A success that reports `message_id`.
    pub fn ok(message_id: Option<String>) -> Self {
        Self {
            result: Ok(message_id),
            notices: Vec::new(),
        }
    }

    /// A failure.
    pub fn failed(error: ActionError) -> Self {
        Self {
            result: Err(error),
            notices: Vec::new(),
        }
    }

    /// The records written for action `reply_to`: the reply, then the notices.
    fn into_records(self, reply_to: String) -> Vec<AdapterRecord> {
        let reply = match self.result {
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
        };
        std::iter::once(AdapterRecord::Reply(reply))
            .chain(self.notices.into_iter().map(AdapterRecord::Notice))
            .collect()
    }
}

impl From<Result<Option<String>, ActionError>> for Performed {
    fn from(result: Result<Option<String>, ActionError>) -> Self {
        Self {
            result,
            notices: Vec::new(),
        }
    }
}

/// What platform tasks hand to [`serve`] for the bridge.
// `Record` is the hot variant and `Fatal` happens at most once, so boxing the record to shrink
// the enum would only add an allocation per record.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum Inbound {
    /// Write the record.
    Record(AdapterRecord),
    /// Write the notice, then stop the adapter with its message as a
    /// [`PermanentFailure`].
    Fatal(AdapterNotice),
    /// Write the notice, then stop the adapter with its message as an error
    /// that a restart may fix.
    Failed(AdapterNotice),
}

/// An error that a restart cannot fix, such as a refused token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermanentFailure(pub String);

impl std::fmt::Display for PermanentFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PermanentFailure {}

/// The exit code of an adapter that stops with a [`PermanentFailure`] (BSD
/// `EX_CONFIG`). The bridge then stops the channel. After any other failure it
/// starts the adapter again.
pub const FATAL_EXIT_CODE: i32 = 78;

/// End the adapter process because of `error`.
///
/// Do not return from `main` instead. Tokio reads standard input on a thread
/// that the process then waits for, and the bridge keeps that input open while
/// it takes the adapter for connected.
pub fn exit(error: &anyhow::Error) -> ! {
    eprintln!("Error: {error:?}");
    std::process::exit(if error.is::<PermanentFailure>() {
        FATAL_EXIT_CODE
    } else {
        1
    })
}

impl From<AdapterRecord> for Inbound {
    fn from(record: AdapterRecord) -> Self {
        Self::Record(record)
    }
}

impl From<MessageEvent> for Inbound {
    fn from(message: MessageEvent) -> Self {
        Self::Record(AdapterRecord::Message(Box::new(message)))
    }
}

/// How [`serve`] runs actions.
#[derive(Clone, Copy, Debug)]
pub struct ServeOptions {
    /// Names the adapter in error messages and logs, for example `telegram`.
    pub name: &'static str,
    /// The longest an action may take from its arrival to its reply, waiting
    /// for a concurrency slot included.
    pub action_deadline: Duration,
    /// How many actions run at the same time; `None` runs every action at
    /// once. The bridge sends one action per chat at a time, so this bounds
    /// how many chats are served in parallel.
    pub max_concurrent_actions: Option<usize>,
}

impl ServeOptions {
    /// The defaults: [`DEFAULT_ACTION_DEADLINE`] and no concurrency limit.
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            action_deadline: DEFAULT_ACTION_DEADLINE,
            max_concurrent_actions: None,
        }
    }

    /// Replace the action deadline.
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.action_deadline = deadline;
        self
    }

    /// Run at most `limit` actions at the same time.
    pub fn with_concurrency(mut self, limit: usize) -> Self {
        self.max_concurrent_actions = Some(limit.max(1));
        self
    }
}

/// Serve the bridge until it closes the channel.
///
/// Every action runs in its own task and gets exactly one reply: a panicking
/// action, or one still running at its deadline, is answered with an error
/// that tells the bridge whether it may send the action again (see
/// [`Platform::repeatable`]). A record that cannot be decoded is answered
/// with [`error_code::INVALID_REQUEST`] when its id is readable, so a record
/// from a newer bridge never leaves the bridge waiting. Records from
/// `inbound` are written as they arrive, so a slow action never holds them
/// up.
///
/// Once the bridge closes the channel, the actions still running are answered
/// before `serve` returns. When every `inbound` sender is gone, actions are
/// still served; an adapter that must stop when its event source ends watches
/// that source itself.
pub async fn serve<R, W, P, T>(
    session: AdapterSession<R, W>,
    platform: Arc<P>,
    mut inbound: mpsc::Receiver<T>,
    options: ServeOptions,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    P: Platform,
    T: Into<Inbound>,
{
    let AdapterSession {
        mut reader,
        mut writer,
        ..
    } = session;
    let name = options.name;
    let permits = options
        .max_concurrent_actions
        .map(|limit| Arc::new(Semaphore::new(limit.max(1))));
    let mut actions: JoinSet<Vec<AdapterRecord>> = JoinSet::new();
    let mut reading = true;
    let mut receiving = true;
    loop {
        if !reading && actions.is_empty() {
            return Ok(());
        }
        tokio::select! {
            // Cancel safe: a record half read when another branch wins is
            // finished on the next pass.
            line = reader.next_record(), if reading => match line {
                Ok(Some(line)) => match decode(&line, name) {
                    Decoded::Action(action) => {
                        actions.spawn(run_action(
                            Arc::clone(&platform),
                            action,
                            permits.clone(),
                            options.action_deadline,
                            name,
                        ));
                    }
                    Decoded::Rejected(reply) => {
                        write_record(&mut writer, &AdapterRecord::Reply(reply)).await?;
                    }
                    Decoded::Ignored => {}
                },
                Ok(None) => reading = false,
                Err(error) if error.downcast_ref::<std::io::Error>().is_some() => {
                    return Err(error.context("read from the bridge"));
                }
                // An oversized record is dropped; the stream itself is intact.
                Err(error) => eprintln!("{name}: skipped a bridge record: {error:#}"),
            },
            Some(joined) = actions.join_next() => match joined {
                Ok(records) => {
                    for record in &records {
                        write_record(&mut writer, record).await?;
                    }
                }
                // `run_action` turns a failed action into a reply, so this
                // only happens while the runtime shuts down.
                Err(error) => eprintln!("{name}: an action task stopped: {error}"),
            },
            item = inbound.recv(), if receiving => match item.map(Into::<Inbound>::into) {
                Some(Inbound::Record(record)) => write_record(&mut writer, &record).await?,
                Some(Inbound::Fatal(notice)) => {
                    let message = notice.message.clone();
                    write_record(&mut writer, &AdapterRecord::Notice(notice)).await?;
                    return Err(PermanentFailure(message).into());
                }
                Some(Inbound::Failed(notice)) => {
                    let message = notice.message.clone();
                    write_record(&mut writer, &AdapterRecord::Notice(notice)).await?;
                    bail!(message);
                }
                None => receiving = false,
            },
        }
    }
}

/// What one line from the bridge asks of the adapter.
enum Decoded {
    Action(BridgeRecord),
    /// The line cannot be decoded, but names an action to reply to.
    Rejected(ActionReply),
    Ignored,
}

fn decode(line: &[u8], name: &str) -> Decoded {
    match serde_json::from_slice::<BridgeRecord>(line) {
        Ok(BridgeRecord::HelloOk(_)) => {
            eprintln!("{name}: ignoring a repeated hello_ok handshake");
            Decoded::Ignored
        }
        Ok(action) => Decoded::Action(action),
        Err(error) => match rejection(line, &error, name) {
            Some(reply) => {
                eprintln!(
                    "{name}: rejected the undecodable action {}: {error}",
                    reply.reply_to
                );
                Decoded::Rejected(reply)
            }
            None => {
                eprintln!("{name}: ignoring an undecodable bridge record: {error}");
                Decoded::Ignored
            }
        },
    }
}

/// The reply to a record the adapter cannot decode, when it names an id.
fn rejection(line: &[u8], error: &serde_json::Error, name: &str) -> Option<ActionReply> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())?;
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("untyped");
    Some(ActionReply {
        reply_to: id.to_owned(),
        ok: false,
        message_id: None,
        error: Some(ActionError {
            code: error_code::INVALID_REQUEST.to_owned(),
            message: format!("the {name} adapter cannot decode this {kind} record: {error}"),
            retry_after_ms: None,
            permanent: true,
        }),
    })
}

/// Run one action within `limit` of its arrival and build its records.
async fn run_action<P: Platform>(
    platform: Arc<P>,
    action: BridgeRecord,
    permits: Option<Arc<Semaphore>>,
    limit: Duration,
    name: &'static str,
) -> Vec<AdapterRecord> {
    let deadline = Instant::now() + limit;
    let reply_to = action.action_id().unwrap_or_default().to_owned();
    let repeatable = platform.repeatable(&action);
    let _permit = match permits {
        Some(permits) => match timeout_at(deadline, permits.acquire_owned()).await {
            Ok(Ok(permit)) => Some(permit),
            // Nothing reached the platform yet, so the bridge may send it
            // again.
            _ => return Performed::failed(busy(name)).into_records(reply_to),
        },
        None => None,
    };
    // A separate task, so a panic or an overrun still produces a reply.
    let worker = tokio::spawn(async move { platform.perform(action, deadline).await });
    let abort = worker.abort_handle();
    let performed = match timeout_at(deadline, worker).await {
        Ok(Ok(performed)) => performed,
        Ok(Err(error)) => {
            eprintln!("{name}: an action failed: {error}");
            Performed::failed(abandoned(name, repeatable, "failed while it ran"))
        }
        Err(_) => {
            abort.abort();
            Performed::failed(abandoned(name, repeatable, "did not finish in time"))
        }
    };
    performed.into_records(reply_to)
}

/// The error for an action whose outcome was lost.
fn abandoned(name: &str, repeatable: bool, what: &str) -> ActionError {
    if repeatable {
        ActionError {
            code: error_code::TRANSIENT.to_owned(),
            message: format!("the {name} action {what}"),
            retry_after_ms: None,
            permanent: false,
        }
    } else {
        ActionError {
            code: error_code::OUTCOME_UNKNOWN.to_owned(),
            message: format!("the {name} action {what}; it may already have taken effect"),
            retry_after_ms: None,
            permanent: true,
        }
    }
}

fn busy(name: &str) -> ActionError {
    ActionError {
        code: error_code::TRANSIENT.to_owned(),
        message: format!(
            "the {name} adapter had too many actions in flight to start this one in time"
        ),
        retry_after_ms: None,
        permanent: false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tokio::{
        io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf, duplex, split},
        task::JoinHandle,
        time::{sleep, timeout},
    };

    use super::*;
    use crate::channel::{
        MAX_RECORD_BYTES, RecordReader,
        protocol::{
            Capabilities, ChatKind, ChatRef, Document, EditAction, Hello, HelloOk, NoticeLevel,
            PROTOCOL_VERSION, PostAction, TypingAction,
        },
    };

    /// Performs actions by their text: `slow` takes 300 ms, `stall` never
    /// finishes, `panic` panics, and anything else succeeds at once.
    struct TestPlatform;

    impl Platform for TestPlatform {
        fn perform(
            &self,
            action: BridgeRecord,
            _deadline: Instant,
        ) -> impl Future<Output = Performed> + Send {
            perform_test_action(action)
        }
    }

    async fn perform_test_action(action: BridgeRecord) -> Performed {
        let text = match &action {
            BridgeRecord::Post(post) => post.document.markdown.clone(),
            BridgeRecord::Edit(edit) => edit.document.markdown.clone(),
            _ => String::new(),
        };
        match text.as_str() {
            "slow" => {
                sleep(Duration::from_millis(300)).await;
                Performed::ok(Some("slow".into()))
            }
            "stall" => std::future::pending().await,
            "panic" => panic!("the platform failed"),
            _ => Performed::ok(action.action_id().map(|id| format!("m-{id}"))),
        }
    }

    /// The bridge's end of a served session.
    struct TestBridge {
        reader: RecordReader<BufReader<ReadHalf<DuplexStream>>>,
        writer: Option<WriteHalf<DuplexStream>>,
        inbound: mpsc::Sender<Inbound>,
        served: JoinHandle<Result<()>>,
    }

    impl TestBridge {
        async fn start(options: ServeOptions) -> Self {
            let (adapter_side, bridge_side) = duplex(1 << 16);
            let (adapter_read, adapter_write) = split(adapter_side);
            let (bridge_read, bridge_write) = split(bridge_side);
            let (inbound, inbox) = mpsc::channel(8);
            let served = tokio::spawn(async move {
                let session =
                    AdapterSession::start(BufReader::new(adapter_read), adapter_write, hello())
                        .await?;
                serve(session, Arc::new(TestPlatform), inbox, options).await
            });
            let mut bridge = Self {
                reader: RecordReader::new(BufReader::new(bridge_read), MAX_RECORD_BYTES),
                writer: Some(bridge_write),
                inbound,
                served,
            };
            assert!(matches!(bridge.next().await, AdapterRecord::Hello(_)));
            bridge
                .send(&BridgeRecord::HelloOk(HelloOk {
                    protocol: PROTOCOL_VERSION,
                    durable_inbound: false,
                    bridge: "test".into(),
                    spool_dir: "/tmp".into(),
                    locale: "en".into(),
                    allowed_senders: None,
                }))
                .await;
            bridge
        }

        async fn send(&mut self, record: &BridgeRecord) {
            write_record(self.writer.as_mut().expect("bridge writer"), record)
                .await
                .expect("write to the adapter");
        }

        async fn send_raw(&mut self, line: &str) {
            let writer = self.writer.as_mut().expect("bridge writer");
            writer.write_all(line.as_bytes()).await.expect("write");
            writer.write_all(b"\n").await.expect("write newline");
        }

        async fn next(&mut self) -> AdapterRecord {
            timeout(Duration::from_secs(5), self.reader.next_json())
                .await
                .expect("an adapter record in time")
                .expect("decode the adapter record")
                .expect("the adapter keeps the channel open")
        }

        async fn next_reply(&mut self) -> ActionReply {
            match self.next().await {
                AdapterRecord::Reply(reply) => reply,
                other => panic!("expected a reply, got {other:?}"),
            }
        }

        /// The next `count` replies by the action they answer.
        async fn replies(&mut self, count: usize) -> HashMap<String, ActionReply> {
            let mut replies = HashMap::new();
            for _ in 0..count {
                let reply = self.next_reply().await;
                replies.insert(reply.reply_to.clone(), reply);
            }
            replies
        }
    }

    fn hello() -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            channel: "test".into(),
            instance: "test".into(),
            account: None,
            capabilities: Capabilities::minimal(1024),
        }
    }

    fn chat() -> ChatRef {
        ChatRef {
            id: "c1".into(),
            thread_id: None,
            kind: ChatKind::Dm,
            title: None,
        }
    }

    fn document(markdown: &str) -> Document {
        Document {
            markdown: markdown.into(),
            buttons: Vec::new(),
            attachments: Vec::new(),
        }
    }

    fn post(id: &str, markdown: &str) -> BridgeRecord {
        BridgeRecord::Post(Box::new(PostAction {
            id: id.into(),
            chat: chat(),
            document: document(markdown),
            reply_to: None,
            options: Default::default(),
        }))
    }

    fn edit(id: &str, markdown: &str) -> BridgeRecord {
        BridgeRecord::Edit(Box::new(EditAction {
            id: id.into(),
            chat: chat(),
            message_id: "m1".into(),
            document: document(markdown),
            options: Default::default(),
        }))
    }

    fn notice(message: &str) -> AdapterNotice {
        AdapterNotice {
            level: NoticeLevel::Info,
            message: message.into(),
            chat: None,
        }
    }

    #[tokio::test]
    async fn inbound_records_pass_an_action_in_flight() {
        let mut bridge = TestBridge::start(ServeOptions::new("test")).await;
        bridge.send(&post("p1", "slow")).await;
        sleep(Duration::from_millis(50)).await;
        bridge
            .inbound
            .send(Inbound::Record(AdapterRecord::Notice(notice("inbound"))))
            .await
            .expect("queue an inbound record");
        match bridge.next().await {
            AdapterRecord::Notice(notice) => assert_eq!(notice.message, "inbound"),
            other => panic!("the inbound record waited for the action: {other:?}"),
        }
        let reply = bridge.next_reply().await;
        assert_eq!(reply.reply_to, "p1");
        assert!(reply.ok);
        assert_eq!(reply.message_id.as_deref(), Some("slow"));
    }

    #[tokio::test]
    async fn a_stalled_or_failed_action_still_gets_one_reply_in_time() {
        let options = ServeOptions::new("test").with_deadline(Duration::from_millis(200));
        let mut bridge = TestBridge::start(options).await;
        bridge.send(&post("post-stall", "stall")).await;
        bridge.send(&edit("edit-stall", "stall")).await;
        bridge.send(&post("post-panic", "panic")).await;
        let replies = bridge.replies(3).await;

        let error = replies["post-stall"].error.clone().expect("post error");
        assert_eq!(error.code, error_code::OUTCOME_UNKNOWN);
        assert!(error.permanent, "an unanswered post must not be repeated");
        let error = replies["edit-stall"].error.clone().expect("edit error");
        assert_eq!(error.code, error_code::TRANSIENT);
        assert!(!error.permanent, "an edit may be sent again");
        let error = replies["post-panic"].error.clone().expect("panic error");
        assert!(error.permanent);
        assert!(!bridge.served.is_finished());
    }

    #[tokio::test]
    async fn undecodable_actions_are_answered_and_reading_continues() {
        let mut bridge = TestBridge::start(ServeOptions::new("test")).await;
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
        let reply = bridge.next_reply().await;
        assert_eq!(reply.reply_to, "bad-2");
        assert!(reply.error.expect("error").message.contains("react"));

        // Nothing to answer, but the session keeps reading.
        bridge.send_raw("not json").await;
        bridge.send_raw(r#"{"type":"post"}"#).await;
        bridge.send_raw(r#"{"type":"post","id":"  "}"#).await;
        bridge
            .send(&BridgeRecord::Typing(TypingAction {
                id: "typing-1".into(),
                chat: chat(),
            }))
            .await;
        let reply = bridge.next_reply().await;
        assert_eq!(reply.reply_to, "typing-1");
        assert!(reply.ok);
        assert!(!bridge.served.is_finished());
    }

    #[tokio::test]
    async fn the_concurrency_limit_runs_actions_one_after_another() {
        let options = ServeOptions::new("test")
            .with_deadline(Duration::from_secs(5))
            .with_concurrency(1);
        let mut bridge = TestBridge::start(options).await;
        let started = Instant::now();
        bridge.send(&edit("e1", "slow")).await;
        bridge.send(&edit("e2", "slow")).await;
        let replies = bridge.replies(2).await;
        assert!(replies.values().all(|reply| reply.ok), "{replies:?}");
        assert!(
            started.elapsed() >= Duration::from_millis(550),
            "the second action waited for the first"
        );
    }

    #[tokio::test]
    async fn a_fatal_notice_is_written_and_stops_the_adapter() {
        let mut bridge = TestBridge::start(ServeOptions::new("test")).await;
        bridge
            .inbound
            .send(Inbound::Fatal(notice("the token was rejected")))
            .await
            .expect("queue the fatal notice");
        match bridge.next().await {
            AdapterRecord::Notice(notice) => assert_eq!(notice.message, "the token was rejected"),
            other => panic!("expected the notice, got {other:?}"),
        }
        let error = timeout(Duration::from_secs(5), bridge.served)
            .await
            .expect("the adapter stops")
            .expect("the serve task")
            .expect_err("a fatal notice is an error");
        assert!(error.to_string().contains("token was rejected"));
        assert!(error.is::<PermanentFailure>());
    }

    #[tokio::test]
    async fn closing_the_channel_still_answers_actions_in_flight() {
        let mut bridge = TestBridge::start(ServeOptions::new("test")).await;
        bridge.send(&post("p1", "slow")).await;
        let mut writer = bridge.writer.take().expect("bridge writer");
        writer.shutdown().await.expect("close the adapter's input");
        let reply = bridge.next_reply().await;
        assert_eq!(reply.reply_to, "p1");
        assert!(reply.ok);
        timeout(Duration::from_secs(5), bridge.served)
            .await
            .expect("the adapter stops")
            .expect("the serve task")
            .expect("a clean exit");
    }
}
