//! Prompt entry points, the agent run they drive, and manual compaction.

use super::session::run_executor_needs_update;
use super::*;

/// Outcome of submitting an authored prompt.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PromptRunResult {
    /// True when a multi-user room message was handled silently (for example
    /// human-only `chitchat` or `[[NO_REPLY]]`) without producing an assistant
    /// response.
    pub silent: bool,
}

struct ActiveTriggerAuthorGuard {
    multi_user: Arc<crate::runtime::multi_user::MultiUserContext>,
}

impl ActiveTriggerAuthorGuard {
    fn set(
        multi_user: &Arc<crate::runtime::multi_user::MultiUserContext>,
        author: Option<crate::protocol::MessageAuthor>,
    ) -> Self {
        multi_user.set_active_trigger_author(author);
        Self {
            multi_user: Arc::clone(multi_user),
        }
    }
}

impl Drop for ActiveTriggerAuthorGuard {
    fn drop(&mut self) {
        self.multi_user.set_active_trigger_author(None);
    }
}

/// Whether watched background work is running in a session whose completions
/// will start a new turn while idle.
fn has_awaited_background_work(
    queue: &AgentQueueHandle,
    executor: &dyn ToolCommandExecutor,
    subagents: &BackgroundSubagentManager,
    workflows: &workflow::WorkflowRegistry,
    session_id: &str,
) -> bool {
    if queue.background_sender().is_none() {
        return false;
    }
    if !agent::watched_running_processes(executor).is_empty() {
        return true;
    }
    if subagents.runs().into_iter().any(|run| {
        !run.status.is_terminal()
            && (session_id.is_empty() || run.parent_session_id.as_deref() == Some(session_id))
    }) {
        return true;
    }
    workflow::workflow_runs(workflows)
        .into_iter()
        .any(|run| run.is_active())
}

/// Text, visible reasoning and tool calls all count as activity on a continuation.
pub(crate) fn goal_turn_has_activity(message: Option<&Value>, tool_calls: usize) -> bool {
    tool_calls > 0
        || message
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks.iter().any(|block| match block["type"].as_str() {
                    Some("text") => block["text"]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty()),
                    Some("thinking") => block["thinking"]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty()),
                    Some("toolCall" | "image") => true,
                    _ => false,
                })
            })
}

pub(crate) fn terminal_failure_assistant_message(
    provider: &provider::ProviderClient,
    error_message: &str,
    aborted: bool,
    partial_text: &str,
    partial_content: Vec<model::PiAssistantContent>,
    thinking_level: Option<String>,
) -> Result<(model::Message, Value)> {
    let (provider_id, api, model_id) = provider.history_identity();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    let stop_reason = if aborted { "aborted" } else { "error" };
    let usage = ProviderUsage::default();
    let content = if partial_content.is_empty() {
        vec![model::PiAssistantContent::Text(model::PiTextContent {
            text: partial_text.to_owned(),
            text_signature: None,
        })]
    } else {
        partial_content
    };
    let completion = model::Completion {
        text: partial_text.to_owned(),
        usage: Some(usage.clone()),
        stop_reason: Some(stop_reason.to_owned()),
        error_message: Some(error_message.to_owned()),
        content,
        ..model::Completion::default()
    };
    let replay = completion.to_pi_assistant_message(
        provider_id,
        api,
        model_id,
        thinking_level,
        "",
        timestamp,
        None,
    );
    let message = model::Message::Assistant {
        text: partial_text.to_owned(),
        tool_calls: Vec::new(),
        usage: Some(usage),
        stop_reason: Some(stop_reason.to_owned()),
        response_id: None,
        replay: Some(Box::new(replay)),
    };
    let event = message.pi_event_value(timestamp)?;
    Ok((message, event))
}

