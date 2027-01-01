//! In-memory steering and follow-up queues for an agent session.

use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, sleep_until};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::runtime::model::{self, ImageContent, RawImageContent};
use crate::runtime::plugins;
use crate::runtime::prompt_templates::PromptTemplates;
use crate::runtime::skills::SkillCatalog;
use crate::runtime::{
    AgentQueueSnapshot, AgentQueueStatus, CancellationToken, ClearedQueue, ModelImageResizeOptions,
    PromptBehavior, PromptDisposition, QueueMode, QueuedInputDisposition, SessionDefaults,
};

/// A duration in the words a check-in reports: `12s`, `3m 05s`, `1h 02m`.
fn format_duration_ms(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3_600, (seconds % 3_600) / 60)
    }
}

/// What a mid-run check-in reports: the estimate it was scheduled from,
/// when the command started, and how to read the output produced since.
pub struct ProcessCheck {
    pub(crate) expected_ms: u64,
    pub(crate) started_at_ms: u64,
    pub(crate) progress: Box<dyn Fn() -> (String, bool) + Send>,
}

/// How many consecutive check-ins a session may answer with a bare
/// rearm before the scheduler stops offering them and waits for the
/// completion it reports regardless.
pub(crate) const MAX_IDLE_REARMS: u32 = 2;

#[derive(Default)]
struct PendingQueue {
    run: QueueRunState,
    steering: VecDeque<Arc<EnqueuedInput>>,
    follow_up: VecDeque<Arc<EnqueuedInput>>,
    background_input: VecDeque<BackgroundInput>,
    background_generation: Option<u64>,
    background_tasks: usize,
    process_checks: HashMap<String, watch::Sender<Option<Instant>>>,
    /// Consecutive check-ins of one background session that the model answered
    /// by rearming alone. A run of idle rearms means nobody is acting on the
    /// progress notices, so the scheduler stops sending them and waits for
    /// the completion it reports anyway.
    idle_rearms: HashMap<String, u32>,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
    cancellation: Option<CancellationToken>,
    enqueue_order: u64,
    drain_suspended: bool,
}

impl PendingQueue {
    fn discard_process_check(&mut self, id: &str) {
        self.background_input.retain(|input| {
            !matches!(input, BackgroundInput::ProcessCheckIn { session_id, .. } if session_id == id)
        });
    }

    // An addressed completion requires its own run, even if an unrelated
    // prompt is already consuming ordinary steering and follow-ups.
    fn has_steerable_background(&self) -> bool {
        self.background_input.iter().any(BackgroundInput::can_steer)
    }

    fn has_ready_input(&self) -> bool {
        !self.drain_suspended
            && (!self.steering.is_empty()
                || !self.follow_up.is_empty()
                || self.has_steerable_background())
    }

    fn push(&mut self, behavior: PromptBehavior, input: QueuedInput) {
        self.enqueue_order += 1;
        let order = self.enqueue_order;
        self.inputs_mut(behavior)
            .push_back(Arc::new(EnqueuedInput { order, input }));
    }

    fn inputs(&self, behavior: PromptBehavior) -> &VecDeque<Arc<EnqueuedInput>> {
        match behavior {
            PromptBehavior::Steer => &self.steering,
            PromptBehavior::FollowUp => &self.follow_up,
        }
    }

