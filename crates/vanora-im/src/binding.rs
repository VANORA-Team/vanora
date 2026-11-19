//! One actor per chat binding: ownership, session lifecycle, and message rendering.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde_json::Value;
use tokio::{
    sync::mpsc,
    time::{Instant, sleep, sleep_until},
};
use uuid::Uuid;
use vanora_channel::{
    ActionEvent, ActionOptions, ActionReply, Attachment, AttachmentKind, BridgeRecord,
    Capabilities, ChatKind, ChatRef, Document, EditAction, MessageEvent, PostAction,
    protocol::AnswerAction,
};
use vanora_client::{RemoteServerClient, RemoteSessionCoordinator, RemoteSessionUpdate};
use vanora_protocol::{
    InteractionReplyStatus, InteractionRequestMessage, InteractionResponse, ReplyInteractionResult,
    RpcCommand, RpcOutputRecord, RpcResponse, SessionListItem,
};

use crate::{
    commands::{self, ChatCommand},
    interactions::{self, InteractionCommand, PendingInteractions, TokenRegistry},
    render::{self, Renderer, chunk_document},
    state::State,
    supervisor::{Channel, InboundRecord},
};

const ACTOR_CAPACITY: usize = 64;
const OUTBOUND_CAPACITY: usize = 128;
const RECENT_HISTORY_LIMIT: usize = 50;
const QUERY_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_INBOUND_IMAGES: usize = 16;
const DEFAULT_MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
const OUTBOUND_ATTEMPTS: u32 = 4;
const OUTBOUND_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const OUTBOUND_MAX_BACKOFF: Duration = Duration::from_secs(5);
const NOTICE_LIMIT_CHARS: usize = 300;
const MAX_TRACKED_INTERACTIONS: usize = 64;

/// The chat an actor serves: `(instance, chat_id, thread_id)`.
///
/// An empty `thread_id` means the chat has no thread.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct BindingKey {
    pub instance: String,
    pub chat_id: String,
    pub thread_id: String,
}

impl BindingKey {
    pub fn new(instance: impl Into<String>, chat: &ChatRef) -> Self {
        Self {
            instance: instance.into(),
            chat_id: chat.id.clone(),
            thread_id: chat.thread_id.clone().unwrap_or_default(),
        }
    }

    /// The thread ID, or an empty string when the chat has no thread.
    pub fn thread(&self) -> &str {
        &self.thread_id
    }

    /// Stable identity of the binding, used for session creation request IDs.
    pub fn hash(&self) -> String {
        sha256_hex(&format!(
            "{}\u{1f}{}\u{1f}{}",
            self.instance, self.chat_id, self.thread_id
        ))
    }

    fn chat(&self) -> ChatRef {
        ChatRef {
            id: self.chat_id.clone(),
            thread_id: Some(self.thread_id.clone()).filter(|thread| !thread.is_empty()),
            kind: ChatKind::Unknown,
            title: None,
        }
    }
}

/// Lowercase hex SHA-256 of one string.
pub fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Everything one binding actor needs from the bridge.
pub struct ActorContext {
    pub key: BindingKey,
    pub owners: Arc<Vec<String>>,
    pub state: Arc<State>,
    pub client: RemoteServerClient,
    pub channel: Arc<Channel>,
}

/// One message an outbound worker reported back to its actor.
#[derive(Debug)]
pub enum SendOutcome {
    Sent { message_id: Option<String> },
    Failed { code: Option<String>, error: String },
}

/// Input of one binding actor.
#[derive(Debug)]
pub enum ActorMessage {
    Inbound(Box<InboundRecord>),
    Update(Box<RemoteSessionUpdate>),
    Sent {
        action_id: String,
        outcome: SendOutcome,
    },
}

