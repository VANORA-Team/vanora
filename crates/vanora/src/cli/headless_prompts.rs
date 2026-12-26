//! Prompts of a text or JSON headless run, sent to its Core.
//!
//! `vanora -p`, `--mode json` and a plain `vanora "prompt"` without a
//! terminal send each prompt to the conversation in the run's Core and turn
//! the events it streams back into their output. An approval or question is
//! asked on the terminal when the run has one; otherwise the Core fails it
//! closed.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};

use super::TerminalInteraction;
use crate::protocol::{
    InteractionRequestMessage, RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse,
};
use crate::remote::{RemoteSessionReader, RemoteSessionWriter};
use crate::runtime::{AgentEvent, CancellationToken, InteractionResponse};

/// Whoever answers a conversation's approvals and questions: the terminal
/// of a text run, or the editor of an ACP session. Requests and their
/// withdrawals go out on one channel, and answers come back on another.
pub(super) struct InteractionAnswers {
    requests: mpsc::UnboundedSender<TerminalInteraction>,
    answers: mpsc::UnboundedReceiver<(u64, InteractionResponse)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl InteractionAnswers {
    /// Ask the process's terminal.
    pub(super) fn terminal() -> Self {
        let (requests, receiver) = mpsc::unbounded_channel();
        let (answer_sender, answers) = mpsc::unbounded_channel();
        let worker = super::spawn_interaction_worker(receiver, answer_sender);
        Self {
            requests,
            answers,
            worker: Some(worker),
        }
    }

    /// Hand requests to `requests` and read their answers from `answers`.
    pub(super) fn channels(
        requests: mpsc::UnboundedSender<TerminalInteraction>,
        answers: mpsc::UnboundedReceiver<(u64, InteractionResponse)>,
    ) -> Self {
        Self {
            requests,
            answers,
            worker: None,
        }
    }

    /// Stop asking and wait for the terminal prompt, if any, to close.
    pub(super) fn finish(self) -> Result<()> {
        drop(self.requests);
        match self.worker {
            Some(worker) => worker
                .join()
                .map_err(|_| anyhow::anyhow!("interaction worker exited unexpectedly")),
            None => Ok(()),
        }
    }
}

/// What a conversation's stream delivered, as [`RemoteSessionReader`]
/// reports it.
type StreamRecord = Result<Option<RpcOutputRecord>>;

/// A conversation's stream from the run's Core, read for as long as it is
/// held.
///
/// The Core closes a stream that answers none of its pings for 30 seconds, and
/// a stream answers pings only while it is read. A client between prompts, such
/// as an ACP or MCP session waiting for its editor, would otherwise lose its
/// conversation. Reading all the time also keeps a slow consumer of a run's
/// output (a stalled standard output) from falling behind the Core's replay
/// journal, which drops the events a client missed: they wait here instead.
pub(super) struct StreamReader {
    /// Records read from the stream, oldest first.
    records: mpsc::UnboundedReceiver<StreamRecord>,
    reading: tokio::task::JoinHandle<()>,
}

impl StreamReader {
    pub(super) fn new(mut reader: RemoteSessionReader) -> Self {
        let (sender, records) = mpsc::unbounded_channel();
        let reading = tokio::spawn(async move {
            loop {
                let record = reader.receive_record().await;
                let ended = !matches!(record, Ok(Some(_)));
                if sender.send(record).is_err() || ended {
                    return;
                }
            }
        });
        Self { records, reading }
    }

