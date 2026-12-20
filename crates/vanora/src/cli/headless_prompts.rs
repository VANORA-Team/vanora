//! Prompts of a text or JSON headless run, sent to its Core.
//!
//! `vanora -p`, `--mode json` and a plain `vanora "prompt"` without a
//! terminal send each prompt to the conversation in the run's Core and turn
//! the events it streams back into their output. An approval or question is
//! asked on the terminal when the run has one; otherwise the Core fails it
//! closed.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::sync::mpsc;

use super::TerminalInteraction;
use crate::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord};
use crate::remote::{RemoteSessionReader, RemoteSessionWriter};
use crate::runtime::{AgentEvent, InteractionResponse};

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

/// One conversation in the run's Core, driven one prompt at a time.
pub(super) struct PromptClient {
    writer: RemoteSessionWriter,
    reader: StreamReader,
    terminal: Option<InteractionAnswers>,
    next_request: u64,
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
            next_request: 0,
        }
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
        cancel: Option<&crate::runtime::CancellationToken>,
        on_event: &mut (dyn FnMut(&Value) -> Result<()> + Send),
    ) -> Result<()> {
        self.next_request += 1;
        let request_id = format!("vanora-headless-prompt-{}", self.next_request);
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
        enum Next {
            Record(Result<Option<RpcOutputRecord>>),
            Answer(u64, InteractionResponse),
            Cancelled,
        }
        let mut abort_sent = false;
        // The Core accepts the prompt as its run starts, tags each event of
        // the run with the prompt's ID, and reports how the run ended last,
        // after its final event.
        loop {
            let next = {
                let Self {
                    reader, terminal, ..
                } = &mut *self;
                let answer = async {
                    match terminal.as_mut() {
                        Some(terminal) => terminal.answers.recv().await,
                        None => std::future::pending().await,
                    }
                };
                let cancelled = async {
                    match cancel.filter(|_| !abort_sent) {
                        Some(cancel) => cancel.cancelled().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    record = reader.receive_record() => Next::Record(record),
                    Some((id, response)) = answer => Next::Answer(id, response),
                    () = cancelled => Next::Cancelled,
                }
            };
            let record = match next {
                Next::Record(record) => record,
                Next::Answer(interaction_id, response) => {
                    self.writer
                        .send_record(RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                            id: None,
                            interaction_id,
                            response,
                        }))
                        .await
                        .context("send an answer to the headless Core")?;
                    continue;
                }
                Next::Cancelled => {
                    abort_sent = true;
                    self.writer
                        .send_record(RpcInputRecord::Command(RpcCommand::Abort { id: None }))
                        .await
                        .context("abort the run in the headless Core")?;
                    continue;
                }
            }
            .context("read from the headless Core")?
            .context("the headless Core closed the conversation")?;
            match record {
                RpcOutputRecord::Response(response)
                    if response.id.as_deref() == Some(request_id.as_str()) =>
                {
                    if !response.success {
                        bail!(
                            "{}",
                            response
                                .error
                                .unwrap_or_else(|| "the prompt failed".to_owned())
                        );
                    }
                }
                RpcOutputRecord::Response(_) => {}
                RpcOutputRecord::SessionEvent(envelope) => {
                    if run_event(&envelope.event, &request_id, on_event)? {
                        return Ok(());
                    }
                }
                RpcOutputRecord::Event(event) => {
                    if run_event(&event, &request_id, on_event)? {
                        return Ok(());
                    }
                }
                RpcOutputRecord::InteractionRequest(request) => {
                    if let Some(terminal) = &self.terminal {
                        let _ = terminal
                            .requests
                            .send(TerminalInteraction::Request(Box::new(request)));
                    }
                }
                RpcOutputRecord::InteractionResolved(resolved) => {
                    if let Some(terminal) = &self.terminal {
                        let _ = terminal
                            .requests
                            .send(TerminalInteraction::Withdrawn(resolved.id));
                    }
                }
            }
        }
    }

    /// Send `command` and return its reply. Answers to approvals and
    /// questions still reach the conversation while it waits; events,
    /// which no run of this client's is producing, are passed over.
    pub(super) async fn request(
        &mut self,
        command: fn(Option<String>) -> RpcCommand,
    ) -> Result<crate::protocol::RpcResponse> {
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
    ) -> Result<crate::protocol::RpcResponse> {
        self.writer
            .send_record(RpcInputRecord::Command(command))
            .await
            .context("send a command to the headless Core")?;
        self.reply(request_id).await
    }

    /// Send the answers given while no prompt or request of this client was
    /// waiting, such as an answer to a question its last turn left open.
    pub(super) async fn flush_answers(&mut self) -> Result<()> {
        while let Some((interaction_id, response)) = self
            .terminal
            .as_mut()
            .and_then(|terminal| terminal.answers.try_recv().ok())
        {
            self.writer
                .send_record(RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                    id: None,
                    interaction_id,
                    response,
                }))
                .await
                .context("send an answer to the headless Core")?;
        }
        Ok(())
    }

    /// A fresh ID for a command sent with [`Self::request_with_id`].
    pub(super) fn next_request_id(&mut self) -> String {
        self.next_request += 1;
        format!("vanora-headless-request-{}", self.next_request)
    }

    async fn reply(&mut self, request_id: &str) -> Result<crate::protocol::RpcResponse> {
        loop {
            let next = {
                let Self {
                    reader, terminal, ..
                } = &mut *self;
                let answer = async {
                    match terminal.as_mut() {
                        Some(terminal) => terminal.answers.recv().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    record = reader.receive_record() => Ok(record),
                    Some(answer) = answer => Err(answer),
                }
            };
            match next {
                Err((interaction_id, response)) => {
                    self.writer
                        .send_record(RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                            id: None,
                            interaction_id,
                            response,
                        }))
                        .await
                        .context("send an answer to the headless Core")?;
                }
                Ok(record) => match record
                    .context("read from the headless Core")?
                    .context("the headless Core closed the conversation")?
                {
                    RpcOutputRecord::Response(response)
                        if response.id.as_deref() == Some(request_id) =>
                    {
                        return Ok(response);
                    }
                    RpcOutputRecord::InteractionRequest(request) => {
                        if let Some(terminal) = &self.terminal {
                            let _ = terminal
                                .requests
                                .send(TerminalInteraction::Request(Box::new(request)));
                        }
                    }
                    RpcOutputRecord::InteractionResolved(resolved) => {
                        if let Some(terminal) = &self.terminal {
                            let _ = terminal
                                .requests
                                .send(TerminalInteraction::Withdrawn(resolved.id));
                        }
                    }
                    _ => {}
                },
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