    fn inputs_mut(&mut self, behavior: PromptBehavior) -> &mut VecDeque<Arc<EnqueuedInput>> {
        match behavior {
            PromptBehavior::Steer => &mut self.steering,
            PromptBehavior::FollowUp => &mut self.follow_up,
        }
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) enum QueueRunState {
    #[default]
    Idle,
    PreparingPrompt,
    Prompt,
    SettlingPrompt,
    Compaction,
}

impl QueueRunState {
    pub(crate) fn accepts_queued_prompt(self) -> bool {
        matches!(
            self,
            Self::PreparingPrompt | Self::Prompt | Self::Compaction
        )
    }
}

struct QueueController {
    state: Mutex<PendingQueue>,
    updates: watch::Sender<AgentQueueSnapshot>,
    background_ready: Notify,
    background_runtime: OnceLock<tokio::runtime::Handle>,
    prompt_resources: Mutex<PromptResources>,
    plugins: Mutex<Option<Arc<plugins::PluginManager>>>,
    plugin_context: Mutex<Option<PluginCommandContext>>,
}

#[derive(Clone)]
pub(crate) struct PluginCommandContext {
    plugins: Arc<plugins::PluginManager>,
    cwd: PathBuf,
    session_id: String,
    actions: Option<Arc<plugins::PluginActions>>,
}

#[derive(Clone, Default)]
pub(crate) struct PromptResources {
    templates: Arc<PromptTemplates>,
    pub(crate) skills: Arc<SkillCatalog>,
}

/// Cloneable controls for steering a session while its owner is running a
/// prompt. The conversation itself remains owned by `AgentSession`.
#[derive(Clone)]
pub struct AgentQueueHandle(Arc<QueueController>, Option<Arc<QueueController>>);

/// Observe new input within a turn. Only the turn loop consumes it.
#[derive(Clone, Default)]
pub(crate) struct SteeringSignal(Option<Arc<SteeringWatch>>);

struct SteeringWatch {
    queue: Arc<QueueController>,
    boundary: u64,
    observed: AtomicBool,
}

impl SteeringSignal {
    pub(crate) fn is_steered(&self) -> bool {
        let Some(watch) = &self.0 else { return false };
        let state = queue_lock(&watch.queue.state);
        // Keep the observation stable while a provider response or an early
        // shell handoff settles, even if the user clears the queue meanwhile.
        if watch.observed.load(Ordering::Relaxed) {
            return true;
        }
        if state
            .steering
            .iter()
            .rev()
            .take_while(|entry| entry.order > watch.boundary)
            .any(|entry| entry.redirects_request())
        {
            watch.observed.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }

    pub(crate) async fn wait(&self) {
        let Some(watch) = &self.0 else {
            return std::future::pending().await;
        };
        // Subscribe before checking for input that arrived during preparation.
        let mut updates = watch.queue.updates.subscribe();
        while !self.is_steered() {
            if updates.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }
}

/// Input that can arrive while a conversation is idle or streaming.
#[derive(Debug, PartialEq, Eq)]
pub enum BackgroundInput {
    Answer(String),
    /// Asynchronous `ask` reply carrying the server-verified participant who answered.
    AuthoredAnswer {
        text: String,
        author: Option<crate::protocol::MessageAuthor>,
    },
    Notification(String),
    /// Only a host-observed worker completion can carry an isolated prompt's origin.
    SubagentCompleted {
        text: String,
        submission_ref: String,
    },
    /// A mid-run check of one background command: it was still running at
    /// its estimated end, with the progress the model needs to re-estimate —
    /// how long it has actually run, the caller's estimate, and the output
    /// tail since the handoff. The exit is reported separately and always.
    ProcessCheckIn {
        session_id: String,
        /// Milliseconds the command has run so far.
        elapsed_ms: u64,
        /// The estimate this check was scheduled from.
        expected_ms: u64,
        /// Output produced since the background handoff, tail-only.
        output_preview: String,
        /// Whether earlier output was dropped from the preview.
        output_truncated: bool,
    },
    ProcessCompleted {
        session_id: String,
        exit_code: Option<i32>,
        timed_out: bool,
        output: String,
        output_truncated: bool,
        /// How the command was confined, if it failed in the sandbox and the
        /// model has not been told yet.
        sandbox_note: Option<String>,
    },
    WorkflowCompleted(String),
}

impl BackgroundInput {
    fn can_steer(&self) -> bool {
        !matches!(self, Self::SubagentCompleted { .. })
    }

    pub(crate) fn into_model_input(
        self,
        redactor: Option<&crate::runtime::privacy::SecretRedactor>,
        collect_workflow: impl FnOnce(&str) -> Option<String>,
    ) -> Option<model::UserInput> {
        let redact = |text: String| match redactor {
            Some(redactor) => redactor.redact_text(&text),
            None => text,
        };
        let text = match self {
            Self::Answer(text) => return Some(model::UserInput::text(text)),
            Self::AuthoredAnswer { text, author } => {
                return Some(model::UserInput {
                    text,
                    images: Vec::new(),
                    kind: model::UserInputKind::User,
                    author,
                    intent: crate::protocol::MessageIntent::Command,
                });
            }
            Self::ProcessCheckIn {
                session_id,
                elapsed_ms,
                expected_ms,
                output_preview,
                output_truncated,
            } => {
                let mut text = format!(
                    "Background bash session {session_id} was still running at its estimated check time: {elapsed_ms_s} elapsed against a {expected_ms_s} estimate.",
                    elapsed_ms_s = format_duration_ms(elapsed_ms),
                    expected_ms_s = format_duration_ms(expected_ms),
                );
                if !output_preview.is_empty() {
                    text.push_str("\nOutput since handoff:\n");
                    text.push_str(&output_preview);
                }
                if output_truncated {
                    text.push_str("\n(earlier output omitted)");
                }
                text.push_str("\nThe exit is reported by itself when it ends. Re-estimate: if the remaining work no longer fits the original estimate, follow up with a new expectedMs; otherwise end the turn and wait.");
                text
            }
            Self::Notification(text) | Self::SubagentCompleted { text, .. } => redact(text),
            Self::ProcessCompleted {
                session_id,
                exit_code,
                timed_out,
                output,
                output_truncated,
                sandbox_note,
            } => {
                let mut result = serde_json::json!({
                    "sessionId": session_id,
                    "status": "exited",
                    "exitCode": exit_code,
                    "timedOut": timed_out,
                    "output": redact(output),
                    "outputTruncated": output_truncated,
                });
                if let Some(note) = sandbox_note {
                    result["sandboxNote"] = note.into();
                }
                format!("Background process finished:\n{result}")
            }
            Self::WorkflowCompleted(run_id) => redact(collect_workflow(&run_id)?),
        };
        Some(model::UserInput {
            text,
            images: Vec::new(),
            kind: model::UserInputKind::Notification,
            author: None,
            intent: crate::protocol::MessageIntent::Command,
        })
    }
}

/// A reply or completion route scoped to one conversation.
#[derive(Clone)]
pub(crate) struct BackgroundInputSender {
    queue: Weak<QueueController>,
    generation: u64,
    runtime: tokio::runtime::Handle,
}

impl BackgroundInputSender {
    pub(crate) fn is_current(&self) -> bool {
        self.queue.upgrade().is_some_and(|queue| {
            queue_lock(&queue.state).background_generation == Some(self.generation)
        })
    }

    pub(crate) fn send(&self, input: BackgroundInput) -> Result<()> {
        let queue = self.queue.upgrade().context("the session has closed")?;
        let mut state = queue_lock(&queue.state);
        anyhow::ensure!(
            state.background_generation == Some(self.generation),
            "the session has changed"
        );
        state.background_input.push_back(input);
        queue.background_ready.notify_one();
        Ok(())
    }

    pub(crate) fn send_when_idle(&self, notifications: Vec<String>) -> Result<bool> {
        if notifications.is_empty() {
            return Ok(false);
        }
        let queue = self.queue.upgrade().context("the session has closed")?;
        let mut state = queue_lock(&queue.state);
        anyhow::ensure!(
            state.background_generation == Some(self.generation),
            "the session has changed"
        );
        if state.run != QueueRunState::Idle {
            return Ok(false);
        }
        for text in notifications {
            state
                .background_input
                .push_back(BackgroundInput::Notification(text));
        }
        queue.background_ready.notify_one();
        Ok(true)
    }

    fn start_task(&self) -> Option<BackgroundTaskGuard> {
        let queue = self.queue.upgrade()?;
        let mut state = queue_lock(&queue.state);
        if state.background_generation != Some(self.generation) {
            return None;
        }
        state.background_tasks += 1;
        Some(BackgroundTaskGuard(self.clone()))
    }

    pub(crate) fn watch(
        self,
        completion: impl Future<Output = Option<BackgroundInput>> + Send + 'static,
    ) -> bool {
        let Some(activity) = self.start_task() else {
            return false;
        };
        let runtime = self.runtime.clone();
        runtime.spawn(async move {
            if let Some(input) = completion.await {
                let _ = self.send(input);
            }
            drop(activity);
        });
        true
    }

    /// Watch for exit and for one check at a time. Changing the estimate wakes
    /// this same task and replaces its previous deadline.
    pub(crate) fn watch_process<F>(
        self,
        id: String,
        first_wait: Duration,
        check: ProcessCheck,
        is_running: impl Fn() -> bool + Send + 'static,
        completion: impl Future<Output = F> + Send + 'static,
    ) -> bool
    where
        F: FnOnce() -> BackgroundInput + Send,
    {
        let ProcessCheck {
            expected_ms,
            started_at_ms,
            progress,
        } = check;
        let Some(mut checks) = self
            .with_current_state(|state, _| {
                let Entry::Vacant(entry) = state.process_checks.entry(id.clone()) else {
                    return None;
                };
                let (sender, receiver) = watch::channel(Some(Instant::now() + first_wait));
                entry.insert(sender);
                Some(receiver)
            })
            .flatten()
        else {
            return false;
        };

        let sender = self.clone();
        self.watch(async move {
            let mut completion = std::pin::pin!(completion);
            loop {
                let next_check = *checks.borrow_and_update();
                let check = async {
                    match next_check {
                        Some(deadline) => {
                            sleep_until(deadline).await;
                            deadline
                        }
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    completed = &mut completion => {
                        sender.with_current_state(|state, ready| {
                            // An explicit check may already have reported this exit.
                            if state.process_checks.remove(&id).is_some() {
                                state.discard_process_check(&id);
                                state.background_input.push_back(completed());
                                ready.notify_one();
                            }
                        });
                        return None;
                    }
                    changed = checks.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                    }
                    deadline = check => {
                        sender.with_current_state(|state, ready| {
                            if let Some(checks) = state.process_checks.get(&id)
                                && checks.send_if_modified(|next| {
                                    if *next != Some(deadline) {
                                        return false;
                                    }
                                    *next = None;
                                    true
                                })
                                && is_running()
                            {
                                let elapsed_ms = crate::runtime::tool_command::now_epoch_ms()
                                    .saturating_sub(started_at_ms);
                                let (output_preview, output_truncated) = progress();
                                state.background_input.push_back(BackgroundInput::ProcessCheckIn {
                                    session_id: id.clone(),
                                    elapsed_ms,
                                    expected_ms,
                                    output_preview,
                                    output_truncated,
                                });
                                ready.notify_one();
                            }
                        });
                    }
                }
            }
        })
    }

    /// Rearm a session's check-in, unless it has already been rearmed
    /// `MAX_IDLE_REARMS` times in a row. Returns false when the ceiling is
    /// reached: the model keeps being woken without doing anything, so the
    /// completion notification is the next and final report.
    pub(crate) fn rearm_process_check(&self, id: &str, wait: Duration) -> bool {
        self.with_current_state(|state, _| {
            let Some(checks) = state.process_checks.get(id) else {
                return false;
            };
            let idle = state.idle_rearms.entry(id.to_owned()).or_default();
            if *idle >= MAX_IDLE_REARMS {
                return false;
            }
            *idle += 1;
            checks.send_replace(Some(Instant::now() + wait));
            state.discard_process_check(id);
            true
        })
        .unwrap_or(false)
    }

    /// Retire the watch when an explicit check returns the exit result.
    /// If exit was enqueued first, recover the sandbox note for the tool result.
    pub(crate) fn consume_process_completion(&self, id: &str) -> Option<String> {
        self.with_current_state(|state, _| {
            state.process_checks.remove(id);
            state.discard_process_check(id);
            let mut note = None;
            state.background_input.retain_mut(|input| {
                if let BackgroundInput::ProcessCompleted {
                    session_id,
                    sandbox_note,
                    ..
                } = input
                    && session_id == id
                {
                    note = sandbox_note.take();
                    return false;
                }
                true
            });
            note
        })
        .flatten()
    }

    fn with_current_state<T>(
        &self,
        update: impl FnOnce(&mut PendingQueue, &Notify) -> T,
    ) -> Option<T> {
        let queue = self.queue.upgrade()?;
        let mut state = queue_lock(&queue.state);
        (state.background_generation == Some(self.generation))
            .then(|| update(&mut state, &queue.background_ready))
    }
}

struct BackgroundTaskGuard(BackgroundInputSender);

impl Drop for BackgroundTaskGuard {
    fn drop(&mut self) {
        if let Some(queue) = self.0.queue.upgrade() {
            let mut state = queue_lock(&queue.state);
            if state.background_generation == Some(self.0.generation) {
                state.background_tasks -= 1;
            }
        }
    }
}

struct EnqueuedInput {
    order: u64,
    input: QueuedInput,
}

impl std::ops::Deref for EnqueuedInput {
    type Target = QueuedInput;

    fn deref(&self) -> &QueuedInput {
        &self.input
    }
}

enum QueuedInput {
    Prepared(model::UserInput),
    Raw {
        text: String,
        images: Vec<RawImageContent>,
        author: Option<crate::protocol::MessageAuthor>,
        intent: crate::protocol::MessageIntent,
    },
    PluginCommand {
        text: String,
        author: Option<crate::protocol::MessageAuthor>,
    },
}

impl QueuedInput {
    fn redirects_request(&self) -> bool {
        // Room chatter and plugin commands may produce no model input at all.
        match self {
            Self::Prepared(input) => input.intent != crate::protocol::MessageIntent::ChatOnly,
            Self::Raw { intent, .. } => *intent != crate::protocol::MessageIntent::ChatOnly,
            Self::PluginCommand { .. } => false,
        }
    }

    fn raw_authored(
        text: String,
        images: Vec<RawImageContent>,
        author: Option<crate::protocol::MessageAuthor>,
        intent: crate::protocol::MessageIntent,
    ) -> Self {
        if images.is_empty() {
            Self::Prepared(model::UserInput {
                text,
                images: Vec::new(),
                kind: model::UserInputKind::User,
                author,
                intent,
            })
        } else {
            Self::Raw {
                text,
                images,
                author,
                intent,
            }
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Prepared(input) => &input.text,
            Self::Raw { text, .. } | Self::PluginCommand { text, .. } => text,
        }
    }

    fn prepare(&self, image_resize: Option<&ModelImageResizeOptions>) -> model::UserInput {
        match self {
            Self::Prepared(input) => input.clone(),
            Self::Raw {
                text,
                images,
                author,
                intent,
            } => {
                let mut prepared = model::prepare_queued_input(text.clone(), images, image_resize);
                prepared.author = author.clone();
                prepared.intent = *intent;
                prepared
            }
            Self::PluginCommand { text, author } => model::UserInput {
                author: author.clone(),
                ..model::UserInput::text(text.clone())
            },
        }
    }
}

pub(crate) fn plugin_command_parts(text: &str) -> Option<(&str, &str)> {
    let command = text.trim_start().strip_prefix('/')?;
    let (name, args) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    (!name.is_empty()).then_some((name, args.trim()))
}

fn queue_lock(mutex: &Mutex<PendingQueue>) -> MutexGuard<'_, PendingQueue> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn queue_status(state: &PendingQueue) -> AgentQueueStatus {
    AgentQueueStatus {
        running: state.run != QueueRunState::Idle,
        steering_count: state.steering.len(),
        follow_up_count: state.follow_up.len(),
        steering_mode: state.steering_mode,
        follow_up_mode: state.follow_up_mode,
    }
}

fn queue_snapshot(state: &PendingQueue) -> AgentQueueSnapshot {
    let status = queue_status(state);
    AgentQueueSnapshot {
        running: status.running,
        streaming: matches!(
            state.run,
            QueueRunState::Prompt | QueueRunState::SettlingPrompt
        ),
        steering: state
            .steering
            .iter()
            .map(|input| input.text().to_owned())
            .collect(),
        follow_up: state
            .follow_up
            .iter()
            .map(|input| input.text().to_owned())
            .collect(),
        steering_mode: status.steering_mode,
        follow_up_mode: status.follow_up_mode,
    }
}

fn queue_has_prefix(
    pending: &VecDeque<Arc<EnqueuedInput>>,
    selected: &[Arc<EnqueuedInput>],
) -> bool {
    selected.len() <= pending.len() && selected.iter().zip(pending).all(|(a, b)| Arc::ptr_eq(a, b))
}

impl AgentQueueHandle {
    /// Create an idle queue that is not attached to an [`crate::runtime::AgentSession`].
    ///
    /// Background subagent tasks use this as their in-memory inbox so queued
    /// steering and follow-up input is drained at the child run's turn
    /// boundaries with the same semantics as a session queue.
    pub(crate) fn new_detached() -> Self {
        Self::new(SessionDefaults::default())
    }

