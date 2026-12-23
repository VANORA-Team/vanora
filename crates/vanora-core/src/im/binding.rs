//! One actor per chat binding: ownership, session lifecycle, and message rendering.

mod agent_service;
pub(crate) use agent_service::AgentService;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use crate::im::channel::{
    ActionEvent, ActionOptions, ActionReply, AnswerAction, Attachment, AttachmentKind,
    BridgeRecord, Capabilities, ChatKind, ChatRef, DeleteAction, Document, EditAction,
    MessageEvent, PostAction, Sender, TypingAction,
};
use crate::protocol::{
    InteractionKind, InteractionReplyStatus, InteractionRequestMessage, InteractionResponse,
    MessageIntent, ReplyInteractionResult, RpcCommand, RpcOutputRecord, RpcRequestEnvelope,
    RpcResponse, SessionActiveRun, SessionListItem, commands::RPC_ISOLATED_PROMPT_RECORD_TYPE,
    serialized_json_size,
};
use crate::remote::{
    RemoteGrantPermission, RemotePeer, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionCoordinator, RemoteSessionUpdate, RemoteSessionWriter,
};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde_json::Value;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, sleep, sleep_until},
};
use uuid::Uuid;

use crate::im::{
    commands::{self, ChatCommand},
    config::{GroupConfig, GroupMemberRole, ResolvedGroupMember},
    interactions::{self, InteractionCommand, PendingInteractions, TokenRegistry},
    pacing::{ChatPacer, PaceKind},
    presentation::{Behavior, Presentation},
    render::{self, Renderer, chunk_document},
    state::{InboundMember, InboundRequest, OutboxEntry, State},
    supervisor::{Channel, InboundRecord, OutcomeUnknown},
};

/// Error code reported when an action reached the adapter but its result is
/// unknown, so it was not sent again.
pub const OUTCOME_UNKNOWN: &str = crate::im::channel::error_code::OUTCOME_UNKNOWN;

const RECENT_HISTORY_LIMIT: usize = 50;
const QUERY_TIMEOUT: Duration = Duration::from_secs(20);
const BINDING_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_INBOUND_IMAGES: usize = 16;
const DEFAULT_MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
const OUTBOUND_ATTEMPTS: u32 = 4;
const OUTBOUND_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const OUTBOUND_MAX_BACKOFF: Duration = Duration::from_secs(5);
/// Pauses between single attempts once a chat could not be reached.
const OUTAGE_INITIAL_PAUSE: Duration = Duration::from_secs(2);
const OUTAGE_MAX_PAUSE: Duration = Duration::from_secs(30);
/// Chat content that could not be sent for this long is outdated.
const OUTBOUND_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
/// The most posts one chat gets after it could not be reached.
const MAX_WAITING_POSTS: usize = 50;
/// How often an adapter may fail the same action before the next one gets its
/// turn. With the pauses this takes about a quarter of an hour.
const MAX_REFUSALS: u32 = 32;
const NOTICE_LIMIT_CHARS: usize = 300;
/// Platforms show a typing indicator for about five seconds.
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
const MAX_TRACKED_INTERACTIONS: usize = 64;
const MAX_LEGACY_EVENTS: usize = 64;
const MAX_LEGACY_EVENT_BYTES: usize = 256 * 1024;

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

fn same_chat_location(first: &ChatRef, second: &ChatRef) -> bool {
    first.id == second.id
        && first.thread_id.as_deref().unwrap_or_default()
            == second.thread_id.as_deref().unwrap_or_default()
}

/// Everything one binding actor needs from the bridge.
pub struct ActorContext {
    pub key: BindingKey,
    pub owners: Arc<Vec<String>>,
    pub group: Option<GroupConfig>,
    pub owner_dm_tokens: Arc<Mutex<HashMap<String, BindingKey>>>,
    pub state: Arc<State>,
    /// The remote peer for this binding. Keep the field name for existing struct literals.
    pub client: RemotePeer,
    pub channel: Arc<Channel>,
}

/// One message an outbound worker reported back to its actor.
#[derive(Debug)]
pub enum SendOutcome {
    Sent {
        message_id: Option<String>,
    },
    Failed {
        code: Option<String>,
        error: String,
    },
    /// A newer queued edit of the same message replaced this one before it
    /// was sent.
    Superseded,
}

/// Input of one binding actor.
#[derive(Debug)]
pub enum ActorMessage {
    RestoreWake,
    PluginNotice {
        session: String,
        provider: String,
        text: String,
    },
    Inbound(Box<InboundRecord>),
    Update(Box<RemoteSessionUpdate>),
    /// RPC response received on a group member's scoped `message`-grant socket.
    MemberResponse(RpcResponse),
    Sent {
        action_id: String,
        outcome: SendOutcome,
    },
    /// An action persisted before a previous shutdown, to send again behind
    /// the chat's pacing.
    Recover(Box<BridgeRecord>),
}

/// What an outbound action is for, so its acknowledgement can be applied.
///
/// Run purposes carry the run ID, so an acknowledgement that arrives after its
/// run was replaced is not applied to the new run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostPurpose {
    /// A streaming message that later edits target.
    RunChunk {
        run: u64,
        chunk: usize,
    },
    /// A run message that is never edited.
    RunFinal,
    InteractionChunk {
        interaction_id: u64,
        generation: u64,
        chunk: usize,
    },
    Notice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditPurpose {
    RunChunk { run: u64, chunk: usize },
    Interaction { interaction_id: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingAction {
    Post(PostPurpose),
    Edit(EditPurpose),
    Delete,
    Typing,
    Recovered,
}

/// An unrecoverable failure while replaying a durable inbound event (expired
/// retry window, session switched/deleted, or corrupted record). Settling the
/// event prevents a poison pill from looping forever across restarts.
#[derive(Debug)]
struct UnrecoverableInbound(String);

impl std::fmt::Display for UnrecoverableInbound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for UnrecoverableInbound {}

fn unrecoverable_inbound(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(UnrecoverableInbound(message.into()))
}

/// Whether an outbound record changes chat content and must survive restarts.
fn is_durable_outbound(record: &BridgeRecord) -> bool {
    matches!(
        record,
        BridgeRecord::Post(_) | BridgeRecord::Edit(_) | BridgeRecord::Delete(_)
    )
}

/// One record handed to a binding's ordered outbound worker.
struct OutboundRequest {
    action_id: String,
    record: BridgeRecord,
    /// Why the record breaks the adapter's declared capabilities. A rejected
    /// record is reported as failed without reaching the adapter.
    rejected: Option<String>,
    /// The outbox already holds the record, from a previous run or an earlier
    /// attempt, so its persisted copy must be dropped even when it is never
    /// sent.
    recovered: bool,
    /// Commit notification for the SQLite outbox write queued when this action
    /// was enqueued, awaited before handing the action to the adapter.
    persisted: Option<oneshot::Receiver<Result<()>>>,
    /// When the action was queued.
    created_ms: i64,
    /// How often an adapter took the action and failed it for a passing reason.
    refusals: u32,
}

/// Why an action was not delivered, although a later attempt may succeed.
struct PassingFailure {
    code: Option<String>,
    error: String,
    retry_after: Option<Duration>,
    /// The adapter took the action, so the reason can also be the action.
    refused: bool,
}

impl PassingFailure {
    fn into_outcome(self) -> SendOutcome {
        SendOutcome::Failed {
            code: self.code,
            error: self.error,
        }
    }
}

/// The time between attempts while actions fail for passing reasons.
struct Outage {
    pause: Duration,
    retry_at: Instant,
}

/// Start a binding actor and its ordered outbound worker.
///
/// The mailbox is unbounded so the shared inbound reader and the outbound
/// worker never wait on one busy chat.
pub fn spawn(context: ActorContext) -> mpsc::UnboundedSender<ActorMessage> {
    spawn_worker(context, None, |_| false).0
}

#[derive(Clone)]
pub(crate) struct ChannelEvents {
    pub(crate) plugins: Arc<crate::runtime::plugins::PluginManager>,
    pub(crate) allowed: Arc<[String]>,
}

#[derive(Clone, Default)]
pub(crate) struct ChannelServices {
    pub(crate) events: Option<ChannelEvents>,
    pub(crate) agent: Option<AgentService>,
    pub(crate) presentation: Option<Presentation>,
    pub(crate) behavior: Option<Behavior>,
}

pub(crate) fn spawn_worker(
    context: ActorContext,
    services: Option<ChannelServices>,
    retire: impl Fn(&mpsc::UnboundedReceiver<ActorMessage>) -> bool + Send + 'static,
) -> (mpsc::UnboundedSender<ActorMessage>, JoinHandle<()>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let (outbound, outbound_receiver) = mpsc::unbounded_channel();
    let channel = context.channel.clone();
    let state = context.state.clone();
    let report = sender.downgrade();
    let mut actor = BindingActor::new(context, receiver, outbound, report.clone());
    actor.services = services.unwrap_or_default();
    let task = tokio::spawn(async move {
        let mut outbound_worker =
            std::pin::pin!(run_outbound(channel, state, report, outbound_receiver));
        let actor_finished = tokio::select! {
            result = actor.run_until_idle(retire, BINDING_IDLE_TIMEOUT) => {
                if let Err(error) = result {
                    eprintln!("vanora im: binding actor stopped: {error:#}");
                }
                true
            }
            () = &mut outbound_worker => false,
        };
        // Graceful shutdown drops the actor (closing its outbound sender)
        // before awaiting the worker so any in-flight Post send completes and
        // settles its outbox row instead of being aborted blindly.
        if actor_finished {
            outbound_worker.await;
        }
    });
    (sender, task)
}

/// Start the ordered worker that delivers one binding's actions.
///
/// Requests queue without bound while the adapter is slow or rate limited. An
/// edit is skipped when a newer edit of the same message is already queued, so
/// a backlog of streaming edits collapses to the latest content. Actions are
/// paced under the adapter's declared limits; while an edit waits, newer
/// edits can still replace it.
///
/// An action that changes chat content and fails for a passing reason, such as
/// a lost network, stays at the front of the queue and in the outbox until it
/// is delivered or outdated.
async fn run_outbound(
    channel: Arc<Channel>,
    state: Arc<State>,
    report: mpsc::WeakUnboundedSender<ActorMessage>,
    mut receiver: mpsc::UnboundedReceiver<OutboundRequest>,
) {
    let mut queue: VecDeque<OutboundRequest> = VecDeque::new();
    let mut pacer = ChatPacer::default();
    let mut outage: Option<Outage> = None;
    let mut closed = false;
    loop {
        if queue.is_empty() {
            if closed {
                break;
            }
            match receiver.recv().await {
                Some(request) => queue.push_back(request),
                None => break,
            }
        }
        while let Ok(request) = receiver.try_recv() {
            queue.push_back(request);
        }
        // When the actor has already stopped (graceful shutdown), leave
        // not-yet-started durable actions persisted in the SQLite outbox for
        // replay on restart rather than blocking shutdown behind rate limits.
        if closed && report.upgrade().is_none_or(|sender| sender.is_closed()) {
            break;
        }
        if outage.is_some() {
            for (action_id, outcome) in trim_waiting(&mut queue, &state) {
                report_outcome(&report, action_id, outcome);
            }
        }
        let Some(front) = queue.front() else {
            continue;
        };
        let kind = PaceKind::of(&front.record);
        let skip = front.rejected.is_some() || is_superseded(&front.record, &queue);
        if !skip {
            let limits = channel.current_capabilities().limits;
            let now = Instant::now();
            let wait = pacer.delay(&kind, &limits, now).max(
                outage
                    .as_ref()
                    .map(|outage| outage.retry_at.saturating_duration_since(now))
                    .unwrap_or_default(),
            );
            if !wait.is_zero() {
                if closed {
                    sleep(wait).await;
                } else {
                    tokio::select! {
                        _ = sleep(wait) => {}
                        request = receiver.recv() => match request {
                            Some(request) => queue.push_back(request),
                            None => closed = true,
                        },
                    }
                }
                continue;
            }
        }
        let Some(mut request) = queue.pop_front() else {
            continue;
        };
        let action_id = request.action_id.clone();
        let outcome = if let Some(reason) = request.rejected {
            SendOutcome::Failed {
                code: Some(crate::im::channel::error_code::INVALID_REQUEST.to_owned()),
                error: reason,
            }
        } else if is_superseded(&request.record, &queue) {
            if request.recovered || is_durable_outbound(&request.record) {
                // Drop the persisted outbox row so a restart cannot replay
                // stale content over the newer edit.
                state.complete_outbox(&action_id);
            }
            SendOutcome::Superseded
        } else {
            sleep_until(channel.reserve_slot()).await;
            let attempts = if outage.is_some() {
                1
            } else {
                OUTBOUND_ATTEMPTS
            };
            let delivery = deliver(&channel, &state, &mut request, attempts).await;
            pacer.record(&kind, Instant::now());
            match delivery {
                Ok(outcome) => {
                    outage = None;
                    outcome
                }
                Err(failure) if is_durable_outbound(&request.record) => {
                    if outage.is_none() {
                        eprintln!(
                            "vanora im: channel {} cannot deliver now and tries again: {}",
                            channel.name, failure.error
                        );
                    }
                    let pause = outage
                        .map_or(OUTAGE_INITIAL_PAUSE, |outage| outage.pause * 2)
                        .min(OUTAGE_MAX_PAUSE)
                        .max(failure.retry_after.unwrap_or_default());
                    outage = Some(Outage {
                        pause,
                        retry_at: Instant::now() + pause,
                    });
                    request.refusals += u32::from(failure.refused);
                    let age = crate::im::state::now_ms() - request.created_ms;
                    if request.refusals < MAX_REFUSALS && age < OUTBOUND_MAX_AGE_MS {
                        queue.push_front(request);
                        continue;
                    }
                    state.complete_outbox(&action_id);
                    failure.into_outcome()
                }
                // Signs of activity mean nothing any more by the next attempt.
                Err(failure) => failure.into_outcome(),
            }
        };
        if !report_outcome(&report, action_id, outcome) {
            break;
        }
    }
}

/// Tell the actor how its action ended. Returns whether the actor still runs.
fn report_outcome(
    report: &mpsc::WeakUnboundedSender<ActorMessage>,
    action_id: String,
    outcome: SendOutcome,
) -> bool {
    report.upgrade().is_some_and(|report| {
        report
            .send(ActorMessage::Sent { action_id, outcome })
            .is_ok()
    })
}

/// Forget what a chat that cannot be reached should not get later: signs of
/// activity, edits that a later one replaces, and the oldest of too many posts.
fn trim_waiting(
    queue: &mut VecDeque<OutboundRequest>,
    state: &State,
) -> Vec<(String, SendOutcome)> {
    let mut kept = VecDeque::with_capacity(queue.len());
    let mut forgotten = Vec::new();
    let mut posts = 0;
    while let Some(request) = queue.pop_back() {
        let outcome = match &request.record {
            BridgeRecord::Post(_) if posts < MAX_WAITING_POSTS => {
                posts += 1;
                None
            }
            BridgeRecord::Edit(_) if is_superseded(&request.record, &kept) => {
                Some(SendOutcome::Superseded)
            }
            BridgeRecord::Edit(_) | BridgeRecord::Delete(_) => None,
            _ => Some(SendOutcome::Failed {
                code: None,
                error: "the chat could not be reached in time".to_owned(),
            }),
        };
        match outcome {
            None => kept.push_front(request),
            Some(outcome) => {
                if is_durable_outbound(&request.record) {
                    state.complete_outbox(&request.action_id);
                }
                forgotten.push((request.action_id, outcome));
            }
        }
    }
    *queue = kept;
    forgotten
}

/// Whether a later queued edit replaces the whole content of this edit.
fn is_superseded(record: &BridgeRecord, queue: &VecDeque<OutboundRequest>) -> bool {
    let BridgeRecord::Edit(edit) = record else {
        return false;
    };
    queue.iter().any(|later| match &later.record {
        BridgeRecord::Edit(next) => same_message(next, edit),
        _ => false,
    })
}

/// Whether two edits target the same message.
fn same_message(first: &EditAction, second: &EditAction) -> bool {
    first.message_id == second.message_id
        && first.chat.id == second.chat.id
        && first.chat.thread_id == second.chat.thread_id
}

/// Decode the outbox entries of a previous run for replay, oldest first.
///
/// An edit that a later entry edits again would only flash stale content, so
/// only the latest edit of each message is replayed. A chat that was out of
/// reach for long gets only its latest posts. Returns the records to replay
/// and the IDs of the entries to drop, which includes entries that no longer
/// decode.
pub fn recovery_plan(entries: Vec<OutboxEntry>) -> (Vec<BridgeRecord>, Vec<String>) {
    let outdated_ms = crate::im::state::now_ms() - OUTBOUND_MAX_AGE_MS;
    let mut dropped = Vec::new();
    let mut decoded = Vec::new();
    for entry in entries {
        match serde_json::from_str::<BridgeRecord>(&entry.payload) {
            Ok(record)
                if record.action_id() == Some(entry.action_id.as_str())
                    && entry.created_ms > outdated_ms =>
            {
                decoded.push(record)
            }
            _ => dropped.push(entry.action_id),
        }
    }
    let mut replay = Vec::with_capacity(decoded.len());
    for (index, record) in decoded.iter().enumerate() {
        let mut later = decoded[index + 1..].iter();
        let superseded = match record {
            BridgeRecord::Edit(edit) => later
                .any(|later| matches!(later, BridgeRecord::Edit(next) if same_message(next, edit))),
            BridgeRecord::Post(post) => {
                later
                    .filter(|later| {
                        matches!(later, BridgeRecord::Post(next)
                            if same_chat_location(&next.chat, &post.chat))
                    })
                    .count()
                    >= MAX_WAITING_POSTS
            }
            _ => false,
        };
        if superseded {
            dropped.extend(record.action_id().map(str::to_owned));
        } else {
            replay.push(record.clone());
        }
    }
    (replay, dropped)
}

/// Ensure one outbound action is persisted, deliver it, and retry non-permanent
/// failures up to `attempts` times.
async fn deliver(
    channel: &Channel,
    state: &State,
    request: &mut OutboundRequest,
    attempts: u32,
) -> std::result::Result<SendOutcome, PassingFailure> {
    let Some(action_id) = request.record.action_id().map(str::to_owned) else {
        return Ok(SendOutcome::Failed {
            code: Some(crate::im::channel::error_code::INVALID_REQUEST.to_owned()),
            error: "bridge record has no action id".to_owned(),
        });
    };
    // Typing indicators and button answers mean nothing after a restart, so
    // only actions that change chat content are kept for recovery.
    let durable = is_durable_outbound(&request.record);
    if durable && !request.recovered {
        // Durable records are queued into SQLite at enqueue time; await that
        // commit here (or fall back to recording directly when constructed
        // without enqueue persistence).
        if let Some(committed) = request.persisted.take() {
            match committed.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    eprintln!("vanora im: persist action {action_id}: {error:#}");
                }
                Err(_) => {
                    eprintln!("vanora im: persist action {action_id}: outbox writer stopped");
                }
            }
        } else if let Err(error) = state
            .record_outbox(&action_id, &channel.instance, request.record.clone())
            .await
        {
            eprintln!("vanora im: persist action {action_id}: {error:#}");
        }
        // Another attempt must not write it again: the entry keeps its age.
        request.recovered = true;
    }
    let outcome = send_with_retries(channel, &request.record, attempts).await?;
    // Every outcome ends the action: it was delivered, failed for good, or
    // may already have taken effect.
    if durable {
        state.complete_outbox(&action_id);
    }
    Ok(outcome)
}

