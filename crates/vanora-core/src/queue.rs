//! In-memory steering and follow-up queues for an agent session.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use tokio::sync::{Notify, watch};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::model::{self, ImageContent, RawImageContent};
use crate::plugins;
use crate::prompt_templates::PromptTemplates;
use crate::skills::SkillCatalog;
use crate::{
    AgentQueueSnapshot, AgentQueueStatus, CancellationToken, ClearedQueue, ModelImageResizeOptions,
    PromptBehavior, PromptDisposition, QueueMode, QueuedInputDisposition, SessionDefaults,
};

#[derive(Default)]
struct PendingQueue {
    run: QueueRunState,
    steering: VecDeque<Arc<EnqueuedInput>>,
    follow_up: VecDeque<Arc<EnqueuedInput>>,
    background_input: VecDeque<BackgroundInput>,
    background_generation: Option<u64>,
    background_tasks: usize,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
    cancellation: Option<CancellationToken>,
    enqueue_order: u64,
}

impl PendingQueue {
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
pub struct AgentQueueHandle(Arc<QueueController>);

/// Input that can arrive while a conversation is idle or streaming.
#[derive(Debug, PartialEq, Eq)]
pub enum BackgroundInput {
    Answer(String),
    Notification(String),
}

impl BackgroundInput {
    pub(crate) fn into_model_input(self) -> model::UserInput {
        match self {
            Self::Answer(text) => model::UserInput::text(text),
            Self::Notification(text) => model::UserInput {
                text,
                images: Vec::new(),
                kind: model::UserInputKind::Notification,
            },
        }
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
        completion: impl Future<Output = Option<String>> + Send + 'static,
    ) -> bool {
        let Some(activity) = self.start_task() else {
            return false;
        };
        let runtime = self.runtime.clone();
        runtime.spawn(async move {
            if let Some(input) = completion.await {
                let _ = self.send(BackgroundInput::Notification(input));
            }
            drop(activity);
        });
        true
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
    },
    PluginCommand {
        name: String,
        args: String,
    },
}

impl QueuedInput {
    fn raw(text: String, images: Vec<RawImageContent>) -> Self {
        if images.is_empty() {
            Self::Prepared(model::UserInput::text(text))
        } else {
            Self::Raw { text, images }
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Prepared(input) => &input.text,
            Self::Raw { text, .. } => text,
            Self::PluginCommand { name, .. } => name,
        }
    }

    fn prepare(&self, image_resize: Option<&ModelImageResizeOptions>) -> model::UserInput {
        match self {
            Self::Prepared(input) => input.clone(),
            Self::Raw { text, images } => {
                model::prepare_queued_input(text.clone(), images, image_resize)
            }
            Self::PluginCommand { name, args } => {
                model::UserInput::text(format!("/{name} {args}").trim_end().to_owned())
            }
        }
    }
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
    /// Create an idle queue that is not attached to an [`crate::AgentSession`].
    ///
    /// Background subagent tasks use this as their in-memory inbox so queued
    /// steering and follow-up input is drained at the child run's turn
    /// boundaries with the same semantics as a session queue.
    pub(crate) fn new_detached() -> Self {
        Self::new(SessionDefaults::default())
    }

    pub(crate) fn new(defaults: SessionDefaults) -> Self {
        let state = PendingQueue {
            steering_mode: defaults.steering_mode,
            follow_up_mode: defaults.follow_up_mode,
            ..PendingQueue::default()
        };
        let (updates, _) = watch::channel(queue_snapshot(&state));
        Self(Arc::new(QueueController {
            state: Mutex::new(state),
            updates,
            background_ready: Notify::new(),
            background_runtime: OnceLock::new(),
            prompt_resources: Mutex::default(),
            plugins: Mutex::default(),
            plugin_context: Mutex::default(),
        }))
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

    fn plugin_command(&self, text: &str) -> Option<(String, String)> {
        let trimmed = text.trim_start();
        let rest = trimmed.strip_prefix('/')?;
        let mut parts = rest.splitn(2, |character: char| character.is_whitespace());
        let name = parts.next().unwrap_or_default().trim();
        if name.is_empty() {
            return None;
        }
        let args = parts.next().unwrap_or_default().trim().to_owned();
        let plugins = self
            .0
            .plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        plugins
            .commands()
            .any(|command| command.name == name)
            .then(|| (name.to_owned(), args))
    }

    fn queued_text(
        &self,
        text: String,
        images: Vec<ImageContent>,
        expand: bool,
    ) -> Result<QueuedInput> {
        if let Some((name, args)) = self.plugin_command(&text) {
            return Ok(QueuedInput::PluginCommand { name, args });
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
        }))
    }