    /// Prefer this subagent's input and let it consume unaddressed input from
    /// its dispatch when its own inbox is empty.
    pub(crate) fn with_dispatch_inbox(&self, dispatch: &Self) -> Self {
        Self(self.0.clone(), Some(dispatch.0.clone()))
    }

    pub(crate) fn new(defaults: SessionDefaults) -> Self {
        let state = PendingQueue {
            steering_mode: defaults.steering_mode,
            follow_up_mode: defaults.follow_up_mode,
            ..PendingQueue::default()
        };
        let (updates, _) = watch::channel(queue_snapshot(&state));
        Self(
            Arc::new(QueueController {
                state: Mutex::new(state),
                updates,
                background_ready: Notify::new(),
                background_runtime: OnceLock::new(),
                prompt_resources: Mutex::default(),
                plugins: Mutex::default(),
                plugin_context: Mutex::default(),
            }),
            None,
        )
    }

    /// Enable delivery of asynchronous answers and process completions.
    /// The session owner must listen for input while the agent is idle.
    pub fn enable_background_input(&self) {
        self.0
            .background_runtime
            .get_or_init(tokio::runtime::Handle::current);
        queue_lock(&self.0.state)
            .background_generation
            .get_or_insert(0);
    }

    /// Deliver a background completion to the owning session's next turn.
    pub fn send_background_input(&self, message: String) -> anyhow::Result<()> {
        self.background_sender()
            .ok_or_else(|| anyhow::anyhow!("the session does not accept background input"))?
            .send(BackgroundInput::Notification(message))
    }