/// What an outbound action is for, so its acknowledgement can be applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostPurpose {
    /// A streaming message that later edits target.
    RunChunk {
        chunk: usize,
    },
    /// A run message that is never edited.
    RunFinal,
    InteractionChunk {
        interaction_id: u64,
        chunk: usize,
    },
    Notice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditPurpose {
    RunChunk { chunk: usize },
    Interaction { interaction_id: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingAction {
    Post(PostPurpose),
    Edit(EditPurpose),
}

/// One record handed to a binding's ordered outbound worker.
struct OutboundRequest {
    action_id: String,
    record: BridgeRecord,
}

/// Start a binding actor and its ordered outbound worker.
pub fn spawn(context: ActorContext) -> mpsc::Sender<ActorMessage> {
    let (sender, receiver) = mpsc::channel(ACTOR_CAPACITY);
    let outbound = spawn_outbound(
        context.channel.clone(),
        context.state.clone(),
        sender.clone(),
    );
    let actor = BindingActor::new(context, receiver, outbound);
    tokio::spawn(async move {
        if let Err(error) = actor.run().await {
            eprintln!("vanora im: binding actor stopped: {error:#}");
        }
    });
    sender
}

fn spawn_outbound(
    channel: Arc<Channel>,
    state: Arc<State>,
    report: mpsc::Sender<ActorMessage>,
) -> mpsc::Sender<OutboundRequest> {
    let (sender, mut receiver) = mpsc::channel::<OutboundRequest>(OUTBOUND_CAPACITY);
    tokio::spawn(async move {
        while let Some(request) = receiver.recv().await {
            let outcome = deliver(&channel, &state, request.record).await;
            if report
                .send(ActorMessage::Sent {
                    action_id: request.action_id,
                    outcome,
                })
                .await
                .is_err()
            {
                break;
            }
        }
    });
    sender
}

/// Re-send actions that were persisted before a previous shutdown.
pub fn spawn_outbox_recovery(channel: Arc<Channel>, state: Arc<State>) {
    tokio::spawn(async move {
        let entries = match state.pending_outbox(&channel.instance) {
            Ok(entries) => entries,
            Err(error) => {
                eprintln!("vanora im: read outbox for {}: {error:#}", channel.instance);
                return;
            }
        };
        for entry in entries {
            let Ok(record) = serde_json::from_str::<BridgeRecord>(&entry.payload) else {
                let _ = state.complete_outbox(&entry.action_id);
                continue;
            };
            let _ = deliver(&channel, &state, record).await;
        }
    });
}

/// Persist one outbound action, deliver it, and retry non-permanent failures.
async fn deliver(channel: &Channel, state: &State, record: BridgeRecord) -> SendOutcome {
    let Some(action_id) = record.action_id().map(str::to_owned) else {
        return SendOutcome::Failed {
            code: Some(vanora_channel::error_code::INVALID_REQUEST.to_owned()),
            error: "bridge record has no action id".to_owned(),
        };
    };
    match serde_json::to_string(&record) {
        Ok(payload) => {
            if let Err(error) = state.record_outbox(&action_id, &channel.instance, &payload) {
                eprintln!("vanora im: persist action {action_id}: {error:#}");
            }
        }
        Err(error) => eprintln!("vanora im: encode action {action_id}: {error}"),
    }

    let mut backoff = OUTBOUND_INITIAL_BACKOFF;
    let mut last_error = String::from("adapter did not reply");
    let mut last_code = None;
    for attempt in 0..OUTBOUND_ATTEMPTS {
        match channel.send(record.clone()).await {
            Ok(reply) if reply.ok => {
                if let Err(error) = state.complete_outbox(&action_id) {
                    eprintln!("vanora im: acknowledge action {action_id}: {error:#}");
                }
                return SendOutcome::Sent {
                    message_id: reply.message_id,
                };
            }
            Ok(ActionReply {
                ok: false,
                error: Some(error),
                ..
            }) => {
                if error.permanent {
                    let _ = state.complete_outbox(&action_id);
                    return SendOutcome::Failed {
                        code: Some(error.code),
                        error: error.message,
                    };
                }
                last_code = Some(error.code);
                last_error = error.message;
                if let Some(delay) = error.retry_after_ms {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
            }
            Ok(_) => last_error = "adapter rejected the action".to_owned(),
            Err(error) => last_error = format!("{error:#}"),
        }
        if attempt + 1 < OUTBOUND_ATTEMPTS {
            sleep(backoff).await;
            backoff = (backoff * 2).min(OUTBOUND_MAX_BACKOFF);
        }
    }
    let _ = state.complete_outbox(&action_id);
    SendOutcome::Failed {
        code: last_code,
        error: last_error,
    }
}

/// Which reply a sent RPC command is waiting for.
#[derive(Clone, Debug)]
enum RequestKind {
    Prompt,
    Steer {
        message: String,
        images: Vec<Value>,
        event_id: String,
        retried: bool,
    },
    Interaction {
        interaction_id: u64,
    },
    Query,
}

#[derive(Clone, Debug)]
enum SessionPoll {
    Update(RemoteSessionUpdate),
    Timeout,
    Closed,
}

/// The next item an idle actor loop can handle.
enum Polled {
    Message(ActorMessage),
    CoordinatorClosed,
    ReceiverClosed,
}

/// One prompt run rendered into chat messages.
struct RunState {
    prompt_id: String,
    renderer: Renderer,
    /// Message IDs posted for each chunk, filled in as acknowledgements arrive.
    messages: Vec<Option<String>>,
    inflight: HashSet<usize>,
    edit_interval: Duration,
    last_edit: Option<Instant>,
    edit_broken: bool,
    settled: bool,
    finalized: bool,
    interim_body: Option<String>,
}

/// One interaction prompt posted to chat.
struct InteractionMessage {
    body: String,
    messages: Vec<Option<String>>,
}

struct BindingActor {
    key: BindingKey,
    chat: ChatRef,
    capabilities: Capabilities,
    owners: Arc<Vec<String>>,
    state: Arc<State>,
    client: RemoteServerClient,
    channel: Arc<Channel>,
    receiver: mpsc::Receiver<ActorMessage>,
    outbound: mpsc::Sender<OutboundRequest>,
    coordinator: Option<RemoteSessionCoordinator>,
    session_id: Option<String>,
    /// Whether the current session socket accepts commands.
    session_ready: bool,
    busy: bool,
    run: Option<RunState>,
    tokens: TokenRegistry,
    pending: PendingInteractions,
    interactions: HashMap<u64, InteractionMessage>,
    requests: HashMap<String, RequestKind>,
    responses: HashMap<String, RpcResponse>,
    actions: HashMap<String, PendingAction>,
}

impl BindingActor {
    fn new(
        context: ActorContext,
        receiver: mpsc::Receiver<ActorMessage>,
        outbound: mpsc::Sender<OutboundRequest>,
    ) -> Self {
        let chat = context.key.chat();
        Self {
            key: context.key,
            chat,
            capabilities: context.channel.capabilities.clone(),
            owners: context.owners,
            state: context.state,
            client: context.client,
            channel: context.channel,
            receiver,
            outbound,
            coordinator: None,
            session_id: None,
            session_ready: false,
            busy: false,
            run: None,
            tokens: TokenRegistry::new(),
            pending: PendingInteractions::new(),
            interactions: HashMap::new(),
            requests: HashMap::new(),
            responses: HashMap::new(),
            actions: HashMap::new(),
        }
    }

    async fn run(mut self) -> Result<()> {
        loop {
            let polled = {
                let Self {
                    receiver,
                    coordinator,
                    ..
                } = &mut self;
                match coordinator.as_mut() {
                    Some(session) => tokio::select! {
                        message = receiver.recv() => match message {
                            Some(message) => Polled::Message(message),
                            None => Polled::ReceiverClosed,
                        },
                        update = session.next_update() => match update {
                            Some(update) => Polled::Message(ActorMessage::Update(Box::new(update))),
                            None => Polled::CoordinatorClosed,
                        },
                    },
                    None => match receiver.recv().await {
                        Some(message) => Polled::Message(message),
                        None => Polled::ReceiverClosed,
                    },
                }
            };
            match polled {
                Polled::Message(ActorMessage::Inbound(record)) => self.on_inbound(*record).await,
                Polled::Message(ActorMessage::Update(update)) => self.apply_update(*update).await,
                Polled::Message(ActorMessage::Sent { action_id, outcome }) => {
                    self.on_sent(&action_id, outcome).await
                }
                Polled::CoordinatorClosed => self.coordinator = None,
                Polled::ReceiverClosed => break,
            }
        }
        if let Some(mut session) = self.coordinator.take() {
            let _ = session.close().await;
        }
        Ok(())
    }

    async fn on_inbound(&mut self, record: InboundRecord) {
        match record.record {
            vanora_channel::AdapterRecord::Message(message) => self.on_message(*message).await,
            vanora_channel::AdapterRecord::Action(action) => self.on_action(action).await,
            vanora_channel::AdapterRecord::Notice(notice) => eprintln!(
                "vanora im: [{}] adapter {:?}: {}",
                record.channel, notice.level, notice.message
            ),
            vanora_channel::AdapterRecord::Hello(_) | vanora_channel::AdapterRecord::Reply(_) => {}
        }
    }

    async fn on_message(&mut self, message: MessageEvent) {
        if message.sender.is_bot {
            return;
        }
        if !self.is_owner(&message.sender.id) {
            eprintln!(
                "vanora im: ignoring message from {} in {}: not an owner",
                message.sender.id, message.chat.id
            );
            return;
        }
        self.chat = message.chat.clone();
        if let Some(capabilities) = &message.chat_capabilities {
            self.capabilities = capabilities.clone();
        }
        if requires_mention(message.chat.kind)
            && !message.mention
            && !message.text.trim_start().starts_with('/')
        {
            return;
        }
        let fresh = self
            .state
            .mark_seen(&self.key.instance, &message.event_id)
            .unwrap_or(true);
        if !fresh {
            return;
        }

        if let Some(command) = commands::parse(&message.text) {
            if let Err(error) = self.on_command(command).await {
                self.post_text(&format!("Command failed: {error:#}"));
            }
            return;
        }

        let (images, notes) = self.attachment_content(&message);
        let mut prompt = message.text.trim().to_owned();
        if !notes.is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str("Attachments:\n");
            for note in &notes {
                prompt.push_str(&format!("- {note}\n"));
            }
        }
        if prompt.trim().is_empty() {
            return;
        }
        if let Err(error) = self
            .send_prompt(prompt, images, &message.event_id, false)
            .await
        {
            self.post_text(&format!("Could not reach the session: {error:#}"));
        }
    }

    async fn on_action(&mut self, action: ActionEvent) {
        if action.sender.is_bot || !self.is_owner(&action.sender.id) {
            return;
        }
        let fresh = self
            .state
            .mark_seen(&self.key.instance, &action.event_id)
            .unwrap_or(true);
        if !fresh {
            return;
        }
        self.chat = action.chat.clone();
        let reply = self.tokens.resolve(&action.value).cloned();
        match reply {
            Some(reply) => {
                self.acknowledge(&action, None);
                if let Err(error) = self
                    .reply_interaction(reply.interaction_id, reply.response, &action.event_id)
                    .await
                {
                    self.post_text(&format!("Could not deliver the answer: {error:#}"));
                }
            }
            None => {
                self.acknowledge(&action, Some("This request is no longer active."));
            }
        }
    }

    fn acknowledge(&mut self, action: &ActionEvent, text: Option<&str>) {
        let action_id = format!("im-{}", Uuid::new_v4());
        let record = BridgeRecord::AnswerAction(AnswerAction {
            id: action_id.clone(),
            action_id: action.action_id.clone(),
            text: text.map(str::to_owned),
            alert: text.is_some(),
        });
        self.dispatch(action_id, record, PendingAction::Post(PostPurpose::Notice));
    }

    async fn apply_update(&mut self, update: RemoteSessionUpdate) {
        match update {
            RemoteSessionUpdate::Connection(status) => match status {
                vanora_client::RemoteSessionConnectionStatus::Connected { .. }
                | vanora_client::RemoteSessionConnectionStatus::Ready { .. } => {
                    self.session_ready = true;
                }
                vanora_client::RemoteSessionConnectionStatus::Rejected { error } => {
                    self.session_ready = false;
                    eprintln!("vanora im: session access rejected: {error}");
                    self.post_text(&format!("Session access rejected: {error}"));
                }
                vanora_client::RemoteSessionConnectionStatus::Connecting { .. }
                | vanora_client::RemoteSessionConnectionStatus::Resyncing { .. }
                | vanora_client::RemoteSessionConnectionStatus::Disconnected { .. } => {
                    self.session_ready = false;
                }
            },
            RemoteSessionUpdate::PendingInteractionsReset => {
                self.tokens = TokenRegistry::new();
                self.pending.clear();
            }
            RemoteSessionUpdate::Snapshot(snapshot) => {
                if let Some(busy) = snapshot.state.is_busy {
                    self.busy = busy;
                }
            }
            RemoteSessionUpdate::SnapshotFailed { error } => {
                eprintln!("vanora im: session snapshot failed: {error}");
            }
            RemoteSessionUpdate::RequestOutcomeUnknown {
                request_id,
                command,
                ..
            } => {
                eprintln!(
                    "vanora im: request {} ({command}) has an unknown outcome",
                    request_id.unwrap_or_default()
                );
                self.post_text(
                    "The last request may not have been processed. \
                     Check `/status` before sending it again.",
                );
            }
            RemoteSessionUpdate::Record(record) => self.on_record(record).await,
        }
    }

    async fn on_record(&mut self, record: RpcOutputRecord) {
        match record {
            RpcOutputRecord::Response(response) => self.on_response(response).await,
            RpcOutputRecord::SessionEvent(envelope) => self.on_event(&envelope.event).await,
            RpcOutputRecord::Event(event) => self.on_event(&event).await,
            RpcOutputRecord::InteractionRequest(request) => {
                self.on_interaction_request(request).await
            }
            RpcOutputRecord::InteractionResolved(resolved) => {
                self.on_interaction_resolved(resolved.id).await
            }
        }
    }

    async fn on_event(&mut self, event: &Value) {
        match event.get("type").and_then(Value::as_str) {
            Some("session_queue_changed") => {
                if let Some(busy) = event.get("isBusy").and_then(Value::as_bool) {
                    self.busy = busy;
                }
                return;
            }
            Some("session_settings_changed") => return,
            _ => {}
        }
        let matches_run = self.run.as_ref().is_some_and(|run| {
            event.get("promptId").and_then(Value::as_str) == Some(run.prompt_id.as_str())
        });
        if !matches_run {
            return;
        }
        let (finished, settled) = {
            let run = self.run.as_mut().expect("checked run");
            run.renderer.apply(event);
            (run.renderer.finished(), run.settled)
        };
        if finished {
            self.busy = false;
            if let Some(run) = self.run.as_mut() {
                run.settled = true;
            }
        }
        self.flush(finished && !settled).await;
    }

    /// Render the current run state into chat messages.
    async fn flush(&mut self, final_pass: bool) {
        let Some(run) = self.run.as_ref() else {
            return;
        };
        if run.finalized {
            return;
        }
        if !final_pass && run.edit_broken {
            return;
        }
        if final_pass && !run.inflight.is_empty() {
            return;
        }
        let body = run.renderer.body();
        if !final_pass && body.trim().is_empty() {
            return;
        }
        if !final_pass
            && let Some(last) = run.last_edit
            && last.elapsed() < run.edit_interval
        {
            return;
        }
        if final_pass && run.edit_broken && run.interim_body.as_deref() == Some(body.as_str()) {
            if let Some(run) = self.run.as_mut() {
                run.finalized = true;
            }
            return;
        }
        let documents = run.renderer.documents();
        let edit_broken = run.edit_broken;
        let mut plans: Vec<(usize, Option<String>, Document)> = Vec::new();
        for (chunk, document) in documents.into_iter().enumerate() {
            if edit_broken {
                plans.push((chunk, None, document));
                continue;
            }
            match run.messages.get(chunk).and_then(Option::as_ref) {
                Some(message_id) => plans.push((chunk, Some(message_id.clone()), document)),
                None if !run.inflight.contains(&chunk) => plans.push((chunk, None, document)),
                None => {}
            }
        }

        let chat = self.chat.clone();
        for (chunk, message_id, document) in plans {
            match message_id {
                Some(message_id) => {
                    let purpose = if edit_broken {
                        None
                    } else {
                        Some(EditPurpose::RunChunk { chunk })
                    };
                    let Some(purpose) = purpose else {
                        continue;
                    };
                    self.dispatch_edit(&chat, &message_id, document, purpose);
                }
                None => {
                    let purpose = if edit_broken {
                        PostPurpose::RunFinal
                    } else {
                        PostPurpose::RunChunk { chunk }
                    };
                    if let Some(run) = self.run.as_mut() {
                        while run.messages.len() <= chunk {
                            run.messages.push(None);
                        }
                        run.inflight.insert(chunk);
                    }
                    self.post_document(document, purpose);
                }
            }
        }
        if let Some(run) = self.run.as_mut() {
            run.last_edit = Some(Instant::now());
            if final_pass {
                run.finalized = true;
                if run.edit_broken {
                    run.interim_body = Some(body);
                }
            }
        }
    }

    async fn on_response(&mut self, response: RpcResponse) {
        let Some(id) = response.id.clone() else {
            return;
        };
        let Some(kind) = self.requests.remove(&id) else {
            return;
        };
        match kind {
            RequestKind::Prompt => {
                if !response.success {
                    self.busy = false;
                    self.run = None;
                    self.post_text(&format!(
                        "Could not start the run: {}",
                        response.error.unwrap_or_else(|| "unknown error".to_owned())
                    ));
                }
            }
            RequestKind::Steer {
                message,
                images,
                event_id,
                retried,
            } => {
                if response.success {
                    return;
                }
                let error = response.error.unwrap_or_default();
                let no_active_run = error.to_ascii_lowercase().contains("no active run");
                if no_active_run && !retried {
                    self.busy = false;
                    if let Err(error) =
                        Box::pin(self.send_prompt(message, images, &event_id, true)).await
                    {
                        self.post_text(&format!("Could not start the run: {error:#}"));
                    }
                } else {
                    self.post_text(&format!("Could not deliver the message: {error}"));
                }
            }
            RequestKind::Interaction { interaction_id } => {
                self.on_interaction_response(interaction_id, response).await
            }
            RequestKind::Query => {
                self.responses.insert(id, response);
            }
        }
    }

    async fn on_interaction_request(&mut self, request: InteractionRequestMessage) {
        let documents = interactions::request_documents(
            request.id,
            &request.kind,
            &self.capabilities,
            &mut self.tokens,
            &mut self.pending,
        );
        let body = documents
            .iter()
            .map(|document| document.markdown.clone())
            .collect::<Vec<_>>()
            .join("\n\n");
        if self.interactions.len() >= MAX_TRACKED_INTERACTIONS {
            // Older prompts can no longer be rewritten; stop tracking them.
            self.interactions.clear();
        }
        self.interactions.insert(
            request.id,
            InteractionMessage {
                body,
                messages: vec![None; documents.len()],
            },
        );
        for (chunk, document) in documents.into_iter().enumerate() {
            self.post_document(
                document,
                PostPurpose::InteractionChunk {
                    interaction_id: request.id,
                    chunk,
                },
            );
        }
    }

    async fn on_interaction_resolved(&mut self, interaction_id: u64) {
        self.tokens.forget_interaction(interaction_id);
        self.pending.remove(interaction_id);
        self.rewrite_interaction(interaction_id, "resolved");
    }

    async fn on_interaction_response(&mut self, interaction_id: u64, response: RpcResponse) {
        let status = response.data.as_ref().and_then(|data| {
            serde_json::from_value::<ReplyInteractionResult>(data.clone())
                .ok()
                .map(|result| result.status)
        });
        let note = match (response.success, status) {
            (true, _) => "done",
            (false, Some(InteractionReplyStatus::NotPending)) => "expired",
            (false, Some(InteractionReplyStatus::WrongKind)) => "rejected: wrong reply kind",
            (false, _) => "rejected",
        };
        self.tokens.forget_interaction(interaction_id);
        self.pending.remove(interaction_id);
        self.rewrite_interaction(interaction_id, note);
        if note.starts_with("rejected")
            && let Some(error) = response.error.as_deref()
        {
            self.post_text(&format!(
                "Interaction reply failed: {}",
                truncate(error, NOTICE_LIMIT_CHARS)
            ));
        }
    }

    /// Replace the last posted chunk of an interaction with its resolved state.
    fn rewrite_interaction(&mut self, interaction_id: u64, note: &str) {
        let Some(message) = self.interactions.get(&interaction_id) else {
            return;
        };
        let body = interactions::resolved_body(&message.body, note);
        let Some(message_id) = message.messages.iter().rev().flatten().next().cloned() else {
            return;
        };
        let documents = chunk_document(&body, &self.capabilities, Vec::new());
        let Some(document) = documents.into_iter().last() else {
            return;
        };
        let chat = self.chat.clone();
        self.dispatch_edit(
            &chat,
            &message_id,
            document,
            EditPurpose::Interaction { interaction_id },
        );
    }

    async fn on_sent(&mut self, action_id: &str, outcome: SendOutcome) {
        let Some(purpose) = self.actions.remove(action_id) else {
            return;
        };
        match purpose {
            PendingAction::Post(PostPurpose::RunChunk { chunk }) => {
                let sent = match &outcome {
                    SendOutcome::Sent {
                        message_id: Some(message_id),
                    } => Some(message_id.clone()),
                    _ => None,
                };
                let mut broken = false;
                if let Some(run) = self.run.as_mut() {
                    run.inflight.remove(&chunk);
                    match sent {
                        Some(message_id) => {
                            while run.messages.len() <= chunk {
                                run.messages.push(None);
                            }
                            run.messages[chunk] = Some(message_id);
                        }
                        None => {
                            run.edit_broken = true;
                            broken = true;
                        }
                    }
                }
                if broken {
                    self.report_failure("post", &outcome);
                }
            }
            PendingAction::Post(PostPurpose::InteractionChunk {
                interaction_id,
                chunk,
            }) => {
                if let SendOutcome::Sent {
                    message_id: Some(message_id),
                } = &outcome
                    && let Some(message) = self.interactions.get_mut(&interaction_id)
                    && let Some(slot) = message.messages.get_mut(chunk)
                {
                    *slot = Some(message_id.clone());
                }
            }
            PendingAction::Post(PostPurpose::RunFinal | PostPurpose::Notice) => {
                self.report_failure("post", &outcome);
            }
            PendingAction::Edit(EditPurpose::RunChunk { chunk }) => {
                if let SendOutcome::Failed { code, .. } = &outcome {
                    let fallback = matches!(
                        code.as_deref(),
                        Some(
                            vanora_channel::error_code::EDIT_WINDOW_EXPIRED
                                | vanora_channel::error_code::UNSUPPORTED
                                | vanora_channel::error_code::PERMISSION_DENIED
                        )
                    );
                    if fallback {
                        if let Some(run) = self.run.as_mut() {
                            run.edit_broken = true;
                            run.finalized = false;
                            run.last_edit = None;
                            run.interim_body = Some(run.renderer.body());
                        }
                        self.post_interim().await;
                        return;
                    }
                    let _ = chunk;
                    self.report_failure("edit", &outcome);
                }
            }
            PendingAction::Edit(EditPurpose::Interaction { .. }) => {
                self.report_failure("edit", &outcome);
            }
        }
        self.settle_run().await;
    }

    /// Finish a settled run once every posted chunk has an acknowledged ID.
    async fn settle_run(&mut self) {
        let ready = self
            .run
            .as_ref()
            .is_some_and(|run| run.settled && run.inflight.is_empty() && !run.finalized);
        if ready {
            self.flush(true).await;
        }
        let done = self
            .run
            .as_ref()
            .is_some_and(|run| run.finalized && run.inflight.is_empty());
        if done {
            self.run = None;
        }
    }

    /// Post the current run content as a stand-alone message.
    async fn post_interim(&mut self) {
        let Some(run) = self.run.as_ref() else {
            return;
        };
        let documents = run.renderer.documents();
        for document in documents {
            self.post_document(document, PostPurpose::RunFinal);
        }
    }

    fn report_failure(&self, what: &str, outcome: &SendOutcome) {
        if let SendOutcome::Failed { code, error } = outcome {
            eprintln!(
                "vanora im: {what} failed for {}:{}: {} ({})",
                self.key.instance,
                self.key.chat_id,
                error,
                code.as_deref().unwrap_or("unknown")
            );
        }
    }

    async fn on_command(&mut self, command: ChatCommand) -> Result<()> {
        match command {
            ChatCommand::Help => self.post_text(commands::HELP),
            ChatCommand::New => self.new_session().await?,
            ChatCommand::Use(prefix) => self.use_session(&prefix).await?,
            ChatCommand::Sessions => {
                let current = self.session_id.clone();
                let sessions = self.client.list_session_summaries().await?;
                self.post_text(&commands::sessions_text(current.as_deref(), &sessions));
            }
            ChatCommand::Status => self.show_status().await?,
            ChatCommand::Abort => self.abort().await?,
            ChatCommand::Model(argument) => self.model(argument.as_deref()).await?,
            ChatCommand::Interaction(command) => self.reply_command(command).await?,
            ChatCommand::Invalid(usage) => self.post_text(&format!("Usage: {usage}")),
            ChatCommand::Unknown(name) => {
                self.post_text(&format!("Unknown command `/{name}`. Try `/help`."))
            }
        }
        Ok(())
    }

    async fn new_session(&mut self) -> Result<()> {
        let request_id = format!("im-session-new-{}", Uuid::new_v4());
        let session_id = self
            .client
            .create_session_with_request_id(&request_id)
            .await
            .context("create a new session")?;
        self.bind_session(&session_id)?;
        self.post_text(&format!(
            "Started session `{}`.",
            commands::short_id(&session_id)
        ));
        Ok(())
    }

    async fn use_session(&mut self, prefix: &str) -> Result<()> {
        let sessions = self.client.list_session_summaries().await?;
        let matches: Vec<&SessionListItem> = sessions
            .iter()
            .filter(|session| session.session_id.starts_with(prefix))
            .collect();
        match matches.as_slice() {
            [] => self.post_text(&format!("No session matches `{prefix}`.")),
            [session] => {
                self.bind_session(&session.session_id)?;
                self.post_text(&format!(
                    "Using session `{}`.",
                    commands::short_id(&session.session_id)
                ));
            }
            matches => {
                let mut text = format!("`{prefix}` matches {} sessions:\n", matches.len());
                for session in matches {
                    text.push_str(&format!(
                        "\n- `{}`",
                        commands::short_id(&session.session_id)
                    ));
                    if let Some(name) = session.session_name.as_deref() {
                        text.push_str(&format!(" — {name}"));
                    }
                }
                self.post_text(&text);
            }
        }
        Ok(())
    }

    fn bind_session(&mut self, session_id: &str) -> Result<()> {
        self.state.bind(
            &self.key.instance,
            &self.key.chat_id,
            self.key.thread(),
            session_id,
        )?;
        if let Some(mut previous) = self.coordinator.take() {
            tokio::spawn(async move {
                let _ = previous.close().await;
            });
        }
        self.coordinator = Some(
            RemoteSessionCoordinator::spawn_recent(
                self.client.clone(),
                session_id.to_owned(),
                None,
                RECENT_HISTORY_LIMIT,
            )
            .context("open the session stream")?,
        );
        self.session_id = Some(session_id.to_owned());
        self.session_ready = false;
        self.busy = false;
        self.run = None;
        self.tokens = TokenRegistry::new();
        self.pending.clear();
        self.interactions.clear();
        Ok(())
    }

    async fn show_status(&mut self) -> Result<()> {
        let session_id = self.ensure_session().await?;
        let response = self
            .query(RpcCommand::GetState {
                id: Some(format!("im-query-{}", Uuid::new_v4())),
            })
            .await?;
        let state = response.data.unwrap_or(Value::Null);
        self.post_text(&commands::status_text(&session_id, &state));
        Ok(())
    }

    async fn abort(&mut self) -> Result<()> {
        if self.coordinator.is_none() {
            self.post_text("No session is active.");
            return Ok(());
        }
        let response = self
            .query(RpcCommand::Abort {
                id: Some(format!("im-query-{}", Uuid::new_v4())),
            })
            .await?;
        if response.success {
            self.post_text("Aborted the active run.");
        } else {
            self.post_text(&format!(
                "Abort failed: {}",
                response.error.unwrap_or_default()
            ));
        }
        Ok(())
    }

    async fn model(&mut self, argument: Option<&str>) -> Result<()> {
        match argument {
            None => {
                let session_id = self.ensure_session().await?;
                let models = self
                    .query(RpcCommand::GetAvailableModels {
                        id: Some(format!("im-query-{}", Uuid::new_v4())),
                    })
                    .await?;
                let state = self
                    .query(RpcCommand::GetState {
                        id: Some(format!("im-query-{}", Uuid::new_v4())),
                    })
                    .await?;
                let current = state
                    .data
                    .as_ref()
                    .and_then(|data| commands::model_label(data.get("model")));
                let models = models
                    .data
                    .as_ref()
                    .and_then(|data| data.get("models"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let _ = session_id;
                self.post_text(&commands::models_text(current.as_deref(), &models));
                Ok(())
            }
            Some(argument) => {
                let Some((provider, model)) = commands::parse_model_argument(argument) else {
                    self.post_text("Usage: `/model <provider>/<model>`");
                    return Ok(());
                };
                self.ensure_session().await?;
                let response = self
                    .query(RpcCommand::SetModel {
                        id: Some(format!("im-query-{}", Uuid::new_v4())),
                        provider: provider.to_owned(),
                        model_id: model.to_owned(),
                    })
                    .await?;
                if !response.success {
                    self.post_text(&format!(
                        "Model switch failed: {}",
                        response.error.unwrap_or_default()
                    ));
                    return Ok(());
                }
                let pending = response
                    .data
                    .as_ref()
                    .and_then(|data| data.get("pending"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if pending {
                    self.post_text(&format!(
                        "Model `{provider}/{model}` applies at the next turn."
                    ));
                } else {
                    self.post_text(&format!("Model set to `{provider}/{model}`."));
                }
                Ok(())
            }
        }
    }

    async fn reply_command(&mut self, command: InteractionCommand) -> Result<()> {
        let (interaction_id, response) =
            interactions::resolve_command(&self.pending, &command).map_err(anyhow::Error::msg)?;
        let event_id = format!("command-{}", Uuid::new_v4());
        self.reply_interaction(interaction_id, response, &event_id)
            .await
    }

    async fn reply_interaction(
        &mut self,
        interaction_id: u64,
        response: InteractionResponse,
        event_id: &str,
    ) -> Result<()> {
        let command_id = format!("im-{}", Uuid::new_v4());
        let request_id = format!(
            "im-reply-{}",
            sha256_hex(&format!("{}|{}", self.key.instance, event_id))
        );
        self.requests.insert(
            command_id.clone(),
            RequestKind::Interaction { interaction_id },
        );
        self.await_ready().await?;
        let Some(session) = self.coordinator.as_mut() else {
            bail!("no session is active");
        };
        session
            .send_request(
                request_id,
                RpcCommand::ReplyInteraction {
                    id: Some(command_id),
                    interaction_id,
                    response,
                },
            )
            .await
            .context("send the interaction reply")
    }

    async fn ensure_session(&mut self) -> Result<String> {
        if self.coordinator.is_some()
            && let Some(session_id) = self.session_id.clone()
        {
            return Ok(session_id);
        }
        let session_id = match self.session_id.clone().or(self.state.binding(
            &self.key.instance,
            &self.key.chat_id,
            self.key.thread(),
        )?) {
            Some(session_id) => session_id,
            None => {
                let request_id = format!("im-session-{}", self.key.hash());
                let session_id = self
                    .client
                    .create_session_with_request_id(&request_id)
                    .await
                    .context("create a session for this chat")?;
                self.state.bind(
                    &self.key.instance,
                    &self.key.chat_id,
                    self.key.thread(),
                    &session_id,
                )?;
                session_id
            }
        };
        self.coordinator = Some(
            RemoteSessionCoordinator::spawn_recent(
                self.client.clone(),
                session_id.clone(),
                None,
                RECENT_HISTORY_LIMIT,
            )
            .context("open the session stream")?,
        );
        self.session_id = Some(session_id.clone());
        self.session_ready = false;
        Ok(session_id)
    }

    /// Wait until the session socket accepts commands.
    async fn await_ready(&mut self) -> Result<()> {
        if self.session_ready {
            return Ok(());
        }
        let deadline = Instant::now() + QUERY_TIMEOUT;
        while !self.session_ready {
            let polled = {
                let Some(session) = self.coordinator.as_mut() else {
                    bail!("no session is active");
                };
                tokio::select! {
                    update = session.next_update() => match update {
                        Some(update) => SessionPoll::Update(update),
                        None => SessionPoll::Closed,
                    },
                    _ = sleep_until(deadline) => SessionPoll::Timeout,
                }
            };
            match polled {
                SessionPoll::Update(update) => self.apply_update(update).await,
                SessionPoll::Timeout => bail!("the session did not connect in time"),
                SessionPoll::Closed => {
                    self.coordinator = None;
                    bail!("the session stream closed");
                }
            }
        }
        Ok(())
    }

    async fn send_prompt(
        &mut self,
        message: String,
        images: Vec<Value>,
        event_id: &str,
        retried: bool,
    ) -> Result<()> {
        self.ensure_session().await?;
        self.await_ready().await?;
        let hashed = sha256_hex(&format!("{}|{}", self.key.instance, event_id));
        let command_id = format!("im-{}", Uuid::new_v4());
        if self.busy {
            let request_id = format!("im-steer-{hashed}");
            self.requests.insert(
                command_id.clone(),
                RequestKind::Steer {
                    message: message.clone(),
                    images: images.clone(),
                    event_id: event_id.to_owned(),
                    retried,
                },
            );
            let Some(session) = self.coordinator.as_mut() else {
                bail!("no session is active");
            };
            return session
                .send_request(
                    request_id,
                    RpcCommand::Steer {
                        id: Some(command_id),
                        message,
                        images,
                    },
                )
                .await
                .context("send the steering message");
        }
        let request_id = format!("im-prompt-{hashed}");
        self.requests
            .insert(command_id.clone(), RequestKind::Prompt);
        let Some(session) = self.coordinator.as_mut() else {
            bail!("no session is active");
        };
        session
            .send_request(
                request_id,
                RpcCommand::Prompt {
                    id: Some(command_id.clone()),
                    message,
                    images,
                    streaming_behavior: None,
                },
            )
            .await
            .context("send the prompt")?;
        self.start_run(&command_id);
        Ok(())
    }

    fn start_run(&mut self, prompt_id: &str) {
        self.busy = true;
        let edit_broken =
            !self.capabilities.edit.supported || !self.capabilities.addressing.post_returns_id;
        self.run = Some(RunState {
            prompt_id: prompt_id.to_owned(),
            renderer: Renderer::new(&self.capabilities),
            messages: Vec::new(),
            inflight: HashSet::new(),
            edit_interval: render::edit_interval(&self.capabilities),
            last_edit: None,
            edit_broken,
            settled: false,
            finalized: false,
            interim_body: None,
        });
        if edit_broken {
            self.post_text(render::PLACEHOLDER);
        }
    }

    async fn query(&mut self, command: RpcCommand) -> Result<RpcResponse> {
        self.await_ready().await?;
        let Some(id) = command.id().map(str::to_owned) else {
            bail!("session queries need a correlation ID");
        };
        let request_id = format!("im-query-{id}");
        self.requests.insert(id.clone(), RequestKind::Query);
        let Some(session) = self.coordinator.as_mut() else {
            self.requests.remove(&id);
            bail!("no session is active");
        };
        if let Err(error) = session.send_request(request_id, command).await {
            self.requests.remove(&id);
            return Err(error).context("send the session query");
        }
        let deadline = Instant::now() + QUERY_TIMEOUT;
        loop {
            let polled = {
                let Some(session) = self.coordinator.as_mut() else {
                    self.requests.remove(&id);
                    self.responses.remove(&id);
                    bail!("the session stream closed");
                };
                tokio::select! {
                    update = session.next_update() => match update {
                        Some(update) => SessionPoll::Update(update),
                        None => SessionPoll::Closed,
                    },
                    _ = sleep_until(deadline) => SessionPoll::Timeout,
                }
            };
            match polled {
                SessionPoll::Update(update) => self.apply_update(update).await,
                SessionPoll::Timeout => {
                    self.requests.remove(&id);
                    self.responses.remove(&id);
                    bail!("timed out waiting for the session");
                }
                SessionPoll::Closed => {
                    self.coordinator = None;
                    self.requests.remove(&id);
                    self.responses.remove(&id);
                    bail!("the session stream closed");
                }
            }
            if let Some(response) = self.responses.remove(&id) {
                return Ok(response);
            }
            if !self.requests.contains_key(&id) {
                bail!("the session query was cancelled");
            }
        }
    }

    fn is_owner(&self, sender_id: &str) -> bool {
        let owner = format!("{}:{sender_id}", self.key.instance);
        self.owners.iter().any(|candidate| candidate == &owner)
    }

    fn dispatch(&mut self, action_id: String, record: BridgeRecord, purpose: PendingAction) {
        self.actions.insert(action_id.clone(), purpose);
        if let Err(error) = self
            .outbound
            .try_send(OutboundRequest { action_id, record })
        {
            eprintln!("vanora im: outbound queue is closed: {error}");
        }
    }

    fn post_document(&mut self, document: Document, purpose: PostPurpose) {
        let action_id = format!("im-{}", Uuid::new_v4());
        let record = BridgeRecord::Post(Box::new(PostAction {
            id: action_id.clone(),
            chat: self.chat.clone(),
            document,
            reply_to: None,
            options: ActionOptions::default(),
        }));
        self.dispatch(action_id, record, PendingAction::Post(purpose));
    }

    fn dispatch_edit(
        &mut self,
        chat: &ChatRef,
        message_id: &str,
        document: Document,
        purpose: EditPurpose,
    ) {
        let action_id = format!("im-{}", Uuid::new_v4());
        let record = BridgeRecord::Edit(Box::new(EditAction {
            id: action_id.clone(),
            chat: chat.clone(),
            message_id: message_id.to_owned(),
            document,
            options: ActionOptions::default(),
        }));
        self.dispatch(action_id, record, PendingAction::Edit(purpose));
    }

    fn post_text(&mut self, markdown: &str) {
        for document in chunk_document(markdown, &self.capabilities, Vec::new()) {
            self.post_document(document, PostPurpose::Notice);
        }
    }

    /// The images and file notes of one inbound message.
    fn attachment_content(&self, message: &MessageEvent) -> (Vec<Value>, Vec<String>) {
        let mut images = Vec::new();
        let mut notes = Vec::new();
        let max_bytes = match self.capabilities.inbound.attachments.max_bytes {
            0 => DEFAULT_MAX_IMAGE_BYTES,
            declared => declared,
        };
        for attachment in &message.attachments {
            let path = attachment
                .path
                .as_ref()
                .and_then(|path| self.spool_path(path));
            if attachment.kind == AttachmentKind::Image && images.len() < MAX_INBOUND_IMAGES {
                match self.image_bytes(attachment, path.as_ref(), max_bytes) {
                    Some(bytes) => images.push(serde_json::json!({
                        "type": "image",
                        "mimeType": image_mime(attachment),
                        "data": BASE64.encode(bytes),
                    })),
                    None => notes.push(attachment_note(attachment, path.as_ref())),
                }
                continue;
            }
            notes.push(attachment_note(attachment, path.as_ref()));
        }
        (images, notes)
    }

    fn image_bytes(
        &self,
        attachment: &Attachment,
        path: Option<&PathBuf>,
        max_bytes: u64,
    ) -> Option<Vec<u8>> {
        if attachment.size > max_bytes {
            return None;
        }
        match (&attachment.data, path) {
            (Some(data), _) => {
                // Bound the encoded string before allocating the decoded copy.
                let max_encoded = max_bytes.saturating_mul(4).div_ceil(3) + 4;
                if data.len() as u64 > max_encoded {
                    return None;
                }
                let bytes = BASE64.decode(data).ok()?;
                (bytes.len() as u64 <= max_bytes).then_some(bytes)
            }
            (None, Some(path)) => {
                let metadata = std::fs::metadata(path).ok()?;
                if metadata.len() > max_bytes {
                    return None;
                }
                let bytes = std::fs::read(path).ok()?;
                (bytes.len() as u64 <= max_bytes).then_some(bytes)
            }
            (None, None) => None,
        }
    }

    /// A path that stays inside the adapter's spool directory.
    fn spool_path(&self, path: &Path) -> Option<PathBuf> {
        let root = self.channel.spool_dir.canonicalize().ok()?;
        let candidate = path.canonicalize().ok()?;
        candidate.starts_with(&root).then_some(candidate)
    }
}

fn requires_mention(kind: ChatKind) -> bool {
    matches!(kind, ChatKind::Group | ChatKind::Channel)
}

fn image_mime(attachment: &Attachment) -> String {
    if let Some(mime) = attachment.mime.as_deref().filter(|mime| !mime.is_empty()) {
        return mime.to_owned();
    }
    let name = attachment.name.to_ascii_lowercase();
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    match extension {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        _ => "application/octet-stream",
    }
    .to_owned()
}

fn attachment_note(attachment: &Attachment, path: Option<&PathBuf>) -> String {
    let location = match path {
        Some(path) => path.display().to_string(),
        None => "inline".to_owned(),
    };
    format!("{:?} {} ({location})", attachment.kind, attachment.name)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(limit).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanora_channel::ChatKind;

    #[test]
    fn binding_keys_include_the_thread_and_hash_stably() {
        let dm = BindingKey::new(
            "echo",
            &ChatRef {
                id: "chat".to_owned(),
                thread_id: None,
                kind: ChatKind::Dm,
                title: None,
            },
        );
        let topic = BindingKey::new(
            "echo",
            &ChatRef {
                id: "chat".to_owned(),
                thread_id: Some("topic".to_owned()),
                kind: ChatKind::Group,
                title: None,
            },
        );
        assert_eq!(dm.thread(), "");
        assert_eq!(topic.thread(), "topic");
        assert_ne!(dm.hash(), topic.hash());
        assert_eq!(dm.hash(), dm.clone().hash());
        assert_eq!(dm.hash().len(), 64);
        assert_eq!(dm.chat().thread_id, None);
        assert_eq!(topic.chat().thread_id.as_deref(), Some("topic"));
    }

    #[test]
    fn session_request_ids_depend_only_on_the_binding() {
        let key = BindingKey::new(
            "echo",
            &ChatRef {
                id: "chat".to_owned(),
                thread_id: None,
                kind: ChatKind::Dm,
                title: None,
            },
        );
        let expected = format!("im-session-{}", key.hash());
        assert_eq!(expected, format!("im-session-{}", key.clone().hash()));
        assert!(expected.starts_with("im-session-"));
    }

    #[test]
    fn only_group_chats_require_a_mention() {
        assert!(!requires_mention(ChatKind::Dm));
        assert!(requires_mention(ChatKind::Group));
        assert!(requires_mention(ChatKind::Channel));
        assert!(!requires_mention(ChatKind::Thread));
    }

    #[test]
    fn image_mime_prefers_the_declared_type() {
        let attachment = Attachment {
            kind: AttachmentKind::Image,
            name: "photo.JPG".to_owned(),
            mime: Some("image/heic".to_owned()),
            size: 1,
            path: None,
            data: None,
        };
        assert_eq!(image_mime(&attachment), "image/heic");
        let attachment = Attachment {
            mime: None,
            ..attachment
        };
        assert_eq!(image_mime(&attachment), "image/jpeg");
    }

    #[test]
    fn attachment_notes_keep_the_spool_path() {
        let attachment = Attachment {
            kind: AttachmentKind::File,
            name: "report.pdf".to_owned(),
            mime: None,
            size: 10,
            path: Some(PathBuf::from("/tmp/spool/report.pdf")),
            data: None,
        };
        let note = attachment_note(&attachment, attachment.path.as_ref());
        assert!(note.contains("report.pdf"));
        assert!(note.contains("/tmp/spool/report.pdf"));
    }
}
