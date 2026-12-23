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
    sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot},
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

/// The session's conversation in the Core, shared with the task that sends
/// the editor's answers while no operation holds it.
type SharedClient = Arc<AsyncMutex<Option<PromptClient>>>;

pub(super) struct WorkspaceSetup {
    pub(super) cwd: PathBuf,
    pub(super) additional_directories: Vec<PathBuf>,
    pub(super) mcp_servers: Vec<sessions::ForwardedMcpServer>,
}

pub(super) struct LiveSession {
    id: SessionId,
    setup: WorkspaceSetup,
    client_events: events::ClientFeatures,
    /// The session's conversation in the process's Core, driven one
    /// operation at a time.
    client: SharedClient,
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
        // An answer the editor gives to a question after its turn ended
        // resumes the conversation, as background input does.
        let frontend = crate::server::SessionFrontend {
            interactive: true,
            background_input: true,
            sandbox_review: client.events.sandbox_review,
        };
        let (core, core_id) = factory.serve(agent, config, frontend).await?;
        let (requests, incoming) = mpsc::unbounded_channel();
        let (answer_sender, answers) = mpsc::unbounded_channel();
        let conversation = PromptClient::new(
            core.connect_to(&core_id).await?,
            Some(InteractionAnswers::channels(requests, answers)),
        );
        Ok(Self {
            id,
            events: Arc::new(Mutex::new(events::TurnEvents::new(
                setup.cwd.clone(),
                client.events,
            ))),
            setup,
            client_events: client.events,
            client: Arc::new(AsyncMutex::new(Some(conversation))),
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

    pub(super) fn start_interactions(&self) {
        let mut state = lock(&self.state);
        if let Some((incoming, answers)) = state.interactions.take() {
            let (drain, barriers) = mpsc::unbounded_channel();
            let task = tokio::spawn(forward_interactions(
                self.id,
                incoming,
                (answers, Arc::clone(&self.client)),
                self.connection.clone(),
                Arc::clone(&self.events),
                barriers,
            ));
            state.bridge = Some(InteractionBridge { drain, task });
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

    pub(super) fn cancel_prompt(&self) {
        if let Phase::Prompt(token) = &lock(&self.state).phase {
            token.cancel();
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
        if let Phase::Prompt(token) = &state.phase {
            token.cancel();
        }
        state.closing = true;
        true
    }

    pub(super) async fn close(&self) {
        while !matches!(lock(&self.state).phase, Phase::Idle) {
            self.operation_settled.notified().await;
        }
        // Closing the conversation in the Core ends its run and shuts its
        // plugins down; the process's other sessions keep running.
        if let Some(client) = self.client.lock().await.take() {
            let _ = client.close().await;
            let _ = self.core.close(&self.core_id).await;
        }
        let bridge = lock(&self.state).bridge.take();
        if let Some(bridge) = bridge {
            drop(bridge.drain);
            let _ = bridge.task.await;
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
        let mut active = self.client.lock().await;
        let result = match active.as_mut() {
            Some(client) => sessions::set_config(client, id, value)
                .await
                .map_err(invalid),
            None => Err(busy()),
        };
        Ok(json!({"configOptions": encode(result?)?}))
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
        let mut active = self.client.lock().await;
        let client = active.as_mut().ok_or_else(busy)?;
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
        let mut active = self.client.lock().await;
        let Some(client) = active.as_mut() else {
            respond(responder, Err(busy()));
            return;
        };
        let config_before = sessions::live_configuration_identity(client).await;
        let mut run_events = RunEvents::default();
        let (turn_events, connection, id) = (&self.events, &self.connection, self.id);
        let mut sink = |record: &Value| -> anyhow::Result<()> {
            if let Some(event) = run_events.decode(record) {
                for update in lock(turn_events).map(event) {
                    notify(connection, id, update)?;
                }
            }
            Ok(())
        };
        let outcome = if token.is_cancelled() || cancellation.is_cancelled() {
            token.cancel();
            Ok(())
        } else {
            let images = input
                .images
                .iter()
                .map(RawImageContent::to_rpc_value)
                .collect();
            let run = client.prompt_with_cancel(input.text, images, Some(&token), &mut sink);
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
            let _ = notify(&self.connection, self.id, update);
        }
        if config_before != sessions::live_configuration_identity(client).await
            && let Ok(config) = sessions::live_config(client).await
        {
            let _ = notify(
                &self.connection,
                self.id,
                json!({
                    "sessionUpdate": "config_option_update", "configOptions": config
                }),
            );
        }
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
    (answers, client): (AnswerSender, SharedClient),
    connection: Connection,
    events: Arc<Mutex<events::TurnEvents>>,
    mut barriers: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
) {
    let mut pending = HashMap::<u64, PendingInteraction>::new();
    let mut responses = JoinSet::new();
    let id_text = id.to_string();
    let answer = |key: u64, response: InteractionResponse| {
        if answers.send((key, response)).is_err() {
            return false;
        }
        // A turn in progress sends the answer itself; once the session is
        // idle, as after a turn that left a question open, this sends it
        // without waiting for the next one.
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            if let Some(client) = client.lock().await.as_mut() {
                let _ = client.flush_answers().await;
            }
        });
        true
    };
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
