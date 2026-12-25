//! Live session event publication, replay journal, and activity snapshots.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use crate::protocol::{
    RpcOutputRecord, SessionActiveBash, SessionActiveCompaction, SessionActiveRun,
    SessionBashSummary, SessionCompactionSummary, SessionRunSummary, SessionSettingChange,
    SessionStateChange,
};
use crate::runtime::{AgentEvent, AgentQueueStatus, ModelSpeed};
use anyhow::{Context, Result};
use serde_json::json;
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

use crate::service::{
    active_bash, active_run::ActiveRun, compaction_activity::CompactionUpdate,
    rpc_ledger::SessionRuntimeStore, session_worker::session_is_busy, sync::mutex_lock,
};

const EVENT_CAPACITY: usize = 256;
const EVENT_JOURNAL_CAPACITY: usize = 256;
const EVENT_JOURNAL_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const EVENT_JOURNAL_MAX_RECORD_BYTES: usize = 256 * 1024;
/// The largest event sent to connected clients: what a WebSocket message
/// holds, less room for the session envelope around the event.
const EVENT_LIVE_MAX_RECORD_BYTES: usize = crate::protocol::MAX_WEBSOCKET_MESSAGE_BYTES - 1024;

#[derive(Clone)]
pub(crate) struct SessionEventHub {
    pub(crate) events: broadcast::Sender<PublishedSessionEvent>,
    journal: Arc<Mutex<EventJournal>>,
    persistence: Option<SessionRuntimeStore>,
    participants: Arc<Mutex<Vec<crate::protocol::SessionParticipant>>>,
    pub(crate) side_questions: Arc<SideQuestionState>,
    /// A client asked the Core to name this conversation from its first
    /// message, as a terminal named the sessions it ran itself.
    pub(crate) automatic_title: Arc<std::sync::atomic::AtomicBool>,
    /// Changes whenever [`Self::activity`] does.
    activity_changes: watch::Sender<()>,
}

/// What side questions (`/btw`) are asked with, and the answers and automatic
/// title charges waiting to be recorded with the conversation.
///
/// A side question can be asked while a turn runs and owns the session, so
/// the worker keeps the last snapshot of the session's model, prompt, and
/// tools here, and records answers once the session is idle again. An
/// automatic title arrives beside the turn its message started, so its token
/// usage waits here the same way.
///
/// Both are recorded through the session itself rather than straight into
/// its file: a record the session's in-memory copy does not hold would look
/// like a change made by another Core at the next turn, and reload it.
#[derive(Default)]
pub(crate) struct SideQuestionState {
    source: Mutex<Option<Arc<crate::runtime::SideQuestionSource>>>,
    answers: Mutex<Vec<crate::runtime::SideAnswer>>,
    titles: Mutex<Vec<crate::runtime::PendingSessionTitleUsage>>,
    /// Wakes an idle worker to record what arrived while it waited.
    arrived: tokio::sync::Notify,
}

impl SideQuestionState {
    /// Keep an automatic title's token usage for the worker to record.
    pub(crate) fn push_title(&self, title: crate::runtime::PendingSessionTitleUsage) {
        mutex_lock(&self.titles).push(title);
        self.arrived.notify_one();
    }

    /// Resolves once a record arrived since the worker last waited.
    pub(crate) async fn arrived(&self) {
        self.arrived.notified().await;
    }

    pub(crate) fn set_source(&self, source: crate::runtime::SideQuestionSource) {
        *mutex_lock(&self.source) = Some(Arc::new(source));
    }

    pub(crate) fn source(&self) -> Option<Arc<crate::runtime::SideQuestionSource>> {
        mutex_lock(&self.source).clone()
    }

    pub(crate) fn push_answer(&self, answer: crate::runtime::SideAnswer) {
        mutex_lock(&self.answers).push(answer);
    }

    /// Answers not yet in the conversation, oldest first.
    pub(crate) fn unrecorded(&self) -> Vec<crate::runtime::SideAnswer> {
        mutex_lock(&self.answers).clone()
    }

