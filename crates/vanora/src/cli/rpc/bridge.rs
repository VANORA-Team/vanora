//! `vanora --mode rpc` as a client of the run's Core.
//!
//! The run's conversation executes in its Core. This frontend relays the
//! JSONL records on standard input to it and writes its replies and events
//! to standard output in the stdio dialect: messages and session entries the
//! way Pi encodes them, events without the Core's run metadata,
//! `queue_update` with the queued texts and `thinking_level_changed`. It
//! builds a conversation the client switches to itself, as it always has,
//! and hands it to the Core.

use std::{
    io,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{
    QueueUpdateEmitter, SessionSwitchContext,
    browser::handle_browser_request,
    effective_thinking_level,
    session_switch::{prepare_switched_agent, resolve_switch_target},
    stdio::{InputRecord, Output, spawn_input_reader, write_failure, write_record, write_response},
    thinking_level_changed_event, write_session_info_changed,
};
use crate::cli::headless_core::HeadlessCore;
use crate::cli::headless_prompts::StreamReader;
use crate::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse, SwitchSessionResult,
};
use crate::remote::RemoteSessionWriter;
use crate::runtime::{
    AgentEvent, AgentQueueHandle, AgentSession, BrowserControl, ScopedModel, ScopedModelDefaults,
    TaskCompletionTracker,
};

/// Commands the frontend sends for itself; their replies are not written.
const INTERNAL_REQUEST: &str = "vanora-rpc-internal-";

/// Fields the Core adds to a run's events, which the stdio dialect does not have.
const RUN_METADATA_FIELDS: [&str; 3] = ["promptId", "runId", "submissionRef"];

/// Fields the Core adds to compaction events so its clients can follow the
/// compaction, which the stdio dialect does not have either.
const CORE_ACTIVITY_FIELDS: [&str; 3] = ["compactionId", "commandId", "outcome"];

/// Remove the run ID the Core adds to a prompt's reply.
fn strip_run_id(response: &mut RpcResponse) {
    let Some(data) = response.data.as_mut().and_then(Value::as_object_mut) else {
        return;
    };
    data.remove("runId");
    if data.is_empty() {
        response.data = None;
    }
}

/// What the frontend drives in a conversation besides its Core stream.
pub(crate) struct ConversationControls {
    queue: AgentQueueHandle,
    browser: BrowserControl,
}

impl ConversationControls {
    /// Take these from `agent` before the Core runs it: a stdio client drives
    /// the conversation's managed browser and sees its queued prompts.
    pub(crate) fn take(agent: &mut AgentSession) -> Self {
        Self {
            browser: agent.enable_browser_control(),
            queue: agent.queue_handle(),
        }
    }
}

/// The conversation the client is talking to.
struct Conversation {
    id: String,
    writer: RemoteSessionWriter,
    /// Read even while the client's standard output is stalled, so the Core
    /// never drops events the client has not taken yet.
    reader: StreamReader,
    browser: BrowserControl,
    queue_updates: QueueUpdateEmitter,
}

impl Conversation {
    async fn open(core: &HeadlessCore, id: String, controls: ConversationControls) -> Result<Self> {
        let (writer, reader) = core
            .peer()
            .clone()
            .with_pi_history()
            .connect_session(&id)
            .await
            .context("connect to the headless Core")?
            .into_parts();
        Ok(Self {
            id,
            writer,
            reader: StreamReader::new(reader),
            browser: controls.browser,
            queue_updates: QueueUpdateEmitter::new(controls.queue),
        })
    }
}

/// What reading one record from the Core told the frontend.
enum Signal {
    Nothing,
    /// A run of the conversation ended.
    Settled,
    /// The reply to one of the frontend's own commands.
    Internal(RpcResponse),
}

struct Bridge<'a> {
    core: &'a HeadlessCore,
    context: &'a SessionSwitchContext,
    startup_scoped_models: Vec<ScopedModel>,
    output: Output,
    conversation: Conversation,
    /// Commands sent whose replies have not arrived yet.
    outstanding: usize,
    /// Direct bash commands among them, which run beside the conversation.
    bash_running: usize,
    next_internal: u64,
    /// The text of each prompt the client sent by ID, which the desktop
    /// notification of its run reports.
    prompts: std::collections::HashMap<String, String>,
    /// Prompts whose replies have not arrived yet.
    unanswered_prompts: std::collections::HashSet<String>,
    /// Events read while the prompt that started their run waited for its
    /// reply. The client has always received a prompt's reply before the
    /// events of its run, which the Core sends on their own path.
    held_events: std::collections::VecDeque<Value>,
    /// The run the stream last reported starting, until it settles.
    active_run: Option<String>,
    /// How many runs the stream has reported settled.
    settled_runs: u64,
    run_events: crate::remote::events::RemoteEventDecoder,
    notification: TaskCompletionTracker,
}