    pub(crate) fn background_sender(&self) -> Option<BackgroundInputSender> {
        let generation = queue_lock(&self.0.state).background_generation?;
        Some(BackgroundInputSender {
            queue: Arc::downgrade(&self.0),
            generation,
            runtime: self.0.background_runtime.get()?.clone(),
        })
    }

    pub(crate) fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.0.background_runtime.get().cloned()
    }

    pub(crate) fn reset_background_input(&self) {
        let mut state = queue_lock(&self.0.state);
        state.background_input.clear();
        state.process_checks.clear();
        state.background_tasks = 0;
        if let Some(generation) = &mut state.background_generation {
            *generation += 1;
        }
    }

    pub(crate) fn has_background_activity(&self) -> bool {
        let state = queue_lock(&self.0.state);
        state.background_tasks != 0 || !state.background_input.is_empty()
    }

    /// Take background input when idle. The active run drains it between turns.
    pub async fn next_background_input(&self) -> BackgroundInput {
        loop {
            if let Some(input) = queue_lock(&self.0.state).background_input.pop_front() {
                return input;
            }
            self.0.background_ready.notified().await;
        }
    }

    pub(crate) fn prompt_resources(&self) -> PromptResources {
        self.0
            .prompt_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn expand_prompt(&self, prompt: String) -> Result<String> {
        let resources = self.prompt_resources();
        resources.templates.expand(resources.skills.expand(prompt)?)
    }

    pub(crate) fn set_plugins(&self, plugins: Arc<plugins::PluginManager>) {
        *self
            .0
            .plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(plugins);
    }

    /// Manager used by this session for plugin tools and commands.
    pub fn plugin_manager(&self) -> Option<Arc<plugins::PluginManager>> {
        self.0
            .plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_prompt_templates(&self, templates: Arc<PromptTemplates>) {
        self.0
            .prompt_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .templates = templates;
    }

    pub(crate) fn set_skill_catalog(&self, skills: Arc<SkillCatalog>) {
        self.0
            .prompt_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .skills = skills;
    }

    pub(crate) fn set_plugin_context(
        &self,
        plugins: Arc<plugins::PluginManager>,
        cwd: PathBuf,
        session_id: String,
        actions: Option<Arc<plugins::PluginActions>>,
    ) {
        *self
            .0
            .plugin_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PluginCommandContext {
            plugins,
            cwd,
            session_id,
            actions,
        });
    }

    pub(crate) fn plugin_context(&self) -> Option<PluginCommandContext> {
        self.0
            .plugin_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn is_plugin_command(&self, text: &str) -> bool {
        let Some((name, _)) = plugin_command_parts(text) else {
            return false;
        };
        self.0
            .plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|plugins| plugins.commands().any(|command| command.name == name))
    }

    fn queued_text(
        &self,
        text: String,
        images: Vec<ImageContent>,
        expand: bool,
    ) -> Result<QueuedInput> {
        if self.is_plugin_command(&text) {
            return Ok(QueuedInput::PluginCommand { text, author: None });
        }
        let text = if expand {
            self.expand_prompt(text)?
        } else {
            text
        };
        Ok(QueuedInput::Prepared(model::UserInput {
            text,
            images,
            kind: model::UserInputKind::User,
            author: None,
            intent: crate::protocol::MessageIntent::Auto,
        }))
    }

    fn queued_raw(&self, text: String, images: Vec<RawImageContent>) -> Result<QueuedInput> {
        self.queued_raw_authored(text, images, None, crate::protocol::MessageIntent::Auto)
    }

    fn queued_raw_authored(
        &self,
        text: String,
        images: Vec<RawImageContent>,
        author: Option<crate::protocol::MessageAuthor>,
        explicit_intent: crate::protocol::MessageIntent,
    ) -> Result<QueuedInput> {
        let (text, intent) =
            crate::runtime::multi_user::parse_message_shortcut(&text, explicit_intent);
        let allow_plugin_commands = author
            .as_ref()
            .is_none_or(|author| author.role.can_control_session());
        if allow_plugin_commands
            && intent == crate::protocol::MessageIntent::Auto
            && self.is_plugin_command(&text)
        {
            return Ok(QueuedInput::PluginCommand { text, author });
        }
        let text = if allow_plugin_commands && intent != crate::protocol::MessageIntent::ChatOnly {
            self.expand_prompt(text)?
        } else {
            text
        };
        Ok(QueuedInput::raw_authored(text, images, author, intent))
    }

    /// Describe templates, skills, and plugin commands available to a prompt.
    /// Remote transports use the file name as the resource path.
    pub fn prompt_command_metadata(&self, include_host_paths: bool) -> Value {
        let resources = self.prompt_resources();
        let templates = resources.templates.commands().map(|command| {
            (
                command.name.clone(),
                "prompt",
                &command.description,
                command.argument_hint.as_deref(),
                &command.path,
                command.source,
                command.scope,
            )
        });
        let skills = resources.skills.iter().map(|skill| {
            (
                format!("skill:{}", skill.name),
                "skill",
                &skill.description,
                None,
                &skill.path,
                skill.source,
                skill.scope,
            )
        });
        let mut commands = templates
            .chain(skills)
            .map(
                |(name, kind, description, argument_hint, path, source, scope)| {
                    let path = if include_host_paths {
                        path.to_string_lossy()
                    } else {
                        path.file_name().unwrap_or_default().to_string_lossy()
                    };
                    let mut command = serde_json::json!({
                        "name": name,
                        "description": description,
                        "source": kind,
                        "aliases": [],
                        "availability": "available",
                        "conflictPriority": if kind == "prompt" { 20 } else { 10 },
                        "sourceInfo": {
                            "path": path,
                            "source": source,
                            "scope": scope,
                            "origin": "top-level",
                        },
                    });
                    if let Some(hint) = argument_hint {
                        command["argumentHint"] = serde_json::json!(hint);
                    }
                    command
                },
            )
            .collect::<Vec<_>>();
        let plugins = self
            .0
            .plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(plugins) = plugins {
            for command in plugins.commands() {
                commands.push(serde_json::json!({
                    "name": command.name,
                    "description": command.description,
                    "source": "plugin",
                    "aliases": [],
                    "availability": "available",
                    "conflictPriority": 5,
                    "argumentHint": command.argument_hint,
                    "sourceInfo": {
                        "source": "plugin",
                        "scope": "global",
                        "origin": "top-level",
                    },
                }));
            }
        }
        serde_json::json!({ "commands": commands })
    }

    fn publish(&self, state: &PendingQueue) {
        self.0.updates.send_replace(queue_snapshot(state));
    }

    fn enqueue(&self, behavior: PromptBehavior, input: QueuedInput) -> QueuedInputDisposition {
        let mut state = queue_lock(&self.0.state);
        state.push(behavior, input);
        self.publish(&state);
        QueuedInputDisposition::Queued
    }

    /// Submit a prompt while a run is active. Pi-style prompt submission needs
    /// an explicit behavior while streaming; idle prompts start through
    /// `AgentSession::prompt` instead.
    pub fn prompt(
        &self,
        prompt: impl Into<String>,
        streaming_behavior: Option<PromptBehavior>,
    ) -> Result<PromptDisposition> {
        self.prompt_with_images(prompt, Vec::new(), streaming_behavior)
    }

    /// Submit a text-and-image prompt while a run is active.
    pub fn prompt_with_images(
        &self,
        prompt: impl Into<String>,
        images: Vec<ImageContent>,
        streaming_behavior: Option<PromptBehavior>,
    ) -> Result<PromptDisposition> {
        self.enqueue_prompt(
            self.queued_text(prompt.into(), images, true)?,
            streaming_behavior,
        )
    }

    fn enqueue_prompt(
        &self,
        input: QueuedInput,
        streaming_behavior: Option<PromptBehavior>,
    ) -> Result<PromptDisposition> {
        let mut state = queue_lock(&self.0.state);
        if !state.run.accepts_queued_prompt() {
            anyhow::bail!("agent is not running; start an idle prompt through AgentSession");
        }
        let behavior = streaming_behavior.ok_or_else(|| {
            anyhow::anyhow!("agent is already processing; specify steer or follow-up behavior")
        })?;
        state.push(behavior, input);
        self.publish(&state);
        Ok(PromptDisposition::Queued)
    }

    /// Queue a prompt whose attachments will be normalized when delivered.
    pub async fn prompt_with_raw_images(
        &self,
        prompt: impl Into<String>,
        images: Vec<RawImageContent>,
        streaming_behavior: Option<PromptBehavior>,
    ) -> Result<PromptDisposition> {
        self.enqueue_prompt(self.queued_raw(prompt.into(), images)?, streaming_behavior)
    }

    /// Queue a prompt with server-authoritative participant attribution and
    /// optional routing intent.
    pub async fn prompt_with_raw_images_authored(
        &self,
        prompt: impl Into<String>,
        images: Vec<RawImageContent>,
        streaming_behavior: Option<PromptBehavior>,
        author: Option<crate::protocol::MessageAuthor>,
        intent: crate::protocol::MessageIntent,
    ) -> Result<PromptDisposition> {
        self.enqueue_prompt(
            self.queued_raw_authored(prompt.into(), images, author, intent)?,
            streaming_behavior,
        )
    }

    /// Redirect an active session's model request. Running tools finish first.
    pub fn steer(&self, message: impl Into<String>) -> QueuedInputDisposition {
        self.steer_with_images(message, Vec::new())
    }

    /// Queue already-prepared steering input with optional images.
    pub fn steer_with_images(
        &self,
        message: impl Into<String>,
        images: Vec<ImageContent>,
    ) -> QueuedInputDisposition {
        match self.queued_text(message.into(), images, false) {
            Ok(input) => self.enqueue(PromptBehavior::Steer, input),
            Err(error) => {
                log::warn!("vanora: could not queue steering input: {error:#}");
                QueuedInputDisposition::Queued
            }
        }
    }

    /// Expand a user command and queue steering with attachments normalized at delivery.
    pub async fn steer_with_raw_images(
        &self,
        message: impl Into<String>,
        images: Vec<RawImageContent>,
    ) -> Result<QueuedInputDisposition> {
        Ok(self.enqueue(
            PromptBehavior::Steer,
            self.queued_raw(message.into(), images)?,
        ))
    }

    /// Queue steering input with server-authoritative participant attribution.
    pub async fn steer_with_raw_images_authored(
        &self,
        message: impl Into<String>,
        images: Vec<RawImageContent>,
        author: Option<crate::protocol::MessageAuthor>,
    ) -> Result<QueuedInputDisposition> {
        Ok(self.enqueue(
            PromptBehavior::Steer,
            self.queued_raw_authored(
                message.into(),
                images,
                author,
                crate::protocol::MessageIntent::Command,
            )?,
        ))
    }

    /// Queue input to run after the current work and any steering messages.
    pub fn follow_up(&self, message: impl Into<String>) -> QueuedInputDisposition {
        self.follow_up_with_images(message, Vec::new())
    }

    /// Queue already-prepared follow-up input with optional images.
    pub fn follow_up_with_images(
        &self,
        message: impl Into<String>,
        images: Vec<ImageContent>,
    ) -> QueuedInputDisposition {
        match self.queued_text(message.into(), images, false) {
            Ok(input) => self.enqueue(PromptBehavior::FollowUp, input),
            Err(error) => {
                log::warn!("vanora: could not queue follow-up input: {error:#}");
                QueuedInputDisposition::Queued
            }
        }
    }

    /// Expand a user command and queue follow-up with attachments normalized at delivery.
    pub async fn follow_up_with_raw_images(
        &self,
        message: impl Into<String>,
        images: Vec<RawImageContent>,
    ) -> Result<QueuedInputDisposition> {
        Ok(self.enqueue(
            PromptBehavior::FollowUp,
            self.queued_raw(message.into(), images)?,
        ))
    }

    /// Queue follow-up input with server-authoritative participant attribution
    /// and optional routing intent.
    pub async fn follow_up_with_raw_images_authored(
        &self,
        message: impl Into<String>,
        images: Vec<RawImageContent>,
        author: Option<crate::protocol::MessageAuthor>,
        intent: crate::protocol::MessageIntent,
    ) -> Result<QueuedInputDisposition> {
        Ok(self.enqueue(
            PromptBehavior::FollowUp,
            self.queued_raw_authored(message.into(), images, author, intent)?,
        ))
    }

    /// Request cancellation of the active provider/tool operation.
    pub fn abort(&self) {
        let cancellation = queue_lock(&self.0.state).cancellation.clone();
        if let Some(cancellation) = cancellation {
            cancellation.cancel();
        }
    }

    /// Remove all pending steering and follow-up input.
    pub fn clear_queue(&self) -> ClearedQueue {
        let mut state = queue_lock(&self.0.state);
        let cleared = ClearedQueue {
            steering: state
                .steering
                .drain(..)
                .map(|input| input.text().to_owned())
                .collect(),
            follow_up: state
                .follow_up
                .drain(..)
                .map(|input| input.text().to_owned())
                .collect(),
        };
        self.publish(&state);
        cleared
    }

    /// Set how many steering inputs are delivered at each poll boundary.
    pub fn set_steering_mode(&self, mode: QueueMode) {
        let mut state = queue_lock(&self.0.state);
        state.steering_mode = mode;
        self.publish(&state);
    }

    /// Set how many follow-up inputs are delivered when the agent would stop.
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        let mut state = queue_lock(&self.0.state);
        state.follow_up_mode = mode;
        self.publish(&state);
    }