/// Send one action, retrying non-permanent failures up to `attempts` times.
async fn send_with_retries(
    channel: &Channel,
    record: &BridgeRecord,
    attempts: u32,
) -> std::result::Result<SendOutcome, PassingFailure> {
    let mut backoff = OUTBOUND_INITIAL_BACKOFF;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let failure = match channel.send(record.clone()).await {
            Ok(reply) if reply.ok => {
                return Ok(SendOutcome::Sent {
                    message_id: reply.message_id,
                });
            }
            Ok(ActionReply {
                error: Some(error), ..
            }) if error.permanent || (error.code == OUTCOME_UNKNOWN && !is_idempotent(record)) => {
                return Ok(SendOutcome::Failed {
                    code: Some(error.code),
                    error: error.message,
                });
            }
            Ok(ActionReply {
                error: Some(error), ..
            }) => PassingFailure {
                code: Some(error.code),
                error: error.message,
                retry_after: error.retry_after_ms.map(Duration::from_millis),
                // A built-in account only reports a failed connection or a
                // rate limit this way. Neither is the fault of the post.
                refused: !channel.is_builtin(),
            },
            // Nothing says that a later attempt could end differently.
            Ok(_) if attempt >= attempts => {
                return Ok(SendOutcome::Failed {
                    code: None,
                    error: "adapter rejected the action".to_owned(),
                });
            }
            Ok(_) => PassingFailure {
                code: None,
                error: "adapter rejected the action".to_owned(),
                retry_after: None,
                refused: true,
            },
            // The action already waited for a connection in vain.
            Err(error) if error.downcast_ref::<OutcomeUnknown>().is_none() => {
                return Err(PassingFailure {
                    code: None,
                    error: format!("{error:#}"),
                    retry_after: None,
                    refused: false,
                });
            }
            // The adapter may already have posted. Sending the same post
            // again would duplicate it; edits and deletes are idempotent.
            Err(error) if !is_idempotent(record) => {
                return Ok(SendOutcome::Failed {
                    code: Some(OUTCOME_UNKNOWN.to_owned()),
                    error: format!("{error:#}"),
                });
            }
            Err(error) => PassingFailure {
                code: None,
                error: format!("{error:#}"),
                retry_after: None,
                refused: true,
            },
        };
        if attempt >= attempts {
            return Err(failure);
        }
        sleep(backoff + failure.retry_after.unwrap_or_default()).await;
        backoff = (backoff * 2).min(OUTBOUND_MAX_BACKOFF);
    }
}

/// Whether sending a record twice has the same effect as sending it once.
fn is_idempotent(record: &BridgeRecord) -> bool {
    matches!(
        record,
        BridgeRecord::Edit(_) | BridgeRecord::Delete(_) | BridgeRecord::Typing(_)
    )
}

/// Which reply a sent RPC command is waiting for.
#[derive(Clone, Debug)]
enum RequestKind {
    Inbound {
        event_id: String,
        interaction_id: Option<u64>,
        isolate_prompt: bool,
    },
    Query,
}

#[derive(Clone, Debug)]
enum SessionPoll {
    Update(Box<RemoteSessionUpdate>),
    Timeout,
    Closed,
}

/// The next item an idle actor loop can handle.
enum Polled {
    Wake,
    Message(ActorMessage),
    /// The edit interval that held back the run's last change has passed.
    Flush,
    CoordinatorClosed,
    ReceiverClosed,
    Idle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RunOrigin {
    prompt_id: String,
    run_id: String,
}

impl RunOrigin {
    fn matches(&self, prompt_id: &str, run_id: &str) -> bool {
        self.prompt_id == prompt_id && self.run_id == run_id
    }
}

/// Old pending deliveries can receive stream events before the authoritative
/// reply identifying their run. Keep only a bounded tail and never render early.
#[derive(Default)]
struct LegacyRunEvents {
    pending: VecDeque<(Value, usize)>,
    bytes: usize,
}

impl LegacyRunEvents {
    fn remember(&mut self, event: &Value) {
        let Ok(bytes) = serialized_json_size(event) else {
            return;
        };
        if bytes > MAX_LEGACY_EVENT_BYTES {
            return;
        }
        while self.pending.len() == MAX_LEGACY_EVENTS || self.bytes + bytes > MAX_LEGACY_EVENT_BYTES
        {
            let (_, dropped) = self.pending.pop_front().expect("legacy event limit");
            self.bytes -= dropped;
        }
        self.pending.push_back((event.clone(), bytes));
        self.bytes += bytes;
    }

    fn take(&mut self, prompt_id: &str) -> Vec<Value> {
        let mut matching = Vec::new();
        self.pending.retain(|(event, size)| {
            if event["promptId"].as_str() == Some(prompt_id) {
                self.bytes -= size;
                matching.push(event.clone());
                false
            } else {
                true
            }
        });
        matching
    }
}

/// One prompt run rendered into chat messages.
struct RunState {
    /// Distinguishes this run's adapter acknowledgements from an earlier run's.
    id: u64,
    origin: RunOrigin,
    renderer: Renderer,
    /// Message IDs posted for each chunk, filled in as acknowledgements arrive.
    messages: Vec<Option<String>>,
    /// The markdown last dispatched for each chunk, so unchanged chunks are
    /// not edited again.
    sent: Vec<Option<String>>,
    inflight: HashSet<usize>,
    edit_interval: Duration,
    last_edit: Option<Instant>,
    /// When a change held back by the edit interval is sent, even if no
    /// further event arrives, for example while a tool runs.
    next_flush_at: Option<Instant>,
    edit_broken: bool,
    settled: bool,
    finalized: bool,
    interim_body: Option<String>,
    last_typing: Option<Instant>,
}

/// One interaction prompt posted to chat.
struct InteractionMessage {
    generation: u64,
    kind: InteractionKind,
    last_chunk_markdown: String,
    target_chat: ChatRef,
    dm_tokens: Vec<String>,
    messages: Vec<Option<String>>,
    /// Resolution note recorded once the interaction is answered or gone,
    /// kept so an in-flight post is still rewritten once its message ID arrives.
    resolved_note: Option<String>,
    /// Set once a numbered fallback was posted after a failed post.
    fallback_posted: bool,
}

/// Authorized sender of one inbound IM message or action.
enum InboundSender {
    Owner,
    Member(ResolvedGroupMember),
}

/// Cached per-member `message` grant minted for the bound session.
struct MemberGrant {
    session_id: String,
    participant_id: String,
    peer: RemotePeer,
}

/// Live WebSocket held open for one active group member so presence and
/// targeted `ask` resolution stay accurate.
struct MemberConnection {
    session_id: String,
    writer: RemoteSessionWriter,
    reader_task: JoinHandle<()>,
}

impl Drop for MemberConnection {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

impl RunState {
    fn remember_sent(&mut self, chunk: usize, markdown: &str) {
        while self.sent.len() <= chunk {
            self.sent.push(None);
        }
        self.sent[chunk] = Some(markdown.to_owned());
    }

    fn sent_matches(&self, chunk: usize, markdown: &str) -> bool {
        self.sent.get(chunk).and_then(Option::as_deref) == Some(markdown)
    }

    /// Flush again once the edit interval allows it.
    fn schedule_flush(&mut self) {
        let at = self
            .last_edit
            .map_or_else(Instant::now, |last| last + self.edit_interval);
        self.next_flush_at = Some(self.next_flush_at.map_or(at, |next| next.min(at)));
    }
}

struct BindingActor {
    key: BindingKey,
    chat: ChatRef,
    capabilities: Capabilities,
    owners: Arc<Vec<String>>,
    group: Option<GroupConfig>,
    owner_dm_tokens: Arc<Mutex<HashMap<String, BindingKey>>>,
    state: Arc<State>,
    peer: RemotePeer,
    channel: Arc<Channel>,
    services: ChannelServices,
    wake: Option<crate::im::state::ServiceWake>,
    self_sender: mpsc::WeakUnboundedSender<ActorMessage>,
    receiver: mpsc::UnboundedReceiver<ActorMessage>,
    outbound: mpsc::UnboundedSender<OutboundRequest>,
    coordinator: Option<RemoteSessionCoordinator>,
    session_id: Option<String>,
    /// Whether the current session socket accepts commands.
    session_ready: bool,
    /// Last session rejection reported by the server while connecting.
    last_rejection: Option<RemoteServerHttpError>,
    busy: bool,
    run: Option<RunState>,
    /// Settled runs may still be waiting for an adapter's post receipt when a
    /// new prompt starts in this binding.
    settling_runs: HashMap<u64, RunState>,
    /// For a replay of an old staged prompt, only its correlated RPC reply
    /// can identify the run; old envelopes don't publish an origin proof.
    accepted_legacy_run: Option<RunOrigin>,
    legacy_events: LegacyRunEvents,
    next_run_id: u64,
    next_interaction_generation: u64,
    tokens: TokenRegistry,
    pending: PendingInteractions,
    interactions: HashMap<u64, InteractionMessage>,
    /// Tracks interaction IDs replayed between `PendingInteractionsReset` and `Ready`.
    reconciling_interactions: Option<HashSet<u64>>,
    requests: HashMap<String, RequestKind>,
    responses: HashMap<String, RpcResponse>,
    actions: HashMap<String, PendingAction>,
    /// Cached per-member grants keyed by platform `sender.id` for the active session.
    member_grants: HashMap<String, MemberGrant>,
    /// Active scoped WebSocket connections keyed by platform `sender.id`.
    members: HashMap<String, MemberConnection>,
}

impl BindingActor {
    fn new(
        context: ActorContext,
        receiver: mpsc::UnboundedReceiver<ActorMessage>,
        outbound: mpsc::UnboundedSender<OutboundRequest>,
        self_sender: mpsc::WeakUnboundedSender<ActorMessage>,
    ) -> Self {
        let chat = context.key.chat();
        Self {
            key: context.key,
            chat,
            capabilities: context.channel.current_capabilities(),
            owners: context.owners,
            group: context.group,
            owner_dm_tokens: context.owner_dm_tokens,
            state: context.state,
            peer: context.client,
            channel: context.channel,
            services: ChannelServices::default(),
            wake: None,
            self_sender,
            receiver,
            outbound,
            coordinator: None,
            session_id: None,
            session_ready: false,
            last_rejection: None,
            busy: false,
            run: None,
            settling_runs: HashMap::new(),
            accepted_legacy_run: None,
            legacy_events: LegacyRunEvents::default(),
            next_run_id: 1,
            next_interaction_generation: 0,
            tokens: TokenRegistry::new(),
            pending: PendingInteractions::new(),
            interactions: HashMap::new(),
            reconciling_interactions: None,
            requests: HashMap::new(),
            responses: HashMap::new(),
            actions: HashMap::new(),
            member_grants: HashMap::new(),
            members: HashMap::new(),
        }
    }

    #[cfg(test)]
    async fn run(self) -> Result<()> {
        self.run_until_idle(|_| false, BINDING_IDLE_TIMEOUT).await
    }

    /// Whether this actor holds no active work or pending interaction state
    /// and may safely retire after being idle.
    fn can_retire(&self) -> bool {
        self.wake.is_none()
            && !self.busy
            && self.pending.is_empty()
            && self.tokens.is_empty()
            && self.requests.is_empty()
            && self.actions.is_empty()
            && self.settling_runs.is_empty()
            && self.run.as_ref().is_none_or(|run| run.finalized)
    }

