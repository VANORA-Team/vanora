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
use crate::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse, SwitchSessionResult,
};
use crate::remote::{RemoteSessionReader, RemoteSessionWriter};
use crate::runtime::{
    AgentEvent, AgentQueueHandle, AgentSession, BrowserControl, ScopedModel, ScopedModelDefaults,
    TaskCompletionTracker,
};

/// Commands the frontend sends for itself; their replies are not written.
const INTERNAL_REQUEST: &str = "vanora-rpc-internal-";

/// Fields the Core adds to a run's events, which the stdio dialect does not have.
const RUN_METADATA_FIELDS: [&str; 3] = ["promptId", "runId", "submissionRef"];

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
    reader: RemoteSessionReader,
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
            reader,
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
    next_internal: u64,
    /// The text of each prompt the client sent by ID, which the desktop
    /// notification of its run reports.
    prompts: std::collections::HashMap<String, String>,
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
        next_internal: 0,
        prompts: std::collections::HashMap::new(),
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
    // turn ends, and every reply reaches the client before the run exits.
    bridge.settle().await?;
    while bridge.outstanding > 0 {
        bridge.receive().await?;
    }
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
        if let RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some(id),
            message,
            ..
        }) = &record
        {
            self.prompts.insert(id.clone(), message.clone());
        }
        self.conversation.writer.send_record(record).await
    }

    /// Send one of the frontend's own commands and wait for its reply,
    /// relaying everything else meanwhile.
    async fn internal(&mut self, command: fn(Option<String>) -> RpcCommand) -> Result<RpcResponse> {
        self.next_internal += 1;
        let id = format!("{INTERNAL_REQUEST}{}", self.next_internal);
        self.send(RpcInputRecord::Command(command(Some(id.clone()))))
            .await?;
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
            RpcOutputRecord::Response(response) => {
                self.outstanding = self.outstanding.saturating_sub(1);
                if response
                    .id
                    .as_deref()
                    .is_some_and(|id| id.starts_with(INTERNAL_REQUEST))
                {
                    return Ok(Signal::Internal(response));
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
            }
            RpcOutputRecord::SessionEvent(envelope) => return self.event(envelope.event),
            RpcOutputRecord::Event(event) => return self.event(event),
            record @ (RpcOutputRecord::InteractionRequest(_)
            | RpcOutputRecord::InteractionResolved(_)) => write_record(&self.output, &record)?,
        }
        Ok(Signal::Nothing)
    }

    /// Write one event in the stdio dialect.
    fn event(&mut self, mut event: Value) -> Result<Signal> {
        match event.get("type").and_then(Value::as_str) {
            Some("session_settled") => return Ok(Signal::Settled),
            Some("session_queue_changed") => {
                self.conversation
                    .queue_updates
                    .emit_if_changed(&self.output, false)?;
                return Ok(Signal::Nothing);
            }
            Some("session_thinking_level_changed") => {
                write_record(
                    &self.output,
                    &RpcOutputRecord::Event(json!({
                        "type": "thinking_level_changed",
                        "level": event["level"],
                    })),
                )?;
                return Ok(Signal::Nothing);
            }
            // The Core's presence, background-task and settings state, which
            // a client with the conversation to itself does not follow.
            Some(
                "session_participants_changed"
                | "subagent_runs"
                | "session_settings_changed"
                | "server_resync_required"
                | "server_event_stream_ready",
            ) => return Ok(Signal::Nothing),
            // Written with the reply that changed the history instead.
            Some(
                crate::protocol::EVENT_SESSION_HISTORY_CHANGED
                | crate::protocol::EVENT_SESSION_ENTRY_LABEL_CHANGED,
            ) => return Ok(Signal::Nothing),
            _ => {}
        }
        let prompt_id = event
            .get("promptId")
            .and_then(Value::as_str)
            .filter(|id| self.prompts.contains_key(*id))
            .map(str::to_owned);
        if let Some(fields) = event.as_object_mut() {
            for field in RUN_METADATA_FIELDS {
                fields.remove(field);
            }
        }
        if let Some(prompt_id) = prompt_id {
            self.notify(&prompt_id, &event);
        }
        write_record(&self.output, &RpcOutputRecord::Event(event))?;
        Ok(Signal::Nothing)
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

    /// End a running turn and wait for it to settle. Returns the state the
    /// conversation reported before, and whether a turn was ended.
    async fn settle(&mut self) -> Result<(Value, bool)> {
        let state = self.internal(|id| RpcCommand::GetState { id }).await?;
        let state = state.data.unwrap_or_default();
        let running = state["isBusy"] == true
            && state["isBashRunning"] != true
            && state["isCompacting"] != true;
        if running {
            self.next_internal += 1;
            let id = format!("{INTERNAL_REQUEST}{}", self.next_internal);
            self.send(RpcInputRecord::Command(RpcCommand::Abort {
                id: Some(id.clone()),
            }))
            .await?;
            let (mut answered, mut settled) = (false, false);
            while !(answered && settled) {
                match self.receive().await? {
                    Signal::Internal(response) if response.id.as_deref() == Some(id.as_str()) => {
                        answered = true;
                    }
                    Signal::Settled => settled = true,
                    _ => {}
                }
            }
        }
        Ok((state, running))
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
        // they were sent to.
        while self.outstanding > 0 {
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