    pub(crate) fn restore_modes(&self, defaults: SessionDefaults) {
        let mut state = queue_lock(&self.0.state);
        state.steering_mode = defaults.steering_mode;
        state.follow_up_mode = defaults.follow_up_mode;
        self.publish(&state);
    }

    /// Read running state, pending counts, and modes under one queue lock.
    pub fn status(&self) -> AgentQueueStatus {
        queue_status(&queue_lock(&self.0.state))
    }

    /// Read current running state, queue contents, and queue modes.
    pub fn snapshot(&self) -> AgentQueueSnapshot {
        queue_snapshot(&queue_lock(&self.0.state))
    }

    /// Subscribe to changes in queue contents, modes, or running state.
    pub fn subscribe(&self) -> watch::Receiver<AgentQueueSnapshot> {
        self.0.updates.subscribe()
    }

    /// Capture the boundary before draining input. A one-at-a-time batch may
    /// leave older steers queued, which must not preempt the new request.
    pub(crate) fn watch_steering(queue: Option<&Self>) -> SteeringSignal {
        SteeringSignal(queue.and_then(|queue| {
            let state = queue_lock(&queue.0.state);
            // Detached child inboxes and isolated runs drain only at their own boundaries.
            (state.run == QueueRunState::Prompt && !state.drain_suspended).then(|| {
                Arc::new(SteeringWatch {
                    queue: Arc::clone(&queue.0),
                    boundary: state.enqueue_order,
                    observed: AtomicBool::new(false),
                })
            })
        }))
    }

