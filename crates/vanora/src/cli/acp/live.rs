//! Active ACP sessions, their cancellable turns, and requests to the editor.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use crate::cli::headless_core::HeadlessCore;
use crate::cli::headless_prompts::{InteractionAnswers, PromptClient, RunEvents};
use crate::cli::{TerminalInteraction, refused_interaction};
use crate::runtime::{
    AgentSession, CancellationToken, EditorBuffers, InteractionResponse, RawImageContent,
    RunConfig, SessionId, SessionReadHandle, ToolFileSystemFuture,
};
use agent_client_protocol::{
    Error, RequestCancellation, RequestCancellationHandle, UntypedMessage, v1::schema,
};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Notify, mpsc, oneshot},
    task::{AbortHandle, JoinHandle, JoinSet},
};

use super::{
    ClientFeatures, Connection, Responder, RpcResult, SetupParams, encode, events, internal,
    invalid, notify, respond, sessions,
};

/// The approvals and questions of a session's runs, and the editor's
/// answers to them.
type InteractionChannels = (mpsc::UnboundedReceiver<TerminalInteraction>, AnswerSender);

/// Where the editor's answers go, by the ID of the request they answer.
type AnswerSender = mpsc::UnboundedSender<(u64, InteractionResponse)>;

/// The session's conversation in the process's Core, driven one operation at a
/// time. Between the editor's requests a task follows it, because the Core
/// also starts runs by itself: when a background command or subagent finishes,
/// or a question is answered after its turn.
struct Conversation {
    id: SessionId,
    connection: Connection,
    client: AsyncMutex<Option<PromptClient>>,
    /// Asks the task that follows the conversation to let go of the client.
    wanted: Notify,
    /// Stops the run in progress when no prompt of the editor's is.
    stop: Arc<Notify>,
    /// The configuration the editor knows, to tell when a run changed it.
    known_config: Mutex<Option<Value>>,
}

impl Conversation {
    /// Take the client from the task that follows the conversation.
    async fn client(&self) -> AsyncMutexGuard<'_, Option<PromptClient>> {
        let client = self.client.lock();
        tokio::pin!(client);
        tokio::select! {
            // The first poll puts this request in the lock's queue, so the
            // follower cannot take the client again before it is served.
            biased;
            client = &mut client => client,
            () = async {
                self.wanted.notify_one();
                std::future::pending().await
            } => unreachable!("the request waits for the client only"),
        }
    }

    /// Show the editor every run nobody prompted, and pass its answers on,
    /// until the session closes.
    async fn follow(&self) {
        if let Some(client) = self.client().await.as_mut() {
            self.show_config_changes(client).await;
        }
        loop {
            let mut client = self.client.lock().await;
            let Some(client) = client.as_mut() else {
                return;
            };
            loop {
                let next = tokio::select! {
                    biased;
                    () = self.wanted.notified() => break,
                    next = client.next() => next,
                };
                match client.follow(next).await {
                    Ok(true) => self.show_config_changes(client).await,
                    Ok(false) => {}
                    Err(error) => {
                        eprintln!("vanora: ACP session {} ended: {error:#}", self.id);
                        return;
                    }
                }
            }
        }
    }

    /// Tell the editor the session's model, thinking level and mode if they
    /// are not the ones it knows.
    async fn show_config_changes(&self, client: &mut PromptClient) {
        if self.remember_config(client).await
            && let Ok(config) = sessions::live_config(client).await
        {
            self.notify(json!({
                "sessionUpdate": "config_option_update", "configOptions": config
            }));
        }
    }

    /// Take the session's configuration as known to the editor, and say
    /// whether it differs from the one known before.
    async fn remember_config(&self, client: &mut PromptClient) -> bool {
        let current = sessions::live_configuration_identity(client).await;
        let known = std::mem::replace(&mut *lock(&self.known_config), current.clone());
        known.is_some() && known != current
    }

    fn notify(&self, update: Value) {
        let _ = notify(&self.connection, self.id, update);
    }
}

pub(super) struct WorkspaceSetup {
    pub(super) cwd: PathBuf,
    pub(super) additional_directories: Vec<PathBuf>,
    pub(super) mcp_servers: Vec<sessions::ForwardedMcpServer>,
}

pub(super) struct LiveSession {
    id: SessionId,
    setup: WorkspaceSetup,
    client_events: events::ClientFeatures,
    conversation: Arc<Conversation>,
    core: Arc<HeadlessCore>,
    core_id: String,
    /// Reads the conversation's saved history for a replay.
    reader: Option<SessionReadHandle>,
    state: Mutex<State>,
    operation_settled: Notify,
    events: Arc<Mutex<events::TurnEvents>>,
    connection: Connection,
}