    async fn run_until_idle(
        mut self,
        retire: impl Fn(&mpsc::UnboundedReceiver<ActorMessage>) -> bool,
        idle_timeout: Duration,
    ) -> Result<()> {
        let mut idle_since = Instant::now();
        loop {
            let flush_at = self
                .run
                .as_ref()
                .filter(|run| !run.finalized)
                .and_then(|run| run.next_flush_at);
            let can_retire = self.can_retire();
            if !can_retire {
                idle_since = Instant::now();
            }
            let wake_delay = self.wake.as_ref().map(|wake| {
                Duration::from_millis(
                    wake.due_ms
                        .saturating_sub(crate::im::state::now_ms())
                        .max(0) as u64,
                )
            });
            let polled = {
                let Self {
                    receiver,
                    coordinator,
                    ..
                } = &mut self;
                // Without this arm a change that arrived inside the edit
                // interval stays unsent until the next event.
                let flush = sleep_until(flush_at.unwrap_or_else(Instant::now));
                let update = async {
                    match coordinator.as_mut() {
                        Some(session) => session.next_update().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    message = receiver.recv() => match message {
                        Some(message) => Polled::Message(message),
                        None => Polled::ReceiverClosed,
                    },
                    update = update => match update {
                        Some(update) => Polled::Message(ActorMessage::Update(Box::new(update))),
                        None => Polled::CoordinatorClosed,
                    },
                    () = sleep(wake_delay.unwrap_or_default()), if wake_delay.is_some()=>Polled::Wake,
                    () = flush, if flush_at.is_some() => Polled::Flush,
                    () = sleep_until(idle_since + idle_timeout), if can_retire => Polled::Idle,
                }
            };
            match polled {
                Polled::Message(ActorMessage::Inbound(record)) => {
                    self.on_inbound(*record).await;
                    idle_since = Instant::now();
                }
                Polled::Message(ActorMessage::Update(update)) => self.apply_update(*update).await,
                Polled::Message(ActorMessage::MemberResponse(response)) => {
                    self.on_response(response).await;
                    idle_since = Instant::now();
                }
                Polled::Message(ActorMessage::Sent { action_id, outcome }) => {
                    self.on_sent(&action_id, outcome).await;
                    idle_since = Instant::now();
                }
                Polled::Message(ActorMessage::Recover(record)) => self.recover(*record),
                Polled::Message(ActorMessage::PluginNotice {
                    session,
                    provider,
                    text,
                }) => {
                    if self.session_id.as_deref() == Some(&session)
                        && self
                            .services
                            .agent
                            .as_ref()
                            .is_some_and(|agent| agent.accepts(&provider))
                    {
                        self.post_text(&text);
                    }
                }
                Polled::Message(ActorMessage::RestoreWake) => {
                    if let Err(error) = self.load_wake().await {
                        eprintln!("vanora im: restoring service timer: {error:#}");
                    }
                }
                Polled::Wake => {
                    if let Err(error) = self.fire_wake().await {
                        eprintln!("vanora im: service timer: {error:#}");
                        if let Some(wake) = &mut self.wake {
                            wake.due_ms = crate::im::state::now_ms() + 30000;
                        }
                    }
                }
                Polled::Flush => {
                    if let Some(run) = self.run.as_mut() {
                        run.next_flush_at = None;
                    }
                    self.flush(false).await;
                }
                Polled::CoordinatorClosed => self.forget_coordinator(),
                Polled::ReceiverClosed => break,
                Polled::Idle if retire(&self.receiver) => break,
                Polled::Idle => idle_since = Instant::now(),
            }
        }
        if let Some(mut session) = self.coordinator.take() {
            let _ = session.close().await;
        }
        Ok(())
    }

    async fn on_inbound(&mut self, record: InboundRecord) {
        match record.record {
            crate::im::channel::AdapterRecord::Message(message) => self.on_message(*message).await,
            crate::im::channel::AdapterRecord::Action(action) => self.on_action(action).await,
            crate::im::channel::AdapterRecord::Notice(notice) => eprintln!(
                "vanora im: [{}] adapter {:?}: {}",
                record.channel, notice.level, notice.message
            ),
            crate::im::channel::AdapterRecord::Hello(_)
            | crate::im::channel::AdapterRecord::Reply(_) => {}
        }
    }

    fn authorize_sender(&self, sender: &Sender) -> Option<InboundSender> {
        if sender.is_bot {
            return None;
        }
        if self.is_owner(&sender.id) {
            return Some(InboundSender::Owner);
        }
        self.group
            .as_ref()
            .and_then(|group| group.resolve_member(sender))
            .map(InboundSender::Member)
    }

    fn member_participant_id(&self, sender_id: &str) -> Option<&str> {
        let session_id = self.session_id.as_deref()?;
        self.member_grants
            .get(sender_id)
            .filter(|grant| grant.session_id == session_id)
            .map(|grant| grant.participant_id.as_str())
    }

    fn authorize_interaction_reply(
        &self,
        interaction_id: u64,
        sender: &InboundSender,
    ) -> std::result::Result<Option<InboundMember>, String> {
        match sender {
            InboundSender::Owner => Ok(None),
            InboundSender::Member(member) => {
                if member.role == GroupMemberRole::View {
                    return Err("View-only members cannot answer requests.".to_owned());
                }
                let Some(entry) = self.interactions.get(&interaction_id) else {
                    return Err("This request is no longer active.".to_owned());
                };
                match &entry.kind {
                    InteractionKind::Permission { .. }
                    | InteractionKind::PlanApproval { .. }
                    | InteractionKind::HostCoordination { .. } => {
                        Err("Only the Host Owner may approve this request.".to_owned())
                    }
                    InteractionKind::Question { target, .. } => {
                        let allowed = match target.as_ref() {
                            None => true,
                            Some(target) if target.is_any() => true,
                            Some(target) => {
                                self.member_participant_id(&member.sender_id)
                                    == Some(target.participant_id.as_str())
                            }
                        };
                        if allowed {
                            Ok(Some(InboundMember {
                                sender_id: member.sender_id.clone(),
                                name: member.name.clone(),
                            }))
                        } else {
                            let target_name = target
                                .as_ref()
                                .map(|target| target.participant_name.as_str())
                                .unwrap_or("the targeted participant");
                            Err(format!("This question is addressed to {target_name}."))
                        }
                    }
                }
            }
        }
    }

    async fn on_message(&mut self, message: MessageEvent) {
        let Some(sender_auth) = self.authorize_sender(&message.sender) else {
            if !message.sender.is_bot {
                eprintln!(
                    "vanora im: ignoring message from {} in {}: not an owner or group member",
                    message.sender.id, message.chat.id
                );
            }
            self.channel.complete_inbound_async(&message.event_id).await;
            return;
        };
        self.chat = message.chat.clone();
        // A restarted adapter may declare new limits; a chat may narrow them.
        self.capabilities = message
            .chat_capabilities
            .clone()
            .unwrap_or_else(|| self.channel.current_capabilities());
        // Configured multi-user groups pass all non-bot member messages to the
        // server's 3-way room router (`chitchat` / `advise` / `command`) without
        // requiring an explicit @mention on every message.
        if self.group.is_none()
            && requires_mention(message.chat.kind)
            && !message.mention
            && !message.text.trim_start().starts_with('/')
        {
            self.channel.complete_inbound_async(&message.event_id).await;
            return;
        }
        match self.replay_inbound(&message.event_id, None).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                if error.downcast_ref::<UnrecoverableInbound>().is_some()
                    && let Err(settle_error) = self.complete_inbound(&message.event_id).await
                {
                    eprintln!(
                        "vanora im: could not settle unrecoverable inbound message {}: {settle_error:#}",
                        message.event_id
                    );
                }
                self.post_text(&format!("Could not deliver the message: {error:#}"));
                return;
            }
        }

        let mut command = commands::parse(&message.text);
        if let Some(ChatCommand::Unknown(name)) = &command
            && let Some(behavior) = &self.services.behavior
            && let Some(canonical) = behavior.resolve_alias(&self.channel.name, name).await
            && let Some(resolved) = commands::resolve_alias(&message.text, &canonical)
        {
            command = Some(resolved);
        }
        if self.services.agent.is_some() && matches!(command, Some(ChatCommand::Unknown(_))) {
            command = None;
        }
        if let Some(command) = command {
            if matches!(&sender_auth, InboundSender::Member(_)) && command.requires_owner() {
                self.post_text("Only the Host Owner may use that command.");
                let _ = self.complete_inbound(&message.event_id).await;
                return;
            }
            if matches!(
                &sender_auth,
                InboundSender::Member(member) if member.role == GroupMemberRole::View
            ) && matches!(command, ChatCommand::Interaction(_))
            {
                let _ = self.complete_inbound(&message.event_id).await;
                return;
            }
            if let Err(error) = self
                .on_command(command, &message.event_id, &sender_auth)
                .await
            {
                self.post_text(&format!("Command failed: {error:#}"));
            }
            return;
        }

        let member = match sender_auth {
            InboundSender::Owner => None,
            InboundSender::Member(member) => {
                if member.role == GroupMemberRole::View {
                    self.channel.complete_inbound_async(&message.event_id).await;
                    return;
                }
                Some(InboundMember {
                    sender_id: member.sender_id,
                    name: member.name,
                })
            }
        };

        let (images, notes) = self.attachment_content(&message).await;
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
        if prompt.trim().is_empty() && images.is_empty() {
            self.channel.complete_inbound_async(&message.event_id).await;
            return;
        }
        // Only ordinary inbound messages reach observers. Some slash shortcuts
        // are forwarded as prompts, and attachment notes may contain local paths.
        if let Some(events) = &self.services.events
            && !message.text.trim_start().starts_with('/')
        {
            let payload = serde_json::json!({
                "eventId": sha256_hex(&message.event_id),
                "binding": self.key.hash(),
                "owner": member.is_none(),
                "group": self.group.is_some() || requires_mention(self.chat.kind),
                "mentioned": message.mention,
                "text": message.text.as_str(),
                "nowMs": crate::im::state::now_ms(),
            });
            events.plugins.publish_im_message(&events.allowed, payload);
        }
        // Group plugins may opt authorized ordinary messages out of model
        // replies. Explicit room shortcuts still go through the native parser.
        let intent = if self.group.is_some()
            && !message.text.trim_start().starts_with('/')
            && let Some(behavior) = &self.services.behavior
            && behavior
                .group_input(&self.channel.name, message.mention)
                .await
        {
            Some(MessageIntent::ChatOnly)
        } else {
            None
        };
        if self.services.agent.is_some() && intent.is_none() {
            if let Err(error) = self
                .route_event(&message.event_id, Some(&message), prompt, images, member)
                .await
            {
                eprintln!("vanora im: agent service delivery failed: {error:#}");
                self.post_text(
                    "Agent service delivery failed. Check the bridge log before retrying.",
                );
            }
            return;
        }
        if let Err(error) = self
            .send_prompt(prompt, images, &message.event_id, member, intent)
            .await
        {
            if error.downcast_ref::<UnrecoverableInbound>().is_some()
                && let Err(settle_error) = self.complete_inbound(&message.event_id).await
            {
                eprintln!(
                    "vanora im: could not settle unrecoverable prompt {}: {settle_error:#}",
                    message.event_id
                );
            }
            self.post_text(&format!("Could not reach the session: {error:#}"));
        }
    }