    /// Wait until the active run and its final event delivery have settled.
    pub async fn wait_for_idle(&self) {
        let mut updates = self.subscribe();
        while updates.borrow().running {
            if updates.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) fn start(
        &self,
        run: QueueRunState,
        cancellation: CancellationToken,
    ) -> Result<QueueRunGuard> {
        let mut state = queue_lock(&self.0.state);
        if state.run != QueueRunState::Idle {
            anyhow::bail!("agent is already processing");
        }
        state.run = run;
        state.cancellation = Some(cancellation);
        self.publish(&state);
        Ok(QueueRunGuard(self.clone()))
    }

    pub(crate) fn start_prepared_prompt(&self) {
        let mut state = queue_lock(&self.0.state);
        debug_assert!(matches!(state.run, QueueRunState::PreparingPrompt));
        state.run = QueueRunState::Prompt;
        self.publish(&state);
    }

    pub(crate) fn finish(&self) {
        let mut state = queue_lock(&self.0.state);
        state.run = QueueRunState::Idle;
        state.cancellation = None;
        self.publish(&state);
    }

    /// Let a server prompt run without consuming queued input from other
    /// submissions. Producers can still enqueue work for a later run.
    pub(crate) fn suspend_input_drain(&self) -> InputDrainGuard {
        let mut state = queue_lock(&self.0.state);
        debug_assert!(
            !state.drain_suspended,
            "a session has only one running prompt"
        );
        state.drain_suspended = true;
        InputDrainGuard(self.clone())
    }

    pub(crate) async fn take_inputs_for_turn(
        &self,
        allow_follow_up: bool,
        image_resize: Option<&ModelImageResizeOptions>,
        cancellation: &CancellationToken,
        redactor: Option<&crate::runtime::privacy::SecretRedactor>,
        mut collect_workflow: impl FnMut(&str) -> Option<String>,
    ) -> Result<Vec<model::UserInput>> {
        let inputs = self
            .take_own_inputs(
                allow_follow_up,
                image_resize,
                cancellation,
                redactor,
                &mut collect_workflow,
            )
            .await?;
        if inputs.is_empty()
            && let Some(dispatch) = &self.1
        {
            return Self(dispatch.clone(), None)
                .take_own_inputs(
                    allow_follow_up,
                    image_resize,
                    cancellation,
                    redactor,
                    collect_workflow,
                )
                .await;
        }
        Ok(inputs)
    }

    async fn take_own_inputs(
        &self,
        allow_follow_up: bool,
        image_resize: Option<&ModelImageResizeOptions>,
        cancellation: &CancellationToken,
        redactor: Option<&crate::runtime::privacy::SecretRedactor>,
        mut collect_workflow: impl FnMut(&str) -> Option<String>,
    ) -> Result<Vec<model::UserInput>> {
        let mut updates = self.subscribe();
        'select_inputs: loop {
            let (behavior, selected) = {
                let state = queue_lock(&self.0.state);
                if state.drain_suspended || cancellation.is_cancelled() {
                    return Ok(Vec::new());
                }
                // Completions share the steering boundary, without advancing
                // follow-ups that must still wait for the current work to end.
                let (behavior, mode) = if allow_follow_up
                    && state.steering.is_empty()
                    && !state.has_steerable_background()
                {
                    (PromptBehavior::FollowUp, state.follow_up_mode)
                } else {
                    (PromptBehavior::Steer, state.steering_mode)
                };
                let inputs = state.inputs(behavior);
                let count = match mode {
                    QueueMode::All => inputs.len(),
                    QueueMode::OneAtATime => 1,
                };
                (
                    behavior,
                    inputs.iter().take(count).cloned().collect::<Vec<_>>(),
                )
            };
            let prepared: Vec<model::UserInput> = if selected
                .iter()
                .any(|input| matches!(input.input, QueuedInput::Raw { .. }))
            {
                let inputs = selected.clone();
                let image_resize = image_resize.cloned();
                let mut task = tokio::task::spawn_blocking(move || {
                    inputs
                        .iter()
                        .map(|input| input.prepare(image_resize.as_ref()))
                        .collect()
                });
                // The selected inputs stay pending during preparation, so clearing
                // the queue or cancelling a run can leave them out of the transcript.
                loop {
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            task.abort();
                            return Ok(Vec::new());
                        }
                        result = &mut task => break result.context("queued attachment preparation failed")?,
                        changed = updates.changed() => {
                            changed.context("input queue closed during preparation")?;
                            if !queue_has_prefix(queue_lock(&self.0.state).inputs(behavior), &selected) {
                                task.abort();
                                continue 'select_inputs;
                            }
                        }
                    }
                }
            } else {
                selected
                    .iter()
                    .map(|input| input.prepare(image_resize))
                    .collect()
            };