    /// The next record, or `None` once the Core closed the stream.
    pub(super) async fn receive_record(&mut self) -> StreamRecord {
        self.records.recv().await.unwrap_or(Ok(None))
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        self.reading.abort();
    }
}

/// What every prompt's ID starts with, which tells the runs of a client's
/// prompts from the ones the Core starts by itself.
const PROMPT_ID_PREFIX: &str = "vanora-headless-prompt-";

/// Receives the events of every run of a conversation, whoever started it.
/// The end of a run (`session_settled`) reaches it only when no prompt of the
/// client started that run: a prompt returns how its own run ended.
pub(super) type RunObserver = Box<dyn FnMut(&Value) + Send>;

/// How a client follows the runs that none of its prompts started.
struct Follower {
    observer: RunObserver,
    /// Aborts the run in progress.
    stop: Arc<Notify>,
}

/// What a client waits for: a record of the stream, an answer to an approval
/// or question, or the wish to stop the run in progress.
pub(super) enum Next {
    Record(StreamRecord),
    Answer(u64, InteractionResponse),
    Stop,
}

/// What the stream delivered, once approvals and questions are passed on.
enum Delivered {
    Reply(RpcResponse),
    Event(Value),
}

/// One conversation in the run's Core, driven one prompt at a time.
pub(super) struct PromptClient {
    writer: RemoteSessionWriter,
    reader: StreamReader,
    terminal: Option<InteractionAnswers>,
    follower: Option<Follower>,
    next_request: u64,
    /// Whether the stream reported a run that has not settled.
    running: bool,
    /// How many runs the stream has reported settled.
    settled_runs: u64,
}

impl PromptClient {
    pub(super) fn new(
        (writer, reader): (RemoteSessionWriter, RemoteSessionReader),
        terminal: Option<InteractionAnswers>,
    ) -> Self {
        Self {
            writer,
            reader: StreamReader::new(reader),
            terminal,
            follower: None,
            next_request: 0,
            running: false,
            settled_runs: 0,
        }
    }

    /// Also follow the runs the Core starts by itself, such as one for a
    /// finished background command. `observer` receives the events of every
    /// run, and `stop` aborts the one in progress. Between prompts, whoever
    /// holds the client must keep passing [`Self::next`] to [`Self::follow`].
    pub(super) fn follow_runs(mut self, observer: RunObserver, stop: Arc<Notify>) -> Self {
        self.follower = Some(Follower { observer, stop });
        self
    }

    /// Send `message` and pass each event record of its run to `on_event`
    /// until the run settles. A prompt the conversation rejects, or whose run
    /// fails, returns the error the conversation reports, as the prompt itself
    /// would have.
    pub(super) async fn prompt(
        &mut self,
        message: String,
        images: Vec<Value>,
        on_event: &mut (dyn FnMut(&Value) -> Result<()> + Send),
    ) -> Result<()> {
        self.prompt_with_cancel(message, images, None, on_event)
            .await
    }

    /// Like [`Self::prompt`]; once `cancel` fires, the run is aborted and
    /// its remaining events still reach `on_event` until it settles.
    pub(super) async fn prompt_with_cancel(
        &mut self,
        message: String,
        images: Vec<Value>,
        cancel: Option<&CancellationToken>,
        on_event: &mut (dyn FnMut(&Value) -> Result<()> + Send),
    ) -> Result<()> {
        match self.run_prompt(message, images, cancel, on_event).await? {
            None => Ok(()),
            Some(refusal) => bail!("{refusal}"),
        }
    }

    /// Send `message` once no other run is in progress, and wait until its own
    /// run settles. The Core may start a run by itself at any moment, and
    /// refuses a prompt until that run settles; the prompt then waits for it
    /// too. The observer of [`Self::follow_runs`] receives the events. Once
    /// `cancel` fires, the run in progress is aborted, and a prompt that still
    /// waits is never sent.
    pub(super) async fn prompt_after_runs(
        &mut self,
        message: String,
        images: Vec<Value>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        loop {
            self.wait_for_run(cancel).await?;
            if cancel.is_cancelled() {
                return Ok(());
            }
            let settled_before = self.settled_runs;
            let Some(refusal) = self
                .run_prompt(message.clone(), images.clone(), Some(cancel), &mut |_| {
                    Ok(())
                })
                .await?
            else {
                return Ok(());
            };
            // Only another run is a reason to try again.
            let running = self.is_running().await?;
            if !running && self.settled_runs == settled_before {
                bail!("{refusal}");
            }
        }
    }