impl AgentSession {
    /// Submit one prompt while retaining prior turns in this conversation.
    pub async fn prompt<F>(&mut self, prompt: String, sink: &mut F) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        self.prompt_with_images(prompt, Vec::new(), sink).await
    }

    /// Submit a text-and-image prompt while retaining prior turns.
    pub async fn prompt_with_images<F>(
        &mut self,
        prompt: String,
        images: Vec<ImageContent>,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        let cancellation = CancellationToken::new();
        self.prompt_with_images_with_cancel(prompt, images, &cancellation, sink)
            .await
    }

    /// Submit a text-and-raw-image prompt. Attachments are resized for the
    /// currently selected model before they are persisted in the transcript.
    pub async fn prompt_with_raw_images<F>(
        &mut self,
        prompt: String,
        images: Vec<RawImageContent>,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        let cancellation = CancellationToken::new();
        self.prompt_with_raw_images_with_cancel(prompt, images, &cancellation, sink)
            .await
    }

    /// Submit one prompt and report that it started immediately. Concurrent
    /// submissions should use the session's [`AgentQueueHandle`] and specify a
    /// steering or follow-up behavior.
    pub async fn prompt_with_disposition<F>(
        &mut self,
        prompt: String,
        sink: &mut F,
    ) -> Result<PromptDisposition>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        self.prompt(prompt, sink).await?;
        Ok(PromptDisposition::Started)
    }

    /// Start one automatic goal turn when an active goal exists.
    ///
    /// The turn input is a hidden developer message, matching the continuation
    /// the runtime starts at an idle boundary, so it never becomes a user turn.
    /// Returns whether a turn ran.
    pub async fn continue_goal<F>(
        &mut self,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<bool>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        if self.permission.plan.is_active() {
            return Ok(false);
        }
        let Some(goal) = self.goal.active() else {
            return Ok(false);
        };
        let goal_id = goal.id;
        let text = crate::runtime::goal::continuation_prompt(goal);
        let _run = self
            .queue
            .start(QueueRunState::Prompt, cancellation.clone())?;
        let mut started = false;
        let result = self
            .run_prepared_prompt(
                text,
                Vec::new(),
                model::UserInputKind::Developer,
                false,
                cancellation,
                &mut |event| {
                    started |= matches!(event, AgentEvent::AgentStart);
                    sink(event)
                },
            )
            .await;
        if let Err(error) = result {
            // Setup can fail before the agent loop starts its turn lifecycle.
            if !started
                && let Ok(Some(event)) = self.record_failed_goal(
                    Some(goal_id),
                    cancellation.is_cancelled(),
                    &format!("{error:#}"),
                )
            {
                let _ = sink(event);
            }
            return Err(error);
        }
        Ok(true)
    }

    fn record_failed_goal(
        &mut self,
        goal_id: Option<u64>,
        cancelled: bool,
        message: &str,
    ) -> Result<Option<AgentEvent>> {
        if goal_id.is_none() || self.goal.current().map(|goal| goal.id) != goal_id {
            return Ok(None);
        }
        let mut next = self.goal.clone();
        let usage_limited =
            !cancelled && crate::runtime::agent::is_permanent_provider_limit_error(message);
        if !next.note_failed_pass(cancelled, usage_limited) {
            return Ok(None);
        }
        append_session_entry_with_trigger(
            self.persistence.as_ref(),
            &self.read_snapshot,
            "goal_state",
            serde_json::to_value(&next)?,
            true,
        )?;
        next.mark_persisted();
        self.goal = next;
        Ok(Some(AgentEvent::GoalTodoStateChanged {
            goal: self.goal.clone(),
            todos: self.todos.clone(),
        }))
    }

    /// Submit one prompt that can be cancelled through a shared token.
    /// User cancellation records the interrupted assistant turn and returns
    /// `Ok(())`. An available partial completion emits `TurnEnd`; cancellation
    /// before any completion emits `AgentCancelled`.
    pub async fn prompt_with_cancel<F>(
        &mut self,
        prompt: String,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        self.prompt_with_images_with_cancel(prompt, Vec::new(), cancellation, sink)
            .await
    }

    /// Start an idle turn with an async question answer or process completion.
    pub async fn prompt_from_background<F>(
        &mut self,
        input: crate::runtime::BackgroundInput,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        let _run = self
            .queue
            .start(QueueRunState::Prompt, cancellation.clone())?;
        let redactor = self
            .multi_user
            .is_privacy_enforced()
            .then_some(self.redactor.as_ref());
        let Some(input) = input.into_model_input(redactor, |run_id| {
            crate::runtime::workflow::collect_completion(
                &self.workflows,
                run_id,
                &mut self.session_allowed_tools,
                &mut *sink,
            )
        }) else {
            return Ok(());
        };
        self.run_prepared_prompt_authored(
            Some(input.text),
            input.images,
            input.kind,
            input.author,
            Some(crate::protocol::MessageIntent::Command),
            false,
            cancellation,
            sink,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn apply_input_hook(&self, text: String) -> Result<Option<String>> {
        if self.plugins.is_empty() {
            return Ok(Some(text));
        }
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        let mut payload = serde_json::json!({
            "text": text,
            "source": "interactive",
        });
        let actions = self.plugin_actions(&CancellationToken::new());
        self.plugins
            .bus_with_actions(Some(actions))
            .input(&mut payload, &self.tool_dir, &session_id)
            .await?;
        if payload.get("action").and_then(Value::as_str) == Some("handled") {
            return Ok(None);
        }
        Ok(Some(
            payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        ))
    }

    /// Run `before_agent_start` and report a plugin-owned reply when one takes
    /// over an eligible user turn. The prompt hook never widens permissions:
    /// takeover only supplies final text, and only for a trusted workspace,
    /// an owner-issued turn, and a session outside multi-user or host-task
    /// delegation.
    pub(crate) async fn apply_before_agent_start(
        &self,
        input: Option<&model::UserInput>,
        allow_takeover: bool,
        cancellation: &CancellationToken,
        system_prompt: String,
    ) -> Result<(String, Option<agent::PluginReply>)> {
        if self.plugins.is_empty() {
            return Ok((system_prompt, None));
        }
        let takeover_eligible = allow_takeover
            && self.workspace_trusted
            && !self.is_host_task()
            && input.is_some_and(|input| {
                input.kind == model::UserInputKind::User
                    && !matches!(input.intent, crate::protocol::MessageIntent::Retry(_))
                    && input
                        .author
                        .as_ref()
                        .is_none_or(|author| author.role.is_owner())
            })
            && !self.multi_user.is_active(&self.messages);
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        // The hook shares the run's cancellation so `loop.abort` from the
        // callback stops this pass instead of a detached token.
        let actions = self.plugin_actions(cancellation);
        let mut hook_prompt = system_prompt.clone();
        agent::append_model_identity(&mut hook_prompt, &self.provider);
        let (appended, takeover) = self
            .plugins
            .bus_with_actions(Some(actions))
            .before_agent_start(
                input,
                &hook_prompt,
                self.interaction
                    .as_ref()
                    .and_then(InteractionClient::submission_ref),
                takeover_eligible,
                &self.tool_dir,
                &session_id,
            )
            .await?;
        let system_prompt = if appended.is_empty() {
            system_prompt
        } else {
            format!("{system_prompt}\n\n{appended}")
        };
        Ok((system_prompt, takeover))
    }

    pub(crate) async fn try_plugin_command(&self, prompt: String) -> Result<Option<String>> {
        let Some((name, args)) = crate::runtime::queue::plugin_command_parts(&prompt) else {
            return Ok(Some(prompt));
        };
        if !self.plugins.commands().any(|command| command.name == name) {
            return Ok(Some(prompt));
        }

        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        let actions = self.plugin_actions(&CancellationToken::new());
        match self
            .plugins
            .execute_command_with_actions(name, args, &self.tool_dir, &session_id, Some(actions))
            .await
        {
            Ok(outcome) => Ok(outcome.prompt),
            Err(error) => {
                log::warn!("vanora: plugin command {name} failed: {error}");
                Ok(None)
            }
        }
    }

    /// Notify plugins that this session is closing. The process-wide manager
    /// stays alive for other sessions.
    pub async fn shutdown_plugins(&mut self) {
        if !self.plugins_started || self.plugins.is_empty() {
            return;
        }
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        let actions = self.plugin_actions(&CancellationToken::new());
        self.plugins
            .bus_with_actions(Some(actions))
            .session_event(
                plugins::PluginEventName::SessionShutdown,
                serde_json::json!({ "reason": "quit" }),
                &self.tool_dir,
                &session_id,
            )
            .await;
        self.plugins_started = false;
    }

    /// Submit a text-and-image prompt that can be cancelled through a shared
    /// token. Cancellation records the interrupted turn before returning.
    pub async fn prompt_with_images_with_cancel<F>(
        &mut self,
        prompt: String,
        images: Vec<ImageContent>,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        let Some(prompt) = self.try_plugin_command(prompt).await? else {
            return Ok(());
        };
        let Some(prompt) = self.apply_input_hook(prompt).await? else {
            return Ok(());
        };
        let _run = self
            .queue
            .start(QueueRunState::Prompt, cancellation.clone())?;
        let prompt = self.queue.expand_prompt(prompt)?;
        self.run_prepared_prompt(
            prompt,
            images,
            model::UserInputKind::User,
            true,
            cancellation,
            sink,
        )
        .await
    }

    pub(crate) async fn run_prepared_prompt<F>(
        &mut self,
        prompt: String,
        images: Vec<ImageContent>,
        kind: model::UserInputKind,
        allow_takeover: bool,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        // The agent loop takes its sink as a `Send` trait object so it compiles
        // once and its future stays `Send` for spawned sessions.
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        self.run_prepared_prompt_authored(
            Some(prompt),
            images,
            kind,
            None,
            None,
            allow_takeover,
            cancellation,
            sink,
        )
        .await?;
        Ok(())
    }

    /// Run `prompt`, or without one the messages that are queued.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_prepared_prompt_authored<F>(
        &mut self,
        prompt: Option<String>,
        images: Vec<ImageContent>,
        kind: model::UserInputKind,
        author: Option<crate::protocol::MessageAuthor>,
        intent: Option<crate::protocol::MessageIntent>,
        allow_takeover: bool,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<PromptRunResult>
    where
        // The agent loop takes its sink as a `Send` trait object so it compiles
        // once and its future stays `Send` for spawned sessions.
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        // A guest may have answered a question of the plugin that wrote this
        // prompt. And nobody's message starts a run on the results of
        // background work: it goes on with what the run that started the work
        // was asked to do.
        let collaborator_run = self.multi_user.is_collaborator_run()
            || (self.collaborator_work && kind == model::UserInputKind::Notification);
        let _author_guard = ActiveTriggerAuthorGuard::set(&self.multi_user, author.clone());
        if collaborator_run {
            self.multi_user.continue_collaborator_run();
        }
        self.sync_multi_user_privacy();
        if self.refresh_request_model()? {
            sink(AgentEvent::SessionModelChanged {
                model: self.model_info()?,
            })?;
            if let Some(level) =
                model_selection::thinking_selection_level_name(self.thinking_selection())
            {
                sink(AgentEvent::SessionThinkingLevelChanged {
                    level: level.to_owned(),
                })?;
            }
        }
        let (provider, _, model) = self.provider.history_identity();
        if crate::runtime::is_signed_out_model(provider, model) {
            anyhow::bail!("No model is selected. Sign in to a provider and select a model first.");
        }
        let _writer = self
            .persistence
            .as_ref()
            .map(Persistence::acquire_writer)
            .transpose()?;
        // Retry after a startup failure so a repaired sandbox can take over.
        self.adopt_available_sandbox().await;
        self.sync_multi_user_privacy();

        let multi_user_active = self.multi_user.is_active(&self.messages);
        let explicit_intent = if let Some(crate::protocol::MessageIntent::Retry(target)) = intent {
            anyhow::ensure!(
                author.as_ref().is_some_and(|a| matches!(
                    a.role,
                    crate::protocol::ParticipantRole::Owner
                        | crate::protocol::ParticipantRole::Paired
                )),
                "retry requires session control"
            );
            let persistence = self
                .persistence
                .as_ref()
                .context("retry requires a saved session")?;
            let mut snapshot = persistence
                .store
                .clear_retry_error(persistence.id, EntryId::from_uuid(target))?;
            let (messages, exclusions, ..) = decode_persisted_session(&snapshot)?;
            self.messages = messages;
            self.tool_workspace
                .reset_read_state(!self.messages.is_empty());
            self.retry_excluded_messages = exclusions;
            self.invalidate_context_usage();
            persistence.remember_index(snapshot.entries.len(), snapshot.active_leaf);
            snapshot.entries.clear();
            snapshot.entries.shrink_to_fit();
            *self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
            crate::protocol::MessageIntent::Auto
        } else {
            intent.unwrap_or_default()
        };
        let mut initial_input = prompt.map(|text| model::UserInput {
            text,
            images,
            kind,
            author,
            intent: explicit_intent,
        });
        let (multi_user_mode, initial_room_class) = if multi_user_active
            && kind == model::UserInputKind::User
            && initial_input.is_some()
        {
            let participants = self.multi_user.participants();
            let active_runs = self.background_subagents.runs();
            let (input_text, input_author) = {
                let input = initial_input.as_ref().expect("initial input present");
                (input.text.as_str(), input.author.as_ref())
            };
            let class = if cancellation.is_cancelled() {
                crate::protocol::RoomMessageClass::Command
            } else {
                Box::pin(crate::runtime::multi_user::classify_room_message(
                    &self.provider,
                    &self.request_options,
                    &participants,
                    &active_runs,
                    &self.messages,
                    input_text,
                    input_author,
                    explicit_intent,
                    cancellation,
                ))
                .await
            };
            match class {
                crate::protocol::RoomMessageClass::Chitchat => {
                    let message = initial_input
                        .take()
                        .expect("initial input present")
                        .into_message_with_class(Some(crate::protocol::RoomMessageClass::Chitchat));
                    let entry_ids =
                        active_message_entry_ids(self.persistence.as_ref(), &self.read_snapshot)?;
                    append_conversation_message(
                        self.persistence.as_ref(),
                        &self.read_snapshot,
                        &message,
                        &entry_ids,
                        None,
                    )?;
                    self.messages.push(message.clone());
                    self.invalidate_context_usage();
                    let timestamp = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64;
                    let event_value = message.pi_event_value(timestamp)?;
                    sink(AgentEvent::AgentStart)?;
                    sink(AgentEvent::MessageStart {
                        message: event_value.clone(),
                    })?;
                    sink(AgentEvent::MessageEnd {
                        message: event_value,
                    })?;
                    sink(AgentEvent::AgentEnd)?;
                    if self.queue.settle_if_empty() {
                        sink(AgentEvent::AgentSettled { aborted: false })?;
                        return Ok(PromptRunResult { silent: true });
                    }
                    // Another input arrived while classifying; run the queued pass.
                    (
                        crate::runtime::multi_user::SuperAgentTurnMode::Command,
                        Some(crate::protocol::RoomMessageClass::Chitchat),
                    )
                }
                crate::protocol::RoomMessageClass::Advise => (
                    crate::runtime::multi_user::SuperAgentTurnMode::Advise,
                    Some(crate::protocol::RoomMessageClass::Advise),
                ),
                crate::protocol::RoomMessageClass::Command => (
                    crate::runtime::multi_user::SuperAgentTurnMode::Command,
                    Some(crate::protocol::RoomMessageClass::Command),
                ),
            }
        } else if multi_user_active {
            (
                crate::runtime::multi_user::SuperAgentTurnMode::Command,
                None,
            )
        } else {
            (
                crate::runtime::multi_user::SuperAgentTurnMode::SingleUser,
                None,
            )
        };

        let effective_tool_allowlist = self.tool_allowlist.clone();
        let privacy_redactor = self
            .multi_user
            .is_privacy_enforced()
            .then(|| Arc::clone(&self.redactor));
        // Model goal actions may create state the session cannot persist (an
        // ephemeral --no-session run) or exceed a configured budget cap.
        self.goal.policy = GoalPolicy {
            persisted: self.persistence.is_some(),
            token_budget_cap: self
                .settings
                .as_ref()
                .and_then(|settings| settings.max_goal_token_budget),
        };
        self.refresh_request_session_id();
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        if matches!(kind, model::UserInputKind::User) {
            self.plugin_auto_turns.store(0, Ordering::Release);
        }
        self.subagent_config.plugin_subagent_paths = self
            .plugins
            .subagent_paths()
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        self.subagent_config.request_options = self.request_options.clone();
        self.subagent_config.request_options.model_speed = None;
        self.subagent_config.provider_overrides = self.runtime_provider_overrides.clone();
        let queue = self.queue.clone();
        let plugin_actions = self.plugin_actions(cancellation);
        self.queue.set_plugin_context(
            Arc::clone(&self.plugins),
            self.tool_dir.clone(),
            session_id.clone(),
            Some(Arc::clone(&plugin_actions)),
        );
        if !self.plugins_started && !self.plugins.is_empty() {
            self.plugins
                .bus_with_actions(Some(Arc::clone(&plugin_actions)))
                .session_event(
                    plugins::PluginEventName::SessionStart,
                    serde_json::json!({
                        "reason": "startup",
                        "sessionId": session_id,
                        "cwd": self.tool_dir.to_string_lossy(),
                    }),
                    &self.tool_dir,
                    &session_id,
                )
                .await;
            self.plugins_started = true;
        }
        let system_prompt = self.system_prompt_with_skills();
        let (system_prompt, mut plugin_takeover) = self
            .apply_before_agent_start(
                initial_input.as_ref(),
                allow_takeover,
                cancellation,
                system_prompt,
            )
            .await?;
        self.subagent_config.system_prompt = system_prompt.clone();
        let retry_control = self.retry_control.clone();
        let retry_policy = self.retry_policy;
        let compaction_settings = self.compaction_settings;
        let compact_tool_catalog = self.compact_tool_catalog();
        let auto_resize_images = Arc::clone(&self.auto_resize_images.enabled);
        let mut recorder = self.checkpoint_recorder();
        let sink_failed = AtomicBool::new(false);
        let live_goals = self.live_goals.upgrade();
        let mut audited_goal = self.goal.active().map(|goal| goal.id);
        let current_goal_request = || {
            live_goals
                .as_ref()
                .is_none_or(|control| control.current_request())
        };
        let mut pass_goal_id = audited_goal;
        let pass_turns = AtomicUsize::new(0);
        let pass_trailing_empty = AtomicUsize::new(0);
        let pass_ended_in_error = AtomicBool::new(false);
        let pass_ended_at_usage_limit = AtomicBool::new(false);
        let pass_open = AtomicBool::new(false);
        let turn_finished = AtomicBool::new(false);
        let assistant_message_open = AtomicBool::new(false);
        let assistant_text = Mutex::new(String::new());
        let assistant_content = Mutex::new(agent::StreamedAssistantContent::default());
        let current_turn = AtomicUsize::new(1);
        let retry_number = AtomicUsize::new(0);
        let notification_plugins = Arc::clone(&self.plugins);
        let notification_actions = Arc::clone(&plugin_actions);
        let notification_cwd = self.tool_dir.clone();
        let notification_session_id = session_id.clone();
        let mut tracked_sink = |event| {
            let synced_in_agent_loop = matches!(
                &event,
                AgentEvent::TurnEnd {
                    tool_calls: 0,
                    stop_reason,
                    ..
                } if !matches!(stop_reason.as_deref(), Some("error" | "aborted" | "steered"))
            );
            if !synced_in_agent_loop
                && let Some((name, payload)) =
                    subscribed_plugin_notification(notification_plugins.as_ref(), &event)
            {
                let plugins = Arc::clone(&notification_plugins);
                let actions = Arc::clone(&notification_actions);
                let cwd = notification_cwd.clone();
                let session_id = notification_session_id.clone();
                tokio::spawn(async move {
                    plugins
                        .bus_with_actions(Some(actions))
                        .session_event(name, payload, &cwd, &session_id)
                        .await;
                });
            }
            match &event {
                AgentEvent::AutoRetryStart { attempt, .. } => {
                    retry_number.store(*attempt as usize, Ordering::Relaxed);
                }
                AgentEvent::AutoRetryEnd { .. } => {
                    retry_number.store(0, Ordering::Relaxed);
                }
                AgentEvent::GoalTodoStateChanged { goal, .. } => {
                    let active_id = goal.active().map(|goal| goal.id);
                    if active_id != audited_goal || !current_goal_request() {
                        // A replacement or resumed goal starts a fresh pass audit.
                        audited_goal = active_id;
                        pass_turns.store(0, Ordering::Relaxed);
                        pass_trailing_empty.store(0, Ordering::Relaxed);
                        pass_ended_in_error.store(false, Ordering::Relaxed);
                    }
                }
                AgentEvent::AgentStart => {
                    if !pass_open.load(Ordering::Relaxed) {
                        current_turn.store(1, Ordering::Relaxed);
                    }
                    pass_open.store(true, Ordering::Relaxed);
                }
                AgentEvent::TurnStart { turn } => {
                    current_turn.store(*turn, Ordering::Relaxed);
                    turn_finished.store(false, Ordering::Relaxed);
                }
                AgentEvent::TurnEnd {
                    turn,
                    stop_reason,
                    error_message,
                    message,
                    tool_calls,
                    ..
                } => {
                    current_turn.store((*turn).saturating_add(1), Ordering::Relaxed);
                    turn_finished.store(true, Ordering::Relaxed);
                    let interrupted = matches!(stop_reason.as_deref(), Some("error" | "aborted"));
                    let current_request = current_goal_request();
                    pass_ended_in_error.store(interrupted && current_request, Ordering::Relaxed);
                    pass_ended_at_usage_limit.store(
                        current_request
                            && stop_reason.as_deref() == Some("error")
                            && error_message.as_deref().is_some_and(
                                crate::runtime::agent::is_permanent_provider_limit_error,
                            ),
                        Ordering::Relaxed,
                    );
                    // The provider retry loop owns failed requests. Only completed
                    // turns can count toward the goal's progress or turn limits.
                    if !interrupted && stop_reason.as_deref() != Some("steered") && current_request
                    {
                        pass_turns.fetch_add(1, Ordering::Relaxed);
                        if goal_turn_has_activity(message.as_ref(), *tool_calls) {
                            pass_trailing_empty.store(0, Ordering::Relaxed);
                        } else {
                            pass_trailing_empty.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                AgentEvent::MessageStart { message }
                    if message.get("role").and_then(Value::as_str) == Some("assistant") =>
                {
                    assistant_message_open.store(true, Ordering::Relaxed);
                    assistant_text
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    assistant_content
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                }
                AgentEvent::MessageEnd { message }
                    if message.get("role").and_then(Value::as_str) == Some("assistant") =>
                {
                    assistant_message_open.store(false, Ordering::Relaxed);
                    assistant_text
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    assistant_content
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                }
                AgentEvent::TextDelta { text }
                    if assistant_message_open.load(Ordering::Relaxed) =>
                {
                    assistant_text
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push_str(text);
                }
                AgentEvent::AssistantStream { event }
                    if assistant_message_open.load(Ordering::Relaxed) =>
                {
                    assistant_content
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .observe_stream_event(event);
                }
                AgentEvent::AgentEnd => pass_open.store(false, Ordering::Relaxed),
                _ => {}
            }
            let result = sink(event);
            if result.is_err() {
                sink_failed.store(true, Ordering::Relaxed);
            }
            result
        };
        let shared_from_start = self.permission.multi_user_privacy;
        let result = async {
            let Self {
                provider,
                credential_type,
                tool_dir,
                host_task_checkout,
                tool_workspace,
                command_executor,
                command_executor_settings,
                messages,
                read_snapshot,
                compaction_active,
                retry_excluded_messages,
                persistence,
                session_search_enabled,
                pending_permission_review,
                pending_notices,
                permission,
                tool_execution_mode,
                interaction,
                goal,
                todos,
                codemode_store,
                workflows,
                session_allowed_tools,
                mcp,
                subagent_config,
                background_subagents,
                request_options,
                configured_reasoning,
                thinking_selection,
                runtime_provider_overrides,
                scoped_models,
                auto_compaction_enabled,
                auto_retry_enabled,
                ultracode_enabled,
                settings,
                pending_switch,
                live_permissions,
                bash_control,
                multi_user,
                project,
                ..
            } = self;
            let session_project_environment = crate::runtime::session::project_environment_variables(project.as_ref());
            let compaction_trigger_percent = settings
                .as_deref()
                .and_then(|settings| settings.compaction_trigger_percent);
            permission.collaborator_run = multi_user.is_collaborator_run();
            tracked_sink(AgentEvent::AgentStart)?;
            if std::mem::take(pending_permission_review) {
                tracked_sink(AgentEvent::Warning {
                    message: "The saved plan had broader sandbox access than this session. Vanora kept the session’s limits. Review them with `/permissions` after leaving plan mode.".to_owned(),
                })?;
            }
            for message in std::mem::take(pending_notices) {
                tracked_sink(AgentEvent::Warning { message })?;
            }
            // MCP startup can spend up to the configured timeout per server.
            // Keep abort responsive during that setup, then let the normal
            // cancelled prompt path persist the user input and close events.
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {},
                _ = mcp.connect(permission, interaction.as_ref()) => {},
            }
            subagent_config.mcp = Some(mcp.clone());
            for message in mcp.take_diagnostics() {
                tracked_sink(AgentEvent::Warning { message })?;
            }
            if let Some(message) = command_executor.take_sandbox_notice() {
                tracked_sink(AgentEvent::Warning { message })?;
            } else if command_executor.sandbox_refusal().is_some() {
                tracked_sink(AgentEvent::Warning {
                    message: "Shell commands are still blocked. Check `vanora sandbox status` (or `/sandbox status` in the TUI).".to_owned(),
                })?;
            }
            let persistence = persistence.as_ref();
            let background_subagents = &*background_subagents;
            tools::request_worktree_cleanup(subagent_config);
            let mut subagent_follow_up = tools::FollowUp::default();
            let session_search = persistence
                .filter(|_| *session_search_enabled)
                .map(|persistence| (&persistence.store, persistence.id));
            let read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>> = read_snapshot;
            let (initial_message_entry_ids, mut recorded_permissions) =
                active_conversation(persistence, read_snapshot)?;
            let session_message_entry_ids = Mutex::new(initial_message_entry_ids);
            // What the model knows comes from the active branch each time, so
            // a resumed, forked or reloaded conversation notices a change too.
            let announced_permissions = Arc::clone(&self.mid_convo_state.announced_permissions);
            announced_permissions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone_from(&recorded_permissions);
            let mut persist = |message: &model::Message| -> Result<()> {
                let mut entry_ids = session_message_entry_ids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let entry = if matches!(message, model::Message::Assistant { stop_reason: Some(reason), .. } if reason == "error") {
                    let mut data = serde_json::to_value(message)?;
                    data["vanoraRetry"] = serde_json::json!({
                        "attempt": retry_number.load(Ordering::Relaxed),
                        "maxAttempts": retry_policy.max_retries,
                    });
                    append_session_entry_with_trigger(persistence, read_snapshot, "message", data, true)?
                } else {
                    let announced = announced_permissions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                        .filter(|announced| recorded_permissions.as_ref() != Some(announced));
                    let entry = append_conversation_message(
                        persistence,
                        read_snapshot,
                        message,
                        &entry_ids,
                        announced.as_ref(),
                    )?;
                    if entry.data.get(ANNOUNCED_PERMISSIONS_FIELD).is_some() {
                        recorded_permissions = announced;
                    }
                    entry
                };
                entry_ids.push(entry.id);
                drop(entry_ids);
                // The outcome of a background agent counts as reported once
                // the saved conversation contains it, and not before.
                match message {
                    model::Message::Notification { text, .. } => {
                        background_subagents.acknowledge_reports(text);
                    }
                    model::Message::ToolResult {
                        content,
                        replay: Some(result),
                        ..
                    } if result.tool_name == "task_get" => {
                        background_subagents.acknowledge_reports(content);
                    }
                    _ => {}
                }
                Ok(())
            };
            let mut persist_retry_exclusion =
                |message_index: usize, reason: &str| -> Result<()> {
                    let entry_id = session_message_entry_ids
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(message_index)
                        .copied()
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "context exclusion has no session message entry ID for index {message_index}"
                            )
                        })?;
                append_session_entry(
                    persistence,
                    read_snapshot,
                    "context_edit",
                    serde_json::json!({
                        "excludeEntryIds": [entry_id.to_string()],
                        "reason": reason,
                        "attempt": retry_number.load(Ordering::Relaxed) + 1,
                        "maxAttempts": retry_policy.max_retries,
                    }),
                )?;
                Ok(())
            };
            let mut persist_goal = |goal: &GoalState| -> Result<()> {
                append_session_entry_with_trigger(
                    persistence,
                    read_snapshot,
                    "goal_state",
                    serde_json::to_value(goal)?,
                    true,
                )?;
                Ok(())
            };
            let mut persist_todos = |todos: &TodoState| -> Result<()> {
                append_session_entry(
                    persistence,
                    read_snapshot,
                    "todo_state",
                    serde_json::to_value(todos)?,
                )?;
                Ok(())
            };
            let mut publish_preview = |input: html_preview::PreviewInput| {
                let preview = HtmlPreviewInfo {
                    id: input.id,
                    title: input.title,
                    revision: uuid::Uuid::new_v4(),
                };
                append_session_entry(
                    persistence,
                    read_snapshot,
                    html_preview::ENTRY_KIND,
                    serde_json::json!({
                        "id": preview.id,
                        "title": preview.title,
                        "revision": preview.revision,
                        "html": input.html,
                    }),
                )?;
                Ok(preview)
            };
            let mut persist_plan = |plan: &PlanState| -> Result<()> {
                append_session_entry(
                    persistence,
                    read_snapshot,
                    "plan_state",
                    serde_json::to_value(plan)?,
                )?;
                Ok(())
            };
            let mut persist_codemode_store = |writes: &codemode::StoreWrites| -> Result<()> {
                append_session_entry(
                    persistence,
                    read_snapshot,
                    "codemode_store",
                    serde_json::to_value(writes)?,
                )?;
                Ok(())
            };
            let mut persist_review_usage = |provider: &str, model: &str, usage: &ProviderUsage| -> Result<()> {
                append_session_entry(
                    persistence,
                    read_snapshot,
                    crate::runtime::session_read::MODEL_USAGE_ENTRY_KIND,
                    serde_json::json!({
                        "provider": provider,
                        "modelId": model,
                        "reason": "automatic_review",
                        "usage": usage,
                    }),
                )?;
                Ok(())
            };

            let mut next_prompt = initial_input.take();
            let mut start_turn = 1;
            let mut start_with_follow_up = false;
            // Only runtime-started turns count toward the automatic turn cap.
            let mut automatic_pass = kind == model::UserInputKind::Developer;
            // Preserve pass-level counters when continuing the same pass after a
            // mid-run model or thinking switch.
            let mut continue_same_pass = false;
            let mut resource_turn = None;
            loop {
                if !continue_same_pass {
                    resource_turn = Some(permission.resources.begin_turn());
                    pass_goal_id = goal.active().map(|goal| goal.id);
                    pass_turns.store(0, Ordering::Relaxed);
                    pass_trailing_empty.store(0, Ordering::Relaxed);
                    pass_ended_in_error.store(false, Ordering::Relaxed);
                    pass_ended_at_usage_limit.store(false, Ordering::Relaxed);
                }
                continue_same_pass = false;
                if pending_switch.has_pending() {
                    apply_pending_switches(
                        provider,
                        subagent_config,
                        request_options,
                        thinking_selection,
                        configured_reasoning,
                        credential_type,
                        runtime_provider_overrides,
                        persistence,
                        read_snapshot,
                        scoped_models,
                        auto_compaction_enabled,
                        auto_retry_enabled,
                        ultracode_enabled,
                        pending_switch,
                        &mut tracked_sink,
                    )
                    .await?;
                }
                // Borrow the provider only for this foreground turn. A model or
                // thinking switch can replace `provider` and `request_options`
                // before the next turn, so the reviewer is rebuilt each pass.
                let reviewer = crate::runtime::auto_review::ProviderAutoReviewer::new(
                    provider,
                    request_options,
                );
                let outcome = Box::pin(agent::run_prompt_with_queue(
                    agent::PromptRunContext {
                        provider,
                        messages,
                        tool_dir,
                        tool_workspace,
                        command_executor,
                        permissions: permission,
                        session_permissions: Some(agent::SessionRunPermissions {
                            resource_turn: &mut resource_turn,
                            executor_handle: &self.command_executor_handle,
                            capabilities: &self.sandbox_capabilities,
                            sandbox_review: interaction.as_ref().is_some_and(InteractionClient::supports_sandbox_review),
                            control: live_permissions.as_ref(),
                            executor_settings: command_executor_settings,
                            multi_user,
                            project_environment: session_project_environment.clone(),
                        }),
                        computer_use: Some(&self.computer_use),
                        browser: self.browser.as_ref().map(|owner| &owner.0),
                        host_task_desktop_workspace: self.host_task_desktop_workspace.as_deref(),
                        reviewer: Some(&reviewer),
                        tool_execution_mode: *tool_execution_mode,
                        interaction: interaction.as_ref(),
                        session_allowed_tools,
                        mcp,
                        plugins: Some(self.plugins.as_ref()),
                        session_id: &session_id,
                        session_search,
                        plugin_actions: Some(&plugin_actions),
                        goal,
                        live_goals: live_goals.as_deref(),
                        automatic_goal: automatic_pass,
                        todos,
                        subagent_config,
                        background_subagents: Some(background_subagents),
                        mid_convo_state: &mut self.mid_convo_state,
                        prompt: next_prompt.take(),
                        plugin_takeover: plugin_takeover.take(),
                        cancellation,
                        system_prompt: &system_prompt,
                        allowed_tools: effective_tool_allowlist.as_ref(),
                        compact_tool_catalog,
                        codemode_store,
                        workflows,
                        queue: Some(&queue),
                        request_options,
                        auto_resize_images: Some(auto_resize_images.as_ref()),
                        auto_compaction_enabled: *auto_compaction_enabled,
                        compaction_settings,
                        compaction_trigger_percent,
                        compaction_active: compaction_active.as_ref(),
                        auto_retry_enabled: *auto_retry_enabled,
                        ultracode_enabled: *ultracode_enabled,
                        retry_policy,
                        retry_control: &retry_control,
                        retry_excluded_messages,
                        message_entry_ids: Some(&session_message_entry_ids),
                        start_turn,
                        start_with_follow_up,
                        pending_switch: Some(pending_switch),
                        multi_user_mode,
                        multi_user: Some(multi_user),
                        redactor: privacy_redactor.as_deref(),
                        initial_room_class,
                    },
                    agent::PromptRunCallbacks {
                        persist: &mut persist,
                        persist_goal: &mut persist_goal,
                        persist_todos: &mut persist_todos,
                        publish_preview: Some(&mut publish_preview),
                        persist_plan: &mut persist_plan,
                        persist_codemode_store: &mut persist_codemode_store,
                        persist_retry_exclusion: &mut persist_retry_exclusion,
                        persist_review_usage: &mut persist_review_usage,
                        sink: &mut tracked_sink,
                    },
                    recorder.as_mut(),
                ))
                .await?;
                if run_executor_needs_update(
                    command_executor.as_ref(),
                    *command_executor_settings,
                    permission,
                ) {
                    *command_executor_settings = rebuild_command_executor_for_session(
                        tool_dir,
                        host_task_checkout.as_deref(),
                        tool_workspace.workspace_trusted,
                        session_project_environment.clone(),
                        command_executor,
                        &self.command_executor_handle,
                        permission,
                        *command_executor_settings,
                    );
                    command_executor.set_strip_sensitive_env(multi_user.is_privacy_enforced());
                }
                let (cancelled, silent) = match outcome {
                    agent::RunPromptOutcome::Cancelled => (true, false),
                    agent::RunPromptOutcome::Completed(_)
                    | agent::RunPromptOutcome::Failed(_)
                    | agent::RunPromptOutcome::NoResponse => (false, false),
                    agent::RunPromptOutcome::Silent => (false, true),
                    agent::RunPromptOutcome::PendingSwitch {
                        next_turn,
                        allow_follow_up,
                    } => {
                        start_turn = next_turn;
                        start_with_follow_up = allow_follow_up;
                        continue_same_pass = true;
                        continue;
                    }
                };
                // End resource access before announcing the end of the user
                // request. A pending model switch above continues the same turn.
                drop(resource_turn.take());
                {
                    let ids = session_message_entry_ids
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    crate::runtime::persistence::archive_compacted_messages(
                        messages,
                        persistence,
                        &ids,
                    );
                }
                start_turn = 1;
                start_with_follow_up = false;
                if cancelled {
                    // A user abort stops the whole run, including live edits made
                    // after the provider request began.
                    if goal.note_failed_pass(true, false) {
                        persist_goal(goal)?;
                        goal.mark_persisted();
                        tracked_sink(AgentEvent::GoalTodoStateChanged {
                            goal: goal.clone(),
                            todos: todos.clone(),
                        })?;
                    }
                    // Pi emits `agent_end` after an aborted run as well. Keep
                    // that completion marker before releasing idle waiters so
                    // headless consumers can settle the prompt consistently.
                    // A cancelled retry already closed its failed pass.
                    if pass_open.load(Ordering::Relaxed) {
                        tracked_sink(AgentEvent::AgentEnd)?;
                    }
                    if persist_completed_rpc_bash_results(
                        bash_control,
                        messages,
                        retry_excluded_messages,
                        persistence,
                        read_snapshot,
                        &mut tracked_sink,
                    )? > 0
                    {
                        let synced = active_message_entry_ids(persistence, read_snapshot)?;
                        *session_message_entry_ids
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = synced;
                    }
                    return Ok((true, false));
                }

                if pass_open.load(Ordering::Relaxed) {
                    tracked_sink(AgentEvent::AgentEnd)?;
                }
                if persist_completed_rpc_bash_results(
                    bash_control,
                    messages,
                    retry_excluded_messages,
                    persistence,
                    read_snapshot,
                    &mut tracked_sink,
                )? > 0
                {
                    let synced = active_message_entry_ids(persistence, read_snapshot)?;
                    *session_message_entry_ids
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = synced;
                }
                if silent && queue.settle_if_empty() {
                    return Ok((false, true));
                }
                let usage_limited = pass_ended_at_usage_limit.load(Ordering::Relaxed);
                let request_goal_id = live_goals.as_ref().and_then(|control| control.request_goal_id()).unwrap_or(pass_goal_id);
                let stopped_at_budget = usage_limited && goal.current().is_some_and(|goal| {
                    Some(goal.id) == request_goal_id && goal.status == crate::runtime::goal::GoalStatus::BudgetLimited
                });
                if !silent && (goal.active().is_some() || stopped_at_budget)
                    && !sink_failed.load(Ordering::Relaxed)
                    && !permission.plan.is_active()
                {
                    let turns = pass_turns.swap(0, Ordering::Relaxed) as u32;
                    let trailing_empty =
                        pass_trailing_empty.swap(0, Ordering::Relaxed) as u32;
                    // Usage is already current from per-response tokens and
                    // per-tool seconds; this pass only advances the audits.
                    if stopped_at_budget || pass_ended_in_error.load(Ordering::Relaxed) {
                        goal.note_failed_pass(false, usage_limited);
                    } else if turns > 0 {
                        goal.note_goal_pass(
                            if automatic_pass { turns } else { 0 },
                            turns,
                            trailing_empty,
                        );
                    }
                    if goal.persistence_due() {
                        persist_goal(goal)?;
                        goal.mark_persisted();
                    }
                    tracked_sink(AgentEvent::GoalTodoStateChanged {
                        goal: goal.clone(),
                        todos: todos.clone(),
                    })?;
                }
                if let Some(control) = &live_goals {
                    control.apply_pending(goal, todos, &mut persist_goal, &mut tracked_sink, None)?;
                }
                // A queued user prompt always wins over automatic work.
                if !sink_failed.load(Ordering::Relaxed)
                    && !permission.plan.is_active()
                    && !pass_ended_in_error.load(Ordering::Relaxed)
                    && !queue.has_pending()
                    && !has_awaited_background_work(
                        &queue,
                        command_executor.as_ref(),
                        background_subagents,
                        &*workflows,
                        &session_id,
                    )
                    && let Some(current) = goal.active()
                {
                    let text = crate::runtime::goal::continuation_prompt(current);
                    next_prompt = Some(model::UserInput::developer(text));
                    automatic_pass = true;
                    tracked_sink(AgentEvent::AgentStart)?;
                    continue;
                }
                // Before it stops, the parent hears about results it has not
                // seen and changes it has not settled.
                if !silent
                    && !sink_failed.load(Ordering::Relaxed)
                    && !permission.plan.is_active()
                    && !pass_ended_in_error.load(Ordering::Relaxed)
                    && multi_user_mode
                        == crate::runtime::multi_user::SuperAgentTurnMode::SingleUser
                    && !queue.has_pending()
                {
                    let can_integrate = permission.effective_sandbox_mode()
                        != SandboxMode::ReadOnly
                        && effective_tool_allowlist
                            .as_ref()
                            .is_none_or(|tools| tools.contains("agent_workspaces"));
                    let follow_up = Box::pin(subagent_follow_up.next(
                        tools::FollowUpContext {
                            config: &*subagent_config,
                            manager: background_subagents,
                            workflows: &*workflows,
                            executor: command_executor.as_ref(),
                            session_allowed_tools: &mut *session_allowed_tools,
                            can_integrate,
                            todos: &*todos,
                            goal: &*goal,
                            messages: messages.as_slice(),
                            cancellation,
                        },
                        &mut tracked_sink,
                    ))
                    .await;
                    if cancellation.is_cancelled() {
                        return Ok((true, false));
                    }
                    if let Some(text) = follow_up {
                        next_prompt = Some(model::UserInput::notification(text));
                        automatic_pass = false;
                        tracked_sink(AgentEvent::AgentStart)?;
                        continue;
                    }
                }
                if queue.settle_if_empty() {
                    return Ok((false, silent));
                }

                // Input queued by an `agent_end` observer starts one more pass
                // against the same transcript before the session settles.
                automatic_pass = false;
                tracked_sink(AgentEvent::AgentStart)?;
            }
        }
        .await;

        // The limits of a collaborator's run end with it, except for what it
        // left in the background, whose results can start another run.
        self.permission.collaborator_run = false;
        self.collaborator_work = (self.collaborator_work || self.multi_user.is_collaborator_run())
            && self.queue.has_background_activity();
        // If the first guest joined during the run, the session still has to
        // end the approvals from before, which the run could not do.
        self.permission.multi_user_privacy = shared_from_start;
        self.publish_sandbox_capabilities();
        // Cancellation and errors retain queued input for the next prompt.
        // Deliver the terminal event before publishing idle so waiters cannot
        // observe a settled queue while its final lifecycle event is pending.
        match result {
            Ok((aborted, silent)) => {
                self.flush_rpc_bash_results(&mut tracked_sink)?;
                tracked_sink(AgentEvent::AgentSettled { aborted })?;
                Ok(PromptRunResult { silent })
            }

            Err(error) => {
                let message = format!("{error:#}");
                let request_goal_id = live_goals
                    .as_ref()
                    .and_then(|control| control.request_goal_id())
                    .unwrap_or(pass_goal_id);
                let cancelled = cancellation.is_cancelled();
                if (cancelled || current_goal_request())
                    && let Ok(Some(event)) = self.record_failed_goal(
                        if cancelled {
                            self.goal.active().map(|goal| goal.id)
                        } else {
                            request_goal_id
                        },
                        cancelled,
                        &message,
                    )
                    && !sink_failed.load(Ordering::Relaxed)
                {
                    let _ = tracked_sink(event);
                }
                let (partial_text, partial_content) =
                    if assistant_message_open.load(Ordering::Relaxed) {
                        let text = assistant_text
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let content = std::mem::take(
                            &mut *assistant_content
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                        )
                        .into_content(&text);
                        (text, content)
                    } else {
                        (String::new(), Vec::new())
                    };
                if !sink_failed.load(Ordering::Relaxed)
                    && pass_open.load(Ordering::Relaxed)
                    && !turn_finished.load(Ordering::Relaxed)
                    && let Ok((failure_message, event_value)) = terminal_failure_assistant_message(
                        &self.provider,
                        &message,
                        cancellation.is_cancelled(),
                        &partial_text,
                        partial_content,
                        self.request_options.thinking_name().map(str::to_owned),
                    )
                {
                    // Only expose the terminal failure in the active context
                    // after its session entry is durable. A failed append must
                    // not leave assistant content the next run can project.
                    let persisted = serde_json::to_value(&failure_message).is_ok_and(|data| {
                        append_session_entry(
                            self.persistence.as_ref(),
                            &self.read_snapshot,
                            "message",
                            data,
                        )
                        .is_ok()
                    });
                    if persisted {
                        self.messages.push(failure_message.clone());
                    }
                    if !assistant_message_open.load(Ordering::Relaxed) {
                        let _ = tracked_sink(AgentEvent::MessageStart {
                            message: event_value.clone(),
                        });
                    }
                    if !sink_failed.load(Ordering::Relaxed) {
                        let _ = tracked_sink(AgentEvent::MessageEnd {
                            message: event_value.clone(),
                        });
                    }
                    if !sink_failed.load(Ordering::Relaxed) {
                        let aborted = cancellation.is_cancelled();
                        let stop_reason = if aborted { "aborted" } else { "error" };
                        let _ = tracked_sink(AgentEvent::TurnEnd {
                            turn: current_turn.load(Ordering::Relaxed),
                            tool_calls: 0,
                            usage: Some(ProviderUsage::default()),
                            stop_reason: Some(stop_reason.to_owned()),
                            response_id: None,
                            error_message: Some(message.clone()),
                            message: Some(event_value),
                            tool_results: Vec::new(),
                        });
                    }
                }
                if !sink_failed.load(Ordering::Relaxed) {
                    let _ = tracked_sink(AgentEvent::AgentError {
                        message: message.clone(),
                    });
                }
                if !sink_failed.load(Ordering::Relaxed) && pass_open.load(Ordering::Relaxed) {
                    let _ = tracked_sink(AgentEvent::AgentEnd);
                }
                let _ = self.flush_rpc_bash_results(&mut tracked_sink);
                if !sink_failed.load(Ordering::Relaxed) {
                    let _ = tracked_sink(AgentEvent::AgentSettled {
                        aborted: cancellation.is_cancelled(),
                    });
                }
                Err(error)
            }
        }
    }

    /// Submit raw image attachments with cancellation support. Image
    /// normalization runs off the async executor and completes before the
    /// session starts persisting the prompt.
    pub async fn prompt_with_raw_images_with_cancel<F>(
        &mut self,
        prompt: String,
        images: Vec<RawImageContent>,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        self.prompt_with_raw_images_authored(prompt, images, None, None, cancellation, sink)
            .await?;
        Ok(())
    }

    /// Submit a raw-image prompt attributed to a server-verified participant
    /// with an optional multi-user intent override (`/chat`, `/advise`).
    pub async fn prompt_with_raw_images_authored<F>(
        &mut self,
        prompt: String,
        images: Vec<RawImageContent>,
        author: Option<crate::protocol::MessageAuthor>,
        intent: Option<crate::protocol::MessageIntent>,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<PromptRunResult>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        if let Some(author) = &author {
            self.multi_user.remember_author(author);
        }
        let (prompt, resolved_intent) = crate::runtime::multi_user::parse_message_shortcut(
            &prompt,
            intent.unwrap_or(crate::protocol::MessageIntent::Auto),
        );
        let intent =
            (resolved_intent != crate::protocol::MessageIntent::Auto).then_some(resolved_intent);
        if intent == Some(crate::protocol::MessageIntent::ChatOnly)
            && prompt.trim().is_empty()
            && images.is_empty()
        {
            return Ok(PromptRunResult { silent: true });
        }
        let can_control = author.as_ref().is_none_or(|a| a.role.can_control_session());
        let allow_expansion =
            can_control && intent != Some(crate::protocol::MessageIntent::ChatOnly);
        // A plugin can ask the room a question before the run starts. What a
        // guest answers then counts for this prompt, and for no later one.
        let _answer_guard = ActiveTriggerAuthorGuard::set(&self.multi_user, None);
        let prompt = if allow_expansion {
            let queued = self.queue.message_count();
            let prompt = match self.try_plugin_command(prompt).await? {
                Some(prompt) => self.apply_input_hook(prompt).await?,
                None => None,
            };
            let Some(prompt) = prompt else {
                if cancellation.is_cancelled() || !self.queue.has_message_after(queued) {
                    return Ok(PromptRunResult { silent: false });
                }
                // A plugin handled the prompt, but this run accepted messages
                // meanwhile, and no other run takes them in.
                let _run = self
                    .queue
                    .start(QueueRunState::Prompt, cancellation.clone())?;
                return self
                    .run_prepared_prompt_authored(
                        None,
                        Vec::new(),
                        model::UserInputKind::User,
                        None,
                        None,
                        false,
                        cancellation,
                        sink,
                    )
                    .await;
            };
            prompt
        } else {
            prompt
        };
        let _run = self
            .queue
            .start(QueueRunState::PreparingPrompt, cancellation.clone())?;
        let prompt = if allow_expansion {
            self.queue.expand_prompt(prompt)?
        } else {
            prompt
        };
        let image_resize = self.image_resize_options().cloned();
        let images = normalize_raw_images_for_model(images, image_resize).await?;
        self.queue.start_prepared_prompt();
        self.run_prepared_prompt_authored(
            Some(prompt),
            images,
            model::UserInputKind::User,
            author,
            intent,
            true,
            cancellation,
            sink,
        )
        .await
    }

    /// Manually compact the current conversation regardless of the automatic
    /// context threshold. The checkpoint is appended to the active session so
    /// resume and fork replay use the same projection as automatic compaction.
    ///
    /// Like Pi's `AgentSession.compact()`, an active run is aborted first and
    /// allowed to settle before compaction begins. Manual compaction never
    /// retries or continues the interrupted turn. The queue is marked busy for
    /// the complete provider request and checkpoint write, so concurrent RPC
    /// callers can reject another compaction deterministically.
    pub async fn compact(
        &mut self,
        custom_instructions: Option<&str>,
    ) -> Result<ManualCompactionResult> {
        self.compact_with_events(custom_instructions, &mut |_| Ok(()))
            .await
    }

    /// Compact the current conversation and report its lifecycle through the sink.
    pub async fn compact_with_events<F>(
        &mut self,
        custom_instructions: Option<&str>,
        sink: &mut F,
    ) -> Result<ManualCompactionResult>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        if self.queue.snapshot().running {
            // Manual compaction outranks an active prompt. Abort and wait for
            // its lifecycle to settle so the checkpoint sees a stable
            // transcript and the queue guard is free for this compaction.
            self.queue.abort();
            self.queue.wait_for_idle().await;
        }
        let cancellation = CancellationToken::new();
        let _run = self
            .queue
            .start(QueueRunState::Compaction, cancellation.clone())?;
        let compaction_active = Arc::clone(&self.compaction_active);
        self.refresh_request_model()?;
        self.refresh_request_session_id();

        sink(AgentEvent::CompactionStart {
            reason: CompactionReason::Manual,
        })?;

        let compaction_started = std::time::Instant::now();
        let result = async {
            tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let _ = self.mcp.take_diagnostics();
                anyhow::bail!("Compaction cancelled");
            }
            _ = self
                .mcp
                .connect(&self.permission, self.interaction.as_ref()) => {},
            }
            for message in self.mcp.take_diagnostics() {
                sink(AgentEvent::Warning { message })?;
            }
            let mut tool_specs = self.model_tool_specs()?;
            let system_prompt = agent::model_system_prompt(
                &self.system_prompt_with_skills(),
                &mut tool_specs,
                &self.provider,
            );
            let persistence = self.persistence.as_ref();
            let read_snapshot = &self.read_snapshot;
            let message_entry_ids = active_message_entry_ids(persistence, read_snapshot)?;
            let session_id = self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .id
                .to_string();
            let plugin_actions = self.plugin_actions(&cancellation);
            let mut persist = |message: &model::Message| -> Result<()> {
                append_conversation_message(
                    persistence,
                    read_snapshot,
                    message,
                    &message_entry_ids,
                    None,
                )?;
                Ok(())
            };
            let compacted = agent::compact_manually(
                &self.provider,
                &self.subagent_config,
                &mut self.messages,
                &tool_specs.specs,
                &system_prompt,
                &cancellation,
                &self.request_options,
                self.auto_retry_enabled,
                self.retry_policy,
                self.compaction_settings,
                compaction_active.as_ref(),
                &self.retry_excluded_messages,
                custom_instructions,
                Some(self.plugins.as_ref()),
                &self.tool_dir,
                &session_id,
                Some(plugin_actions),
                &message_entry_ids,
                &mut persist,
            )
            .await?;
            crate::runtime::persistence::archive_compacted_messages(
                &mut self.messages,
                persistence,
                &message_entry_ids,
            );
            let compaction_tokens = compacted
                .usage
                .as_ref()
                .map_or(0, ProviderUsage::goal_tokens);
            if self
                .goal
                .record_usage_duration(compaction_tokens, compaction_started.elapsed())
            {
                agent::enforce_goal_budget(
                    &mut self.goal,
                    &self.todos,
                    &mut self.messages,
                    &mut persist,
                    &mut |goal| {
                        append_session_entry(
                            persistence,
                            read_snapshot,
                            "goal_state",
                            serde_json::to_value(goal)?,
                        )
                        .map(|_| ())
                    },
                    sink,
                )?;
            }
            Ok(compacted)
        }
        .await;

        match &result {
            Ok(compaction) => {
                sink(AgentEvent::CompactionEnd {
                    reason: CompactionReason::Manual,
                    result: Some(compaction.clone()),
                    aborted: false,
                    will_retry: false,
                    error_message: None,
                })?;
            }
            Err(error) => {
                let aborted = cancellation.is_cancelled();
                sink(AgentEvent::CompactionEnd {
                    reason: CompactionReason::Manual,
                    result: None,
                    aborted,
                    will_retry: false,
                    error_message: (!aborted).then(|| format!("Compaction failed: {error:#}")),
                })?;
            }
        }
        result
    }
}