    /// Record the waiting answers and title charges with an idle session.
    pub(crate) fn record(&self, agent: &mut crate::runtime::AgentSession) {
        for answer in std::mem::take(&mut *mutex_lock(&self.answers)) {
            if let Err(error) = agent.record_side_question(&answer) {
                log::warn!("vanora: could not record a side question: {error:#}");
            }
        }
        // A charge this session cannot take (it belongs to a conversation the
        // worker has since replaced, or another Core holds the writer) is
        // written to its own conversation when it is dropped.
        for title in std::mem::take(&mut *mutex_lock(&self.titles)) {
            let _ = title.record(agent);
        }
    }
}

/// One session event with an optional replay cursor.
#[derive(Clone)]
pub(crate) struct PublishedSessionEvent {
    /// Session-local cursor for replayable agent events. Interaction records
    /// use `None` because their active state is replayed from the pending set.
    pub(crate) cursor: Option<u64>,
    pub(crate) replayed: bool,
    /// The protocol record delivered to the subscriber.
    pub(crate) record: PublishedRecord,
}

/// The record of a [`PublishedSessionEvent`].
#[derive(Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum PublishedRecord {
    /// A runtime event shared by the journal, the active run, and every
    /// subscriber without being copied.
    Event(Arc<SharedEvent>),
    /// Interaction records, cursor controls, and replacement events.
    Record(RpcOutputRecord),
}

impl PublishedRecord {
    /// The event payload, when this record is a runtime event.
    pub(crate) fn event(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Event(event) => Some(event.value()),
            Self::Record(RpcOutputRecord::Event(event)) => Some(event),
            Self::Record(_) => None,
        }
    }

    pub(crate) fn into_output(self) -> RpcOutputRecord {
        match self {
            Self::Event(event) => RpcOutputRecord::Event(match Arc::try_unwrap(event) {
                Ok(event) => event.value,
                Err(shared) => shared.value.clone(),
            }),
            Self::Record(record) => record,
        }
    }
}

/// A runtime event serialized once, when it is published.
///
/// The journal needs the encoded size anyway, and every WebSocket subscriber
/// needs the encoding: keeping it lets each socket write only its own envelope
/// fields around the stored JSON instead of reserializing the event.
pub(crate) struct SharedEvent {
    value: serde_json::Value,
    json: String,
}

impl SharedEvent {
    pub(crate) fn new(value: serde_json::Value) -> serde_json::Result<Self> {
        let json = serde_json::to_string(&value)?;
        Ok(Self { value, json })
    }

    pub(crate) fn value(&self) -> &serde_json::Value {
        &self.value
    }

    /// The compact JSON encoding of [`SharedEvent::value`].
    pub(crate) fn json(&self) -> &str {
        &self.json
    }
}

#[derive(Default)]
struct EventJournal {
    cursor: u64,
    bytes: usize,
    events: VecDeque<JournaledEvent>,
    active_run: Option<ActiveRun>,
    live_context: Option<(u64, u64)>,
    last_run: Option<SessionRunSummary>,
    active_bash: Option<SessionActiveBash>,
    last_bash: Option<SessionBashSummary>,
    active_compaction: Option<SessionActiveCompaction>,
    last_compaction: Option<SessionCompactionSummary>,
    pending_counts: (usize, usize),
    model_speed: ModelSpeed,
    permission_preset: Option<crate::protocol::PermissionPreset>,
    permission: Option<crate::protocol::PermissionSettings>,
}