/// Relay the run's RPC client on standard input and output to its
/// conversation in `core` until the input ends.
pub(crate) async fn run(
    core: &HeadlessCore,
    controls: ConversationControls,
    context: &SessionSwitchContext,
    startup_scoped_models: Vec<ScopedModel>,
) -> Result<()> {
    let (sender, mut input) = mpsc::unbounded_channel();
    spawn_input_reader(sender);
    let conversation = Conversation::open(core, core.session_id().to_owned(), controls).await?;
    let mut bridge = Bridge {
        core,
        context,
        startup_scoped_models,
        output: Arc::new(Mutex::new(io::stdout())),
        conversation,
        outstanding: 0,
        bash_running: 0,
        next_internal: 0,
        prompts: std::collections::HashMap::new(),
        unanswered_prompts: std::collections::HashSet::new(),
        held_events: std::collections::VecDeque::new(),
        active_run: None,
        settled_runs: 0,
        run_events: crate::remote::events::RemoteEventDecoder::default(),
        notification: TaskCompletionTracker::default(),
    };
    enum Next {
        Input(Option<InputRecord>),
        Core(Result<Signal>),
    }
    loop {
        let next = tokio::select! {
            record = input.recv() => Next::Input(record),
            signal = bridge.receive() => Next::Core(signal),
        };
        match next {
            Next::Input(None | Some(InputRecord::Eof)) => break,
            Next::Input(Some(record)) => bridge.input(record).await?,
            Next::Core(signal) => {
                signal?;
            }
        }
    }
    // Like a conversation in this process at the end of its input, a running
    // turn, compaction or bash command ends, and every reply reaches the
    // client before the run exits.
    bridge.settle().await?;
    while bridge.outstanding > 0 {
        bridge.receive().await?;
    }
    bridge.release_held_events(true)?;
    let _ = bridge.conversation.writer.close().await;
    Ok(())
}