    fn queued_raw(&self, text: String, images: Vec<RawImageContent>) -> Result<QueuedInput> {
        if let Some((name, args)) = self.plugin_command(&text) {
            return Ok(QueuedInput::PluginCommand { name, args });
        }
        Ok(QueuedInput::raw(self.expand_prompt(text)?, images))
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
                &skill.path,
                skill.source,
                skill.scope,
            )
        });
        let mut commands = templates
            .chain(skills)
            .map(|(name, kind, description, path, source, scope)| {
                let path = if include_host_paths {
                    path.to_string_lossy()
                } else {
                    path.file_name().unwrap_or_default().to_string_lossy()
                };
                serde_json::json!({
                    "name": name,
                    "description": description,
                    "source": kind,
                    "sourceInfo": {
                        "path": path,
                        "source": source,
                        "scope": scope,
                        "origin": "top-level",
                    },
                })
            })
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

    /// Queue steering input, delivered after the current assistant/tool turn
    /// and before the next model request.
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
                eprintln!("vanora: could not queue steering input: {error:#}");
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
                eprintln!("vanora: could not queue follow-up input: {error:#}");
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

    /// Withdraw the most recently submitted prompt across both pending lanes.
    pub fn take_undo_prompt(&self) -> Option<vanora_protocol::UndoPrompt> {
        let input = {
            let mut state = queue_lock(&self.0.state);
            let last = |queue: &VecDeque<Arc<EnqueuedInput>>| queue.back().map(|input| input.order);
            let input = if last(&state.steering) > last(&state.follow_up) {
                state.steering.pop_back()
            } else {
                state.follow_up.pop_back()
            }?;
            self.publish(&state);
            input
        };
        let input = input.prepare(None);
        Some(vanora_protocol::UndoPrompt {
            text: input.text,
            images: input
                .images
                .into_iter()
                .filter_map(|image| serde_json::to_value(image).ok())
                .collect(),
        })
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

    pub(crate) async fn take_inputs_for_turn(
        &self,
        allow_follow_up: bool,
        image_resize: Option<&ModelImageResizeOptions>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<model::UserInput>> {
        let mut updates = self.subscribe();
        'select_inputs: loop {
            let (behavior, selected) = {
                let mut state = queue_lock(&self.0.state);
                if !cancellation.is_cancelled() && !state.background_input.is_empty() {
                    return Ok(state
                        .background_input
                        .drain(..)
                        .map(BackgroundInput::into_model_input)
                        .collect());
                }
                let (behavior, mode) = if allow_follow_up && state.steering.is_empty() {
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
            if selected.is_empty() || cancellation.is_cancelled() {
                return Ok(Vec::new());
            }

            let mut command_prompts: Vec<model::UserInput> = Vec::new();
            let mut message_inputs: Vec<Arc<EnqueuedInput>> = Vec::new();
            for input in &selected {
                match &input.input {
                    QueuedInput::PluginCommand { name, args } => {
                        let Some(context) = self.plugin_context() else {
                            eprintln!(
                                "vanora: plugin command /{name} was dropped because no plugin context is active"
                            );
                            continue;
                        };
                        match context
                            .plugins
                            .execute_command_with_actions(
                                name,
                                args,
                                &context.cwd,
                                &context.session_id,
                                context.actions.clone(),
                            )
                            .await
                        {
                            Ok(outcome) => {
                                if let Some(prompt) = outcome.prompt {
                                    command_prompts.push(model::UserInput::text(prompt));
                                }
                            }
                            Err(error) => {
                                eprintln!("vanora: plugin command /{name} failed: {error:#}");
                            }
                        }
                    }
                    _ => message_inputs.push(input.clone()),
                }
            }

            let mut prepared: Vec<model::UserInput> = if message_inputs
                .iter()
                .any(|input| matches!(input.input, QueuedInput::Raw { .. }))
            {
                let inputs = message_inputs.clone();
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
                message_inputs
                    .iter()
                    .map(|input| input.prepare(image_resize))
                    .collect()
            };
            prepared.extend(command_prompts);

            let mut state = queue_lock(&self.0.state);
            if cancellation.is_cancelled() {
                return Ok(Vec::new());
            }
            let pending = state.inputs_mut(behavior);
            if !queue_has_prefix(pending, &selected) {
                continue;
            }
            pending.drain(..selected.len());
            self.publish(&state);
            return Ok(prepared);
        }
    }

    pub(crate) fn settle_if_empty(&self) -> bool {
        let mut state = queue_lock(&self.0.state);
        if !state.steering.is_empty()
            || !state.follow_up.is_empty()
            || !state.background_input.is_empty()
        {
            return false;
        }
        // Stop accepting prompts for this run while keeping it active until
        // the owner emits the final event and releases the guard.
        state.run = QueueRunState::SettlingPrompt;
        true
    }

    pub(crate) fn has_pending(&self) -> bool {
        let state = queue_lock(&self.0.state);
        !state.steering.is_empty()
            || !state.follow_up.is_empty()
            || !state.background_input.is_empty()
    }
}

pub(crate) struct QueueRunGuard(AgentQueueHandle);

impl Drop for QueueRunGuard {
    fn drop(&mut self) {
        self.0.finish();
    }
}