struct State {
    phase: Phase,
    closing: bool,
    interactions: Option<InteractionChannels>,
    bridge: Option<InteractionBridge>,
}

struct InteractionBridge {
    drain: mpsc::UnboundedSender<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    follower: JoinHandle<()>,
}

enum Phase {
    Idle,
    Prompt(CancellationToken),
    Configuring,
}

impl LiveSession {
    /// Serve the session the factory built in the process's Core. The editor
    /// answers its approvals and questions, and its file tools read the
    /// editor's buffers when the editor offers them.
    pub(super) async fn serve(
        id: SessionId,
        setup: WorkspaceSetup,
        mut agent: AgentSession,
        config: RunConfig,
        factory: &sessions::SessionFactory,
        connection: Connection,
        client: ClientFeatures,
    ) -> anyhow::Result<Self> {
        if client.read_text_file {
            agent.set_editor_buffers(Arc::new(Buffers {
                id,
                connection: connection.clone(),
            }));
        }
        let reader = agent.session_read_handle();
        let frontend = crate::server::SessionFrontend {
            interactive: true,
            // The session follows the runs this starts; see [`Conversation`].
            background_input: true,
            sandbox_review: client.events.sandbox_review,
        };
        let (core, core_id) = factory.serve(agent, config, frontend).await?;
        let (requests, incoming) = mpsc::unbounded_channel();
        let (answer_sender, answers) = mpsc::unbounded_channel();
        let events = Arc::new(Mutex::new(events::TurnEvents::new(
            setup.cwd.clone(),
            client.events,
        )));
        let stop = Arc::new(Notify::new());
        let observer = {
            let (events, connection) = (Arc::clone(&events), connection.clone());
            let mut run_events = RunEvents::default();
            move |record: &Value| {
                let updates = if record["type"] == "session_settled" {
                    lock(&events).settle(record["error"].as_str())
                } else if let Some(event) = run_events.decode(record) {
                    lock(&events).map(event)
                } else {
                    return;
                };
                for update in updates {
                    let _ = notify(&connection, id, update);
                }
            }
        };
        let conversation = PromptClient::new(
            core.connect_to(&core_id).await?,
            Some(InteractionAnswers::channels(requests, answers)),
        )
        .follow_runs(Box::new(observer), Arc::clone(&stop));
        Ok(Self {
            id,
            events,
            setup,
            client_events: client.events,
            conversation: Arc::new(Conversation {
                id,
                connection: connection.clone(),
                client: AsyncMutex::new(Some(conversation)),
                wanted: Notify::new(),
                stop,
                known_config: Mutex::new(None),
            }),
            core,
            core_id,
            reader,
            state: Mutex::new(State {
                phase: Phase::Idle,
                closing: false,
                interactions: Some((incoming, answer_sender)),
                bridge: None,
            }),
            operation_settled: Notify::new(),
            connection,
        })
    }

    /// Start showing the editor the conversation's runs and requests, once it
    /// knows the session.
    pub(super) fn start_interactions(&self) {
        let mut state = lock(&self.state);
        if let Some((incoming, answers)) = state.interactions.take() {
            let (drain, barriers) = mpsc::unbounded_channel();
            let task = tokio::spawn(forward_interactions(
                self.id,
                incoming,
                answers,
                self.connection.clone(),
                Arc::clone(&self.events),
                barriers,
            ));
            let conversation = Arc::clone(&self.conversation);
            let follower = tokio::spawn(async move { conversation.follow().await });
            state.bridge = Some(InteractionBridge {
                drain,
                task,
                follower,
            });
        }
    }

    pub(super) fn publish_commands(&self, metadata: Value) {
        let available = metadata["commands"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|command| {
                let name = command["name"].as_str()?;
                let description = command["description"].as_str().unwrap_or_default();
                let mut available = json!({"name": name, "description": description});
                if let Some(hint) = command["argumentHint"].as_str() {
                    available["input"] = json!({"hint": hint});
                }
                Some(available)
            })
            .collect::<Vec<_>>();
        let _ = notify(
            &self.connection,
            self.id,
            json!({
                "sessionUpdate": "available_commands_update", "availableCommands": available
            }),
        );
    }

    pub(super) fn begin_prompt(&self) -> RpcResult<CancellationToken> {
        let mut state = lock(&self.state);
        if state.closing || !matches!(state.phase, Phase::Idle) {
            return Err(busy());
        }
        let token = CancellationToken::new();
        state.phase = Phase::Prompt(token.clone());
        Ok(token)
    }

    /// Cancel the editor's prompt, or else the run the Core started by itself.
    pub(super) fn cancel(&self) {
        self.stop_run(&lock(&self.state).phase);
    }