/// Runs one prompt through the shared headless conversation runtime.
pub async fn run<F>(config: RunConfig, prompt: String, sink: &mut F) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()> + Send,
{
    AgentSession::new(config)?.prompt(prompt, sink).await
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn queued_plugin_command_executes_at_turn_boundary() {
        let directory = tempfile::tempdir().unwrap();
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
                serde_json::json!({ "prompt": "Handled Ada" }).to_string(),
            ),
        );
        let wasm =
            crate::wasm_host::component_builder::build_json_scripted_component(&spec).unwrap();
        std::fs::write(directory.path().join("plugin.wasm"), wasm).unwrap();
        let manifest: plugins::PluginManifest = serde_json::from_value(serde_json::json!({
            "apiVersion": 2,
            "id": "queue-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
        }))
        .unwrap();
        let mut manager = plugins::PluginManager::empty();
        manager
            .load_plugin(manifest, directory.path().to_path_buf())
            .await
            .unwrap();
        let plugins = Arc::new(manager);

        let queue = AgentQueueHandle::new(SessionDefaults::default());
        queue.set_plugins(Arc::clone(&plugins));
        let cancellation = CancellationToken::new();
        let _run = queue
            .start(QueueRunState::Prompt, cancellation.clone())
            .unwrap();
        queue.set_plugin_context(
            plugins,
            directory.path().to_path_buf(),
            "s1".to_owned(),
            None,
        );
        queue
            .prompt("/greet Ada", Some(PromptBehavior::Steer))
            .unwrap();
        let ready = queue
            .take_inputs_for_turn(true, None, &cancellation, None, |_| None)
            .await
            .unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].text, "Handled Ada");
    }

    #[test]
    fn closing_an_empty_run_keeps_it_active_through_settlement() {
        let queue = AgentQueueHandle::new(SessionDefaults::default());
        let run = queue
            .start(QueueRunState::Prompt, CancellationToken::new())
            .unwrap();
        assert!(queue.settle_if_empty());
        assert!(queue.snapshot().running);
        assert!(queue.snapshot().streaming);
        assert!(
            queue
                .prompt("Too late", Some(PromptBehavior::FollowUp))
                .is_err()
        );

        drop(run);
        assert!(!queue.snapshot().running);
        assert!(!queue.snapshot().streaming);
    }

    #[test]
    fn attachment_preparation_obeys_clear_and_abort() {
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (started, blocking_started) = tokio::sync::oneshot::channel();
                let (release, blocked) = tokio::sync::oneshot::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    let _ = started.send(());
                    let _ = blocked.blocking_recv();
                });
                blocking_started.await.unwrap();

                let queue = AgentQueueHandle::new(SessionDefaults::default());
                let cancellation = CancellationToken::new();
                let _run = queue
                    .start(QueueRunState::Prompt, cancellation.clone())
                    .unwrap();
                let image = RawImageContent::from_image_bytes(b"\xff\xd8\xff\xe0").unwrap();

                queue
                    .follow_up_with_raw_images("Clear this", vec![image.clone()])
                    .await
                    .unwrap();
                let prepare = queue.take_inputs_for_turn(true, None, &cancellation, None, |_| None);
                tokio::pin!(prepare);
                assert!(futures_util::poll!(prepare.as_mut()).is_pending());
                assert_eq!(queue.clear_queue().follow_up, ["Clear this"]);
                queue.follow_up("Replacement");
                let ready = tokio::time::timeout(Duration::from_secs(2), prepare)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(ready.len(), 1);
                assert_eq!(ready[0].text, "Replacement");
                assert!(queue.snapshot().follow_up.is_empty());

                queue
                    .follow_up_with_raw_images("Keep this", vec![image])
                    .await
                    .unwrap();
                let prepare = queue.take_inputs_for_turn(true, None, &cancellation, None, |_| None);
                tokio::pin!(prepare);
                assert!(futures_util::poll!(prepare.as_mut()).is_pending());
                cancellation.cancel();
                let ready = tokio::time::timeout(Duration::from_secs(2), prepare)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(ready.is_empty());
                assert_eq!(queue.snapshot().follow_up, ["Keep this"]);

                release.send(()).unwrap();
                blocker.await.unwrap();
            });
    }
}

