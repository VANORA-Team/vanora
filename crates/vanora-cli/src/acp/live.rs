//! Active ACP sessions, their cancellable turns, and requests to the editor.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use agent_client_protocol::{
    Error, RequestCancellation, RequestCancellationHandle, UntypedMessage, v1::schema,
};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot},
    task::{AbortHandle, JoinHandle, JoinSet},
};
use vanora_core::{
    AgentSession, CancellationToken, EditorBuffers, InteractionEvent, InteractionReceiver,
    InteractionRequest, SessionId, ToolFileSystemFuture,
};

use super::{
    ClientFeatures, Connection, Responder, RpcResult, SetupParams, encode, events, internal,
    invalid, notify, respond, sessions,
};

pub(super) struct WorkspaceSetup {
    pub(super) cwd: PathBuf,
    pub(super) additional_directories: Vec<PathBuf>,
    pub(super) mcp_servers: Vec<sessions::ForwardedMcpServer>,
}

pub(super) struct LiveSession {
    id: SessionId,
    setup: WorkspaceSetup,
    client_events: events::ClientFeatures,
    agent: AsyncMutex<Option<AgentSession>>,
    state: Mutex<State>,
    operation_settled: Notify,
    events: Arc<Mutex<events::TurnEvents>>,
    connection: Connection,
}

struct State {
    phase: Phase,
    closing: bool,
    interactions: Option<InteractionReceiver>,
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
    pub(super) fn new(
        id: SessionId,
        setup: WorkspaceSetup,
        mut agent: AgentSession,
        interactions: InteractionReceiver,
        connection: Connection,
        client: ClientFeatures,
    ) -> Self {
        if client.read_text_file {
            agent.set_editor_buffers(Arc::new(Buffers {
                id,
                connection: connection.clone(),
            }));
        }
        Self {
            id,
            events: Arc::new(Mutex::new(events::TurnEvents::new(
                setup.cwd.clone(),
                client.events,
            ))),
            setup,
            client_events: client.events,
            agent: AsyncMutex::new(Some(agent)),
            state: Mutex::new(State {
                phase: Phase::Idle,
                closing: false,
                interactions: Some(interactions),
                bridge: None,
            }),
            operation_settled: Notify::new(),
            connection,
        }
    }

    pub(super) fn start_interactions(&self) {
        let mut state = lock(&self.state);
        if let Some(receiver) = state.interactions.take() {
            let (drain, barriers) = mpsc::unbounded_channel();
            let task = tokio::spawn(forward_interactions(
                self.id,
                receiver,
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
        if let Some(agent) = self.agent.lock().await.take() {
            sessions::close(agent).await;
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
        let mut active = self.agent.lock().await;
        let result = match active.as_mut() {
            Some(agent) => sessions::set_config(agent, id, value)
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
        let active = self.agent.lock().await;
        let agent = active.as_ref().ok_or_else(busy)?;
        let config = sessions::config(agent).await.map_err(internal)?;
        if cancellation.is_cancelled() {
            return Err(Error::request_cancelled());
        }
        if replay && let Some(reader) = agent.session_read_handle() {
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
        let mut active = self.agent.lock().await;
        let Some(agent) = active.as_mut() else {
            respond(responder, Err(busy()));
            return;
        };
        let config_before = configuration_identity(agent);
        let mut sink = |event| {
            for update in lock(&self.events).map(event) {
                notify(&self.connection, self.id, update)?;
            }
            Ok(())
        };
        let outcome = if token.is_cancelled() || cancellation.is_cancelled() {
            token.cancel();
            Ok(())
        } else {
            let run = agent.prompt_with_raw_images_with_cancel(
                input.text,
                input.images,
                &token,
                &mut sink,
            );
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => result,
                _ = cancellation.cancelled() => {
                    token.cancel();
                    run.await
                }
            }
        };
        if token.is_cancelled() {
            self.drain_interactions().await;
        }
        let completion = lock(&self.events).complete(token.is_cancelled());
        for update in completion.updates {
            let _ = notify(&self.connection, self.id, update);
        }
        if config_before != configuration_identity(agent)
            && let Ok(config) = sessions::config(agent).await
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

fn configuration_identity(
    agent: &AgentSession,
) -> (Option<Value>, vanora_core::ThinkingSelection, bool) {
    (
        agent.model_info().ok(),
        agent.thinking_selection(),
        agent.plan_state().is_active(),
    )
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
    core: InteractionRequest,
    call: events::InteractionCall,
    cancel: RequestCancellationHandle,
    task: AbortHandle,
}

async fn forward_interactions(
    id: SessionId,
    mut incoming: InteractionReceiver,
    connection: Connection,
    events: Arc<Mutex<events::TurnEvents>>,
    mut barriers: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
) {
    let mut pending = HashMap::<u64, PendingInteraction>::new();
    let mut responses = JoinSet::new();
    let id_text = id.to_string();
    loop {
        tokio::select! {
            biased;
            _ = connection.incoming_closed() => break,
            event = incoming.recv() => match event {
                Some(InteractionEvent::Request(core)) if core.is_pending() => {
                    let key = core.id();
                    let interaction = lock(&events).interaction(&id_text, &core);
                    for update in interaction.updates { let _ = notify(&connection, id, update); }
                    if let Some(call) = interaction.call
                        && let Ok(message) = UntypedMessage::new(call.method, &call.params)
                    {
                        let request = connection.send_request(message);
                        let cancel = request.cancellation_handle();
                        let task = responses.spawn(async move { (key, request.block_task().await) });
                        pending.insert(key, PendingInteraction { core, call, cancel, task });
                    }
                }
                Some(InteractionEvent::Request(_)) => {}
                Some(InteractionEvent::Withdrawn(key)) => {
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
                    let response = interaction.call.resolve(result.as_ref().ok());
                    let accepted = response.is_some_and(|response| interaction.core.respond(response).is_ok());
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