    fn stop_run(&self, phase: &Phase) {
        match phase {
            Phase::Prompt(token) => token.cancel(),
            Phase::Idle | Phase::Configuring => self.conversation.stop.notify_one(),
        }
    }

    pub(super) fn begin_config(&self) -> RpcResult<()> {
        let mut state = lock(&self.state);
        if state.closing || !matches!(state.phase, Phase::Idle) {
            return Err(busy());
        }
        state.phase = Phase::Configuring;
        Ok(())
    }

    pub(super) fn begin_close(&self) -> bool {
        let mut state = lock(&self.state);
        if state.closing {
            return false;
        }
        // A configuration change waits in the Core for the run in progress, and
        // closing waits for the change.
        self.stop_run(&state.phase);
        state.closing = true;
        true
    }

    pub(super) async fn close(&self) {
        while !matches!(lock(&self.state).phase, Phase::Idle) {
            self.operation_settled.notified().await;
        }
        // Closing the conversation in the Core ends its run and shuts its
        // plugins down; the process's other sessions keep running.
        if let Some(client) = self.conversation.client().await.take() {
            let _ = client.close().await;
            let _ = self.core.close(&self.core_id).await;
        }
        let bridge = lock(&self.state).bridge.take();
        if let Some(bridge) = bridge {
            drop(bridge.drain);
            let _ = bridge.task.await;
            let _ = bridge.follower.await;
        }
    }

    async fn drain_interactions(&self) {
        let drain = lock(&self.state)
            .bridge
            .as_ref()
            .map(|bridge| bridge.drain.clone());
        if let Some(drain) = drain {
            let (done, settled) = oneshot::channel();
            if drain.send(done).is_ok() {
                let _ = settled.await;
            }
        }
    }

    pub(super) async fn configure(&self, id: &str, value: Value) -> RpcResult<Value> {
        let _operation = Operation(Some(self));
        let mut active = self.conversation.client().await;
        let client = active.as_mut().ok_or_else(busy)?;
        let config = sessions::set_config(client, id, value)
            .await
            .map_err(invalid)?;
        // The reply tells the editor, so no update has to.
        self.conversation.remember_config(client).await;
        Ok(json!({"configOptions": encode(config)?}))
    }

    pub(super) async fn reattach(&self, params: SetupParams, replay: bool, responder: Responder) {
        let operation = Operation(Some(self));
        let result = self
            .reattach_result(params, replay, responder.cancellation())
            .await;
        operation.respond(responder, result);
    }

    async fn reattach_result(
        &self,
        params: SetupParams,
        replay: bool,
        cancellation: RequestCancellation,
    ) -> RpcResult<Value> {
        let canonical_additional =
            sessions::canonical_roots(&self.setup.cwd, params.additional_directories).ok();
        if !params.cwd.is_absolute()
            || params.cwd.canonicalize().ok().as_ref() != Some(&self.setup.cwd)
            || canonical_additional.as_ref() != Some(&self.setup.additional_directories)
            || params.mcp_servers != self.setup.mcp_servers
        {
            return Err(Error::new(
                -32602,
                "close the session before changing its workspace or MCP servers",
            ));
        }
        let mut active = self.conversation.client().await;
        let client = active.as_mut().ok_or_else(busy)?;
        // A run in progress is partly in the history and partly in events the
        // editor already has, so replaying now would show it wrong. A prompt
        // of the editor's makes the session busy in the same way.
        if replay && client.is_running().await.map_err(internal)? {
            return Err(busy());
        }
        let config = sessions::live_config(client).await.map_err(internal)?;
        if cancellation.is_cancelled() {
            return Err(Error::request_cancelled());
        }
        if replay && let Some(reader) = &self.reader {
            let snapshot = reader.share_snapshot().map_err(internal)?;
            for update in
                events::replay(&snapshot, &self.setup.cwd, self.client_events).map_err(internal)?
            {
                notify(&self.connection, self.id, update)?;
            }
        }
        Ok(json!({"configOptions": config}))
    }

    pub(super) async fn prompt(
        &self,
        input: events::Prompt,
        token: CancellationToken,
        responder: Responder,
    ) {
        let operation = Operation(Some(self));
        let cancellation = responder.cancellation();
        let mut active = self.conversation.client().await;
        let Some(client) = active.as_mut() else {
            respond(responder, Err(busy()));
            return;
        };
        self.conversation.show_config_changes(client).await;
        let images = input
            .images
            .iter()
            .map(RawImageContent::to_rpc_value)
            .collect();
        let outcome = {
            // A prompt that is already cancelled is not sent, but still stops
            // the run it would have waited for.
            let run = client.prompt_after_runs(input.text, images, &token);
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => result,
                _ = cancellation.cancelled() => {
                    token.cancel();
                    run.await
                }
            }
        };
        self.drain_interactions().await;
        let completion = lock(&self.events).complete(token.is_cancelled());
        for update in completion.updates {
            self.conversation.notify(update);
        }
        self.conversation.show_config_changes(client).await;
        let result = if cancellation.is_cancelled() {
            Err(Error::request_cancelled())
        } else if completion.stop_reason == "cancelled" {
            Ok(json!({"stopReason": "cancelled"}))
        } else if let Some(error) = completion.error {
            Err(Error::new(-32603, error))
        } else {
            outcome
                .map_err(internal)
                .map(|()| json!({"stopReason": completion.stop_reason}))
        };
        operation.respond(responder, result);
    }
}