            let mut delivered = Vec::with_capacity(selected.len());
            let mut remaining = selected.as_slice();
            let mut prepared = prepared.into_iter();
            while !remaining.is_empty() {
                let count = self.claim_through_next_command(behavior, remaining, cancellation);
                if count == 0 {
                    if remaining.len() == selected.len() && !cancellation.is_cancelled() {
                        continue 'select_inputs;
                    }
                    break;
                }
                let (claimed, tail) = remaining.split_at(count);
                remaining = tail;
                for (queued, input) in claimed.iter().zip(prepared.by_ref()) {
                    if matches!(queued.input, QueuedInput::PluginCommand { .. }) {
                        if let Some(prompt) = self.run_queued_command(&input.text).await {
                            delivered.push(model::UserInput {
                                text: prompt,
                                ..input
                            });
                        }
                    } else {
                        delivered.push(input);
                    }
                }
            }
            // Leave notifications queued during cancellable attachment preparation
            // and plugin execution. Convert them outside the lock after claiming input.
            if behavior == PromptBehavior::Steer {
                let background = {
                    let mut state = queue_lock(&self.0.state);
                    if cancellation.is_cancelled() || state.drain_suspended {
                        return Ok(delivered);
                    }
                    let (steerable, addressed): (VecDeque<_>, VecDeque<_>) =
                        std::mem::take(&mut state.background_input)
                            .into_iter()
                            .partition(BackgroundInput::can_steer);
                    state.background_input = addressed;
                    steerable
                };
                if !background.is_empty() {
                    delivered.extend(background.into_iter().filter_map(|input| {
                        input.into_model_input(redactor, &mut collect_workflow)
                    }));
                    if delivered.is_empty() && selected.is_empty() {
                        continue 'select_inputs;
                    }
                }
            }
            return Ok(delivered);
        }
    }

    /// Only claim work that can start now. A plugin can wait on the host; during that
    /// wait subsequent messages and commands must remain available to abort or clear.
    fn claim_through_next_command(
        &self,
        behavior: PromptBehavior,
        selected: &[Arc<EnqueuedInput>],
        cancellation: &CancellationToken,
    ) -> usize {
        let mut state = queue_lock(&self.0.state);
        if cancellation.is_cancelled() {
            return 0;
        }
        let pending = state.inputs_mut(behavior);
        let mut count = 0;
        for (current, expected) in pending.iter().zip(selected) {
            if !Arc::ptr_eq(current, expected) {
                break;
            }
            count += 1;
            if matches!(current.input, QueuedInput::PluginCommand { .. }) {
                break;
            }
        }
        if count > 0 {
            pending.drain(..count);
            self.publish(&state);
        }
        count
    }

    async fn run_queued_command(&self, text: &str) -> Option<String> {
        let (name, args) = plugin_command_parts(text)?;
        let Some(context) = self.plugin_context() else {
            log::warn!(
                "vanora: plugin command /{name} was dropped because no plugin context is active"
            );
            return None;
        };
        match context
            .plugins
            .execute_command_with_actions(
                name,
                args,
                &context.cwd,
                &context.session_id,
                context.actions,
            )
            .await
        {
            Ok(outcome) => outcome.prompt,
            Err(error) => {
                log::warn!("vanora: plugin command /{name} failed: {error:#}");
                None
            }
        }
    }

    pub(crate) fn settle_if_empty(&self) -> bool {
        let mut state = queue_lock(&self.0.state);
        if state.has_ready_input() {
            return false;
        }
        // Stop accepting prompts for this run while keeping it active until
        // the owner emits the final event and releases the guard.
        state.run = QueueRunState::SettlingPrompt;
        true
    }

    pub(crate) fn has_pending(&self) -> bool {
        queue_lock(&self.0.state).has_ready_input()
    }

    /// How many messages were queued so far, for [`Self::has_message_after`].
    pub(crate) fn message_count(&self) -> u64 {
        queue_lock(&self.0.state).enqueue_order
    }

    /// Whether a run can take in a message that was queued after `count` others.
    pub(crate) fn has_message_after(&self, count: u64) -> bool {
        let state = queue_lock(&self.0.state);
        !state.drain_suspended
            && [&state.steering, &state.follow_up]
                .into_iter()
                .filter_map(|messages| messages.back())
                .any(|message| message.order > count)
    }
}

pub(crate) struct InputDrainGuard(AgentQueueHandle);

impl Drop for InputDrainGuard {
    fn drop(&mut self) {
        queue_lock(&self.0.0.state).drain_suspended = false;
    }
}