    async fn on_action(&mut self, action: ActionEvent) {
        let Some(sender_auth) = self.authorize_sender(&action.sender) else {
            self.channel.complete_inbound_async(&action.event_id).await;
            return;
        };
        if action.chat.id == self.key.chat_id
            && action.chat.thread_id.as_deref().unwrap_or_default() == self.key.thread()
        {
            self.chat = action.chat.clone();
        }
        match self.replay_inbound(&action.event_id, Some(&action)).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                if error.downcast_ref::<UnrecoverableInbound>().is_some()
                    && let Err(settle_error) = self.complete_inbound(&action.event_id).await
                {
                    eprintln!(
                        "vanora im: could not settle unrecoverable inbound action {}: {settle_error:#}",
                        action.event_id
                    );
                }
                self.post_text(&format!("Could not deliver the answer: {error:#}"));
                return;
            }
        }
        let reply = self.tokens.resolve(&action.value).cloned();
        match reply {
            Some(reply) => {
                let member =
                    match self.authorize_interaction_reply(reply.interaction_id, &sender_auth) {
                        Ok(member) => member,
                        Err(reason) => {
                            self.acknowledge(&action, Some(&reason));
                            self.channel.complete_inbound_async(&action.event_id).await;
                            return;
                        }
                    };
                let from_recipient = self
                    .interactions
                    .get(&reply.interaction_id)
                    .is_some_and(|message| same_chat_location(&message.target_chat, &action.chat));
                if !from_recipient {
                    self.acknowledge(&action, Some("This request is no longer active."));
                    self.channel.complete_inbound_async(&action.event_id).await;
                    return;
                }
                self.acknowledge(&action, None);
                if let Err(error) = self
                    .reply_interaction(
                        reply.interaction_id,
                        reply.response,
                        &action.event_id,
                        member,
                    )
                    .await
                {
                    if error.downcast_ref::<UnrecoverableInbound>().is_some()
                        && let Err(settle_error) = self.complete_inbound(&action.event_id).await
                    {
                        eprintln!(
                            "vanora im: could not settle unrecoverable action reply {}: {settle_error:#}",
                            action.event_id
                        );
                    }
                    self.post_text(&format!("Could not deliver the answer: {error:#}"));
                }
            }
            None => {
                self.acknowledge(&action, Some("This request is no longer active."));
                self.channel.complete_inbound_async(&action.event_id).await;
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
                crate::remote::RemoteSessionConnectionStatus::Ready { .. } => {
                    self.session_ready = true;
                    self.last_rejection = None;
                    if let Some(replayed) = self.reconciling_interactions.take() {
                        let stale_ids: Vec<u64> = self
                            .interactions
                            .iter()
                            .filter(|(id, message)| {
                                message.resolved_note.is_none() && !replayed.contains(id)
                            })
                            .map(|(id, _)| *id)
                            .collect();
                        for id in stale_ids {
                            self.tokens.forget_interaction(id);
                            self.pending.remove(id);
                            self.rewrite_interaction(id, "resolved");
                        }
                        self.pending.retain_ids(|id| replayed.contains(&id));
                    }
                }
                crate::remote::RemoteSessionConnectionStatus::Rejected { error } => {
                    self.session_ready = false;
                    self.last_rejection = Some(error);
                    eprintln!("vanora im: session access rejected: {error}");
                    // The next prompt replaces a missing session and says so.
                    if !self.session_is_missing() {
                        self.post_text(&format!("Session access rejected: {error}"));
                    }
                }
                crate::remote::RemoteSessionConnectionStatus::Connected { .. }
                | crate::remote::RemoteSessionConnectionStatus::Connecting { .. }
                | crate::remote::RemoteSessionConnectionStatus::Resyncing { .. }
                | crate::remote::RemoteSessionConnectionStatus::Disconnected { .. } => {
                    self.session_ready = false;
                }
            },
            RemoteSessionUpdate::PendingInteractionsReset => {
                // Keep existing chat prompts and tokens intact until Ready so
                // replayed still-pending interactions reuse them without
                // posting duplicates or breaking existing buttons.
                self.reconciling_interactions = Some(HashSet::new());
            }
            RemoteSessionUpdate::Snapshot(snapshot) => {
                if let Some(busy) = snapshot.state.is_busy {
                    self.busy = busy;
                }
                if self.session_id.as_deref() == Some(snapshot.session_id.as_str())
                    && let Some(active) = snapshot.active_run
                {
                    self.restore_active_run(active).await;
                }
            }
            RemoteSessionUpdate::SnapshotFailed { error } => {
                eprintln!("vanora im: session snapshot failed: {error}");
            }
            RemoteSessionUpdate::RequestOutcomeUnknown {
                request_id,
                command_id,
                command,
            } => {
                self.requests.remove(&command_id);
                let _ = self.legacy_events.take(&command_id);
                eprintln!(
                    "vanora im: request {} ({command}) has an unknown outcome",
                    request_id.unwrap_or_default()
                );
                self.post_text(
                    "The last request may have reached the server. Check `/status` or the session history before sending it as a new message.",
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

    async fn owns_run(&self, reference: &str) -> bool {
        let Some(session_id) = &self.session_id else {
            return false;
        };
        self.state
            .owns_prompt_async(self.key.clone(), session_id.clone(), reference.to_owned())
            .await
            .unwrap_or_else(|error| {
                eprintln!("vanora im: could not verify the run's origin: {error:#}");
                false
            })
    }

    async fn restore_active_run(&mut self, active: SessionActiveRun) {
        let Some(prompt_id) = active.prompt_id.as_deref() else {
            return;
        };
        if !self
            .run
            .as_ref()
            .is_some_and(|run| run.origin.matches(prompt_id, &active.run_id))
        {
            let Some(reference) = active.submission_ref.as_deref() else {
                return;
            };
            if !self.owns_run(reference).await {
                return;
            }
            self.start_run(prompt_id, &active.run_id);
        }
        if !active.events.is_empty() {
            let mut renderer = Renderer::new(&self.capabilities);
            for event in active.events {
                // The snapshot is fenced at its cursor. Replace transient output
                // rather than applying the same deltas a second time.
                renderer.apply(&event);
            }
            self.run.as_mut().expect("active run restored").renderer = renderer;
            self.flush(false).await;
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
        let (Some(prompt_id), Some(run_id)) = (
            event.get("promptId").and_then(Value::as_str),
            event.get("runId").and_then(Value::as_str),
        ) else {
            return;
        };
        if !self
            .run
            .as_ref()
            .is_some_and(|run| run.origin.matches(prompt_id, run_id))
        {
            let legacy = self
                .accepted_legacy_run
                .as_ref()
                .is_some_and(|run| run.matches(prompt_id, run_id));
            // The prompt ID is public and chosen by the caller. Require the
            // private envelope's origin before attributing a new run to this chat.
            let attributed = if event["type"] == "agent_start"
                && let Some(reference) = event["submissionRef"].as_str()
            {
                self.owns_run(reference).await
            } else {
                false
            };
            if !attributed && !legacy {
                if matches!(
                    self.requests.get(prompt_id),
                    Some(RequestKind::Inbound {
                        interaction_id: None,
                        isolate_prompt: false,
                        ..
                    })
                ) {
                    self.legacy_events.remember(event);
                }
                return;
            }
            if legacy {
                self.accepted_legacy_run = None;
            }
            self.start_run(prompt_id, run_id);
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
        } else {
            let is_tool_start =
                event.get("type").and_then(Value::as_str) == Some("tool_execution_start");
            let is_assistant_delta = event.get("type").and_then(Value::as_str)
                == Some("message_update")
                && matches!(
                    event
                        .get("assistantMessageEvent")
                        .and_then(|inner| inner.get("type"))
                        .and_then(Value::as_str),
                    Some("text_delta" | "thinking_delta")
                );
            if is_tool_start || (self.group.is_some() && is_assistant_delta) {
                // Tools can run for a while without new text; in multi-user
                // groups typing is deferred until real assistant output begins.
                self.send_typing();
            }
        }
        self.flush(finished && !settled).await;
        if finished {
            self.settle_run().await;
        }
    }

    /// Show a typing indicator for the active run, at most every few seconds.
    fn send_typing(&mut self) {
        if !self.capabilities.typing {
            return;
        }
        let Some(run) = self.run.as_mut() else {
            return;
        };
        if run
            .last_typing
            .is_some_and(|at| at.elapsed() < TYPING_INTERVAL)
        {
            return;
        }
        run.last_typing = Some(Instant::now());
        let action_id = format!("im-{}", Uuid::new_v4());
        let record = BridgeRecord::Typing(TypingAction {
            id: action_id.clone(),
            chat: self.chat.clone(),
        });
        self.dispatch(action_id, record, PendingAction::Typing);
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
        if final_pass && run.renderer.is_silent() && body.trim().is_empty() {
            // Multi-user chitchat or `[[NO_REPLY]]` runs intentionally produce
            // zero outbound IM messages.
            if let Some(run) = self.run.as_mut() {
                run.finalized = true;
                run.next_flush_at = None;
            }
            return;
        }
        if !final_pass && body.trim().is_empty() {
            return;
        }
        if !final_pass
            && let Some(last) = run.last_edit
            && last.elapsed() < run.edit_interval
        {
            // The actor loop flushes again once the interval has passed.
            if let Some(run) = self.run.as_mut() {
                run.schedule_flush();
            }
            return;
        }
        let replacement = if final_pass {
            match &self.services.presentation {
                Some(presentation) => presentation.render(&self.channel.name, &body).await,
                None => None,
            }
        } else {
            match &self.services.behavior {
                Some(behavior) => behavior.render_live(&self.channel.name, &body).await,
                None => None,
            }
        };
        let body = replacement.unwrap_or(body);
        if final_pass && run.edit_broken && run.interim_body.as_deref() == Some(body.as_str()) {
            if let Some(run) = self.run.as_mut() {
                run.finalized = true;
            }
            return;
        }
        let documents = run.renderer.documents_for(&body);
        let run_id = run.id;
        let edit_broken = run.edit_broken;
        let document_count = documents.len();
        let mut edits: Vec<(usize, String, Document)> = Vec::new();
        let mut posts: Vec<(usize, Document)> = Vec::new();
        for (chunk, document) in documents.into_iter().enumerate() {
            if edit_broken {
                posts.push((chunk, document));
                continue;
            }
            match run.messages.get(chunk).and_then(Option::as_ref) {
                // An unchanged chunk is not edited again; it only costs rate limit.
                Some(_) if run.sent_matches(chunk, &document.markdown) => {}
                Some(message_id) => edits.push((chunk, message_id.clone(), document)),
                None if !run.inflight.contains(&chunk) => posts.push((chunk, document)),
                None => {}
            }
        }
        // Chunks past the end hold text the run no longer renders, for example
        // after a later assistant message turned out shorter.
        let stale: Vec<(usize, String)> = if edit_broken {
            Vec::new()
        } else {
            run.messages
                .iter()
                .enumerate()
                .skip(document_count)
                .filter_map(|(chunk, message_id)| Some((chunk, message_id.clone()?)))
                .collect()
        };

        // A flush that sends nothing must not hold back the next change.
        let sends = !edits.is_empty() || !posts.is_empty() || !stale.is_empty();
        let chat = self.chat.clone();
        for (chunk, message_id, document) in edits {
            if let Some(run) = self.run.as_mut() {
                run.remember_sent(chunk, &document.markdown);
            }
            self.dispatch_edit(
                &chat,
                &message_id,
                document,
                EditPurpose::RunChunk { run: run_id, chunk },
            );
        }
        for (chunk, document) in posts {
            if edit_broken {
                self.post_document(document, PostPurpose::RunFinal);
                continue;
            }
            if let Some(run) = self.run.as_mut() {
                while run.messages.len() <= chunk {
                    run.messages.push(None);
                }
                run.inflight.insert(chunk);
                run.remember_sent(chunk, &document.markdown);
            }
            self.post_document(document, PostPurpose::RunChunk { run: run_id, chunk });
        }
        for (chunk, message_id) in stale {
            if self.capabilities.delete.supported {
                if let Some(run) = self.run.as_mut() {
                    run.messages[chunk] = None;
                    if let Some(sent) = run.sent.get_mut(chunk) {
                        *sent = None;
                    }
                }
                self.dispatch_delete(&chat, &message_id);
                continue;
            }
            let unchanged = self
                .run
                .as_ref()
                .is_some_and(|run| run.sent_matches(chunk, render::PLACEHOLDER));
            if unchanged {
                continue;
            }
            if let Some(run) = self.run.as_mut() {
                run.remember_sent(chunk, render::PLACEHOLDER);
            }
            let placeholder = chunk_document(render::PLACEHOLDER, &self.capabilities, Vec::new())
                .into_iter()
                .next()
                .expect("the placeholder renders one document");
            self.dispatch_edit(
                &chat,
                &message_id,
                placeholder,
                EditPurpose::RunChunk { run: run_id, chunk },
            );
        }
        if let Some(run) = self.run.as_mut() {
            if sends {
                run.last_edit = Some(Instant::now());
            }
            run.next_flush_at = None;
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
            RequestKind::Inbound {
                event_id,
                interaction_id,
                isolate_prompt,
            } => {
                if isolate_prompt
                    && !response.success
                    && response.command == RPC_ISOLATED_PROMPT_RECORD_TYPE
                {
                    // An older server rejects the distinct record type without
                    // submitting anything. Never retry it as a plain prompt.
                    self.post_text("This server does not support separate IM runs. Upgrade it, then resend your message.");
                    if let Err(error) = self.complete_inbound(&event_id).await {
                        eprintln!("vanora im: could not settle an unsupported delivery: {error:#}");
                    }
                    return;
                }
                if !isolate_prompt && interaction_id.is_none() {
                    let buffered = self.legacy_events.take(&id);
                    if response.success
                        && let Some(data) = response
                            .data
                            .as_ref()
                            .filter(|data| data["disposition"] == "started")
                        && let Some(run_id) = data["runId"].as_str()
                    {
                        self.accepted_legacy_run = Some(RunOrigin {
                            prompt_id: id,
                            run_id: run_id.to_owned(),
                        });
                        for event in buffered
                            .iter()
                            .filter(|event| event["runId"].as_str() == Some(run_id))
                        {
                            self.on_event(event).await;
                        }
                    }
                }
                self.finish_inbound(&event_id, interaction_id, response)
                    .await;
            }
            RequestKind::Query => {
                self.responses.insert(id, response);
            }
        }
    }

    async fn on_interaction_request(&mut self, request: InteractionRequestMessage) {
        let (Some(session_id), Some(submission_ref)) = (&self.session_id, &request.submission_ref)
        else {
            return;
        };
        // The session stream is shared by every binding. Seeing a request there does not
        // authorize this chat to receive it; require a locally staged origin, even on replay.
        match self
            .state
            .owns_prompt_async(self.key.clone(), session_id.clone(), submission_ref.clone())
            .await
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                eprintln!("vanora im: could not verify the interaction's origin: {error:#}");
                return;
            }
        }
        if let Some(replayed) = self.reconciling_interactions.as_mut() {
            replayed.insert(request.id);
        }
        if self
            .interactions
            .get(&request.id)
            .is_some_and(|message| message.resolved_note.is_none() && message.kind == request.kind)
        {
            return;
        }
        if self.interactions.contains_key(&request.id) {
            self.clear_dm_tokens(request.id);
            self.tokens.forget_interaction(request.id);
            self.pending.remove(request.id);
        }
        let owner_dm_chat = self.group.as_ref().and_then(|group| {
            let is_owner_approval = matches!(
                request.kind,
                InteractionKind::Permission { .. } | InteractionKind::PlanApproval { .. }
            );
            is_owner_approval
                .then_some(group.owner_dm_chat_id.as_deref())
                .flatten()
                .map(|id| ChatRef {
                    id: id.to_owned(),
                    thread_id: None,
                    kind: ChatKind::Dm,
                    title: None,
                })
        });
        // Numbered replies belong to the current binding. A private owner DM
        // must retain its native button routing instead of losing that route.
        let mut documents = if owner_dm_chat.is_none()
            && self.capabilities.buttons.supported
            && let Some(behavior) = &self.services.behavior
            && behavior.numbered_interactions(&self.channel.name).await
        {
            interactions::fallback_documents(
                request.id,
                &request.kind,
                &self.capabilities,
                &mut self.pending,
            )
        } else {
            interactions::request_documents(
                request.id,
                &request.kind,
                &self.capabilities,
                &mut self.tokens,
                &mut self.pending,
            )
        };
        let (target_chat, dm_tokens) = if let Some(dm_chat) = owner_dm_chat {
            let mut tokens_registered = Vec::new();
            for document in &documents {
                for row in &document.buttons {
                    for button in row {
                        tokens_registered.push(button.value.clone());
                    }
                }
            }
            // Numbered replies are local to a binding and cannot refer to a
            // card in another chat, even when the same owner uses both.
            self.pending.remove(request.id);
            if tokens_registered.is_empty() {
                documents = self.private_approval_fallback(&request.kind);
            } else {
                let mut routing = self
                    .owner_dm_tokens
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for token in &tokens_registered {
                    routing.insert(token.clone(), self.key.clone());
                }
            }
            (dm_chat, tokens_registered)
        } else {
            (self.chat.clone(), Vec::new())
        };
        if self.interactions.len() >= MAX_TRACKED_INTERACTIONS {
            // Reclaim already-resolved entries first so active prompts keep
            // their message IDs and resolution rewrite tracking.
            self.interactions
                .retain(|_, message| message.resolved_note.is_none());
            if self.interactions.len() >= MAX_TRACKED_INTERACTIONS {
                // Drop the whole table, and forget the button tokens and
                // numbered pending entries with it the way resolution does, so
                // stale inputs cannot half-resolve against dropped records.
                let overflow_ids: Vec<u64> = self.interactions.keys().copied().collect();
                self.clear_all_dm_tokens();
                for id in overflow_ids {
                    self.tokens.forget_interaction(id);
                    self.pending.remove(id);
                }
                self.interactions.clear();
            }
        }
        self.next_interaction_generation = self.next_interaction_generation.wrapping_add(1);
        let generation = self.next_interaction_generation;
        let notify_group_waiting = !same_chat_location(&target_chat, &self.chat);
        let last_chunk_markdown = documents
            .last()
            .map(|document| document.markdown.clone())
            .unwrap_or_default();
        self.interactions.insert(
            request.id,
            InteractionMessage {
                generation,
                kind: request.kind.clone(),
                last_chunk_markdown,
                target_chat: target_chat.clone(),
                dm_tokens,
                messages: vec![None; documents.len()],
                resolved_note: None,
                fallback_posted: false,
            },
        );
        for (chunk, document) in documents.into_iter().enumerate() {
            self.post_document_to(
                &target_chat,
                document,
                PostPurpose::InteractionChunk {
                    interaction_id: request.id,
                    generation,
                    chunk,
                },
            );
        }
        if notify_group_waiting {
            self.post_text("_Waiting for Host Owner approval…_");
        }
    }

    fn clear_dm_tokens(&mut self, interaction_id: u64) {
        let Some(message) = self.interactions.get_mut(&interaction_id) else {
            return;
        };
        if message.dm_tokens.is_empty() {
            return;
        }
        let mut routing = self
            .owner_dm_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for token in message.dm_tokens.drain(..) {
            routing.remove(&token);
        }
    }

    fn clear_all_dm_tokens(&mut self) {
        let mut routing = self
            .owner_dm_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for message in self.interactions.values_mut() {
            for token in message.dm_tokens.drain(..) {
                routing.remove(&token);
            }
        }
    }

    async fn on_interaction_resolved(&mut self, interaction_id: u64) {
        self.tokens.forget_interaction(interaction_id);
        self.pending.remove(interaction_id);
        self.clear_dm_tokens(interaction_id);
        self.rewrite_interaction(interaction_id, "resolved");
    }

    async fn finish_inbound(
        &mut self,
        event_id: &str,
        interaction_id: Option<u64>,
        response: RpcResponse,
    ) {
        let interaction_status = response
            .data
            .as_ref()
            .and_then(|data| serde_json::from_value::<ReplyInteractionResult>(data.clone()).ok())
            .map(|result| result.status);
        if response.success || interaction_status == Some(InteractionReplyStatus::NotPending) {
            if let Err(error) = self.complete_inbound(event_id).await {
                eprintln!("vanora im: could not record the acknowledged delivery: {error:#}");
                self.post_text(
                    "The server acknowledged the request, but recording it locally failed.",
                );
            }
            if let Some(interaction_id) = interaction_id {
                self.tokens.forget_interaction(interaction_id);
                self.pending.remove(interaction_id);
                self.clear_dm_tokens(interaction_id);
                let note = if response.success { "done" } else { "expired" };
                self.rewrite_interaction(interaction_id, note);
            }
            return;
        }

        // An RPC failure doesn't settle an event stream. A run that started
        // will finish via session_settled for its own run ID.
        let error = response.error.as_deref().unwrap_or("unknown error");
        let what = if interaction_id.is_some() {
            "answer"
        } else {
            "message"
        };
        self.post_text(&format!(
            "Could not confirm delivery of the {what}: {}",
            truncate(error, NOTICE_LIMIT_CHARS)
        ));
    }

    /// Replace the last posted chunk of an interaction with its resolved state.
    fn rewrite_interaction(&mut self, interaction_id: u64, note: &str) {
        let Some(message) = self.interactions.get_mut(&interaction_id) else {
            return;
        };
        message.resolved_note = Some(note.to_owned());
        if !self.capabilities.edit.supported {
            return;
        }
        let target_chat = message.target_chat.clone();
        let Some(message_id) = message.messages.last().and_then(Option::clone) else {
            return;
        };
        let body = interactions::resolved_body(&message.last_chunk_markdown, note);
        let mut documents = chunk_document(&body, &self.capabilities, Vec::new());
        let document = if documents.len() == 1 {
            documents.pop()
        } else {
            // Adding the resolution footer overflowed the final chunk's limit:
            // keep the final chunk's prompt body and strip its buttons instead
            // of replacing it with a bare footer chunk.
            chunk_document(&message.last_chunk_markdown, &self.capabilities, Vec::new())
                .into_iter()
                .next()
        };
        let Some(document) = document else {
            return;
        };
        self.dispatch_edit(
            &target_chat,
            &message_id,
            document,
            EditPurpose::Interaction { interaction_id },
        );
    }

    async fn on_sent(&mut self, action_id: &str, outcome: SendOutcome) {
        let Some(purpose) = self.actions.remove(action_id) else {
            return;
        };
        let previous = match purpose {
            PendingAction::Post(PostPurpose::RunChunk { run, .. })
            | PendingAction::Edit(EditPurpose::RunChunk { run, .. }) => {
                self.settling_runs.remove(&run)
            }
            _ => None,
        };
        if let Some(previous) = previous {
            // Finish the earlier render using its own posted message IDs.
            // Processing a receipt doesn't consume session events.
            let current = self.run.replace(previous);
            self.apply_send_outcome(purpose, outcome).await;
            if let Some(previous) = std::mem::replace(&mut self.run, current) {
                self.settling_runs.insert(previous.id, previous);
            }
        } else {
            self.apply_send_outcome(purpose, outcome).await;
        }
    }

    async fn apply_send_outcome(&mut self, purpose: PendingAction, outcome: SendOutcome) {
        match purpose {
            PendingAction::Post(PostPurpose::RunChunk { run: run_id, chunk }) => {
                let sent = match &outcome {
                    SendOutcome::Sent {
                        message_id: Some(message_id),
                    } => Some(message_id.clone()),
                    _ => None,
                };
                let mut broken = false;
                if let Some(run) = self.run.as_mut().filter(|run| run.id == run_id) {
                    run.inflight.remove(&chunk);
                    match sent {
                        Some(message_id) => {
                            while run.messages.len() <= chunk {
                                run.messages.push(None);
                            }
                            run.messages[chunk] = Some(message_id);
                            // Text that arrived while the post was in flight
                            // still needs an edit, even if no event follows.
                            let current = run
                                .renderer
                                .documents()
                                .into_iter()
                                .nth(chunk)
                                .map(|document| document.markdown);
                            let outdated =
                                current.is_some_and(|markdown| !run.sent_matches(chunk, &markdown));
                            if !run.settled && outdated {
                                run.schedule_flush();
                            }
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
                generation,
                chunk,
            }) => {
                let current_generation = self
                    .interactions
                    .get(&interaction_id)
                    .is_some_and(|message| message.generation == generation);
                if !current_generation {
                    if matches!(outcome, SendOutcome::Failed { .. }) {
                        self.report_failure("post", &outcome);
                    }
                } else {
                    match &outcome {
                        SendOutcome::Sent {
                            message_id: Some(message_id),
                        } => {
                            let deferred_note =
                                if let Some(message) = self.interactions.get_mut(&interaction_id) {
                                    if let Some(slot) = message.messages.get_mut(chunk) {
                                        *slot = Some(message_id.clone());
                                    }
                                    if chunk + 1 == message.messages.len() {
                                        message.resolved_note.clone()
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                            if let Some(note) = deferred_note {
                                self.rewrite_interaction(interaction_id, &note);
                            }
                        }
                        SendOutcome::Sent { message_id: None } | SendOutcome::Superseded => {}
                        SendOutcome::Failed { .. } => {
                            self.report_failure("post", &outcome);
                            // Otherwise the agent waits on a prompt nobody can see.
                            self.post_interaction_fallback(interaction_id);
                        }
                    }
                }
            }
            PendingAction::Post(PostPurpose::RunFinal | PostPurpose::Notice) => {
                self.report_failure("post", &outcome);
            }
            PendingAction::Edit(EditPurpose::RunChunk { run: run_id, chunk }) => {
                if let SendOutcome::Failed { code, .. } = &outcome {
                    let Some(run) = self.run.as_mut().filter(|run| run.id == run_id) else {
                        self.report_failure("edit", &outcome);
                        return;
                    };
                    let fallback = matches!(
                        code.as_deref(),
                        Some(
                            crate::im::channel::error_code::EDIT_WINDOW_EXPIRED
                                | crate::im::channel::error_code::UNSUPPORTED
                                | crate::im::channel::error_code::PERMISSION_DENIED
                        )
                    );
                    if fallback {
                        // Every queued edit of the run can fail the same way;
                        // post the interim copy once, not once per failure.
                        if run.edit_broken {
                            return;
                        }
                        run.edit_broken = true;
                        run.finalized = false;
                        run.last_edit = None;
                        run.interim_body = Some(run.renderer.body());
                        self.post_interim().await;
                        return;
                    }
                    // Let the next flush send this chunk again.
                    if let Some(sent) = run.sent.get_mut(chunk) {
                        *sent = None;
                    }
                    self.report_failure("edit", &outcome);
                }
            }
            PendingAction::Delete => {
                self.report_failure("delete", &outcome);
            }
            // A missed typing indicator changes nothing in chat.
            PendingAction::Typing => {}
            PendingAction::Recovered => self.report_failure("recover outbound action", &outcome),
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

    fn private_approval_fallback(&self, kind: &InteractionKind) -> Vec<Document> {
        let body = format!(
            "{}\n\nOpen this session in Vanora to respond.",
            interactions::describe(kind)
        );
        chunk_document(&body, &self.capabilities, Vec::new())
    }

    /// Retry without buttons. Numbers only work in the chat that owns the binding.
    fn post_interaction_fallback(&mut self, interaction_id: u64) {
        let Some(message) = self.interactions.get_mut(&interaction_id) else {
            return;
        };
        if message.resolved_note.is_some() || message.fallback_posted {
            return;
        }
        message.fallback_posted = true;
        let kind = message.kind.clone();
        let target_chat = message.target_chat.clone();
        let documents = if same_chat_location(&target_chat, &self.chat) {
            interactions::fallback_documents(
                interaction_id,
                &kind,
                &self.capabilities,
                &mut self.pending,
            )
        } else {
            self.pending.remove(interaction_id);
            self.private_approval_fallback(&kind)
        };
        self.next_interaction_generation = self.next_interaction_generation.wrapping_add(1);
        let generation = self.next_interaction_generation;
        if let Some(message) = self.interactions.get_mut(&interaction_id) {
            message.generation = generation;
            message.last_chunk_markdown = documents
                .last()
                .map(|document| document.markdown.clone())
                .unwrap_or_default();
            message.target_chat = target_chat.clone();
            message.messages = vec![None; documents.len()];
        }
        self.clear_dm_tokens(interaction_id);
        for (chunk, document) in documents.into_iter().enumerate() {
            self.post_document_to(
                &target_chat,
                document,
                PostPurpose::InteractionChunk {
                    interaction_id,
                    generation,
                    chunk,
                },
            );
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

    async fn on_command(
        &mut self,
        command: ChatCommand,
        event_id: &str,
        sender: &InboundSender,
    ) -> Result<()> {
        match command {
            ChatCommand::Help => self.post_text(commands::HELP),
            ChatCommand::New => {
                self.new_session(event_id, "").await?;
            }
            ChatCommand::Use(prefix) => self.use_session(&prefix).await?,
            ChatCommand::Sessions => {
                let current = self.session_id.clone();
                let sessions = self.peer.list_session_summaries().await?;
                self.post_text(&commands::sessions_text(current.as_deref(), &sessions));
            }
            ChatCommand::Status => self.show_status(event_id).await?,
            ChatCommand::Abort => self.abort(event_id).await?,
            ChatCommand::Model(argument) => self.model(argument.as_deref(), event_id).await?,
            ChatCommand::Interaction(command) => {
                return self.reply_command(command, event_id, sender).await;
            }
            ChatCommand::Invalid(usage) => self.post_text(&format!("Usage: {usage}")),
            ChatCommand::Unknown(name) => {
                self.post_text(&format!("Unknown command `/{name}`. Try `/help`."))
            }
        }
        self.complete_inbound(event_id).await?;
        Ok(())
    }

    /// Move the chat to a new session and announce it after `reason`.
    async fn new_session(&mut self, event_id: &str, reason: &str) -> Result<String> {
        let request_id = self.inbound_request_id("session-new", event_id);
        let session_id = self
            .peer
            .create_session_with_request_id(&request_id)
            .await
            .context("create a new session")?;
        self.bind_session(&session_id).await?;
        self.post_text(&format!(
            "{reason}Started session `{}`.",
            commands::short_id(&session_id)
        ));
        Ok(session_id)
    }

    async fn use_session(&mut self, prefix: &str) -> Result<()> {
        let sessions = self.peer.list_session_summaries().await?;
        let matches: Vec<&SessionListItem> = sessions
            .iter()
            .filter(|session| session.session_id.starts_with(prefix))
            .collect();
        match matches.as_slice() {
            [] => self.post_text(&format!("No session matches `{prefix}`.")),
            [session] => {
                self.bind_session(&session.session_id).await?;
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

    async fn bind_session(&mut self, session_id: &str) -> Result<()> {
        self.state
            .bind_async(
                self.key.instance.clone(),
                self.key.chat_id.clone(),
                self.key.thread().to_owned(),
                session_id.to_owned(),
            )
            .await?;
        if let Some(mut previous) = self.coordinator.take() {
            tokio::spawn(async move {
                let _ = previous.close().await;
            });
        }
        self.forget_coordinator();
        self.member_grants.clear();
        self.wake = self
            .wake
            .take()
            .filter(|wake| wake.session_id == session_id);
        self.session_id = Some(session_id.to_owned());
        self.coordinator = Some(
            RemoteSessionCoordinator::spawn_recent(
                self.peer.clone(),
                session_id.to_owned(),
                None,
                RECENT_HISTORY_LIMIT,
            )
            .context("open the session stream")?,
        );
        Ok(())
    }

    fn forget_coordinator(&mut self) {
        self.coordinator = None;
        self.requests.clear();
        self.responses.clear();
        self.session_ready = false;
        self.last_rejection = None;
        self.busy = false;
        self.run = None;
        self.settling_runs.clear();
        self.accepted_legacy_run = None;
        self.legacy_events = LegacyRunEvents::default();
        self.tokens = TokenRegistry::new();
        self.pending.clear();
        self.clear_all_dm_tokens();
        self.interactions.clear();
        self.reconciling_interactions = None;
        self.members.clear();
    }

    async fn show_status(&mut self, event_id: &str) -> Result<()> {
        let session_id = self.live_session(event_id).await?;
        let response = self
            .query(RpcCommand::GetState {
                id: Some(format!("im-query-{}", Uuid::new_v4())),
            })
            .await?;
        let state = response.data.unwrap_or(Value::Null);
        self.post_text(&commands::status_text(&session_id, &state));
        Ok(())
    }

    async fn abort(&mut self, event_id: &str) -> Result<()> {
        if self.session_id.is_none()
            && self
                .state
                .binding_async(
                    self.key.instance.clone(),
                    self.key.chat_id.clone(),
                    self.key.thread().to_owned(),
                )
                .await?
                .is_none()
        {
            self.post_text("No session is active.");
            return Ok(());
        }
        self.ensure_session().await?;
        let response = self
            .query(RpcCommand::Abort {
                id: Some(self.inbound_request_id("abort", event_id)),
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

    async fn model(&mut self, argument: Option<&str>, event_id: &str) -> Result<()> {
        match argument {
            None => {
                self.live_session(event_id).await?;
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
                self.post_text(&commands::models_text(current.as_deref(), &models));
                Ok(())
            }
            Some(argument) => {
                let Some((provider, model)) = commands::parse_model_argument(argument) else {
                    self.post_text("Usage: `/model <provider>/<model>`");
                    return Ok(());
                };
                self.live_session(event_id).await?;
                let response = self
                    .query(RpcCommand::SetModel {
                        id: Some(format!("im-query-{}", Uuid::new_v4())),
                        provider: provider.to_owned(),
                        model_id: model.to_owned(),
                        fast: None,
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

    async fn reply_command(
        &mut self,
        command: InteractionCommand,
        event_id: &str,
        sender: &InboundSender,
    ) -> Result<()> {
        let (interaction_id, response) =
            match interactions::resolve_command(&self.pending, &command) {
                Ok(reply) => reply,
                Err(error) => {
                    self.complete_inbound(event_id).await?;
                    return Err(anyhow::Error::msg(error));
                }
            };
        let member = match self.authorize_interaction_reply(interaction_id, sender) {
            Ok(member) => member,
            Err(reason) => {
                self.complete_inbound(event_id).await?;
                self.post_text(&reason);
                return Ok(());
            }
        };
        self.reply_interaction(interaction_id, response, event_id, member)
            .await
    }

    async fn reply_interaction(
        &mut self,
        interaction_id: u64,
        response: InteractionResponse,
        event_id: &str,
        member: Option<InboundMember>,
    ) -> Result<()> {
        let session_id = self.ensure_session().await?;
        let request = InboundRequest::new_for_member(
            session_id,
            RpcCommand::ReplyInteraction {
                id: Some(format!("im-{}", Uuid::new_v4())),
                interaction_id,
                response,
            },
            member,
        );
        self.stage_inbound(event_id, &request).await?;
        self.send_inbound(event_id, request).await
    }

    async fn complete_inbound(&self, event_id: &str) -> Result<()> {
        self.state
            .mark_seen_async(self.key.instance.clone(), event_id.to_owned())
            .await?;
        self.channel.complete_inbound_async(event_id).await;
        Ok(())
    }

    fn inbound_request_id(&self, operation: &str, event_id: &str) -> String {
        let key = sha256_hex(&format!("{}|{event_id}", self.key.instance));
        format!("im-{operation}-{key}")
    }

    /// Consume duplicates only after the server confirmed the original delivery.
    /// A platform redelivery in the replay window uses the original session
    /// and command, even when the session now has a different busy state.
    async fn replay_inbound(
        &mut self,
        event_id: &str,
        action: Option<&ActionEvent>,
    ) -> Result<bool> {
        if self
            .state
            .was_seen_async(self.key.instance.clone(), event_id.to_owned())
            .await?
        {
            if let Some(action) = action {
                self.acknowledge(action, None);
            }
            self.channel.complete_inbound_async(event_id).await;
            return Ok(true);
        }
        let pending = self
            .state
            .pending_inbound_async(self.key.instance.clone(), event_id.to_owned())
            .await
            .map_err(|error| {
                if format!("{error:#}").contains("decode IM delivery") {
                    unrecoverable_inbound(format!("{error:#}"))
                } else {
                    error
                }
            })?;
        let Some(request) = pending else {
            return Ok(false);
        };
        if let Some(action) = action {
            self.acknowledge(action, None);
        }
        self.send_inbound(event_id, request).await?;
        Ok(true)
    }

    /// Send a new prompt to the chat's session, and return the session that
    /// got it: a new one if the chat's own does not exist any more.
    async fn submit_prompt(
        &mut self,
        event_id: &str,
        mut request: InboundRequest,
    ) -> Result<String> {
        self.stage_inbound(event_id, &request).await?;
        let session_id = self.live_session(event_id).await?;
        if request.session_id != session_id {
            request.session_id.clone_from(&session_id);
            self.stage_inbound(event_id, &request).await?;
        }
        self.send_inbound(event_id, request).await?;
        Ok(session_id)
    }

    async fn stage_inbound(&self, event_id: &str, request: &InboundRequest) -> Result<()> {
        self.state
            .stage_inbound_async(self.key.clone(), event_id.to_owned(), request.clone())
            .await
    }

    async fn send_inbound(&mut self, event_id: &str, request: InboundRequest) -> Result<()> {
        let command_id = request
            .command
            .id()
            .ok_or_else(|| unrecoverable_inbound("inbound delivery has no RPC correlation ID"))?
            .to_owned();
        if self.requests.contains_key(&command_id) {
            return Ok(());
        }
        if !request.can_replay() {
            return Err(unrecoverable_inbound(
                "the retry window expired; inspect the session before sending it as a new message",
            ));
        }
        let session_id = self.ensure_session().await?;
        if session_id != request.session_id {
            return Err(unrecoverable_inbound(
                "the original delivery belongs to another session; check that session before sending again",
            ));
        }
        self.await_ready().await?;
        if !request.can_replay() {
            return Err(unrecoverable_inbound(
                "the retry window expired while connecting; inspect the session before sending it as a new message",
            ));
        }
        let (operation, interaction_id) = match &request.command {
            RpcCommand::Prompt { .. } => ("prompt", None),
            RpcCommand::ReplyInteraction { interaction_id, .. } => ("reply", Some(*interaction_id)),
            _ => {
                return Err(unrecoverable_inbound(
                    "unsupported inbound delivery command",
                ));
            }
        };
        let request_id = request
            .request_id
            .unwrap_or_else(|| self.inbound_request_id(operation, event_id));
        let envelope = if request.isolate_prompt {
            RpcRequestEnvelope::isolated_prompt(request_id, request.command)
        } else {
            RpcRequestEnvelope::new(request_id, request.command)
        };
        self.requests.insert(
            command_id.clone(),
            RequestKind::Inbound {
                event_id: event_id.to_owned(),
                interaction_id,
                isolate_prompt: request.isolate_prompt,
            },
        );
        let send_result = match request.member {
            Some(member) => {
                self.send_member_session_request(&session_id, &member, envelope)
                    .await
            }
            None => self.send_session_request(envelope).await,
        };
        if let Err(error) = send_result {
            self.requests.remove(&command_id);
            return Err(error).context("send the recorded delivery");
        }
        Ok(())
    }

    async fn ensure_member_connection(
        &mut self,
        session_id: &str,
        member: &InboundMember,
    ) -> Result<&mut MemberConnection> {
        let reuse_existing = self
            .members
            .get(&member.sender_id)
            .is_some_and(|conn| conn.session_id == session_id && !conn.reader_task.is_finished());
        if reuse_existing {
            return Ok(self
                .members
                .get_mut(&member.sender_id)
                .expect("checked member connection"));
        }
        self.members.remove(&member.sender_id);

        let mut mint_needed = self
            .member_grants
            .get(&member.sender_id)
            .is_none_or(|grant| grant.session_id != session_id);
        let connection = loop {
            if mint_needed {
                let created = match self
                    .peer
                    .create_session_grant_with_options(
                        session_id,
                        RemoteGrantPermission::Message,
                        None,
                        Some(&member.name),
                        false,
                    )
                    .await
                {
                    Ok(created) => created,
                    Err(error) => {
                        if error
                            .downcast_ref::<RemoteServerHttpError>()
                            .and_then(RemoteServerHttpError::code)
                            == Some(
                                RemoteServerHttpErrorCode::PersonalDesktopHistoryConfirmationRequired,
                            )
                        {
                            return Err(unrecoverable_inbound(
                                "this session contains personal desktop history; start a fresh `/new` session for group collaboration",
                            ));
                        }
                        return Err(error).context("mint a member message grant");
                    }
                };
                let participant_id = format!("grant:{}", created.grant.grant_id);
                let peer = self
                    .peer
                    .with_bearer_token(created.bearer_token)
                    .context("create scoped member peer")?
                    .with_participant_name(&member.name)
                    .context("set member participant name")?;
                self.member_grants.insert(
                    member.sender_id.clone(),
                    MemberGrant {
                        session_id: session_id.to_owned(),
                        participant_id,
                        peer,
                    },
                );
            }
            let peer = self
                .member_grants
                .get(&member.sender_id)
                .expect("member grant cached")
                .peer
                .clone();
            match peer.connect_session(session_id).await {
                Ok(connection) => break connection,
                Err(error) => {
                    let unauthorized = error
                        .downcast_ref::<RemoteServerHttpError>()
                        .is_some_and(|http| matches!(http.status(), 401 | 403));
                    if unauthorized && !mint_needed {
                        self.member_grants.remove(&member.sender_id);
                        mint_needed = true;
                        continue;
                    }
                    return Err(error).context("connect the member session stream");
                }
            }
        };

        let (writer, mut reader) = connection.into_parts();
        let mailbox = self.self_sender.clone();
        let reader_task = tokio::spawn(async move {
            while let Ok(Some(record)) = reader.receive_record().await {
                if let RpcOutputRecord::Response(response) = record {
                    let Some(mailbox) = mailbox.upgrade() else {
                        break;
                    };
                    if mailbox
                        .send(ActorMessage::MemberResponse(response))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        });
        self.members.insert(
            member.sender_id.clone(),
            MemberConnection {
                session_id: session_id.to_owned(),
                writer,
                reader_task,
            },
        );
        Ok(self
            .members
            .get_mut(&member.sender_id)
            .expect("inserted member connection"))
    }

    async fn send_member_session_request(
        &mut self,
        session_id: &str,
        member: &InboundMember,
        envelope: RpcRequestEnvelope,
    ) -> Result<()> {
        let first_attempt = {
            let connection = self.ensure_member_connection(session_id, member).await?;
            connection.writer.send_envelope(envelope.clone()).await
        };
        if first_attempt.is_ok() {
            return Ok(());
        }
        // Retry once over a fresh socket if the member connection had gone stale.
        self.members.remove(&member.sender_id);
        let connection = self.ensure_member_connection(session_id, member).await?;
        connection.writer.send_envelope(envelope).await
    }

    /// A full update queue can pause the coordinator before it handles a
    /// command. Keep consuming updates until the command write is confirmed.
    async fn send_session_request(&mut self, envelope: RpcRequestEnvelope) -> Result<()> {
        let session = self.coordinator.as_mut().context("no session is active")?;
        let send = session.send_envelope(envelope);
        let deadline = sleep(QUERY_TIMEOUT);
        tokio::pin!(send, deadline);
        loop {
            let session = self.coordinator.as_mut().context("no session is active")?;
            tokio::select! {
                biased;
                result = &mut send => return result,
                () = &mut deadline => {
                    bail!("timed out sending the session command; it may have reached the server");
                }
                update = session.next_update() => match update {
                    Some(update) => self.apply_update(update).await,
                    None => {
                        self.forget_coordinator();
                        bail!("the session stream closed");
                    }
                },
            }
        }
    }

    async fn ensure_session(&mut self) -> Result<String> {
        if self.coordinator.is_some()
            && let Some(session_id) = self.session_id.clone()
        {
            return Ok(session_id);
        }
        let stored_binding = match self.session_id.clone() {
            Some(session_id) => Some(session_id),
            None => {
                self.state
                    .binding_async(
                        self.key.instance.clone(),
                        self.key.chat_id.clone(),
                        self.key.thread().to_owned(),
                    )
                    .await?
            }
        };
        let session_id = match stored_binding {
            Some(session_id) => session_id,
            None => {
                let request_id = format!("im-session-{}", self.key.hash());
                let session_id = self
                    .peer
                    .create_session_with_request_id(&request_id)
                    .await
                    .context("create a session for this chat")?;
                self.state
                    .bind_async(
                        self.key.instance.clone(),
                        self.key.chat_id.clone(),
                        self.key.thread().to_owned(),
                        session_id.clone(),
                    )
                    .await?;
                session_id
            }
        };
        self.coordinator = Some(
            RemoteSessionCoordinator::spawn_recent(
                self.peer.clone(),
                session_id.clone(),
                None,
                RECENT_HISTORY_LIMIT,
            )
            .context("open the session stream")?,
        );
        self.session_id = Some(session_id.clone());
        self.session_ready = false;
        self.last_rejection = None;
        Ok(session_id)
    }

    /// The chat's session, ready for commands. If it does not exist any more,
    /// the chat moves to a new one. A session that exists but cannot be opened
    /// now stays the chat's session.
    async fn live_session(&mut self, event_id: &str) -> Result<String> {
        let session_id = self.ensure_session().await?;
        let ready = self.await_ready().await;
        if self.session_is_missing() {
            return self
                .new_session(event_id, "The previous session no longer exists. ")
                .await;
        }
        ready.map(|()| session_id)
    }

    fn session_is_missing(&self) -> bool {
        self.last_rejection
            .is_some_and(|error| error.code() == Some(RemoteServerHttpErrorCode::SessionNotFound))
    }

    /// Wait until the session socket accepts commands.
    async fn await_ready(&mut self) -> Result<()> {
        if self.session_ready {
            return Ok(());
        }
        let deadline = Instant::now() + QUERY_TIMEOUT;
        while !self.session_ready {
            if let Some(error) = self.last_rejection
                && self.session_is_missing()
            {
                return Err(unrecoverable_inbound(format!(
                    "the bound session no longer exists: {error}"
                )));
            }
            let polled = {
                let Some(session) = self.coordinator.as_mut() else {
                    bail!("no session is active");
                };
                tokio::select! {
                    update = session.next_update() => match update {
                        Some(update) => SessionPoll::Update(Box::new(update)),
                        None => SessionPoll::Closed,
                    },
                    _ = sleep_until(deadline) => SessionPoll::Timeout,
                }
            };
            match polled {
                SessionPoll::Update(update) => self.apply_update(*update).await,
                SessionPoll::Timeout => bail!("the session did not connect in time"),
                SessionPoll::Closed => {
                    self.forget_coordinator();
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
        member: Option<InboundMember>,
        intent: Option<MessageIntent>,
    ) -> Result<()> {
        let session_id = self.ensure_session().await?;
        let request = InboundRequest::new_for_member(
            session_id,
            RpcCommand::Prompt {
                id: Some(format!("im-{}", Uuid::new_v4())),
                message,
                images,
                streaming_behavior: None,
                intent,
            },
            member,
        );
        self.submit_prompt(event_id, request).await?;
        Ok(())
    }

    fn start_run(&mut self, prompt_id: &str, run_id: &str) {
        if let Some(previous) = self
            .run
            .take()
            .filter(|run| run.settled && (!run.finalized || !run.inflight.is_empty()))
        {
            self.settling_runs.insert(previous.id, previous);
        }
        self.busy = true;
        let edit_broken =
            !self.capabilities.edit.supported || !self.capabilities.addressing.post_returns_id;
        let id = self.next_run_id;
        self.next_run_id += 1;
        self.run = Some(RunState {
            id,
            origin: RunOrigin {
                prompt_id: prompt_id.to_owned(),
                run_id: run_id.to_owned(),
            },
            renderer: Renderer::new(&self.capabilities),
            messages: Vec::new(),
            sent: Vec::new(),
            inflight: HashSet::new(),
            edit_interval: render::edit_interval(&self.capabilities),
            last_edit: None,
            next_flush_at: None,
            edit_broken,
            settled: false,
            finalized: false,
            interim_body: None,
            last_typing: None,
        });
        // Multi-user group turns may settle silently (chitchat / `[[NO_REPLY]]`),
        // so defer typing and placeholders until real assistant activity starts.
        if self.group.is_none() {
            self.send_typing();
            if edit_broken && !self.channel.is_builtin() {
                self.post_text(render::PLACEHOLDER);
            }
        }
    }

    async fn query(&mut self, command: RpcCommand) -> Result<RpcResponse> {
        self.await_ready().await?;
        let Some(id) = command.id().map(str::to_owned) else {
            bail!("session queries need a correlation ID");
        };
        let request_id = format!("im-query-{id}");
        self.requests.insert(id.clone(), RequestKind::Query);
        if let Err(error) = self
            .send_session_request(RpcRequestEnvelope::new(request_id, command))
            .await
        {
            self.requests.remove(&id);
            self.responses.remove(&id);
            return Err(error).context("send the session query");
        }
        let deadline = Instant::now() + QUERY_TIMEOUT;
        loop {
            if let Some(response) = self.responses.remove(&id) {
                return Ok(response);
            }
            if !self.requests.contains_key(&id) {
                bail!("the session query was cancelled");
            }
            let polled = {
                let Some(session) = self.coordinator.as_mut() else {
                    self.requests.remove(&id);
                    self.responses.remove(&id);
                    bail!("the session stream closed");
                };
                tokio::select! {
                    update = session.next_update() => match update {
                        Some(update) => SessionPoll::Update(Box::new(update)),
                        None => SessionPoll::Closed,
                    },
                    _ = sleep_until(deadline) => SessionPoll::Timeout,
                }
            };
            match polled {
                SessionPoll::Update(update) => self.apply_update(*update).await,
                SessionPoll::Timeout => {
                    self.requests.remove(&id);
                    self.responses.remove(&id);
                    bail!("timed out waiting for the session");
                }
                SessionPoll::Closed => {
                    self.forget_coordinator();
                    bail!("the session stream closed");
                }
            }
        }
    }

    fn is_owner(&self, sender_id: &str) -> bool {
        let owner = format!("{}:{sender_id}", self.key.instance);
        self.owners.iter().any(|candidate| candidate == &owner)
    }

    fn dispatch(&mut self, action_id: String, record: BridgeRecord, purpose: PendingAction) {
        self.actions.insert(action_id.clone(), purpose);
        // A record that breaks the declared capabilities would only be
        // rejected by the adapter; fail it here through the same path.
        let rejected = crate::im::channel::validate_record(&record, &self.capabilities)
            .err()
            .map(|error| format!("{error:#}"));
        if let Some(reason) = &rejected {
            eprintln!(
                "vanora im: not sending an action to {}:{}: {reason}",
                self.key.instance, self.key.chat_id
            );
        }
        // Persist durable outbound actions immediately upon enqueue so queued
        // rate-limited messages survive a crash or restart before send.
        let persisted =
            if rejected.is_none() && is_durable_outbound(&record) && !self.outbound.is_closed() {
                match self
                    .state
                    .enqueue_outbox(&action_id, &self.key.instance, record.clone())
                {
                    Ok(committed) => Some(committed),
                    Err(error) => {
                        eprintln!("vanora im: enqueue outbox action {action_id}: {error:#}");
                        None
                    }
                }
            } else {
                None
            };
        let request = OutboundRequest {
            action_id: action_id.clone(),
            record,
            rejected,
            recovered: false,
            persisted,
            created_ms: crate::im::state::now_ms(),
            refusals: 0,
        };
        if self.outbound.send(request).is_err() {
            // No acknowledgement will arrive, so do not wait for one.
            eprintln!(
                "vanora im: the outbound worker for {} stopped",
                self.key.chat_id
            );
            self.actions.remove(&action_id);
            if let PendingAction::Post(PostPurpose::RunChunk { run: run_id, chunk }) = purpose
                && let Some(run) = self.run.as_mut().filter(|run| run.id == run_id)
            {
                run.inflight.remove(&chunk);
                run.edit_broken = true;
            }
        }
    }

    /// Queue an action persisted before a restart behind this chat's pacing.
    /// Its acknowledgement changes nothing here, so it is not tracked.
    fn recover(&mut self, record: BridgeRecord) {
        let Some(action_id) = record.action_id().map(str::to_owned) else {
            return;
        };
        let request = OutboundRequest {
            action_id: action_id.clone(),
            record,
            rejected: None,
            recovered: true,
            persisted: None,
            created_ms: crate::im::state::now_ms(),
            refusals: 0,
        };
        if self.outbound.send(request).is_ok() {
            self.actions.insert(action_id, PendingAction::Recovered);
        } else {
            eprintln!(
                "vanora im: the outbound worker for {} stopped",
                self.key.chat_id
            );
        }
    }

    fn dispatch_delete(&mut self, chat: &ChatRef, message_id: &str) {
        let action_id = format!("im-{}", Uuid::new_v4());
        let record = BridgeRecord::Delete(DeleteAction {
            id: action_id.clone(),
            chat: chat.clone(),
            message_id: message_id.to_owned(),
        });
        self.dispatch(action_id, record, PendingAction::Delete);
    }

    fn post_document(&mut self, document: Document, purpose: PostPurpose) {
        let chat = self.chat.clone();
        self.post_document_to(&chat, document, purpose);
    }

    fn post_document_to(&mut self, chat: &ChatRef, document: Document, purpose: PostPurpose) {
        let action_id = format!("im-{}", Uuid::new_v4());
        let record = BridgeRecord::Post(Box::new(PostAction {
            id: action_id.clone(),
            chat: chat.clone(),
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

    /// The images and file notes of one inbound message, read off the Tokio
    /// blocking pool so large attachment files never stall async workers.
    async fn attachment_content(&self, message: &MessageEvent) -> (Vec<Value>, Vec<String>) {
        if message.attachments.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let attachments = message.attachments.clone();
        let spool_dir = self.channel.spool_dir.clone();
        let max_bytes = match self.capabilities.inbound.attachments.max_bytes {
            0 => DEFAULT_MAX_IMAGE_BYTES,
            declared => declared,
        };
        tokio::task::spawn_blocking(move || {
            read_attachment_content(&attachments, &spool_dir, max_bytes)
        })
        .await
        .unwrap_or_default()
    }
}

fn read_attachment_content(
    attachments: &[Attachment],
    spool_dir: &Path,
    max_bytes: u64,
) -> (Vec<Value>, Vec<String>) {
    let mut images = Vec::new();
    let mut notes = Vec::new();
    let spool_root = spool_dir.canonicalize().ok();
    for attachment in attachments {
        let path = attachment
            .path
            .as_ref()
            .and_then(|path| spool_path(spool_root.as_deref(), path));
        if attachment.kind == AttachmentKind::Image && images.len() < MAX_INBOUND_IMAGES {
            match image_bytes(attachment, path.as_ref(), max_bytes) {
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

fn image_bytes(attachment: &Attachment, path: Option<&PathBuf>, max_bytes: u64) -> Option<Vec<u8>> {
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
fn spool_path(spool_root: Option<&Path>, path: &Path) -> Option<PathBuf> {
    let root = spool_root?;
    let candidate = path.canonicalize().ok()?;
    candidate.starts_with(root).then_some(candidate)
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
    use crate::im::channel::ChatKind;
    use crate::protocol::StreamingBehavior;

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
        // Two topics of one chat must not share a hash: they would otherwise
        // share one session.
        assert_ne!(dm.hash(), topic.hash());
    }

    fn edit_request(id: &str, message_id: &str, markdown: &str) -> OutboundRequest {
        OutboundRequest {
            action_id: id.to_owned(),
            record: BridgeRecord::Edit(Box::new(EditAction {
                id: id.to_owned(),
                chat: ChatRef {
                    id: "chat".to_owned(),
                    thread_id: None,
                    kind: ChatKind::Dm,
                    title: None,
                },
                message_id: message_id.to_owned(),
                document: Document {
                    markdown: markdown.to_owned(),
                    buttons: Vec::new(),
                    attachments: Vec::new(),
                },
                options: ActionOptions::default(),
            })),
            rejected: None,
            recovered: false,
            persisted: None,
            created_ms: crate::im::state::now_ms(),
            refusals: 0,
        }
    }

    fn post(id: &str, chat_id: &str) -> BridgeRecord {
        BridgeRecord::Post(Box::new(PostAction {
            id: id.to_owned(),
            chat: ChatRef {
                id: chat_id.to_owned(),
                thread_id: None,
                kind: ChatKind::Dm,
                title: None,
            },
            document: Document {
                markdown: "text".to_owned(),
                buttons: Vec::new(),
                attachments: Vec::new(),
            },
            reply_to: None,
            options: ActionOptions::default(),
        }))
    }

    fn entry(record: &BridgeRecord) -> OutboxEntry {
        OutboxEntry {
            action_id: record.action_id().expect("action id").to_owned(),
            payload: serde_json::to_string(record).expect("encode"),
            created_ms: crate::im::state::now_ms(),
        }
    }

    #[test]
    fn recovery_replays_only_the_latest_edit_of_each_message() {
        let older = edit_request("a1", "m1", "partial").record;
        let post = post("a2", "chat");
        let other = edit_request("a3", "m2", "other message").record;
        let newer = edit_request("a4", "m1", "complete").record;
        let garbled = OutboxEntry {
            action_id: "a5".to_owned(),
            payload: "not json".to_owned(),
            created_ms: 0,
        };
        let (replay, mut dropped) = recovery_plan(vec![
            entry(&older),
            entry(&post),
            entry(&other),
            entry(&newer),
            garbled,
        ]);
        let replayed: Vec<&str> = replay.iter().filter_map(BridgeRecord::action_id).collect();
        assert_eq!(replayed, ["a2", "a3", "a4"], "oldest to newest");
        dropped.sort();
        assert_eq!(dropped, ["a1", "a5"], "superseded and unreadable");
    }

    #[test]
    fn recovery_does_not_flood_a_chat_after_a_long_outage() {
        let mut outdated = entry(&post("outdated", "busy"));
        outdated.created_ms -= OUTBOUND_MAX_AGE_MS;
        let mut entries = vec![outdated, entry(&post("quiet", "other"))];
        entries.extend(
            (0..=MAX_WAITING_POSTS).map(|index| entry(&post(&format!("p{index}"), "busy"))),
        );
        let (replay, dropped) = recovery_plan(entries);
        assert_eq!(dropped, ["outdated", "p0"]);
        assert_eq!(replay.len(), MAX_WAITING_POSTS + 1);
        assert_eq!(replay[0].action_id(), Some("quiet"));
    }

    fn test_state() -> (tempfile::TempDir, Arc<State>) {
        let directory = tempfile::tempdir().expect("state directory");
        let state = State::open(&directory.path().join("state.sqlite")).expect("open state");
        (directory, Arc::new(state))
    }

    fn editable_capabilities() -> Capabilities {
        let mut capabilities = Capabilities::minimal(4096);
        capabilities.edit = crate::im::channel::EditCapability {
            supported: true,
            min_interval_ms: 0,
            max_age_ms: None,
            notifies: false,
        };
        capabilities
    }

    #[tokio::test]
    async fn failed_and_uncertain_inbound_requests_remain_pending_until_acknowledged() {
        let (directory, state) = test_state();
        let mut capabilities = editable_capabilities();
        capabilities
            .extensions
            .insert(crate::im::channel::sdk::DURABLE_INBOUND.into(), true.into());
        let (channel, _) = Channel::accepting(capabilities, directory.path().to_path_buf());
        let journal = crate::im::channel::sdk::InboundJournal::open(directory.path(), "test")
            .expect("open adapter journal");
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, mut outgoing) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "chat".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(Vec::new()),
                group: None,
                owner_dm_tokens: Arc::default(),
                state: state.clone(),
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );
        let command_id = "rpc-a".to_owned();
        let event_id = "event-a";
        journal
            .stage(event_id, &"original text")
            .expect("stage adapter event");
        let request = InboundRequest::new(
            "session-a".to_owned(),
            RpcCommand::Prompt {
                id: Some(command_id.clone()),
                message: "original text".to_owned(),
                images: Vec::new(),
                streaming_behavior: Some(StreamingBehavior::Steer),
                intent: None,
            },
        );
        state
            .stage_inbound(&actor.key, event_id, &request)
            .expect("stage delivery");
        let kind = RequestKind::Inbound {
            event_id: event_id.to_owned(),
            interaction_id: None,
            isolate_prompt: false,
        };

        actor.requests.insert(command_id.clone(), kind.clone());
        actor
            .on_response(RpcResponse::failure(
                Some(command_id.clone()),
                "prompt",
                "rejected",
            ))
            .await;
        assert!(outgoing.try_recv().is_ok(), "report the rejected delivery");
        assert!(!state.was_seen("test", event_id).expect("seen"));

        actor.requests.insert(command_id.clone(), kind.clone());
        actor
            .apply_update(RemoteSessionUpdate::RequestOutcomeUnknown {
                request_id: Some("idempotency-key".to_owned()),
                command_id: command_id.clone(),
                command: "prompt".to_owned(),
            })
            .await;
        assert!(outgoing.try_recv().is_ok(), "report the uncertain delivery");
        assert!(!state.was_seen("test", event_id).expect("seen"));
        assert_eq!(
            journal.pending::<String>().expect("pending adapter events"),
            ["original text"]
        );
        assert_eq!(
            state.pending_inbound("test", event_id).expect("load"),
            Some(request)
        );

        actor.requests.insert(command_id.clone(), kind);
        actor
            .on_response(RpcResponse::success(
                Some(command_id),
                "prompt",
                Some(serde_json::json!({"disposition": "steered"})),
            ))
            .await;
        assert!(state.was_seen("test", event_id).expect("seen"));
        assert_eq!(state.pending_inbound("test", event_id).expect("load"), None);
        assert!(
            journal
                .pending::<String>()
                .expect("pending adapter events")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_superseded_recovered_edit_leaves_the_outbox() {
        let (directory, state) = test_state();
        let (channel, records) =
            Channel::accepting(editable_capabilities(), directory.path().to_path_buf());
        let stale = edit_request("old", "m1", "stale");
        let fresh = edit_request("new", "m1", "fresh");
        for request in [&stale, &fresh] {
            state
                .record_outbox(&request.action_id, "test", request.record.clone())
                .await
                .expect("persist");
        }
        let (report, mut reports) = mpsc::unbounded_channel();
        let (outbound, receiver) = mpsc::unbounded_channel();
        tokio::spawn(run_outbound(
            Arc::new(channel),
            state.clone(),
            report.downgrade(),
            receiver,
        ));
        // Both are queued before the worker runs, so the older one is skipped.
        for mut request in [stale, fresh] {
            request.recovered = true;
            outbound.send(request).expect("queue");
        }
        for _ in 0..2 {
            let Some(ActorMessage::Sent { .. }) = reports.recv().await else {
                panic!("expected an outcome");
            };
        }
        assert!(
            state
                .pending_outbox("test")
                .await
                .expect("outbox")
                .is_empty(),
            "neither edit is replayed after another restart"
        );
        let sent = records.lock().expect("records").clone();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].action_id(), Some("new"));
    }

    /// Queue one recorded post per ID for an outbound worker of `channel`.
    async fn deliver_posts(
        channel: Channel,
        state: &Arc<State>,
        ids: &[&str],
    ) -> (
        mpsc::UnboundedSender<ActorMessage>,
        mpsc::UnboundedReceiver<ActorMessage>,
    ) {
        let (report, reports) = mpsc::unbounded_channel();
        let (outbound, receiver) = mpsc::unbounded_channel();
        for id in ids {
            let mut request = edit_request(id, "", "");
            request.record = post(id, "chat");
            request.recovered = true;
            state
                .record_outbox(id, "test", request.record.clone())
                .await
                .expect("persist");
            outbound.send(request).expect("queue");
        }
        tokio::spawn(run_outbound(
            Arc::new(channel),
            state.clone(),
            report.downgrade(),
            receiver,
        ));
        (report, reports)
    }

    #[tokio::test(start_paused = true)]
    async fn posts_wait_in_order_for_the_end_of_an_outage() {
        let (directory, state) = test_state();
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let online = connected.clone();
        let (channel, records) = Channel::failing(
            editable_capabilities(),
            directory.path().to_path_buf(),
            move |_| {
                (!online.load(std::sync::atomic::Ordering::Relaxed))
                    .then(|| Err(anyhow::anyhow!("not connected")))
            },
        );
        let (_report, mut reports) = deliver_posts(channel, &state, &["a1", "a2"]).await;
        sleep(Duration::from_secs(60 * 60)).await;
        assert_eq!(
            state.pending_outbox("test").await.expect("outbox").len(),
            2,
            "both posts are kept"
        );
        connected.store(true, std::sync::atomic::Ordering::Relaxed);
        for _ in 0..2 {
            let Some(ActorMessage::Sent { outcome, .. }) = reports.recv().await else {
                panic!("expected an outcome");
            };
            assert!(matches!(outcome, SendOutcome::Sent { .. }), "{outcome:?}");
        }
        let sent: Vec<_> = records
            .lock()
            .expect("records")
            .iter()
            .filter_map(|record| record.action_id().map(str::to_owned))
            .collect();
        assert_eq!(sent, ["a1", "a2"]);
        assert!(
            state
                .pending_outbox("test")
                .await
                .expect("outbox")
                .is_empty()
        );
    }

    /// A post that may have been published is not sent again, and one that the
    /// adapter keeps failing does not hold up the chat for good.
    #[tokio::test(start_paused = true)]
    async fn posts_in_doubt_or_refused_too_often_are_given_up() {
        let (directory, state) = test_state();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let log = attempts.clone();
        let (channel, _) = Channel::failing(
            editable_capabilities(),
            directory.path().to_path_buf(),
            move |record| {
                let id = record.action_id().expect("action id").to_owned();
                log.lock().expect("attempts").push(id.clone());
                match id.as_str() {
                    "doubtful" => Some(Err(anyhow::Error::new(OutcomeUnknown))),
                    "refused" => Some(Ok(ActionReply {
                        reply_to: id,
                        ok: false,
                        message_id: None,
                        error: Some(crate::im::channel::ActionError {
                            code: crate::im::channel::error_code::TRANSIENT.to_owned(),
                            message: "try again".to_owned(),
                            retry_after_ms: None,
                            permanent: false,
                        }),
                    })),
                    _ => None,
                }
            },
        );
        let (_report, mut reports) =
            deliver_posts(channel, &state, &["doubtful", "refused", "fine"]).await;
        let mut delivered = Vec::new();
        for _ in 0..3 {
            let Some(ActorMessage::Sent { outcome, .. }) = reports.recv().await else {
                panic!("expected an outcome");
            };
            delivered.push(matches!(outcome, SendOutcome::Sent { .. }));
        }
        assert_eq!(delivered, [false, false, true]);
        let attempts = attempts.lock().expect("attempts");
        let count = |id: &str| attempts.iter().filter(|attempt| *attempt == id).count();
        assert_eq!(count("doubtful"), 1);
        assert!(count("refused") > OUTBOUND_ATTEMPTS as usize);
        assert_eq!(count("fine"), 1);
    }

    #[tokio::test]
    async fn a_change_inside_the_edit_interval_is_sent_once_it_passes() {
        let (directory, state) = test_state();
        let mut capabilities = editable_capabilities();
        // Remove the adapter's own pacing: only the edit interval may hold
        // the flush back.
        capabilities.limits.post_per_sec = f64::INFINITY;
        capabilities.limits.edit_per_sec_per_message = f64::INFINITY;
        let gated = Channel::gated(capabilities, directory.path().to_path_buf());
        let (channel, records, started, release) =
            (gated.channel, gated.records, gated.started, gated.release);
        let channel = Arc::new(channel);
        let key = BindingKey::new(
            "test",
            &ChatRef {
                id: "chat".to_owned(),
                thread_id: None,
                kind: ChatKind::Dm,
                title: None,
            },
        );
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, outbound_receiver) = mpsc::unbounded_channel();
        tokio::spawn(run_outbound(
            channel.clone(),
            state.clone(),
            sender.downgrade(),
            outbound_receiver,
        ));
        let mut actor = BindingActor::new(
            ActorContext {
                key,
                owners: Arc::new(Vec::new()),
                group: None,
                owner_dm_tokens: Arc::default(),
                state,
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel,
            },
            receiver,
            outbound,
            sender.downgrade(),
        );
        let event = |mut value: Value| {
            value["promptId"] = Value::from("prompt-1");
            value["runId"] = Value::from("run-1");
            value
        };
        actor.start_run("prompt-1", "run-1");
        actor
            .on_event(&event(serde_json::json!({
                "type": "message_start",
                "message": { "role": "assistant" }
            })))
            .await;
        actor
            .on_event(&event(serde_json::json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "delta": "Hello" }
            })))
            .await;
        // The first chunk is posted at once; apply its acknowledgement.
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the first chunk enters the adapter");
        release.notify_one();
        let Some(ActorMessage::Sent { action_id, outcome }) = actor.receiver.recv().await else {
            panic!("expected the post's outcome");
        };
        actor.on_sent(&action_id, outcome).await;

        // A tool starts right after the post, inside the edit interval.
        actor
            .on_event(&event(serde_json::json!({
                "type": "tool_execution_start",
                "toolCallId": "t1",
                "toolName": "bash"
            })))
            .await;
        let interval = render::edit_interval(&actor.capabilities);
        // Push the paused clock past the edit interval's platform floor. The
        // flush timer alone must deliver the edit: no further event arrives.
        tokio::time::pause();
        tokio::spawn(actor.run());
        tokio::time::advance(interval + Duration::from_millis(1)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the edit enters the adapter without a further event");
        release.notify_one();
        tokio::task::yield_now().await;
        let records = records.lock().expect("records").clone();
        let edit = records
            .iter()
            .find_map(|record| match record {
                BridgeRecord::Edit(edit) => Some(edit),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no edit was flushed; saw {records:?}"));
        assert!(
            edit.document.markdown.contains("Hello") && edit.document.markdown.contains("bash"),
            "the flushed edit carries the text and the tool line: {}",
            edit.document.markdown
        );
    }

    #[tokio::test]
    async fn outbox_items_are_persisted_on_enqueue_before_delivery() {
        let (directory, state) = test_state();
        let (channel, _records) =
            Channel::accepting(editable_capabilities(), directory.path().to_path_buf());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, _outbound_rx) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "chat".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(Vec::new()),
                group: None,
                owner_dm_tokens: Arc::default(),
                state: state.clone(),
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );
        // Enqueue without running the outbound worker (simulating rate-limit backlog).
        actor.post_text("queued while rate limited");
        let pending = state.pending_outbox("test").await.expect("pending outbox");
        assert_eq!(
            pending.len(),
            1,
            "durable outbound posts must be persisted immediately upon enqueue"
        );
        let persisted: BridgeRecord =
            serde_json::from_str(&pending[0].payload).expect("decode the persisted post");
        assert!(matches!(persisted, BridgeRecord::Post(_)), "{persisted:?}");
        assert_eq!(persisted.action_id(), Some(pending[0].action_id.as_str()));
    }

    #[tokio::test]
    async fn graceful_shutdown_waits_for_an_inflight_post_to_finish() {
        let (directory, state) = test_state();
        let gated = Channel::gated(editable_capabilities(), directory.path().to_path_buf());
        let (channel, records, started, release) =
            (gated.channel, gated.records, gated.started, gated.release);
        let (sender, task) = spawn_worker(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "chat".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(vec!["test:owner".to_owned()]),
                group: None,
                owner_dm_tokens: Arc::default(),
                state: state.clone(),
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel: Arc::new(channel),
            },
            None,
            |_| false,
        );
        sender
            .send(ActorMessage::Inbound(Box::new(InboundRecord {
                channel: "test".into(),
                record: crate::im::channel::AdapterRecord::Message(Box::new(MessageEvent {
                    event_id: "ev-help".into(),
                    chat: ChatRef {
                        id: "chat".into(),
                        thread_id: None,
                        kind: ChatKind::Dm,
                        title: None,
                    },
                    sender: crate::im::channel::Sender {
                        id: "owner".into(),
                        name: None,
                        is_bot: false,
                        dm_chat: None,
                    },
                    message_id: None,
                    text: "/help".into(),
                    attachments: Vec::new(),
                    reply_to: None,
                    mention: true,
                    timestamp_ms: 0,
                    chat_capabilities: None,
                })),
            })))
            .expect("send /help");
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("post enters adapter");

        // Trigger graceful shutdown while the Post is still in flight. During
        // this pause the actor observes the closed mailbox; an implementation
        // that aborts the post would then record no delivery at all.
        drop(sender);
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("worker finishes after in-flight post replies")
            .expect("worker exits cleanly");
        assert_eq!(
            records.lock().expect("records").len(),
            1,
            "an in-flight post aborted by shutdown would record 0 deliveries"
        );
        assert!(
            state
                .pending_outbox("test")
                .await
                .expect("outbox")
                .is_empty(),
            "completed in-flight post is settled in the outbox"
        );
    }

    #[tokio::test]
    async fn unrecoverable_durable_inbound_errors_settle_poison_pills() {
        let (directory, state) = test_state();
        let mut capabilities = editable_capabilities();
        capabilities
            .extensions
            .insert(crate::im::channel::sdk::DURABLE_INBOUND.into(), true.into());
        let (channel, _) = Channel::accepting(capabilities, directory.path().to_path_buf());
        let journal = crate::im::channel::sdk::InboundJournal::open(directory.path(), "test")
            .expect("open adapter journal");
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, mut outgoing) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "chat".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(vec!["test:owner".to_owned()]),
                group: None,
                owner_dm_tokens: Arc::default(),
                state: state.clone(),
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );

        let make_msg = |event_id: &str| MessageEvent {
            event_id: event_id.into(),
            chat: ChatRef {
                id: "chat".into(),
                thread_id: None,
                kind: ChatKind::Dm,
                title: None,
            },
            sender: crate::im::channel::Sender {
                id: "owner".into(),
                name: None,
                is_bot: false,
                dm_chat: None,
            },
            message_id: None,
            text: "hello".into(),
            attachments: Vec::new(),
            reply_to: None,
            mention: true,
            timestamp_ms: 0,
            chat_capabilities: None,
        };

        // 1. Expired retry window must settle both bridge state and adapter journal.
        journal
            .stage("ev-expired", &"expired")
            .expect("stage journal");
        let mut expired = InboundRequest::new(
            "session-a".into(),
            RpcCommand::Prompt {
                id: Some("rpc-expired".into()),
                message: "hello".into(),
                images: Vec::new(),
                streaming_behavior: Some(StreamingBehavior::Steer),
                intent: None,
            },
        );
        expired.first_attempt_ms -= 20 * 60 * 1000;
        state
            .stage_inbound(&actor.key, "ev-expired", &expired)
            .expect("stage bridge");
        actor.on_message(make_msg("ev-expired")).await;
        assert!(outgoing.try_recv().is_ok(), "user is notified");
        assert!(state.was_seen("test", "ev-expired").expect("seen"));
        assert_eq!(
            state.pending_inbound("test", "ev-expired").expect("db"),
            None
        );
        assert!(journal.pending::<String>().expect("journal").is_empty());

        // 2. Staged request for an older session when the chat is now bound to
        //    another session must also be settled so it cannot loop forever.
        state
            .bind("test", "chat", "", "session-new")
            .expect("bind new session");
        journal.stage("ev-moved", &"moved").expect("stage journal");
        let moved = InboundRequest::new(
            "session-old".into(),
            RpcCommand::Prompt {
                id: Some("rpc-moved".into()),
                message: "hello".into(),
                images: Vec::new(),
                streaming_behavior: Some(StreamingBehavior::Steer),
                intent: None,
            },
        );
        state
            .stage_inbound(&actor.key, "ev-moved", &moved)
            .expect("stage bridge");
        actor.on_message(make_msg("ev-moved")).await;
        assert!(outgoing.try_recv().is_ok(), "user is notified");
        assert!(state.was_seen("test", "ev-moved").expect("seen"));
        assert_eq!(state.pending_inbound("test", "ev-moved").expect("db"), None);
        assert!(journal.pending::<String>().expect("journal").is_empty());
    }

    const TEST_PROMPT_ID: &str = "im-origin-prompt";

    fn stage_origin_prompt(actor: &mut BindingActor) -> String {
        let session_id = "session-a".to_owned();
        let request = InboundRequest::new(
            session_id.clone(),
            RpcCommand::Prompt {
                id: Some(TEST_PROMPT_ID.to_owned()),
                message: "test prompt".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            },
        );
        actor
            .state
            .stage_inbound(&actor.key, "origin-event", &request)
            .expect("stage origin prompt");
        actor.session_id = Some(session_id);
        crate::protocol::request_submission_ref(request.request_id.as_deref().unwrap())
    }

    #[tokio::test]
    async fn run_proof_and_run_id_fence_replies_across_resync_and_prompt_id_reuse() {
        use serde_json::json;

        let (directory, state) = test_state();
        let (channel, _) =
            Channel::accepting(editable_capabilities(), directory.path().to_path_buf());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, mut outgoing) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "chat".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(Vec::new()),
                group: None,
                owner_dm_tokens: Arc::default(),
                state,
                client: RemotePeer::new("http://127.0.0.1:9", "token").unwrap(),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );
        let reference = stage_origin_prompt(&mut actor);
        let start = |run_id, submission_ref| {
            json!({
                "type": "agent_start", "promptId": TEST_PROMPT_ID, "runId": run_id,
                "submissionRef": submission_ref,
            })
        };
        let delta = |run_id, text| {
            json!({
                "type": "message_update", "promptId": TEST_PROMPT_ID, "runId": run_id,
                "assistantMessageEvent": { "type": "text_delta", "delta": text },
            })
        };
        let settle = |run_id| {
            json!({
                "type": "session_settled", "promptId": TEST_PROMPT_ID, "runId": run_id,
            })
        };

        actor.on_event(&start("foreign", "not-this-chat")).await;
        assert!(
            outgoing.try_recv().is_err(),
            "a foreign run start must not post"
        );
        let active = SessionActiveRun {
            run_id: "first".to_owned(),
            prompt_id: Some(TEST_PROMPT_ID.to_owned()),
            submission_ref: Some(reference),
            turn: Some(1),
            events: vec![delta("first", "Hello")],
            truncated: false,
        };
        actor
            .restore_active_run(SessionActiveRun {
                submission_ref: Some("not-this-chat".to_owned()),
                ..active.clone()
            })
            .await;
        assert!(
            outgoing.try_recv().is_err(),
            "a snapshot for another submission ref must not attach"
        );
        // The snapshot cursor is already past agent_start. A freshly attached
        // actor still recognizes the run, and replacing the snapshot is idempotent.
        actor.restore_active_run(active.clone()).await;
        actor.restore_active_run(active).await;
        let post = outgoing.try_recv().expect("initial chunk");
        actor.on_event(&delta("foreign", "Don't leak this")).await;
        actor.on_event(&settle("foreign")).await;
        assert!(
            outgoing.try_recv().is_err(),
            "a foreign run's delta and settle must not post"
        );
        actor.on_event(&delta("first", " world")).await;
        actor.on_event(&settle("first")).await;

        // A new owned run can start before the previous streaming post is
        // acknowledged. The prior final edit must target its own message.
        actor.start_run("second-prompt", "second");
        actor
            .on_sent(
                &post.action_id,
                SendOutcome::Sent {
                    message_id: Some("first-message".to_owned()),
                },
            )
            .await;
        let edit = outgoing.try_recv().expect("pending final edit");
        let BridgeRecord::Edit(edit) = edit.record else {
            panic!("expected final edit");
        };
        assert_eq!(edit.message_id, "first-message");
        assert_eq!(edit.document.markdown, "Hello world");
    }

    #[tokio::test]
    async fn legacy_receipt_fences_run_events_even_when_it_arrives_after_settlement() {
        use serde_json::json;

        let (directory, state) = test_state();
        let (channel, _) =
            Channel::accepting(editable_capabilities(), directory.path().to_path_buf());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, mut outgoing) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".into(),
                    chat_id: "chat".into(),
                    thread_id: String::new(),
                },
                owners: Arc::new(Vec::new()),
                group: None,
                owner_dm_tokens: Arc::default(),
                state: state.clone(),
                client: RemotePeer::new("http://127.0.0.1:9", "token").unwrap(),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );
        actor.requests.insert(
            "legacy-prompt".into(),
            RequestKind::Inbound {
                event_id: "legacy-event".into(),
                interaction_id: None,
                isolate_prompt: false,
            },
        );
        for (run, text) in [("unrelated", "Must stay private"), ("mine", "My reply")] {
            actor
                .on_event(
                    &json!({"type": "message_update", "promptId": "legacy-prompt", "runId": run,
                "assistantMessageEvent": {"type": "text_delta", "delta": text}}),
                )
                .await;
            actor
                .on_event(
                    &json!({"type": "session_settled", "promptId": "legacy-prompt", "runId": run}),
                )
                .await;
        }
        assert!(actor.run.is_none());
        assert!(outgoing.try_recv().is_err());
        actor
            .on_response(RpcResponse::success(
                Some("legacy-prompt".into()),
                "prompt",
                Some(json!({"disposition": "started", "runId": "mine"})),
            ))
            .await;
        let post = outgoing.try_recv().expect("only our run is rendered");
        assert!(
            matches!(&post.record, BridgeRecord::Post(post) if post.document.markdown == "My reply")
        );
        assert!(outgoing.try_recv().is_err());
        assert!(state.was_seen("test", "legacy-event").unwrap());
    }

    #[tokio::test]
    async fn pending_interactions_reset_reuses_replayed_prompt_and_resolves_stale_prompt() {
        let (directory, state) = test_state();
        let mut capabilities = editable_capabilities();
        capabilities.buttons = crate::im::channel::ButtonsCapability {
            supported: true,
            max_rows: 3,
            max_per_row: 2,
            callback_data_max_bytes: 64,
        };
        let (channel, _) = Channel::accepting(capabilities, directory.path().to_path_buf());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, mut outgoing) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "chat".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(Vec::new()),
                group: None,
                owner_dm_tokens: Arc::default(),
                state,
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );

        let origin_ref = stage_origin_prompt(&mut actor);
        let kind_a = InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: serde_json::json!({ "command": "echo a" }),
            reason: Some("needs approval".to_owned()),
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
            once_only: false,
        };
        let kind_b = InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: serde_json::json!({ "command": "echo b" }),
            reason: Some("needs approval".to_owned()),
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
            once_only: false,
        };
        let req_a = InteractionRequestMessage {
            tool_call_id: None,
            message_type: crate::protocol::InteractionRequestType::Request,
            id: 101,
            kind: kind_a,
            deferred: false,
            submission_ref: Some(origin_ref.clone()),
        };
        let req_b = InteractionRequestMessage {
            tool_call_id: None,
            message_type: crate::protocol::InteractionRequestType::Request,
            id: 102,
            kind: kind_b,
            deferred: false,
            submission_ref: Some(origin_ref.clone()),
        };
        for submission_ref in [
            None,
            Some(crate::protocol::request_submission_ref(TEST_PROMPT_ID)),
            Some(crate::protocol::request_submission_ref(&origin_ref)),
        ] {
            actor
                .on_interaction_request(InteractionRequestMessage {
                    tool_call_id: None,
                    submission_ref,
                    ..req_a.clone()
                })
                .await;
            assert!(outgoing.try_recv().is_err());
        }
        actor.on_interaction_request(req_a.clone()).await;
        let first_post = outgoing.try_recv().expect("post for req_a");
        let token_a = match &first_post.record {
            BridgeRecord::Post(post) => post.document.buttons[0][0].value.clone(),
            other => panic!("expected post, got {other:?}"),
        };
        actor
            .on_sent(
                &first_post.action_id,
                SendOutcome::Sent {
                    message_id: Some("msg-101".to_owned()),
                },
            )
            .await;

        actor.on_interaction_request(req_b).await;
        let second_post = outgoing.try_recv().expect("post for req_b");
        actor
            .on_sent(
                &second_post.action_id,
                SendOutcome::Sent {
                    message_id: Some("msg-102".to_owned()),
                },
            )
            .await;

        // Reconnect: req_a is replayed, req_b resolved while disconnected.
        actor
            .apply_update(RemoteSessionUpdate::PendingInteractionsReset)
            .await;
        actor.on_interaction_request(req_a).await;
        assert!(
            outgoing.try_recv().is_err(),
            "replayed interaction must not post a duplicate prompt"
        );
        actor
            .apply_update(RemoteSessionUpdate::Connection(
                crate::remote::RemoteSessionConnectionStatus::Ready {
                    cursor: Some(1),
                    continuity: crate::remote::RemoteSessionContinuity::Recovered,
                },
            ))
            .await;

        assert!(
            actor.tokens.resolve(&token_a).is_some(),
            "replayed interaction must keep its original button token valid"
        );
        let edit_b = outgoing.try_recv().expect("edit resolving stale req_b");
        match edit_b.record {
            BridgeRecord::Edit(edit) => {
                assert_eq!(edit.message_id, "msg-102");
                assert!(edit.document.buttons.is_empty());
            }
            other => panic!("expected edit for resolved req_b, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn private_owner_approval_falls_back_without_group_numbers() {
        let (directory, state) = test_state();
        let mut capabilities = editable_capabilities();
        capabilities.buttons = crate::im::channel::ButtonsCapability {
            supported: true,
            max_rows: 3,
            max_per_row: 2,
            callback_data_max_bytes: 64,
        };
        let (channel, _) = Channel::accepting(capabilities, directory.path().to_path_buf());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, mut outgoing) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "group".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(Vec::new()),
                group: Some(
                    serde_json::from_value(serde_json::json!({
                        "channel": "test",
                        "chatId": "group",
                        "ownerDmChatId": "private-owner",
                    }))
                    .unwrap(),
                ),
                owner_dm_tokens: Arc::default(),
                state,
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );
        let origin_ref = stage_origin_prompt(&mut actor);
        let approval = InteractionRequestMessage {
            tool_call_id: None,
            message_type: crate::protocol::InteractionRequestType::Request,
            id: 301,
            kind: InteractionKind::PlanApproval {
                plan: "Private plan".to_owned(),
            },
            deferred: false,
            submission_ref: Some(origin_ref),
        };
        let mut post = || {
            let request = outgoing.try_recv().expect("queued post");
            match request.record {
                BridgeRecord::Post(post) => *post,
                other => panic!("expected a post, saw {other:?}"),
            }
        };
        let assert_private_fallback = |post: PostAction| {
            assert_eq!(post.chat.id, "private-owner");
            assert!(post.document.buttons.is_empty());
            assert!(!post.document.markdown.contains("/allow"));
        };
        actor.on_interaction_request(approval.clone()).await;
        let card = post();
        assert_eq!(card.chat.id, "private-owner");
        assert!(!card.document.buttons.is_empty());
        assert_eq!(post().chat.id, "group");
        actor.post_interaction_fallback(301);
        assert_private_fallback(post());

        actor.capabilities.buttons.supported = false;
        actor
            .on_interaction_request(InteractionRequestMessage {
                tool_call_id: None,
                id: 302,
                ..approval
            })
            .await;
        assert_private_fallback(post());
        let group = post();
        assert_eq!(group.chat.id, "group");
        assert!(!group.document.markdown.contains("Private plan"));
    }

    #[tokio::test]
    async fn interaction_resolved_while_post_in_flight_edits_once_message_id_arrives() {
        let (directory, state) = test_state();
        let (channel, _) =
            Channel::accepting(editable_capabilities(), directory.path().to_path_buf());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, mut outgoing) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "chat".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(Vec::new()),
                group: None,
                owner_dm_tokens: Arc::default(),
                state,
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );

        let origin_ref = stage_origin_prompt(&mut actor);
        let request = InteractionRequestMessage {
            tool_call_id: None,
            message_type: crate::protocol::InteractionRequestType::Request,
            id: 201,
            submission_ref: Some(origin_ref),
            kind: InteractionKind::Permission {
                tool_name: "bash".to_owned(),
                input: serde_json::json!({ "command": "ls" }),
                reason: Some("needs approval".to_owned()),
                prefix_rule: None,
                requested_by: None,
                owner_only: false,
                once_only: false,
            },
            deferred: false,
        };
        actor.on_interaction_request(request).await;
        let posted = outgoing.try_recv().expect("initial post");
        // Resolve before SendOutcome::Sent returns the platform message ID.
        actor.on_interaction_resolved(201).await;
        assert!(outgoing.try_recv().is_err());

        actor
            .on_sent(
                &posted.action_id,
                SendOutcome::Sent {
                    message_id: Some("msg-201".to_owned()),
                },
            )
            .await;
        let edit = outgoing
            .try_recv()
            .expect("deferred edit must fire once message_id arrives");
        match edit.record {
            BridgeRecord::Edit(edit) => {
                assert_eq!(edit.message_id, "msg-201");
                assert!(edit.document.buttons.is_empty(), "buttons are cleared");
            }
            other => panic!("expected edit, got {other:?}"),
        }
        assert!(
            outgoing.try_recv().is_err(),
            "a resolved interaction is edited exactly once"
        );
    }

    #[tokio::test]
    async fn captionless_image_is_forwarded_to_send_prompt() {
        let (directory, state) = test_state();
        let mut caps = editable_capabilities();
        caps.inbound.attachments.kinds = vec![crate::im::channel::AttachmentKind::Image];
        let (channel, _) = Channel::accepting(caps, directory.path().to_path_buf());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, mut outgoing) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "chat".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(vec!["test:owner".to_owned()]),
                group: None,
                owner_dm_tokens: Arc::default(),
                state,
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );
        let image_path = directory.path().join("photo.png");
        std::fs::write(
            &image_path,
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
        )
        .unwrap();
        let message = MessageEvent {
            event_id: "ev-img".into(),
            chat: ChatRef {
                id: "chat".into(),
                thread_id: None,
                kind: ChatKind::Dm,
                title: None,
            },
            sender: crate::im::channel::Sender {
                id: "owner".into(),
                name: None,
                is_bot: false,
                dm_chat: None,
            },
            message_id: None,
            text: "   ".into(),
            attachments: vec![crate::im::channel::Attachment {
                kind: crate::im::channel::AttachmentKind::Image,
                name: "photo.png".into(),
                mime: Some("image/png".into()),
                size: 8,
                path: Some(image_path),
                data: None,
            }],
            reply_to: None,
            mention: true,
            timestamp_ms: 0,
            chat_capabilities: None,
        };
        actor.on_message(message).await;
        // The dummy server at 127.0.0.1:9 is unreachable, but a captionless
        // image must still attempt send_prompt rather than being dropped as an
        // empty message.
        let notice = outgoing
            .try_recv()
            .expect("captionless image must attempt send_prompt");
        assert!(
            matches!(notice.record, BridgeRecord::Post(_)),
            "expected a post, got {:?}",
            notice.record
        );
    }

    #[tokio::test]
    async fn multi_chunk_interaction_targets_final_chunk_and_evicts_resolved_first() {
        let (directory, state) = test_state();
        let mut caps = editable_capabilities();
        caps.buttons = crate::im::channel::ButtonsCapability {
            supported: true,
            max_rows: 3,
            max_per_row: 2,
            callback_data_max_bytes: 64,
        };
        caps.text.max_len = 120;
        let (channel, _) = Channel::accepting(caps, directory.path().to_path_buf());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (outbound, mut outgoing) = mpsc::unbounded_channel();
        let mut actor = BindingActor::new(
            ActorContext {
                key: BindingKey {
                    instance: "test".to_owned(),
                    chat_id: "chat".to_owned(),
                    thread_id: String::new(),
                },
                owners: Arc::new(Vec::new()),
                group: None,
                owner_dm_tokens: Arc::default(),
                state,
                client: RemotePeer::new("http://127.0.0.1:9", "token").expect("peer"),
                channel: Arc::new(channel),
            },
            receiver,
            outbound,
            sender.downgrade(),
        );

        let origin_ref = stage_origin_prompt(&mut actor);
        let request = InteractionRequestMessage {
            tool_call_id: None,
            message_type: crate::protocol::InteractionRequestType::Request,
            id: 301,
            submission_ref: Some(origin_ref.clone()),
            kind: InteractionKind::Question {
                question: "A".repeat(180),
                choices: vec!["yes".to_owned(), "no".to_owned()],
                questions: Vec::new(),
                target: None,
            },
            deferred: false,
        };
        actor.on_interaction_request(request).await;
        let mut posts = Vec::new();
        while let Ok(post) = outgoing.try_recv() {
            posts.push(post);
        }
        assert!(
            posts.len() >= 2,
            "expected multi-chunk interaction, got {} chunk(s)",
            posts.len()
        );
        let last = posts.pop().expect("final chunk post");
        let last_buttons = match &last.record {
            BridgeRecord::Post(post) => &post.document.buttons,
            other => panic!("expected a post, got {other:?}"),
        };
        assert!(
            !last_buttons.is_empty(),
            "the final chunk carries the interaction buttons"
        );
        for post in &posts {
            let buttons = match &post.record {
                BridgeRecord::Post(post) => &post.document.buttons,
                other => panic!("expected a post, got {other:?}"),
            };
            assert!(buttons.is_empty(), "earlier chunks never carry buttons");
        }

        // Earlier chunks acknowledge first; resolving before the final chunk arrives must not edit them.
        for (index, post) in posts.iter().enumerate() {
            actor
                .on_sent(
                    &post.action_id,
                    SendOutcome::Sent {
                        message_id: Some(format!("msg-chunk-{index}")),
                    },
                )
                .await;
        }
        actor.on_interaction_resolved(301).await;
        assert!(
            outgoing.try_recv().is_err(),
            "earlier chunks must not be edited while final chunk is still in flight"
        );

        // Once the final chunk acknowledges, edit that final chunk and preserve prompt text.
        actor
            .on_sent(
                &last.action_id,
                SendOutcome::Sent {
                    message_id: Some("msg-chunk-final".to_owned()),
                },
            )
            .await;
        let edit = outgoing.try_recv().expect("final chunk edit");
        match edit.record {
            BridgeRecord::Edit(edit) => {
                assert_eq!(edit.message_id, "msg-chunk-final");
                assert!(edit.document.buttons.is_empty());
                assert!(
                    !edit.document.markdown.trim().is_empty()
                        && edit.document.markdown.trim() != "_resolved_",
                    "prompt body must be preserved: {}",
                    edit.document.markdown
                );
            }
            other => panic!("expected edit, got {other:?}"),
        }
    }
}