struct Operation<'a>(Option<&'a LiveSession>);

impl Operation<'_> {
    fn respond(mut self, responder: Responder, result: RpcResult<Value>) {
        if let Some(session) = self.0.take() {
            let mut state = lock(&session.state);
            respond(responder, result);
            state.phase = Phase::Idle;
            session.operation_settled.notify_one();
        }
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.0 {
            lock(&session.state).phase = Phase::Idle;
            session.operation_settled.notify_one();
        }
    }
}

fn busy() -> Error {
    Error::new(-32001, "session is busy")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Buffers {
    id: SessionId,
    connection: Connection,
}

impl EditorBuffers for Buffers {
    fn read_text<'a>(&'a self, path: &'a Path) -> ToolFileSystemFuture<'a, Option<String>> {
        Box::pin(async move {
            let request = schema::ReadTextFileRequest::new(self.id.to_string(), path.to_owned());
            let pending = self.connection.send_request(request);
            let cancellation = pending.cancellation_handle();
            match tokio::time::timeout(Duration::from_secs(15), pending.block_task()).await {
                Ok(Ok(response)) => Ok(Some(response.content)),
                Ok(Err(error))
                    if error.code == agent_client_protocol::ErrorCode::RESOURCE_NOT_FOUND =>
                {
                    Ok(None)
                }
                Ok(Err(error)) => Err(error.into()),
                Err(error) => {
                    let _ = cancellation.cancel();
                    Err(error.into())
                }
            }
        })
    }
}

struct PendingInteraction {
    call: events::InteractionCall,
    cancel: RequestCancellationHandle,
    task: AbortHandle,
}

/// Ask the editor each approval and question of the session's runs, and
/// send its answers back to the conversation in the Core.
async fn forward_interactions(
    id: SessionId,
    mut incoming: mpsc::UnboundedReceiver<TerminalInteraction>,
    answers: AnswerSender,
    connection: Connection,
    events: Arc<Mutex<events::TurnEvents>>,
    mut barriers: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
) {
    let mut pending = HashMap::<u64, PendingInteraction>::new();
    let mut responses = JoinSet::new();
    let id_text = id.to_string();
    let answer = |key: u64, response: InteractionResponse| answers.send((key, response)).is_ok();
    loop {
        tokio::select! {
            biased;
            _ = connection.incoming_closed() => break,
            event = incoming.recv() => match event {
                Some(TerminalInteraction::Request(request)) => {
                    let key = request.id;
                    let interaction = lock(&events).interaction(&id_text, &request);
                    for update in interaction.updates { let _ = notify(&connection, id, update); }
                    if let Some(call) = interaction.call
                        && let Ok(message) = UntypedMessage::new(call.method, &call.params)
                    {
                        let request = connection.send_request(message);
                        let cancel = request.cancellation_handle();
                        let task = responses.spawn(async move { (key, request.block_task().await) });
                        pending.insert(key, PendingInteraction { call, cancel, task });
                    } else {
                        // The editor cannot ask this, so no answer will come.
                        answer(key, refused_interaction(&request.kind));
                    }
                }
                Some(TerminalInteraction::Withdrawn(key)) => {
                    if let Some(interaction) = pending.remove(&key) {
                        let _ = interaction.cancel.cancel();
                        interaction.task.abort();
                        if let Some(update) = interaction.call.finish(false) {
                            let _ = notify(&connection, id, update);
                        }
                    }
                }
                None => break,
            },
            Some(result) = responses.join_next(), if !responses.is_empty() => {
                if let Ok((key, result)) = result
                    && let Some(interaction) = pending.remove(&key)
                {
                    let accepted = answer(key, interaction.call.resolve(result.as_ref().ok()));
                    if let Some(update) = interaction.call.finish(accepted) {
                        let _ = notify(&connection, id, update);
                    }
                }
            }
            barrier = barriers.recv() => match barrier {
                Some(barrier) => { let _ = barrier.send(()); }
                None => break,
            },
        }
    }
    for interaction in pending.into_values() {
        let _ = interaction.cancel.cancel();
    }
}