    /// Send a prompt and follow its run until it settles. Returns the Core's
    /// reason if it refused the prompt without starting a run for it.
    async fn run_prompt(
        &mut self,
        message: String,
        images: Vec<Value>,
        cancel: Option<&CancellationToken>,
        on_event: &mut (dyn FnMut(&Value) -> Result<()> + Send),
    ) -> Result<Option<String>> {
        self.next_request += 1;
        let request_id = format!("{PROMPT_ID_PREFIX}{}", self.next_request);
        self.writer
            .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some(request_id.clone()),
                message,
                images,
                streaming_behavior: None,
                intent: None,
            }))
            .await
            .context("send the prompt to the headless Core")?;
        let mut abort_sent = false;
        // The Core accepts the prompt as its run starts, tags each event of
        // the run with the prompt's ID, and reports how the run ended last,
        // after its final event.
        loop {
            let Some(next) = self.next_unless(cancel.filter(|_| !abort_sent)).await else {
                abort_sent = true;
                self.abort().await?;
                continue;
            };
            match self.handle(next).await? {
                Some(Delivered::Reply(response))
                    if response.id.as_deref() == Some(request_id.as_str()) && !response.success =>
                {
                    let refusal = response
                        .error
                        .unwrap_or_else(|| "the prompt failed".to_owned());
                    // The reply to a prompt whose run started, and then failed
                    // before its first event, names that run.
                    if response
                        .data
                        .is_some_and(|data| data.get("runId").is_some())
                    {
                        bail!("{refusal}");
                    }
                    return Ok(Some(refusal));
                }
                Some(Delivered::Event(event)) => {
                    if run_event(&event, &request_id, on_event)? {
                        return Ok(None);
                    }
                }
                Some(Delivered::Reply(_)) | None => {}
            }
        }
    }

    /// Wait for the run in progress, if there is one. Once `cancel` fires,
    /// the run is aborted.
    async fn wait_for_run(&mut self, cancel: &CancellationToken) -> Result<()> {
        if !self.is_running().await? {
            return Ok(());
        }
        let settled_before = self.settled_runs;
        let mut abort_sent = false;
        while self.settled_runs == settled_before {
            match self.next_unless((!abort_sent).then_some(cancel)).await {
                Some(next) => {
                    self.handle(next).await?;
                }
                None => {
                    abort_sent = true;
                    self.abort().await?;
                }
            }
        }
        Ok(())
    }

    /// Whether the conversation has a run in progress, whoever started it.
    ///
    /// Replies and events reach the client on separate paths, so the state
    /// tells of a run whose start the stream has not reported yet, unless the
    /// stream reported a run's end while the state was on its way.
    pub(super) async fn is_running(&mut self) -> Result<bool> {
        let settled_before = self.settled_runs;
        let state = self.request(|id| RpcCommand::GetState { id }).await?;
        let state = state.data.unwrap_or_default();
        // A session is also busy with things that never settle as a run does.
        let busy_with_run = state["isBusy"] == true
            && state["isBashRunning"] != true
            && state["isCompacting"] != true
            && state["pendingMessageCount"] == 0;
        Ok(self.running || (busy_with_run && self.settled_runs == settled_before))
    }

    /// Wait for the next thing to act on. Dropping this before it returns
    /// loses nothing.
    pub(super) async fn next(&mut self) -> Next {
        let Self {
            reader,
            terminal,
            follower,
            ..
        } = self;
        let answer = async {
            match terminal {
                Some(terminal) => terminal.answers.recv().await,
                None => std::future::pending().await,
            }
        };
        let stop = async {
            match follower {
                Some(follower) => follower.stop.notified().await,
                None => std::future::pending().await,
            }
        };
        // A stop goes first: it means the run in progress when it was asked
        // for, never one that a later command starts.
        tokio::select! {
            biased;
            () = stop => Next::Stop,
            Some((id, response)) = answer => Next::Answer(id, response),
            record = reader.receive_record() => Next::Record(record),
        }
    }

    /// Like [`Self::next`], or `None` once `cancel` fires.
    async fn next_unless(&mut self, cancel: Option<&CancellationToken>) -> Option<Next> {
        let cancelled = async {
            match cancel {
                Some(cancel) => cancel.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            next = self.next() => Some(next),
            () = cancelled => None,
        }
    }

    /// Act on `next` between prompts, and say whether a run settled.
    pub(super) async fn follow(&mut self, next: Next) -> Result<bool> {
        let settled_before = self.settled_runs;
        self.handle(next).await?;
        Ok(self.settled_runs != settled_before)
    }

    /// Act on `next`, and return the reply or event it delivered, if any.
    async fn handle(&mut self, next: Next) -> Result<Option<Delivered>> {
        let record = match next {
            Next::Record(record) => record
                .context("read from the headless Core")?
                .context("the headless Core closed the conversation")?,
            Next::Answer(interaction_id, response) => {
                self.answer(interaction_id, response).await?;
                return Ok(None);
            }
            Next::Stop => {
                if self.running {
                    self.abort().await?;
                }
                return Ok(None);
            }
        };
        Ok(match record {
            RpcOutputRecord::Response(response) => Some(Delivered::Reply(response)),
            RpcOutputRecord::SessionEvent(envelope) => Some(self.observe(envelope.event)),
            RpcOutputRecord::Event(event) => Some(self.observe(event)),
            RpcOutputRecord::InteractionRequest(request) => {
                self.ask(request).await?;
                None
            }
            RpcOutputRecord::InteractionResolved(resolved) => {
                if let Some(terminal) = &self.terminal {
                    let _ = terminal
                        .requests
                        .send(TerminalInteraction::Withdrawn(resolved.id));
                }
                None
            }
        })
    }

    /// Follow one event's effect on the conversation's runs, and show it to
    /// the observer.
    fn observe(&mut self, event: Value) -> Delivered {
        let settled = event["type"] == "session_settled";
        if settled {
            self.running = false;
            self.settled_runs += 1;
        } else if event["type"] == "agent_start" {
            self.running = true;
        }
        let ends_prompt = settled
            && event["promptId"]
                .as_str()
                .is_some_and(|id| id.starts_with(PROMPT_ID_PREFIX));
        if let Some(follower) = self.follower.as_mut().filter(|_| !ends_prompt) {
            (follower.observer)(&event);
        }
        Delivered::Event(event)
    }

    async fn abort(&mut self) -> Result<()> {
        self.writer
            .send_record(RpcInputRecord::Command(RpcCommand::Abort { id: None }))
            .await
            .context("abort the run in the headless Core")
    }

    /// Hand `request` to whoever answers the conversation's requests. When
    /// they are gone it is refused, because the run would wait forever for an
    /// answer that nobody can give.
    async fn ask(&mut self, request: InteractionRequestMessage) -> Result<()> {
        let Some(terminal) = &self.terminal else {
            return Ok(());
        };
        let interaction_id = request.id;
        let refusal = super::refused_interaction(&request.kind);
        if terminal
            .requests
            .send(TerminalInteraction::Request(Box::new(request)))
            .is_ok()
        {
            return Ok(());
        }
        self.answer(interaction_id, refusal).await
    }

    async fn answer(&mut self, interaction_id: u64, response: InteractionResponse) -> Result<()> {
        self.writer
            .send_record(RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                id: None,
                interaction_id,
                response,
            }))
            .await
            .context("send an answer to the headless Core")
    }

    /// Send `command` and return its reply. Answers to approvals and
    /// questions still reach the conversation while it waits; events, which
    /// no prompt of this client's is producing, reach only its observer.
    pub(super) async fn request(
        &mut self,
        command: fn(Option<String>) -> RpcCommand,
    ) -> Result<RpcResponse> {
        self.next_request += 1;
        let request_id = format!("vanora-headless-request-{}", self.next_request);
        self.writer
            .send_record(RpcInputRecord::Command(command(Some(request_id.clone()))))
            .await
            .context("send a command to the headless Core")?;
        self.reply(&request_id).await
    }

    /// Send `command`, already carrying `request_id`, and return its reply.
    pub(super) async fn request_with_id(
        &mut self,
        request_id: &str,
        command: RpcCommand,
    ) -> Result<RpcResponse> {
        self.writer
            .send_record(RpcInputRecord::Command(command))
            .await
            .context("send a command to the headless Core")?;
        self.reply(request_id).await
    }

    /// A fresh ID for a command sent with [`Self::request_with_id`].
    pub(super) fn next_request_id(&mut self) -> String {
        self.next_request += 1;
        format!("vanora-headless-request-{}", self.next_request)
    }

    async fn reply(&mut self, request_id: &str) -> Result<RpcResponse> {
        loop {
            let next = self.next().await;
            if let Some(Delivered::Reply(response)) = self.handle(next).await?
                && response.id.as_deref() == Some(request_id)
            {
                return Ok(response);
            }
        }
    }

    /// Close the conversation's stream and the terminal prompt.
    pub(super) async fn close(mut self) -> Result<()> {
        let _ = self.writer.close().await;
        match self.terminal.take() {
            Some(terminal) => terminal.finish(),
            None => Ok(()),
        }
    }
}