#[cfg(test)]
mod plugin_loop_tests {
    use super::*;
    use crate::runtime::BackgroundInput;
    use crate::runtime::RunConfig;
    use crate::runtime::ThinkingSelection;
    use crate::runtime::classifier::test_support::{MockResponse, MockTransport};
    use crate::runtime::permissions::PermissionPreset;
    use crate::runtime::provider::ProviderTransport;
    use crate::runtime::provider::{
        ConfiguredProviderRuntime, ProviderKind, ProviderRequestOptions,
    };
    use crate::wasm_host::component_builder::{
        ScriptedAction, ScriptedPluginSpec, build_json_scripted_component,
    };
    use serde_json::{Value, json};

    fn completion(text: &str) -> MockResponse {
        let chunk = json!({
            "id": "fixture",
            "object": "chat.completion.chunk",
            "model": "test-model",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]
        });
        MockResponse::new(200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    }

    fn run_config(root: &std::path::Path, transport: Arc<MockTransport>) -> RunConfig {
        let models = crate::runtime::model_catalog::parse_provider_catalog(
            "fixture",
            json!({"models": [
                {"id": "test-model", "api": "openai-completions"},
                {"id": "worker-model", "api": "openai-completions"}
            ]}),
        )
        .expect("fixture models");
        let transport: Arc<dyn ProviderTransport> = transport;
        RunConfig {
            provider: ProviderKind::with_runtime(
                None,
                ConfiguredProviderRuntime {
                    id: "fixture".into(),
                    name: None,
                    base_url: Some("https://example.test/v1".into()),
                    api_key: None,
                    api: None,
                    headers: Default::default(),
                    auth_header: false,
                    models,
                },
            ),
            api: None,
            model: "test-model".into(),
            api_key: "fixture-key".into(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            tool_dir: root.to_path_buf(),
            workspace_trusted: true,
            no_context_files: true,
            system_prompt: None,
            append_system_prompt: Vec::new(),
            agent_user_dir: root.join("user-agents"),
            agent_project_dir: root.join("project-agents"),
            request_options: ProviderRequestOptions {
                http_transport: Some(transport),
                ..Default::default()
            },
            thinking_selection: ThinkingSelection::Unspecified,
            permission_mode: Default::default(),
            permission_preset: Some(PermissionPreset::FullAccess),
            sandbox_mode: None,
            approval_policy: None,
            auto_review: None,
            tool_execution_mode: Default::default(),
            mcp: Default::default(),
            scoped_models: Vec::new(),
            auto_resize_images: true,
            project: None,
        }
    }

    async fn takeover_plugin(
        root: &std::path::Path,
        id: &str,
        permissions: Value,
    ) -> Arc<plugins::PluginManager> {
        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::ok(json!({"events": ["before_agent_start"]}).to_string());
        spec.hooks.insert(
            "before_agent_start".to_owned(),
            ScriptedAction::ok(json!({"action": "takeover", "text": "Plugin answer"}).to_string()),
        );
        scripted_plugin(root, id, permissions, &spec).await
    }

    async fn scripted_plugin(
        root: &std::path::Path,
        id: &str,
        permissions: Value,
        spec: &ScriptedPluginSpec,
    ) -> Arc<plugins::PluginManager> {
        let plugin_dir = root.join(id);
        std::fs::create_dir_all(&plugin_dir).expect("plugin directory");
        std::fs::write(
            plugin_dir.join("plugin.wasm"),
            build_json_scripted_component(spec).expect("plugin component"),
        )
        .expect("write plugin");
        let manifest: plugins::PluginManifest = serde_json::from_value(json!({
            "apiVersion": 2,
            "id": id,
            "version": "0.1.0",
            "runtime": {"kind": "wasm", "entry": "plugin.wasm"},
            "permissions": permissions,
        }))
        .expect("manifest");
        let mut manager = plugins::PluginManager::empty();
        manager
            .load_plugin(manifest, plugin_dir)
            .await
            .expect("load plugin");
        Arc::new(manager)
    }

    #[tokio::test]
    async fn plugin_takeover_requires_permission_trust_and_a_foreground_user_turn() {
        let workspace = tempfile::tempdir().expect("workspace");
        let plugins_root = tempfile::tempdir().expect("plugins");
        let allowed = takeover_plugin(
            plugins_root.path(),
            "allowed",
            json!({"loop": {"takeover": true}}),
        )
        .await;
        let denied = takeover_plugin(plugins_root.path(), "denied", json!({})).await;

        // An authorized plugin owns the turn and no provider request is made.
        let transport = MockTransport::with_responses(Vec::new());
        let mut session = AgentSession::new(run_config(workspace.path(), Arc::clone(&transport)))
            .expect("session");
        session.set_plugins(Arc::clone(&allowed));
        let mut events = Vec::new();
        session
            .prompt("hello".to_owned(), &mut |event| {
                events.push(event);
                Ok(())
            })
            .await
            .expect("plugin takeover");
        assert_eq!(
            transport.request_count(),
            0,
            "takeover must not call the provider"
        );
        assert!(matches!(
            session.messages.last(),
            Some(model::Message::Assistant { text, .. }) if text == "Plugin answer"
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::TurnEnd {
                turn: 1,
                tool_calls: 0,
                stop_reason: Some(reason),
                ..
            } if reason == "stop"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::MessageEnd { message }
                if message["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|block| block["text"] == "Plugin answer"))
        )));

        // The hook runs, but a plugin without loop.takeover cannot answer for the model.
        let transport = MockTransport::with_responses(vec![completion("provider answer")]);
        let mut session = AgentSession::new(run_config(workspace.path(), Arc::clone(&transport)))
            .expect("session");
        session.set_plugins(denied);
        session
            .prompt("hello".to_owned(), &mut |_| Ok(()))
            .await
            .expect("provider fallback");
        assert_eq!(transport.request_count(), 1);
        assert!(matches!(
            session.messages.last(),
            Some(model::Message::Assistant { text, .. }) if text == "provider answer"
        ));

        // An injected manager cannot grant takeover inside an untrusted workspace.
        let transport = MockTransport::with_responses(vec![completion("provider answer")]);
        let mut config = run_config(workspace.path(), Arc::clone(&transport));
        config.workspace_trusted = false;
        let mut session = AgentSession::new(config).expect("untrusted session");
        session.set_plugins(Arc::clone(&allowed));
        session
            .prompt("hello".to_owned(), &mut |_| Ok(()))
            .await
            .expect("untrusted fallback");
        assert_eq!(transport.request_count(), 1);

        // Runtime background input is model traffic, not an interactive user turn.
        let transport = MockTransport::with_responses(vec![completion("provider answer")]);
        let mut session = AgentSession::new(run_config(workspace.path(), Arc::clone(&transport)))
            .expect("session");
        session.set_plugins(allowed);
        session
            .prompt_from_background(
                BackgroundInput::Answer("background question".to_owned()),
                &CancellationToken::new(),
                &mut |_| Ok(()),
            )
            .await
            .expect("background fallback");
        assert_eq!(transport.request_count(), 1);
    }

    #[tokio::test]
    async fn a_message_queued_while_a_plugin_handles_the_prompt_runs_next() {
        let workspace = tempfile::tempdir().expect("workspace");
        let plugins_root = tempfile::tempdir().expect("plugins");
        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::ok(
            json!({"commands": [{"name": "later", "description": "Queue work"}]}).to_string(),
        );
        spec.commands.insert(
            "later".to_owned(),
            ScriptedAction::Sequence {
                steps: vec![
                    ScriptedAction::HostLoopEnqueue {
                        mode: crate::wasm_host::QueueMode::FollowUp,
                        prompt: "queued work".to_owned(),
                    },
                    ScriptedAction::ok("{}"),
                ],
            },
        );
        let plugins = scripted_plugin(
            plugins_root.path(),
            "later",
            json!({"loop": {"followUp": true}}),
            &spec,
        )
        .await;
        let transport = MockTransport::with_responses(vec![completion("Done")]);
        let mut session = AgentSession::new(run_config(workspace.path(), Arc::clone(&transport)))
            .expect("session");
        session.set_plugins(plugins);
        session
            .prompt_with_raw_images_with_cancel(
                "/later".to_owned(),
                Vec::new(),
                &CancellationToken::new(),
                &mut |_| Ok(()),
            )
            .await
            .expect("run the queued message");
        assert_eq!(transport.request_count(), 1);
        assert!(session.messages.iter().any(|message| matches!(
            message,
            model::Message::UserAt { text, .. } if text == "queued work"
        )));
        assert!(session.queue_handle().snapshot().follow_up.is_empty());
    }

    #[tokio::test]
    async fn plugin_llm_sample_selects_a_configured_model() {
        let workspace = tempfile::tempdir().expect("workspace");
        let transport =
            MockTransport::with_responses(vec![completion("sampled"), completion("sampled")]);
        let session = AgentSession::new(run_config(workspace.path(), Arc::clone(&transport)))
            .expect("session");
        let actions = session.plugin_actions(&CancellationToken::new());
        let sampler = actions.llm_sampler.as_ref().expect("llm sampler");

        let sampled = sampler(json!({"prompt": "hello", "model": "worker-model"}))
            .await
            .expect("sample with selected model");
        assert_eq!(sampled["text"], json!("sampled"));
        assert_eq!(transport.request_body(0)["model"], json!("worker-model"));

        // A model that is not in the catalog is stale external data, not a
        // plugin error: sampling continues with the session's current model.
        let sampled = sampler(json!({"prompt": "hello", "model": "missing-model"}))
            .await
            .expect("sample falls back to the session model");
        assert_eq!(sampled["text"], json!("sampled"));
        assert_eq!(transport.request_count(), 2);
        assert_eq!(transport.request_body(1)["model"], json!("test-model"));
    }

    #[tokio::test]
    async fn plugin_spawn_subagent_validates_the_selected_model() {
        let workspace = tempfile::tempdir().expect("workspace");
        let transport = MockTransport::with_responses(Vec::new());
        let session = AgentSession::new(run_config(workspace.path(), Arc::clone(&transport)))
            .expect("session");
        let actions = session.plugin_actions(&CancellationToken::new());
        let runner = actions.subagent_runner.as_ref().expect("subagent runner");

        // A stale model id is resolved to the session's current model, so only
        // a model that is not a string is a request error.
        for model in [json!(4), json!("")] {
            let error = runner(json!({
                "prompt": "inspect",
                "agent": "worker",
                "model": model
            }))
            .await
            .expect_err("an invalid model must be rejected");
            assert_eq!(
                error.code,
                plugins::PluginErrorCode::InvalidParams,
                "{}",
                error.message
            );
        }
        assert_eq!(
            transport.request_count(),
            0,
            "a rejected request must not start a child run"
        );
    }
}