pub(crate) struct QueueRunGuard(AgentQueueHandle);

impl Drop for QueueRunGuard {
    fn drop(&mut self) {
        self.0.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn steering_shares_the_next_request_with_process_completions() -> Result<()> {
        for (mode, first, remaining) in [
            (QueueMode::OneAtATime, vec!["one"], vec!["two"]),
            (QueueMode::All, vec!["one", "two"], vec![]),
        ] {
            let queue = AgentQueueHandle::new_detached();
            queue.set_steering_mode(mode);
            queue.enable_background_input();
            let cancel = CancellationToken::new();
            let _run = queue.start(QueueRunState::Prompt, cancel.clone())?;
            queue.follow_up("later");
            queue.steer("one");
            queue
                .background_sender()
                .unwrap()
                .send(BackgroundInput::ProcessCompleted {
                    session_id: "running-shell".into(),
                    exit_code: Some(0),
                    timed_out: false,
                    output: "done".into(),
                    output_truncated: false,
                    sandbox_note: None,
                })?;
            queue.steer("two");
            let mut batch = queue
                .take_inputs_for_turn(false, None, &cancel, None, |_| None)
                .await?;
            let completion = batch.pop().unwrap();
            assert!(completion.text.contains("running-shell"));
            assert_eq!(
                batch.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
                first
            );
            assert_eq!(queue.snapshot().steering, remaining);
            for expected in remaining.into_iter().chain(["later"]) {
                let batch = queue
                    .take_inputs_for_turn(true, None, &cancel, None, |_| None)
                    .await?;
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].text, expected);
            }
            assert!(!queue.has_pending());
        }
        Ok(())
    }

    #[tokio::test]
    async fn isolated_run_preserves_queued_and_background_input() -> Result<()> {
        let queue = AgentQueueHandle::new_detached();
        queue.enable_background_input();
        queue.steer("earlier steering");
        let isolated = queue.suspend_input_drain();
        queue.follow_up("later follow-up");
        queue.send_background_input("background result".to_owned())?;
        let cancellation = CancellationToken::new();
        let run = queue.start(QueueRunState::Prompt, cancellation.clone())?;
        assert!(
            queue
                .take_inputs_for_turn(true, None, &cancellation, None, |_| None)
                .await?
                .is_empty()
        );
        assert!(!queue.has_pending());
        assert!(queue.settle_if_empty());
        assert_eq!(queue.snapshot().steering, ["earlier steering"]);
        assert_eq!(queue.snapshot().follow_up, ["later follow-up"]);
        drop(run);
        drop(isolated);

        assert!(queue.has_pending());
        assert_eq!(
            queue.next_background_input().await,
            BackgroundInput::Notification("background result".to_owned())
        );
        // An unrelated prompt may run while a worker is finishing. Its
        // steering drain cannot claim a completion addressed to another chat.
        queue
            .background_sender()
            .unwrap()
            .send(BackgroundInput::SubagentCompleted {
                text: "private report".into(),
                submission_ref: "original submission".into(),
            })?;
        for text in ["earlier steering", "later follow-up"] {
            let drained = queue
                .take_inputs_for_turn(true, None, &cancellation, None, |_| None)
                .await?;
            assert_eq!(drained.len(), 1);
            assert_eq!(drained[0].text, text);
        }
        assert!(!queue.has_pending());
        assert!(
            matches!(queue.next_background_input().await, BackgroundInput::SubagentCompleted{submission_ref,..} if submission_ref=="original submission")
        );
        Ok(())
    }

    #[test]
    fn later_items_stay_queued_while_a_claimed_command_runs() {
        let queue = AgentQueueHandle::new_detached();
        let lane = PromptBehavior::Steer;
        let cancellation = CancellationToken::new();
        let command = |text: &str| QueuedInput::PluginCommand {
            text: text.into(),
            author: None,
        };
        queue.steer("first");
        queue.enqueue(lane, command("/pause"));
        queue.steer("second");
        queue.enqueue(lane, command("/later"));
        let selected: Vec<_> = queue_lock(&queue.0.state)
            .inputs(lane)
            .iter()
            .cloned()
            .collect();
        assert_eq!(
            queue.claim_through_next_command(lane, &selected, &cancellation),
            2
        );

        cancellation.cancel();
        let tail = &selected[2..];
        assert_eq!(
            queue.claim_through_next_command(lane, tail, &cancellation),
            0
        );
        assert_eq!(queue.clear_queue().steering, ["second", "/later"]);
        queue.steer("second");
        assert_eq!(
            queue.claim_through_next_command(lane, tail, &CancellationToken::new()),
            0
        );
        assert_eq!(queue.snapshot().steering, ["second"]);
    }

    #[tokio::test]
    async fn queued_commands_keep_their_text_and_delivery_order() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let mut spec = crate::wasm_host::component_builder::ScriptedPluginSpec::new();
        spec.activate = crate::wasm_host::component_builder::ScriptedAction::ok(
            serde_json::json!({
                "commands": [{ "name": "greet", "description": "Greet" }]
            })
            .to_string(),
        );
        spec.commands.insert(
            "greet".to_owned(),
            crate::wasm_host::component_builder::ScriptedAction::ok(
                serde_json::json!({ "prompt": "Hello Ada" }).to_string(),
            ),
        );
        let wasm = crate::wasm_host::component_builder::build_json_scripted_component(&spec)?;
        std::fs::write(root.join("plugin.wasm"), wasm)?;
        let manifest = serde_json::from_value(serde_json::json!({
            "apiVersion": 2, "id": "greetings", "version": "0.1.0",
            "runtime": {"kind": "wasm", "entry": "plugin.wasm"}
        }))?;
        let mut plugins = plugins::PluginManager::empty();
        plugins.load_plugin(manifest, root.to_owned()).await?;
        let plugins = Arc::new(plugins);
        let queue = AgentQueueHandle::new_detached();
        queue.set_plugins(plugins.clone());
        queue.set_plugin_context(plugins, root.to_owned(), "s1".to_owned(), None);
        queue.set_steering_mode(QueueMode::All);
        let command = "/greet   Ada";
        queue.steer(command);
        assert_eq!(queue.clear_queue().steering, [command]);
        queue.steer(command);
        queue.steer("then continue");
        assert_eq!(queue.snapshot().steering, [command, "then continue"]);
        let inputs = queue
            .take_inputs_for_turn(false, None, &CancellationToken::new(), None, |_| None)
            .await?;
        assert_eq!(
            inputs
                .iter()
                .map(|input| input.text.as_str())
                .collect::<Vec<_>>(),
            ["Hello Ada", "then continue"],
        );
        Ok(())
    }
}