pub(in crate::service) enum ActivityUpdate<'a> {
    Unchanged,
    PromptEvent(&'a AgentEvent),
    PromptSettled(SessionRunSummary),
    BashStarted(SessionActiveBash),
    BashOutput(&'a str),
    BashSettled(SessionBashSummary),
    Compaction(CompactionUpdate),
    QueueChanged(usize, usize),
}

pub(crate) struct SessionActivitySnapshot {
    pub(crate) cursor: u64,
    pub(crate) model_speed: ModelSpeed,
    pub(crate) permission_preset: Option<crate::protocol::PermissionPreset>,
    pub(crate) permission: Option<crate::protocol::PermissionSettings>,
    pub(crate) active_run: Option<SessionActiveRun>,
    pub(crate) live_context: Option<(u64, u64)>,
    pub(crate) last_run: Option<SessionRunSummary>,
    pub(crate) active_bash: Option<SessionActiveBash>,
    pub(crate) last_bash: Option<SessionBashSummary>,
    pub(crate) active_compaction: Option<SessionActiveCompaction>,
    pub(crate) last_compaction: Option<SessionCompactionSummary>,
}

struct JournaledEvent {
    cursor: u64,
    bytes: usize,
    event: Arc<SharedEvent>,
}

pub(super) struct EventJournalSnapshot {
    pub(super) receiver: broadcast::Receiver<PublishedSessionEvent>,
    pub(super) events: VecDeque<PublishedSessionEvent>,
    pub(super) cursor: u64,
    pub(super) gap: bool,
    /// For a subscriber without a cursor, the run in progress at `cursor`.
    pub(super) active_run: Vec<Arc<SharedEvent>>,
}

impl SessionEventHub {
    pub(crate) fn new(
        persistence: Option<SessionRuntimeStore>,
        initial_model_speed: ModelSpeed,
        initial_permission_preset: Option<crate::protocol::PermissionPreset>,
        initial_permission: Option<crate::protocol::PermissionSettings>,
    ) -> Result<Self> {
        let last_run = match &persistence {
            Some(persistence) => persistence
                .store
                .recover_session_run(persistence.session_id)?,
            None => None,
        };
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        Ok(Self {
            events,
            journal: Arc::new(Mutex::new(EventJournal {
                cursor: Uuid::new_v4().as_u128() as u64 & ((1_u64 << 52) - 1),
                last_run,
                model_speed: initial_model_speed,
                permission_preset: initial_permission_preset,
                permission: initial_permission,
                ..EventJournal::default()
            })),
            persistence,
            participants: Arc::new(Mutex::new(Vec::new())),
            side_questions: Arc::default(),
            automatic_title: Arc::default(),
            activity_changes: watch::Sender::default(),
        })
    }

    /// Report changes of [`Self::activity`] through `changes`, which the hubs
    /// of several sessions can share.
    pub(crate) fn with_activity_changes(mut self, changes: watch::Sender<()>) -> Self {
        self.activity_changes = changes;
        self
    }

    /// Whether the session runs, and how many messages wait.
    pub(crate) fn activity(&self) -> (bool, usize) {
        let journal = mutex_lock(&self.journal);
        let (steering, follow_up) = journal.pending_counts;
        (
            journal.active_run.is_some(),
            steering.saturating_add(follow_up),
        )
    }

    pub(crate) fn participants(&self) -> Vec<crate::protocol::SessionParticipant> {
        mutex_lock(&self.participants).clone()
    }

    pub(crate) fn set_participants(&self, participants: Vec<crate::protocol::SessionParticipant>) {
        *mutex_lock(&self.participants) = participants;
    }

    pub(crate) fn publish(&self, record: RpcOutputRecord) -> Result<()> {
        self.publish_with_activity(record, ActivityUpdate::Unchanged)
    }

    /// Broadcast an ephemeral live event (such as presence roster changes)
    /// without advancing the replayable cursor or storing stale snapshots in
    /// the reconnect journal.
    pub(crate) fn publish_ephemeral(&self, event: serde_json::Value) {
        let _ = self.events.send(PublishedSessionEvent {
            cursor: None,
            replayed: false,
            record: PublishedRecord::Record(RpcOutputRecord::Event(event)),
        });
    }

    pub(in crate::service) fn publish_with_activity(
        &self,
        record: RpcOutputRecord,
        update: ActivityUpdate<'_>,
    ) -> Result<()> {
        let event = match record {
            RpcOutputRecord::Event(event) => event,
            record => {
                let _ = self.events.send(PublishedSessionEvent {
                    cursor: None,
                    replayed: false,
                    record: PublishedRecord::Record(record),
                });
                return Ok(());
            }
        };
        // The encoding measures the event for the reconnect limits and is then
        // shared with every subscriber, so each event is serialized once.
        let event = Arc::new(SharedEvent::new(event).context("serialize server event")?);
        let record_size = event.json().len();
        let changes_activity = matches!(
            update,
            ActivityUpdate::PromptSettled(_) | ActivityUpdate::QueueChanged(..)
        );
        {
            let mut journal = mutex_lock(&self.journal);
            journal.cursor = journal
                .cursor
                .checked_add(1)
                .context("server event cursor exhausted")?;
            let cursor = journal.cursor;
            if event
                .value()
                .get("type")
                .and_then(serde_json::Value::as_str)
                == Some("session_model_changed")
            {
                journal.model_speed = ModelSpeed::from_fast(
                    event.value()["model"]["modelSpeed"].as_str() == Some("fast"),
                );
                journal.live_context = None;
            }
            match update {
                ActivityUpdate::Unchanged => {}
                ActivityUpdate::PromptEvent(runtime_event) => {
                    if let AgentEvent::ContextUsage {
                        tokens,
                        context_window,
                    } = runtime_event
                    {
                        journal.live_context =
                            (*context_window > 0).then_some((*tokens, *context_window));
                    }
                    if let Some(run) = journal.active_run.as_mut() {
                        run.observe(runtime_event, &event, record_size);
                    }
                }
                ActivityUpdate::PromptSettled(run) => {
                    journal.live_context = None;
                    journal.active_run = None;
                    journal.active_compaction = None;
                    journal.last_run = Some(run);
                }
                ActivityUpdate::BashStarted(active) => journal.active_bash = Some(active),
                ActivityUpdate::BashOutput(delta) => {
                    if let Some(active) = journal.active_bash.as_mut() {
                        active_bash::append_output(active, delta);
                    }
                }
                ActivityUpdate::BashSettled(summary) => {
                    journal.active_bash = None;
                    journal.last_bash = Some(summary);
                }
                ActivityUpdate::Compaction(CompactionUpdate::Started(active)) => {
                    journal.live_context = None;
                    journal.active_compaction = Some(active);
                }
                ActivityUpdate::Compaction(CompactionUpdate::Finished(summary)) => {
                    journal.active_compaction = None;
                    journal.last_compaction = Some(summary);
                }
                ActivityUpdate::QueueChanged(steering, follow_up) => {
                    journal.pending_counts = (steering, follow_up);
                }
            }
            // The journal keeps only events small enough to replay, so a
            // client that reconnects across a larger one reloads instead.
            // Connected clients still receive it: `agent_end` carries every
            // message of the run, and a client waiting for it (a JSON or RPC
            // run) must not lose it to the journal's limit.
            if record_size <= EVENT_JOURNAL_MAX_RECORD_BYTES {
                while journal.events.len() >= EVENT_JOURNAL_CAPACITY
                    || journal.bytes + record_size > EVENT_JOURNAL_MAX_BYTES
                {
                    let Some(expired) = journal.events.pop_front() else {
                        break;
                    };
                    journal.bytes = journal.bytes.saturating_sub(expired.bytes);
                }
                journal.bytes += record_size;
                journal.events.push_back(JournaledEvent {
                    cursor,
                    bytes: record_size,
                    event: Arc::clone(&event),
                });
            }
            // Only an event no WebSocket message can carry is replaced.
            let published_record = if record_size <= EVENT_LIVE_MAX_RECORD_BYTES {
                PublishedRecord::Event(event)
            } else {
                PublishedRecord::Record(RpcOutputRecord::Event(
                    json!({ "type": "server_resync_required" }),
                ))
            };
            // Sending while the journal is locked keeps journal order and
            // broadcast order identical for subscribers that replay.
            let _ = self.events.send(PublishedSessionEvent {
                cursor: Some(cursor),
                replayed: false,
                record: published_record,
            });
        }
        if changes_activity {
            self.activity_changes.send_replace(());
        }
        Ok(())
    }

    /// Record a new run. The durable marker is written on the RPC store
    /// thread, so the fsync stalls neither the async workers nor, while slow
    /// blocking work holds Tokio's blocking pool, this session's controls.
    pub(crate) async fn begin_run(
        &self,
        run_id: &str,
        prompt_id: Option<&str>,
        submission_ref: Option<&str>,
    ) -> Result<()> {
        if let Some(persistence) = self.persistence.clone() {
            let persisted_run_id = run_id.to_owned();
            crate::service::store_thread::run(move || {
                persistence
                    .store
                    .begin_session_run(persistence.session_id, &persisted_run_id)
            })
            .await
            .context("run start persistence")??;
        }
        mutex_lock(&self.journal).active_run =
            Some(ActiveRun::new(run_id, prompt_id, submission_ref));
        self.activity_changes.send_replace(());
        Ok(())
    }

    pub(crate) async fn settle_run(
        &self,
        summary: SessionRunSummary,
        prompt_id: Option<String>,
        success: bool,
        error: Option<String>,
        automatic: bool,
    ) -> Result<()> {
        let persisted = match self.persistence.clone() {
            Some(persistence) => {
                let (run_id, outcome) = (summary.run_id.clone(), summary.outcome);
                crate::service::store_thread::run(move || {
                    persistence
                        .store
                        .complete_session_run(persistence.session_id, &run_id, outcome)
                })
                .await
                .context("run outcome persistence")
                .and_then(|completed| completed)
            }
            None => Ok(()),
        };
        if let Err(error) = persisted {
            // The live worker still knows its outcome. A later recovery
            // sees the unfinished marker if this write did not commit.
            eprintln!(
                "vanora: save outcome of prompt run {}: {error:#}",
                summary.run_id
            );
        }
        let mut event = json!({
            "type": "session_settled",
            "promptId": prompt_id,
            "runId": summary.run_id,
            "outcome": summary.outcome,
            "success": success,
            "error": error,
        });
        if automatic {
            event["automatic"] = json!(true);
        }
        if summary.silent {
            event["silent"] = json!(true);
        }
        self.publish_with_activity(
            RpcOutputRecord::Event(event),
            ActivityUpdate::PromptSettled(summary),
        )
    }

    pub(crate) fn begin_bash(&self, active: SessionActiveBash) -> Result<()> {
        let mut event = serde_json::to_value(&active).context("serialize Bash start")?;
        event["type"] = json!("bash_execution_start");
        self.publish_with_activity(
            RpcOutputRecord::Event(event),
            ActivityUpdate::BashStarted(active),
        )
    }

    pub(crate) fn settle_bash(&self, summary: SessionBashSummary) -> Result<()> {
        let mut event = serde_json::to_value(&summary).context("serialize Bash summary")?;
        event["type"] = json!("bash_execution_end");
        self.publish_with_activity(
            RpcOutputRecord::Event(event),
            ActivityUpdate::BashSettled(summary),
        )
    }

    pub(crate) fn is_bash_running(&self) -> bool {
        mutex_lock(&self.journal).active_bash.is_some()
    }

    pub(crate) fn is_compacting(&self) -> bool {
        mutex_lock(&self.journal).active_compaction.is_some()
    }

    pub(crate) fn publish_setting(&self, change: SessionSettingChange) {
        self.publish_state_change(
            SessionStateChange::Settings { change },
            ActivityUpdate::Unchanged,
        );
    }

    pub(crate) fn publish_image_auto_resize(&self, enabled: bool) {
        self.publish_state_change(
            SessionStateChange::ImageAutoResize { enabled },
            ActivityUpdate::Unchanged,
        );
    }

    pub(crate) fn publish_queue_state(&self, queue: AgentQueueStatus) {
        let (steering, follow_up) = (queue.steering_count, queue.follow_up_count);
        let is_busy = {
            let journal = mutex_lock(&self.journal);
            if journal.pending_counts == (steering, follow_up) {
                return;
            }
            session_is_busy(
                queue,
                journal.active_bash.is_some(),
                journal.active_compaction.is_some(),
            )
        };
        // The worker serializes queue observations. Record the counts beside
        // the event cursor so each subsequent snapshot can fence the update.
        self.publish_state_change(
            SessionStateChange::Queue {
                steering_count: steering,
                follow_up_count: follow_up,
                is_busy,
            },
            ActivityUpdate::QueueChanged(steering, follow_up),
        );
    }

    fn publish_state_change(&self, change: SessionStateChange, activity: ActivityUpdate<'_>) {
        let result = serde_json::to_value(change)
            .context("serialize session state change")
            .and_then(|event| self.publish_with_activity(RpcOutputRecord::Event(event), activity));
        if let Err(error) = result {
            eprintln!("vanora: publish session state change: {error:#}");
        }
    }

    pub(crate) fn model_speed(&self) -> ModelSpeed {
        mutex_lock(&self.journal).model_speed
    }

    pub(crate) fn set_model_speed(&self, model_speed: ModelSpeed) {
        mutex_lock(&self.journal).model_speed = model_speed;
    }

    pub(crate) fn set_permissions(
        &self,
        preset: crate::protocol::PermissionPreset,
        permission: crate::protocol::PermissionSettings,
    ) {
        let mut journal = mutex_lock(&self.journal);
        journal.permission_preset = Some(preset);
        journal.permission = Some(permission);
    }

    pub(crate) fn permissions(
        &self,
    ) -> (
        Option<crate::protocol::PermissionPreset>,
        Option<crate::protocol::PermissionSettings>,
    ) {
        let journal = mutex_lock(&self.journal);
        (journal.permission_preset, journal.permission)
    }

    pub(crate) fn is_read_only(&self) -> bool {
        let journal = mutex_lock(&self.journal);
        journal.permission_preset == Some(crate::protocol::PermissionPreset::ReadOnly)
            || journal
                .permission
                .is_some_and(|p| p.sandbox_mode == crate::protocol::SandboxMode::ReadOnly)
    }

    pub(crate) fn snapshot_activity(&self) -> SessionActivitySnapshot {
        let journal = mutex_lock(&self.journal);
        SessionActivitySnapshot {
            cursor: journal.cursor,
            model_speed: journal.model_speed,
            permission_preset: journal.permission_preset,
            permission: journal.permission,
            active_run: journal.active_run.as_ref().map(ActiveRun::snapshot),
            live_context: journal.live_context,
            last_run: journal.last_run.clone(),
            active_bash: journal.active_bash.clone(),
            last_bash: journal.last_bash.clone(),
            active_compaction: journal.active_compaction.clone(),
            last_compaction: journal.last_compaction.clone(),
        }
    }

    pub(super) fn snapshot(&self, after: Option<u64>) -> EventJournalSnapshot {
        let journal = mutex_lock(&self.journal);
        // The sender serializes journal append and broadcast while holding the
        // same lock. Subscribing before releasing it makes the replay/live
        // boundary gap-free.
        let receiver = self.events.subscribe();
        let cursor = journal.cursor;
        // A subscriber that has seen nothing yet joins a run in progress with
        // the output it missed, read under the same lock as the cursor.
        let active_run = match (after, journal.active_run.as_ref()) {
            (None, Some(run)) => run.replay(),
            _ => Vec::new(),
        };
        let after = after.unwrap_or(cursor);
        let mut gap = after > cursor;
        let mut expected = after.checked_add(1);
        let mut events = VecDeque::new();
        if !gap && after < cursor {
            for event in journal.events.iter().filter(|event| event.cursor > after) {
                if expected != Some(event.cursor) {
                    gap = true;
                    break;
                }
                events.push_back(PublishedSessionEvent {
                    cursor: Some(event.cursor),
                    replayed: true,
                    record: PublishedRecord::Event(Arc::clone(&event.event)),
                });
                expected = event.cursor.checked_add(1);
            }
            if expected != cursor.checked_add(1) {
                gap = true;
            }
        }
        if gap {
            events.clear();
        }
        EventJournalSnapshot {
            receiver,
            events,
            cursor,
            gap,
            active_run,
        }
    }
}

pub(super) fn cursor_control_event(cursor: u64, event_type: &'static str) -> PublishedSessionEvent {
    PublishedSessionEvent {
        cursor: Some(cursor),
        replayed: false,
        record: PublishedRecord::Record(RpcOutputRecord::Event(json!({ "type": event_type }))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_event_too_large_to_replay_still_reaches_connected_clients() {
        // `agent_end` carries every message of a run, so a run with a few file
        // reads or an image outgrows the replay journal. A JSON or RPC client
        // waiting for it must still receive it.
        let hub = SessionEventHub::new(None, ModelSpeed::Standard, None, None).expect("event hub");
        let before = hub.snapshot_activity().cursor;
        let mut connected = hub.events.subscribe();
        let text = "x".repeat(EVENT_JOURNAL_MAX_RECORD_BYTES);
        hub.publish(RpcOutputRecord::Event(
            json!({ "type": "agent_end", "text": text }),
        ))
        .expect("publish a large event");

        let received = connected.recv().await.expect("the large event");
        let PublishedRecord::Event(event) = received.record else {
            panic!("the large event was replaced");
        };
        assert_eq!(event.value()["text"], text.as_str());
        // A client that reconnects across it reloads, since the journal
        // cannot replay it.
        assert!(hub.snapshot(Some(before)).gap);
    }

    #[tokio::test]
    async fn settle_run_tags_automatic_background_and_goal_runs() {
        let hub = SessionEventHub::new(None, ModelSpeed::Standard, None, None).expect("event hub");
        let mut rx = hub.events.subscribe();

        hub.begin_run("run-user", Some("p-1"), None)
            .await
            .expect("begin user run");
        hub.settle_run(
            SessionRunSummary {
                run_id: "run-user".to_owned(),
                outcome: crate::protocol::SessionRunOutcome::Completed,
                silent: false,
            },
            Some("p-1".to_owned()),
            true,
            None,
            false,
        )
        .await
        .expect("settle user run");
        let user_event = rx.recv().await.expect("user settled event");
        let PublishedRecord::Event(user_shared) = user_event.record else {
            panic!("expected journaled event");
        };
        let user_json: serde_json::Value =
            serde_json::from_str(user_shared.json()).expect("parse user settled json");
        assert_eq!(user_json["type"], "session_settled");
        assert!(
            user_json.get("automatic").is_none(),
            "foreground user run must omit automatic flag: {user_json}"
        );

        hub.begin_run("run-bg", None, None)
            .await
            .expect("begin background run");
        hub.settle_run(
            SessionRunSummary {
                run_id: "run-bg".to_owned(),
                outcome: crate::protocol::SessionRunOutcome::Completed,
                silent: false,
            },
            None,
            true,
            None,
            true,
        )
        .await
        .expect("settle background run");
        let bg_event = rx.recv().await.expect("background settled event");
        let PublishedRecord::Event(bg_shared) = bg_event.record else {
            panic!("expected journaled event");
        };
        let bg_json: serde_json::Value =
            serde_json::from_str(bg_shared.json()).expect("parse bg settled json");
        assert_eq!(bg_json["type"], "session_settled");
        assert_eq!(bg_json["automatic"], serde_json::json!(true));
    }
}