/// Handle one streamed event and say whether it ended the run of prompt
/// `request_id`. Only the prompt's own run reaches `on_event`: the Core's
/// presence and queue updates, and automatic runs such as a goal's
/// continuation, are not part of its output.
fn run_event(
    event: &Value,
    request_id: &str,
    on_event: &mut (dyn FnMut(&Value) -> Result<()> + Send),
) -> Result<bool> {
    if event.get("promptId").and_then(Value::as_str) != Some(request_id) {
        return Ok(false);
    }
    if event.get("type").and_then(Value::as_str) == Some("session_settled") {
        if event.get("success").and_then(Value::as_bool) != Some(true) {
            bail!(
                "{}",
                event
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("the prompt failed")
            );
        }
        return Ok(true);
    }
    on_event(event)?;
    Ok(false)
}

/// Fields the Core adds to a run's events, which the run's own output, the
/// events as the agent reports them, does not have.
const RUN_METADATA_FIELDS: [&str; 3] = ["promptId", "runId", "submissionRef"];

/// Event records the Core publishes about a session's state while a prompt
/// runs; a run's output, which reports the conversation, leaves them out.
const SESSION_STATE_EVENTS: [&str; 3] = [
    "session_model_changed",
    "session_thinking_level_changed",
    "session_settings_changed",
];