impl Bridge<'_> {
    async fn input(&mut self, record: InputRecord) -> Result<()> {
        match record {
            InputRecord::Record(RpcInputRecord::Command(RpcCommand::SwitchSession {
                id,
                session_path,
            })) => self.switch_session(id, &session_path).await,
            InputRecord::Record(record) => self.send(record).await,
            InputRecord::Browser(request) => {
                handle_browser_request(&self.conversation.browser, request, &self.output)
            }
            InputRecord::SideQuestion(request) => {
                self.outstanding += 1;
                self.conversation.writer.send_side_question(&request).await
            }
            InputRecord::UnknownCommand { id, command } => write_failure(
                &self.output,
                id,
                command.clone(),
                format!("unsupported command: {command}"),
            ),
            InputRecord::ParseError(error) => write_failure(
                &self.output,
                None,
                "parse",
                format!("failed to parse command: {error}"),
            ),
            InputRecord::ReadError(error) => write_failure(
                &self.output,
                None,
                "input",
                format!("could not read stdin: {error}"),
            ),
            InputRecord::Eof => Ok(()),
        }
    }

    async fn send(&mut self, record: RpcInputRecord) -> Result<()> {
        if matches!(record, RpcInputRecord::Command(_)) {
            self.outstanding += 1;
        }
        match &record {
            // Without a run to join, the last two start one like a prompt.
            RpcInputRecord::Command(
                RpcCommand::Prompt {
                    id: Some(id),
                    message,
                    ..
                }
                | RpcCommand::Steer {
                    id: Some(id),
                    message,
                    ..
                }
                | RpcCommand::FollowUp {
                    id: Some(id),
                    message,
                    ..
                },
            ) => {
                self.prompts.insert(id.clone(), message.clone());
                self.unanswered_prompts.insert(id.clone());
            }
            RpcInputRecord::Command(RpcCommand::Bash { .. }) => self.bash_running += 1,
            _ => {}
        }
        self.conversation.writer.send_record(record).await
    }

    /// Send one of the frontend's own commands and wait for its reply,
    /// relaying everything else meanwhile.
    async fn internal(&mut self, command: fn(Option<String>) -> RpcCommand) -> Result<RpcResponse> {
        let id = self.send_internal(command).await?;
        loop {
            if let Signal::Internal(response) = self.receive().await?
                && response.id.as_deref() == Some(id.as_str())
            {
                return Ok(response);
            }
        }
    }

    /// Read one record from the Core and write what the client sees of it.
    async fn receive(&mut self) -> Result<Signal> {
        let record = self
            .conversation
            .reader
            .receive_record()
            .await
            .context("read from the headless Core")?
            .context("the headless Core closed the conversation")?;
        match record {
            RpcOutputRecord::Response(mut response) => {
                self.outstanding = self.outstanding.saturating_sub(1);
                if response.command == "bash" {
                    self.bash_running = self.bash_running.saturating_sub(1);
                }
                if response
                    .id
                    .as_deref()
                    .is_some_and(|id| id.starts_with(INTERNAL_REQUEST))
                {
                    return Ok(Signal::Internal(response));
                }
                let answered_prompt = response
                    .id
                    .as_ref()
                    .is_some_and(|id| self.unanswered_prompts.remove(id));
                if response.command == "prompt" && response.id.is_some() {
                    // The Core names the run a prompt started; a stdio
                    // client's prompt reply never has.
                    strip_run_id(&mut response);
                }
                // As in this process, the client sees the queue a command
                // changed before its reply, and the history a reply changed
                // right after it.
                self.conversation
                    .queue_updates
                    .emit_if_changed(&self.output, false)?;
                let tree_event = crate::runtime::session_rpc::session_tree_change_event(&response);
                write_response(&self.output, response)?;
                if let Some(event) = tree_event {
                    write_record(&self.output, &RpcOutputRecord::Event(event))?;
                }
                if answered_prompt {
                    self.release_held_events(false)?;
                }
            }
            RpcOutputRecord::SessionEvent(envelope) => return self.event(envelope.event),
            RpcOutputRecord::Event(event) => return self.event(event),
            record @ (RpcOutputRecord::InteractionRequest(_)
            | RpcOutputRecord::InteractionResolved(_)) => write_record(&self.output, &record)?,
        }
        Ok(Signal::Nothing)
    }

    /// Follow one event's effect on the conversation's runs, and write it in
    /// the stdio dialect once the reply of the prompt that started its run
    /// has been written.
    fn event(&mut self, event: Value) -> Result<Signal> {
        // A conversation runs one turn at a time, so the run that settles is
        // the one in progress.
        if event.get("type").and_then(Value::as_str) == Some("session_settled") {
            self.active_run = None;
            self.settled_runs += 1;
            return Ok(Signal::Settled);
        }
        if let Some(run_id) = event.get("runId").and_then(Value::as_str) {
            self.active_run = Some(run_id.to_owned());
        }
        let waits_for_reply = event
            .get("promptId")
            .and_then(Value::as_str)
            .is_some_and(|id| self.unanswered_prompts.contains(id));
        if waits_for_reply || !self.held_events.is_empty() {
            self.held_events.push_back(event);
            return Ok(Signal::Nothing);
        }
        self.write_event(event)?;
        Ok(Signal::Nothing)
    }

    /// Write the held events whose prompts have their replies, in order, or
    /// every held event when the run is ending.
    fn release_held_events(&mut self, all: bool) -> Result<()> {
        while let Some(event) = self.held_events.front() {
            let waits_for_reply = event
                .get("promptId")
                .and_then(Value::as_str)
                .is_some_and(|id| self.unanswered_prompts.contains(id));
            if waits_for_reply && !all {
                break;
            }
            let event = self.held_events.pop_front().expect("a held event");
            self.write_event(event)?;
        }
        Ok(())
    }

    /// Write one event in the stdio dialect.
    fn write_event(&mut self, mut event: Value) -> Result<()> {
        match event.get("type").and_then(Value::as_str) {
            Some("session_queue_changed") => {
                return self
                    .conversation
                    .queue_updates
                    .emit_if_changed(&self.output, false);
            }
            Some("session_thinking_level_changed") => {
                return write_record(
                    &self.output,
                    &RpcOutputRecord::Event(json!({
                        "type": "thinking_level_changed",
                        "level": event["level"],
                    })),
                );
            }
            // The Core's presence, background-task, settings and activity
            // state, which a client with the conversation to itself does not
            // follow: a bash command's own reply reports how it ended.
            Some(
                "session_participants_changed"
                | "subagent_runs"
                | "session_settings_changed"
                | "server_resync_required"
                | "server_event_stream_ready"
                | "bash_execution_start"
                | "bash_execution_end",
            ) => return Ok(()),
            // Written with the reply that changed the history instead.
            Some(
                crate::protocol::EVENT_SESSION_HISTORY_CHANGED
                | crate::protocol::EVENT_SESSION_ENTRY_LABEL_CHANGED,
            ) => return Ok(()),
            _ => {}
        }
        let prompt_id = event
            .get("promptId")
            .and_then(Value::as_str)
            .filter(|id| self.prompts.contains_key(*id))
            .map(str::to_owned);
        if let Some(fields) = event.as_object_mut() {
            for field in RUN_METADATA_FIELDS.iter().chain(&CORE_ACTIVITY_FIELDS) {
                fields.remove(*field);
            }
        }
        if let Some(prompt_id) = prompt_id {
            self.notify(&prompt_id, &event);
        }
        write_record(&self.output, &RpcOutputRecord::Event(event))
    }

    /// Follow the run of prompt `prompt_id` and raise the desktop
    /// notification the user's settings ask for when it settles.
    fn notify(&mut self, prompt_id: &str, event: &Value) {
        let Ok(event) = self.run_events.decode(event.clone()) else {
            return;
        };
        self.notification.observe(&event);
        if let AgentEvent::AgentSettled { aborted } = event {
            let message = self.prompts.remove(prompt_id);
            std::mem::take(&mut self.notification).notify(
                message.as_deref(),
                self.context.task_completion_notification_mode,
                aborted,
                true,
            );
        }
    }

    /// End a running turn, compaction or direct bash command and wait for
    /// each to stop. Returns the state the conversation reported before, and
    /// whether a turn was ended.
    ///
    /// A turn counts as running when the stream reports one, or the state
    /// does and the stream has not reported it settled since the state was
    /// asked for: replies and events reach the client on separate paths.
    /// Prompts queued with no turn running end with the conversation.
    async fn settle(&mut self) -> Result<(Value, bool)> {
        let settled_before = self.settled_runs;
        let state = self.internal(|id| RpcCommand::GetState { id }).await?;
        let state = state.data.unwrap_or_default();
        let running = self.active_run.is_some()
            || (state["isStreaming"] == true && self.settled_runs == settled_before);
        if running || state["isCompacting"] == true {
            let settled_target = self.settled_runs + 1;
            let id = self.send_internal(|id| RpcCommand::Abort { id }).await?;
            let mut answered = false;
            while !answered || (running && self.settled_runs < settled_target) {
                if let Signal::Internal(response) = self.receive().await?
                    && response.id.as_deref() == Some(id.as_str())
                {
                    answered = true;
                }
            }
        }
        if self.bash_running > 0 {
            self.internal(|id| RpcCommand::AbortBash { id }).await?;
            while self.bash_running > 0 {
                self.receive().await?;
            }
        }
        Ok((state, running))
    }

    /// Send one of the frontend's own commands and return its ID, leaving
    /// its reply to the caller.
    async fn send_internal(&mut self, command: fn(Option<String>) -> RpcCommand) -> Result<String> {
        self.next_internal += 1;
        let id = format!("{INTERNAL_REQUEST}{}", self.next_internal);
        self.send(RpcInputRecord::Command(command(Some(id.clone()))))
            .await?;
        Ok(id)
    }

    /// The scoped models a conversation the client switches to starts with.
    fn default_scoped_models(&self) -> Vec<ScopedModel> {
        self.context
            .config
            .agent_user_dir
            .parent()
            .map(|directory| ScopedModelDefaults::new(directory.join("settings.json")))
            .and_then(|defaults| defaults.saved())
            .unwrap_or_else(|| self.startup_scoped_models.clone())
    }

    /// Switch the client to the saved conversation at `session_path`, ending
    /// a running turn of the current one first.
    async fn switch_session(&mut self, id: Option<String>, session_path: &str) -> Result<()> {
        // The client's earlier commands were answered by the conversation
        // they were sent to; a bash command still running there ends with it.
        while self.outstanding > self.bash_running {
            self.receive().await?;
        }
        let target = match resolve_switch_target(session_path) {
            Ok(target) => target,
            Err(error) => {
                return write_failure(&self.output, id, "switch_session", format!("{error:#}"));
            }
        };
        let mut agent =
            match prepare_switched_agent(self.context, &target, self.default_scoped_models()).await
            {
                Ok(agent) => agent,
                Err(error) => {
                    return write_failure(&self.output, id, "switch_session", format!("{error:#}"));
                }
            };
        let (previous, cancelled) = self.settle().await?;
        self.release_held_events(true)?;
        self.active_run = None;
        let thinking_level = effective_thinking_level(&agent);
        let name = agent.session_name();
        let controls = ConversationControls::take(&mut agent);
        let next_id = self
            .core
            .register(agent, crate::server::SessionFrontend::default())?;
        let next = Conversation::open(self.core, next_id, controls).await?;
        let mut outgoing = std::mem::replace(&mut self.conversation, next);
        let _ = outgoing.browser.stop().await;
        let _ = outgoing.writer.close().await;
        self.core.close(&outgoing.id).await?;
        write_session_info_changed(&self.output, name)?;
        if previous["thinkingLevel"] != serde_json::to_value(thinking_level)? {
            write_record(
                &self.output,
                &RpcOutputRecord::Event(thinking_level_changed_event(thinking_level)),
            )?;
        }
        self.conversation
            .queue_updates
            .emit_if_changed(&self.output, true)?;
        write_response(
            &self.output,
            RpcResponse::success(
                id,
                "switch_session",
                Some(serde_json::to_value(SwitchSessionResult { cancelled })?),
            ),
        )
    }
}