/// The record `--mode json` writes for one of the run's events, the way the
/// agent reported it before it ran in a Core, or `None` for a record that
/// strict Pi JSON leaves out.
pub(super) fn json_mode_record(event: &Value) -> Option<Value> {
    let kind = event.get("type").and_then(Value::as_str)?;
    if SESSION_STATE_EVENTS.contains(&kind)
        || crate::runtime::pi_events::is_vanora_extension_record(event)
    {
        return None;
    }
    let mut record = event.clone();
    if let Some(fields) = record.as_object_mut() {
        for field in RUN_METADATA_FIELDS {
            fields.remove(field);
        }
    }
    Some(record)
}

/// Decodes a run's events for its text output and notifications.
#[derive(Default)]
pub(super) struct RunEvents(crate::remote::events::RemoteEventDecoder);

impl RunEvents {
    /// The agent event `record` reports, if it is one.
    pub(super) fn decode(&mut self, record: &Value) -> Option<AgentEvent> {
        let kind = record.get("type").and_then(Value::as_str)?;
        if SESSION_STATE_EVENTS.contains(&kind) {
            return None;
        }
        let mut record = record.clone();
        if let Some(fields) = record.as_object_mut() {
            for field in RUN_METADATA_FIELDS {
                fields.remove(field);
            }
        }
        self.0.decode(record).ok()
    }
}
