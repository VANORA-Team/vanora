//! Session tabs: construction, worker event dispatch, titles and shutdown.

use super::*;

pub(crate) struct Tab {
    pub(crate) id: usize,
    pub(crate) title: String,
    pub(crate) app: App,
    pub(crate) autocomplete_root: Option<PathBuf>,
    pub(crate) git_branch: Option<String>,
    pub(crate) local_resources: Option<LocalTabResources>,
    pub(crate) session_reader: Option<SessionReadHandle>,
    pub(crate) session_name_control: Option<vanora_core::runtime::SessionNameHandle>,
    pub(crate) session_store: Option<SessionStore>,
    pub(crate) session_id: Option<SessionId>,
    pub(crate) bash_control: BashControlHandle,
    pub(crate) queue_control: Option<AgentQueueHandle>,
    pub(crate) host: Option<Arc<str>>,
    /// Canonical working directory reported by the remote Core.
    pub(crate) remote_workspace: Option<Arc<str>>,
    pub(crate) remote_session_id: Option<String>,
    /// Remote tabs send prompts here; a local session takes them on `setting_tx` so prompts
    /// and settings keep one order, and has no prompt channel.
    pub(crate) prompt_tx: Option<mpsc::UnboundedSender<TuiPrompt>>,
    pub(crate) queue_tx: mpsc::UnboundedSender<QueuedInputRequest>,
    pub(crate) dequeue_tx: mpsc::UnboundedSender<()>,
    pub(crate) setting_tx: mpsc::UnboundedSender<SessionSettingRequest>,
    pub(crate) remote_interaction_tx: Option<mpsc::UnboundedSender<RemoteInteractionReply>>,
    pub(crate) cancel_tx: tokio::sync::watch::Sender<CancelCommand>,
    pub(crate) worker: Option<JoinHandle<Result<()>>>,
    pub(crate) interaction_worker: Option<JoinHandle<()>>,
}

pub(crate) struct LocalTabResources {
    pub(crate) directory: PathBuf,
    pub(crate) workspace_trusted: bool,
    pub(crate) agent_user_dir: PathBuf,
    pub(crate) prompt_paths: Vec<PathBuf>,
    pub(crate) skill_paths: Vec<PathBuf>,
    pub(crate) templates: Arc<PromptTemplates>,
    pub(crate) skills: Arc<SkillCatalog>,
    pub(crate) plugin_commands: Vec<PromptAutocompleteItem>,
}

impl LocalTabResources {
    pub(crate) fn autocomplete_items(
        &self,
        enable_skill_commands: bool,
    ) -> Vec<PromptAutocompleteItem> {
        let mut items = prompt_resource_autocomplete_items(
            self.templates.commands(),
            self.skills.iter(),
            enable_skill_commands,
        );
        items.extend(self.plugin_commands.iter().cloned());
        items
    }
}

pub(crate) struct NewTabParams {
    pub(crate) id: usize,
    pub(crate) session: AgentSession,
    pub(crate) settings: SessionSettings,
    pub(crate) provider: ProviderKind,
    pub(crate) api: Option<ProviderApi>,
    pub(crate) model: String,
    pub(crate) model_autocomplete_items: Vec<PromptAutocompleteItem>,
    pub(crate) thinking_autocomplete_items: Vec<PromptAutocompleteItem>,
    pub(crate) scoped_model_options: Vec<ScopedModelOption>,
    pub(crate) keymap: keymap::KeymapCell,
    pub(crate) event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
}

impl Tab {
    fn local_workspace(&self) -> Option<&Path> {
        self.local_resources
            .as_ref()
            .map(|resources| resources.directory.as_path())
    }

    pub(crate) fn branch_source_id(&self) -> Option<SessionId> {
        self.session_id.or_else(|| {
            self.remote_session_id
                .as_deref()
                .and_then(|id| id.parse().ok())
        })
    }

    pub(crate) fn new(params: NewTabParams) -> Self {
        let NewTabParams {
            id,
            mut session,
            settings,
            provider,
            api,
            model,
            model_autocomplete_items,
            thinking_autocomplete_items,
            scoped_model_options,
            keymap,
            event_tx,
        } = params;
        let autocomplete_root = settings.tool_dir.canonicalize().ok();
        let git_branch = read_git_branch(&settings.tool_dir);
        let session_store = Some(settings.store.clone());
        session.enable_session_search();
        session.set_prompt_templates(Arc::clone(&settings.prompt_templates));
        session.set_skill_catalog(Arc::clone(&settings.skills));
        let resources = LocalTabResources {
            directory: settings.tool_dir.clone(),
            workspace_trusted: settings.workspace_trusted,
            agent_user_dir: settings.agent_user_dir.clone(),
            prompt_paths: settings.settings_prompt_paths.clone(),
            skill_paths: settings.settings_skill_paths.clone(),
            templates: settings.prompt_templates.clone(),
            skills: settings.skills.clone(),
            plugin_commands: plugin_prompt_autocomplete_items(session.plugins().commands()),
        };
        let prompt_resource_items =
            resources.autocomplete_items(preferences::current().enable_skill_commands);
        let session_reader = session.session_read_handle();
        let session_name_control = Some(session.session_name_control_handle());
        let bash_control = session.bash_control_handle();
        session.enable_browser_control();
        let computer_use = session.computer_use_control();
        computer_use.enable_local_target_selection();
        let queue_control = Some(session.queue_handle());
        let session_id_value = session.session_id();
        let session_id = session_id_value.map(|id| id.to_string());
        let (interaction_client, interaction_receiver) = InteractionClient::channel();
        session.set_interaction_client(
            interaction_client
                .clone()
                .with_host_coordination(Arc::new(std::sync::atomic::AtomicBool::new(true))),
        );
        let session_name = session.session_name();
        let mut app = App::new(
            provider.name(),
            api.map(|api| api.to_string()),
            &model,
            String::new(),
            session_id,
        );
        app.startup_resources = startup_resources_with_trust(
            settings
                .workspace_trusted
                .then_some(settings.tool_dir.as_path()),
            &settings.prompt_templates,
            &settings.skills,
        );
        if !settings.workspace_trusted {
            app.status = format!(
                "Restricted workspace · {} · Workspace trust in the Host menu",
                sanitize_terminal_text(&settings.tool_dir.to_string_lossy()),
            );
        }
        app.keymap = keymap;
        if !app.keymap.current().diagnostics().is_empty() {
            app.status = format!(
                "{} · Keybindings: {}",
                app.status,
                app.keymap.current().diagnostics().join(" · ")
            );
        }
        app.model_autocomplete_items = model_autocomplete_items;
        app.model_catalog_refresh_sink = Some(ModelCatalogRefreshSink {
            tab_id: id,
            event_tx: event_tx.clone(),
        });
        app.task_completion_notification_mode = settings.task_completion_notification_mode;
        app.http_idle_timeout_ms = settings.settings.http_idle_timeout_ms;
        app.preferred_transport = settings.settings.preferred_transport;
        app.install_telemetry = settings.settings.enable_install_telemetry;
        app.anthropic_extra_usage_warning = settings.settings.anthropic_extra_usage_warning;
        app.branch_summary_skip_prompt = settings.settings.branch_summary_skip_prompt;
        app.thinking_autocomplete_items = thinking_autocomplete_items;
        app.model_thinking_levels = settings.settings.model_thinking_levels.clone();
        app.scoped_model_options = scoped_model_options;
        app.scoped_models = session.scoped_models().to_vec();
        app.prompt_resource_items = prompt_resource_items;
        app.current_model_value = Some(format!("{}/{}", provider.id(), model));
        app.session_name = session_name.clone();
        app.workspace_root = settings
            .tool_dir
            .canonicalize()
            .ok()
            .or_else(|| Some(settings.tool_dir.clone()));
        let queue_status = session.queue_handle().status();
        app.steering_mode = queue_status.steering_mode;
        app.follow_up_mode = queue_status.follow_up_mode;
        app.update_thinking_selection(session.thinking_selection());
        app.auto_resize_images = session.auto_resize_images();
        app.update_agent_settings(
            session.auto_compaction_enabled(),
            session.auto_retry_enabled(),
        );
        app.compaction_trigger_percent = settings.settings.compaction_trigger_percent;
        app.compaction_threshold_path = settings.compaction_threshold_path();
        app.permission_preset = Some(session.permission_preset());
        let (queue_tx, queue_rx) = mpsc::unbounded_channel::<QueuedInputRequest>();
        let (dequeue_tx, dequeue_rx) = mpsc::unbounded_channel::<()>();
        let (setting_tx, setting_rx) = mpsc::unbounded_channel::<SessionSettingRequest>();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(CancelCommand::Idle);
        let interaction_worker = tokio::spawn(forward_interactions(
            id,
            interaction_receiver,
            event_tx.clone(),
        ));
        let worker = tokio::spawn(run_session_worker(SessionWorkerParams {
            tab_id: id,
            session,
            queue_rx,
            dequeue_rx,
            setting_rx,
            cancel_rx,
            event_tx,
        }));
        Self {
            id,
            title: session_name
                .as_deref()
                .map(|name| tab_title(name, id))
                .unwrap_or_else(|| format!("Session {id}")),
            app,
            autocomplete_root,
            git_branch,
            local_resources: Some(resources),
            session_reader,
            session_name_control,
            session_store,
            session_id: session_id_value,
            bash_control,
            queue_control,
            host: None,
            remote_workspace: None,
            remote_session_id: None,
            prompt_tx: None,
            queue_tx,
            dequeue_tx,
            setting_tx,
            remote_interaction_tx: None,
            cancel_tx,
            worker: Some(worker),
            interaction_worker: Some(interaction_worker),
        }
    }

    pub(crate) fn new_remote(
        id: usize,
        connection: RemoteSessionConnection,
        remote: &RemoteSessionMode,
        workspace: Option<vanora_core::protocol::workspace::WorkspaceTrustStatus>,
        history_anchor: Option<EntryId>,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Self {
        let session_id = connection.session_id().to_owned();
        let mut app = App::new(
            "Remote server",
            None,
            "server-configured model",
            String::new(),
            Some(session_id.clone()),
        );
        app.keymap = remote.keymap.clone();
        let model_catalog = remote
            .model_catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        app.model_autocomplete_items = model_catalog.items.clone();
        app.scoped_model_options = model_catalog.scoped_options.clone();
        if matches!(
            remote.access,
            vanora_core::remote::RemoteAccess::Owner
                | vanora_core::remote::RemoteAccess::Paired { .. }
        ) {
            app.remote_provider_auth = Some(login::RemoteProviderAuth::new(
                remote.peer.clone(),
                Arc::clone(&remote.model_catalog),
                model_catalog,
            ));
        }
        app.remote_access = Some(remote.access.clone());
        if let Some(workspace) = &workspace
            && workspace.trusted.is_none()
        {
            hosts::review_attached_workspace(&mut app, remote.host.clone(), &workspace.path);
        }
        app.state = RunState::Connecting;
        app.status = "Loading remote session history…".to_owned();
        if !app.keymap.current().diagnostics().is_empty() {
            app.status = format!(
                "{} · Keybindings: {}",
                app.status,
                app.keymap.current().diagnostics().join(" · ")
            );
        }
        let (prompt_tx, prompt_rx) = mpsc::unbounded_channel::<TuiPrompt>();
        let (queue_tx, queue_rx) = mpsc::unbounded_channel::<QueuedInputRequest>();
        let (dequeue_tx, dequeue_rx) = mpsc::unbounded_channel::<()>();
        let (setting_tx, setting_rx) = mpsc::unbounded_channel::<SessionSettingRequest>();
        let (remote_interaction_tx, remote_interaction_rx) =
            mpsc::unbounded_channel::<RemoteInteractionReply>();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(CancelCommand::Idle);
        let (writer, reader) = connection.into_parts();
        let worker = tokio::spawn(run_remote_session_worker(RemoteSessionWorkerParams {
            tab_id: id,
            session_id: session_id.clone(),
            history_anchor,
            peer: remote.peer.clone(),
            writer,
            reader,
            prompt_rx,
            queue_rx,
            dequeue_rx,
            setting_rx,
            interaction_rx: remote_interaction_rx,
            cancel_rx,
            event_tx,
        }));
        Self {
            id,
            title: host_tab_title(
                remote.host.as_deref(),
                workspace.as_ref().map(|workspace| workspace.path.as_str()),
                format!("Session {id}"),
            ),
            app,
            autocomplete_root: None,
            git_branch: None,
            local_resources: None,
            session_reader: None,
            session_name_control: None,
            session_store: None,
            session_id: None,
            bash_control: BashControlHandle::default(),
            queue_control: None,
            host: remote.host.clone(),
            remote_workspace: workspace.map(|workspace| Arc::from(workspace.path)),
            remote_session_id: Some(session_id),
            prompt_tx: Some(prompt_tx),
            queue_tx,
            dequeue_tx,
            setting_tx,
            remote_interaction_tx: Some(remote_interaction_tx),
            cancel_tx,
            worker: Some(worker),
            interaction_worker: None,
        }
    }

    pub(crate) fn is_remote_session(&self, host: Option<&str>, session_id: &str) -> bool {
        self.host.as_deref() == host && self.remote_session_id.as_deref() == Some(session_id)
    }

    pub(crate) fn set_session_title(&mut self, name: &str) {
        self.title = host_tab_title(
            self.host.as_deref(),
            self.remote_workspace.as_deref(),
            tab_title(name, self.id),
        );
    }
}

fn host_tab_title(host: Option<&str>, workspace: Option<&str>, title: String) -> String {
    match host {
        Some(host) => {
            let label = workspace
                .and_then(|workspace| workspace.rsplit(['/', '\\']).find(|name| !name.is_empty()))
                .map(sanitize_single_line);
            label.map_or_else(
                || format!("{host} · {title}"),
                |label| format!("{host} · {label} · {title}"),
            )
        }
        None => title,
    }
}

pub(crate) fn send_image_auto_resize_request(
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    enabled: bool,
    save_default: bool,
) -> bool {
    setting_tx
        .send(SessionSettingRequest::ImageAutoResize {
            enabled,
            save_default,
        })
        .is_ok()
}

fn dispatch_worker_event(
    tabs: &mut [Tab],
    tab_id: usize,
    event: UiEvent,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let source = tabs.iter().find(|tab| tab.id == tab_id);
    let host = source.and_then(|tab| tab.host.clone());
    let remote_session_id = source.and_then(|tab| tab.remote_session_id.clone());
    let matches_remote = |tab: &Tab, session_id| tab.is_remote_session(host.as_deref(), session_id);
    let session_name_update = match &event {
        UiEvent::SessionNameInfo(name) => Some(name.clone()),
        UiEvent::SessionNameFinished {
            name, error: None, ..
        } => Some(name.clone()),
        UiEvent::SessionTitled(usage) => {
            let Some(tab) = source else {
                return;
            };
            let Some(control) = tab
                .session_name_control
                .as_ref()
                .filter(|control| control.session_id() == usage.session_id())
            else {
                return;
            };
            let _ = tab
                .setting_tx
                .send(SessionSettingRequest::RecordSessionTitle(Arc::clone(usage)));
            // A manual rename may have landed since the model finished.
            Some(control.get())
        }
        _ => None,
    };
    let model_info = match &event {
        UiEvent::ModelInfo(model_info) => Some(model_info.clone()),
        UiEvent::ModelSwitchFinished {
            model_info: Some(model_info),
            ..
        } => Some(model_info.clone()),
        _ => None,
    };
    let thinking_selection = match &event {
        UiEvent::ThinkingInfo(selection) => Some(*selection),
        UiEvent::ThinkingLevelFinished {
            selection: Some(selection),
            ..
        } => Some(*selection),
        _ => None,
    };
    let agent_setting_completion = match &event {
        UiEvent::AgentSettingFinished {
            sync_id,
            setting,
            enabled,
            error,
            uncertain,
            ..
        } => Some(AgentSettingCompletion {
            sync_id: *sync_id,
            setting: *setting,
            enabled: *enabled,
            error: error.clone(),
            uncertain: *uncertain,
        }),
        _ => None,
    };
    let agent_settings_info = match &event {
        UiEvent::AgentSettingsInfo {
            auto_compaction_enabled,
            auto_retry_enabled,
            refresh_sync_id,
        } => Some((
            *auto_compaction_enabled,
            *auto_retry_enabled,
            *refresh_sync_id,
        )),
        _ => None,
    };
    let failed_agent_settings_refresh = match &event {
        UiEvent::AgentSettingsRefreshFailed { sync_id } => Some(*sync_id),
        _ => None,
    };

    let history_changed = matches!(
        &event,
        UiEvent::TreeNavigationFinished { error: None, .. }
            | UiEvent::CheckpointFinished {
                result: Ok(vanora_core::protocol::CheckpointReply::Applied { .. }),
                ..
            }
    );

    if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id) {
        if matches!(&event, UiEvent::ModelSpeedsRefreshed {provider,..} | UiEvent::ModelCatalogRefreshed {provider,..} if provider=="vanora")
            && let Some(reader) = &tab.session_reader
            && let Ok(Some((model, selection))) = reader.active_model_selection()
            && model["provider"] == "vanora"
        {
            tab.app.update_model_info(&model);
            tab.app.update_thinking_selection(selection);
        }
        match event {
            UiEvent::PluginPanelLoaded(request, result) => {
                crate::plugin_panel::deliver(tab, request, result)
            }
            event => tab.app.handle_worker_event(event),
        }
    }
    if history_changed
        && let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id)
        && let Some(reader) = tab.session_reader.clone()
    {
        // The store parses the whole session file, so the re-read runs off the event
        // loop; the reply replaces the history the navigation invalidated.
        let id = tab.app.begin_transcript_refresh();
        let saved = tab.session_store.clone().zip(tab.session_id);
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                let transcript = if let Some((store, session_id)) = saved {
                    transcript_from_session(&store, session_id)
                } else {
                    reader
                        .share_snapshot()
                        .and_then(|snapshot| transcript_from_snapshot(&snapshot))
                };
                transcript.map_err(|error| format!("{error:#}"))
            })
            .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => Err(format!("transcript refresh task failed: {error}")),
            };
            let _ = event_tx.send((tab_id, UiEvent::TranscriptRefreshed { id, result }));
        });
    }

    if let Some(name) = session_name_update {
        for tab in tabs.iter_mut().filter(|tab| {
            tab.id == tab_id
                || remote_session_id
                    .as_deref()
                    .is_some_and(|session_id| matches_remote(tab, session_id))
        }) {
            tab.app.session_name = name.clone();
            if let Some(name) = name.as_deref() {
                tab.set_session_title(name);
            }
        }
    }

    if let (Some(session_id), Some(model_info)) = (remote_session_id.as_deref(), model_info) {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && matches_remote(tab, session_id))
        {
            tab.app.update_model_info(&model_info);
        }
    }
    if let (Some(session_id), Some(selection)) = (remote_session_id.as_deref(), thinking_selection)
    {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && matches_remote(tab, session_id))
        {
            tab.app.update_thinking_selection(selection);
        }
    }
    if let (
        Some(session_id),
        Some((auto_compaction_enabled, auto_retry_enabled, Some(refresh_sync_id))),
    ) = (remote_session_id.as_deref(), agent_settings_info)
    {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && matches_remote(tab, session_id))
        {
            tab.app.apply_agent_settings_info(
                auto_compaction_enabled,
                auto_retry_enabled,
                Some(refresh_sync_id),
            );
        }
    }
    if let (Some(session_id), Some(sync_id)) =
        (remote_session_id.as_deref(), failed_agent_settings_refresh)
    {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && matches_remote(tab, session_id))
        {
            tab.app.mark_agent_settings_refresh_failed(sync_id);
        }
    }
    if let (Some(session_id), Some(completion)) = (
        remote_session_id.as_deref(),
        agent_setting_completion.as_ref(),
    ) {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && matches_remote(tab, session_id))
        {
            let Some(mut pending) = tab.app.shared_agent_setting_pending else {
                continue;
            };
            if pending.sync_id != completion.sync_id {
                continue;
            }
            if completion.uncertain {
                pending.uncertain = true;
                tab.app.shared_agent_setting_pending = Some(pending);
                tab.app.status = format!(
                    "{} result uncertain · waiting for remote state refresh",
                    completion.setting.label()
                );
                let _ = tab
                    .setting_tx
                    .send(SessionSettingRequest::RefreshAgentSettings {
                        sync_id: completion.sync_id,
                    });
                continue;
            }
            tab.app.shared_agent_setting_pending = None;
            if let Some(enabled) = completion.enabled {
                tab.app.update_agent_setting(completion.setting, enabled);
                tab.app.status = format!(
                    "{} set to {} in shared remote session",
                    completion.setting.label(),
                    if enabled { "on" } else { "off" }
                );
            } else {
                tab.app.agent_setting_uncertain.remove(&completion.setting);
                tab.app.status = format!(
                    "{} change failed in shared remote session: {}",
                    completion.setting.label(),
                    sanitize_terminal_text(
                        completion
                            .error
                            .as_deref()
                            .unwrap_or("unknown session setting error")
                    )
                );
            }
        }
    }
    if let (Some(session_id), Some(completion)) = (
        remote_session_id.as_deref(),
        agent_setting_completion.as_ref(),
    ) && completion.uncertain
        && let Some(tab) = tabs
            .iter()
            .find(|tab| tab.id == tab_id && matches_remote(tab, session_id))
    {
        let _ = tab
            .setting_tx
            .send(SessionSettingRequest::RefreshAgentSettings {
                sync_id: completion.sync_id,
            });
    }
}

pub(crate) fn dispatch_worker_event_with_notification(
    tabs: &mut [Tab],
    tab_id: usize,
    event: UiEvent,
    background: bool,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let notification_outcome = match &event {
        UiEvent::PromptFinished { error, .. } => Some(if error.is_some() {
            TaskCompletionOutcome::Failed
        } else {
            TaskCompletionOutcome::Completed
        }),
        UiEvent::Interrupted => Some(TaskCompletionOutcome::Aborted),
        UiEvent::RemotePromptSucceeded => Some(TaskCompletionOutcome::Completed),
        UiEvent::RemotePromptFailed(_) => Some(TaskCompletionOutcome::Failed),
        UiEvent::RemoteTurnInterrupted => Some(TaskCompletionOutcome::Aborted),
        _ => None,
    };
    dispatch_worker_event(tabs, tab_id, event, event_tx);
    let Some(outcome) = notification_outcome else {
        return;
    };
    let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id) else {
        return;
    };
    let Some(prompt) = tab.app.notification_prompt.take() else {
        return;
    };
    let outcome = if matches!(outcome, TaskCompletionOutcome::Completed)
        && tab.app.notification_stop_reason.as_deref() == Some("aborted")
    {
        TaskCompletionOutcome::Aborted
    } else if matches!(outcome, TaskCompletionOutcome::Completed)
        && tab.app.notification_stop_reason.as_deref() == Some("length")
    {
        TaskCompletionOutcome::Incomplete
    } else if matches!(outcome, TaskCompletionOutcome::Completed)
        && (tab.app.notification_stop_reason.as_deref() == Some("error")
            || tab.app.notification_error.is_some())
    {
        TaskCompletionOutcome::Failed
    } else {
        outcome
    };
    let error = tab
        .app
        .notification_error
        .as_deref()
        .or_else(|| tab.app.program_outcome.error_message());
    vanora_core::runtime::notify_task_completion(
        tab.app.task_completion_notification_mode,
        background,
        Some(prompt.as_str()),
        tab.app.notification_assistant_text.as_deref(),
        error,
        outcome,
        true,
    );
}

/// The requester's status while its stored session loads off the event loop.
pub(crate) const RESUME_LOADING_STATUS: &str = "Resuming session…";
pub(crate) const IMPORT_LOADING_STATUS: &str = "Importing session…";

/// Only one local worker can own a session's live conversation state.
pub(crate) fn place_loaded_resume(
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    next_tab_id: &mut usize,
    mode: &SessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    requester: usize,
    loaded: ResumedSessionResult,
) {
    if let Ok(loaded) = loaded.as_ref()
        && let Some(position) = existing_local_tab(tabs, loaded.session.session_id())
    {
        finish_resume_loading(tabs, requester);
        select_tab(tabs, active_tab, position, None);
        open_search_pick(tabs, requester, position, false);
        return;
    }

    let placed = loaded.and_then(|loaded| {
        if let Some(closing) = mode.closing_local_sessions()
            && let Some(id) = loaded.session.session_id()
        {
            closing.check(id).map_err(|error| format!("{error:#}"))?;
        }
        mode.create_tab_from_resumed(*next_tab_id, loaded, event_tx.clone())
            .map_err(|error| format!("{error:#}"))
    });
    let opened = placed.is_ok();
    place_resumed_tab(tabs, active_tab, next_tab_id, requester, placed);
    if opened {
        open_search_pick(tabs, requester, *active_tab, true);
    } else if let Some(requesting) = tabs.iter_mut().find(|tab| tab.id == requester) {
        requesting.app.search_open = None;
    }
}

/// Opens the conversation search of the tab at `position` on the history search match the tab
/// `requester` picked, when that tab is the pick's session. The search lands on the match once
/// the tab is laid out (see `App::pending_search_anchor`). A tab opened for the pick goes back to
/// the search on Esc at its root; a tab that was already open stays the reader's own.
pub(crate) fn open_search_pick(tabs: &mut [Tab], requester: usize, position: usize, opened: bool) {
    let Some(requesting) = tabs.iter_mut().find(|tab| tab.id == requester) else {
        return;
    };
    let Some(pick) = requesting.app.search_open.take() else {
        return;
    };
    let host = requesting.host.clone();
    let remote = requesting.remote_session_id.is_some();
    let Some(tab) = tabs.get_mut(position) else {
        return;
    };
    let matches = if remote {
        tab.is_remote_session(host.as_deref(), &pick.session_id.to_string())
    } else {
        tab.session_id == Some(pick.session_id)
    };
    if !matches {
        return;
    }
    input::open_transcript_search(&mut tab.app, &pick.query);
    if opened {
        tab.app.return_to_search = Some(requester);
    }
}

pub(crate) fn existing_local_tab(tabs: &[Tab], id: Option<SessionId>) -> Option<usize> {
    let id = id?;
    tabs.iter()
        .position(|tab| tab.remote_session_id.is_none() && tab.session_id == Some(id))
}

pub(crate) fn rename_picked_session(
    tabs: &mut [Tab],
    active_tab: usize,
    store: &SessionStore,
    id: SessionId,
    name: &str,
) {
    let result = match existing_local_tab(tabs, Some(id)) {
        Some(position) => {
            let target = &mut tabs[position];
            rename_open_session(target, name, position == active_tab)
        }
        None => store
            .set_display_name(id, name)
            .map_err(anyhow::Error::from),
    };
    finish_saved_session_mutation(
        &mut tabs[active_tab].app,
        id,
        SavedSessionMutation::Rename(name.to_owned()),
        result.map_err(|error| format!("{error:#}")),
    );
}

pub(crate) fn finish_saved_session_mutation(
    app: &mut App,
    id: SessionId,
    mutation: SavedSessionMutation,
    result: std::result::Result<(), String>,
) {
    if let Some(picker) = app.session_picker.as_mut() {
        picker.mutation_pending = false;
    }
    match (mutation, result) {
        (SavedSessionMutation::Rename(name), Ok(())) => {
            if let Some(picker) = app.session_picker.as_mut() {
                picker.finish_rename(id, &name);
            }
            app.status = format!("Renamed session {id} to {}", sanitize_terminal_text(&name));
        }
        (SavedSessionMutation::Delete, Ok(())) => {
            if let Some(picker) = app.session_picker.as_mut() {
                picker.finish_delete(id);
            }
            app.status = format!("Deleted session {id}");
        }
        (mutation, Err(error)) => {
            let verb = match mutation {
                SavedSessionMutation::Rename(_) => "rename",
                SavedSessionMutation::Delete => "delete",
            };
            report_resume_error(app, &format!("Could not {verb} session: {error}"));
        }
    }
}

pub(crate) fn request_remote_saved_session_mutation(
    tab: &mut Tab,
    peer: &RemotePeer,
    session_id: SessionId,
    mutation: SavedSessionMutation,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    if let Some(picker) = tab.app.session_picker.as_mut() {
        picker.mutation_pending = true;
    }
    tab.app.status = match &mutation {
        SavedSessionMutation::Rename(_) => "Renaming session…",
        SavedSessionMutation::Delete => "Deleting session…",
    }
    .to_owned();
    let tab_id = tab.id;
    let event_tx = event_tx.clone();
    let peer = peer.clone();
    tokio::spawn(async move {
        let target = session_id.to_string();
        let result = match &mutation {
            SavedSessionMutation::Rename(name) => peer.rename_saved_session(&target, name).await,
            SavedSessionMutation::Delete => peer.delete_saved_session(&target).await,
        }
        .map_err(|error| {
            if error
                .downcast_ref::<vanora_core::remote::RemoteServerHttpError>()
                .and_then(|error| error.code())
                == Some(vanora_core::remote::RemoteServerHttpErrorCode::SessionInUse)
            {
                "Close all tabs for this session and wait for its work to finish".to_owned()
            } else {
                format!("{error:#}")
            }
        });
        let _ = event_tx.send((
            tab_id,
            UiEvent::SavedSessionMutationFinished {
                session_id,
                mutation,
                result,
            },
        ));
    });
}

fn rename_open_session(tab: &mut Tab, name: &str, is_active: bool) -> Result<()> {
    if tab.app.session_name_pending || (is_active && tab.app.has_pending_session_operation()) {
        bail!("wait for the current session operation to finish before changing its name");
    }
    // The session's handle on its name keeps the change in order with what a running turn
    // saves, so a session that is working can be renamed too.
    tab.session_name_control
        .as_ref()
        .context("session is unavailable")?
        .set(name)?;
    tab.app.session_name = Some(name.to_owned());
    tab.title = tab_title(name, tab.id);
    Ok(())
}

fn finish_resume_loading(tabs: &mut [Tab], requester: usize) {
    if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester)
        && matches!(
            tab.app.status.as_str(),
            RESUME_LOADING_STATUS | IMPORT_LOADING_STATUS
        )
    {
        tab.app.status.clear();
    }
}

/// Builds the tab a branch created off the event loop, or reports why it could not open.
#[allow(clippy::too_many_arguments)]
pub(crate) fn place_branched_tab(
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    next_tab_id: &mut usize,
    mode: &SessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    requester: usize,
    result: BranchedSessionResult,
) {
    match result {
        Ok((loaded, prefill)) => {
            match mode.create_tab_from_resumed(*next_tab_id, loaded, event_tx.clone()) {
                Ok(mut tab) => {
                    prefill.install(&mut tab.app);
                    finish_branch_loading(tabs, requester);
                    let requester_is_active = tabs[*active_tab].id == requester;
                    tabs.push(tab);
                    if requester_is_active {
                        *active_tab = tabs.len() - 1;
                    }
                    *next_tab_id += 1;
                }
                Err(error) => {
                    if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
                        tab.app.status = format!("Could not open branch: {error:#}");
                    }
                }
            }
        }
        Err(error) => {
            if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
                tab.app.status = format!("Could not open branch: {error}");
            }
        }
    }
}

/// Makes the one tab a resume built the active tab, or reports the failure on the tab that asked
/// for the resume and leaves the tab list alone.
pub(crate) fn place_resumed_tab(
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    next_tab_id: &mut usize,
    requester: usize,
    placed: std::result::Result<Tab, String>,
) {
    match placed {
        Ok(tab) => {
            finish_resume_loading(tabs, requester);
            tabs.push(tab);
            *active_tab = tabs.len() - 1;
            *next_tab_id += 1;
        }
        // Events name the tab by id, which is not its position once another tab has closed.
        Err(error) => {
            if let Some(requesting_tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
                report_resume_error(
                    &mut requesting_tab.app,
                    &format!("Could not resume session: {error}"),
                );
            }
        }
    }
}

/// Start receiving worker events after the tab can receive them in the event loop.
pub(crate) fn place_remote_tab(
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    requester: usize,
    placed: std::result::Result<ConnectedRemoteTab, String>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    match placed {
        Ok(ConnectedRemoteTab {
            id,
            remote,
            connection,
            workspace,
            prefill,
            history_anchor,
            managed_task_id,
        }) => {
            let mut tab = Tab::new_remote(
                id,
                connection,
                &remote,
                workspace,
                history_anchor,
                event_tx.clone(),
            );
            tab.app.host_tasks.managed_task_id = managed_task_id;
            if let Some(prefill) = prefill {
                prefill.install(&mut tab.app);
                finish_branch_loading(tabs, requester);
            }
            if let Some(session_id) = tab.remote_session_id.as_deref()
                && let Some(pending) = tabs
                    .iter()
                    .filter(|source| source.is_remote_session(tab.host.as_deref(), session_id))
                    .find_map(|source| source.app.pending_remote_agent_setting())
            {
                tab.app.shared_agent_setting_pending = Some(pending);
                tab.app.status = format!(
                    "Waiting for {} update in shared remote session",
                    pending.setting.label()
                );
                if pending.uncertain {
                    let _ = tab
                        .setting_tx
                        .send(SessionSettingRequest::RefreshAgentSettings {
                            sync_id: pending.sync_id,
                        });
                }
            }
            let requester_is_active = tabs[*active_tab].id == requester;
            finish_resume_loading(tabs, requester);
            tabs.push(tab);
            if history_anchor.is_some() {
                let position = tabs.len() - 1;
                open_search_pick(tabs, requester, position, true);
            }
            if requester_is_active {
                *active_tab = tabs.len() - 1;
            }
        }
        Err(error) => {
            if let Some(requesting_tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
                requesting_tab.app.search_open = None;
                report_resume_error(
                    &mut requesting_tab.app,
                    &format!("Could not open remote session · {error}"),
                );
            }
        }
    }
}

fn finish_branch_loading(tabs: &mut [Tab], requester: usize) {
    if let Some(source) = tabs.iter_mut().find(|tab| tab.id == requester)
        && matches!(
            source.app.status.as_str(),
            "Cloning session…" | "Opening branch…"
        )
    {
        source.app.status.clear();
    }
}

pub(crate) fn reset_double_key_timers(app: &mut App) {
    app.last_ctrl_c = None;
    app.last_escape = None;
}

fn read_git_branch(dir: &Path) -> Option<String> {
    let git = dir.join(".git");
    let head = if git.is_dir() {
        git.join("HEAD")
    } else {
        let contents = std::fs::read_to_string(&git).ok()?;
        let gitdir = contents.strip_prefix("gitdir:")?.trim();
        let gitdir = Path::new(gitdir);
        let gitdir = if gitdir.is_absolute() {
            gitdir.to_path_buf()
        } else {
            dir.join(gitdir)
        };
        gitdir.join("HEAD")
    };
    let head = std::fs::read_to_string(head).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
}

pub(crate) fn tab_title(prompt: &str, id: usize) -> String {
    const MAX_TAB_TITLE_WIDTH: usize = 18;
    let prompt = sanitize_single_line(prompt);
    if prompt.is_empty() {
        return format!("Session {id}");
    }
    if display_width(&prompt) <= MAX_TAB_TITLE_WIDTH {
        return prompt;
    }
    let ellipsis = "…";
    let budget = MAX_TAB_TITLE_WIDTH.saturating_sub(display_width(ellipsis));
    let mut title = String::new();
    let mut width = 0usize;
    for grapheme in prompt.graphemes(true) {
        let grapheme_width = grapheme_width(grapheme);
        if width.saturating_add(grapheme_width) > budget {
            break;
        }
        title.push_str(grapheme);
        width = width.saturating_add(grapheme_width);
    }
    format!("{title}{ellipsis}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabActivity {
    Running,
    Waiting,
    Error,
    Idle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabHit {
    pub(crate) index: usize,
    pub(crate) agent: Option<AgentKey>,
    pub(crate) start: u16,
    pub(crate) end: u16,
    pub(crate) close_start: u16,
    pub(crate) close_end: u16,
}

/// The strip and keyboard traverse the same order. Session indices still identify workers,
/// including when several views of the same worker are open.
pub(crate) fn tab_targets(tabs: &[Tab]) -> impl Iterator<Item = (usize, Option<&AgentKey>)> {
    tabs.iter().enumerate().flat_map(|(index, tab)| {
        std::iter::once((index, None))
            .chain(tab.app.agent_tabs.keys().map(move |key| (index, Some(key))))
    })
}

pub(crate) fn select_tab(
    tabs: &mut [Tab],
    active: &mut usize,
    index: usize,
    agent: Option<AgentKey>,
) {
    let Some(tab) = tabs.get_mut(index) else {
        return;
    };
    if let Some(key) = agent {
        // A team member may have left since the frame that supplied the hit.
        if !tab.app.agent_tabs.contains_key(&key) {
            return;
        }
        tab.app.open_agent(key);
    } else {
        tab.app.blur_agents();
    }
    *active = index;
    reset_double_key_timers(&mut tab.app);
}

pub(crate) fn cycle_tab(tabs: &mut [Tab], active: &mut usize, forward: bool) {
    let targets = tab_targets(tabs).collect::<Vec<_>>();
    let current = (*active, tabs[*active].app.agent_view.as_ref());
    let Some(position) = targets.iter().position(|target| *target == current) else {
        return;
    };
    let next = if forward {
        (position + 1) % targets.len()
    } else {
        position.checked_sub(1).unwrap_or(targets.len() - 1)
    };
    let (index, key) = targets[next];
    select_tab(tabs, active, index, key.cloned());
}

/// How long a closing tab waits for its workers before detaching them.
const SHUTDOWN_WORKER_GRACE: Duration = Duration::from_millis(300);

/// The closed tab's id and the worker handles its caller may still choose to wait for.
pub(crate) type TabWorkers = (
    usize,
    Option<JoinHandle<Result<()>>>,
    Option<JoinHandle<()>>,
);

/// Tells the tab's session to shut down and takes its worker handles, so the caller decides
/// whether to wait for them.
fn begin_tab_shutdown(tab: Tab) -> TabWorkers {
    let Tab {
        id,
        mut app,
        prompt_tx,
        queue_tx,
        setting_tx,
        cancel_tx,
        worker,
        interaction_worker,
        ..
    } = tab;
    app.abandon_interactions();
    cancel_tx.send_replace(CancelCommand::Shutdown);
    drop(prompt_tx);
    drop(queue_tx);
    drop(setting_tx);
    drop(cancel_tx);
    (id, worker, interaction_worker)
}

/// Hands a closed tab's workers to a task that waits for them with a grace window. The event
/// loop does not wait: a worker parked in a long tool call must not hold a frame back.
pub(crate) fn detach_tab(
    tab: Tab,
    closing_local_sessions: Option<&ClosingLocalSessions>,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
) {
    let session_id = tab.session_id;
    let (tab_id, mut worker, interaction_worker) = begin_tab_shutdown(tab);
    if let Some((closing, id)) = closing_local_sessions.zip(session_id)
        && let Some(worker) = worker.take()
    {
        closing.track(id, worker);
    }
    tokio::spawn(async move {
        if let Some(worker) = worker {
            let _ = time::timeout(SHUTDOWN_WORKER_GRACE, worker).await;
        }
        if let Some(interaction_worker) = interaction_worker {
            let _ = time::timeout(SHUTDOWN_WORKER_GRACE, interaction_worker).await;
        }
    });
    drain_tab_events(tab_id, event_rx, deferred_events);
}

pub(crate) async fn shutdown_tab(
    tab: Tab,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
) {
    let (tab_id, worker, interaction_worker) = begin_tab_shutdown(tab);
    // Exit must never wait on a worker that is parked in a long tool call.
    if let Some(worker) = worker {
        let _ = time::timeout(SHUTDOWN_WORKER_GRACE, worker).await;
    }
    if let Some(interaction_worker) = interaction_worker {
        let _ = time::timeout(SHUTDOWN_WORKER_GRACE, interaction_worker).await;
    }
    drain_tab_events(tab_id, event_rx, deferred_events);
}

/// Drops the queued events that name a tab that no longer exists.
fn drain_tab_events(
    tab_id: usize,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
) {
    let mut deferred = VecDeque::new();
    while let Some((event_tab_id, event)) = deferred_events.pop_front() {
        if event_tab_id == tab_id {
            reject_shutdown_event(event);
        } else {
            deferred.push_back((event_tab_id, event));
        }
    }
    *deferred_events = deferred;

    while let Ok((event_tab_id, event)) = event_rx.try_recv() {
        if event_tab_id == tab_id {
            reject_shutdown_event(event);
        } else {
            deferred_events.push_back((event_tab_id, event));
        }
    }
}

fn reject_shutdown_event(event: UiEvent) {
    if let UiEvent::Interaction(request) = event {
        deny_or_drop_interaction(request);
    }
}

pub(crate) fn deny_or_drop_interaction(request: UiInteractionRequest) {
    // Remote interactions are left unresolved when this tab detaches.
    let UiInteractionRequest::Local(request) = request else {
        return;
    };
    let denial = match request.kind() {
        InteractionKind::Permission { .. } => {
            Some(InteractionResponse::Permission(PermissionDecision::Deny))
        }
        InteractionKind::PlanApproval { .. } => Some(InteractionResponse::Plan(PlanDecision::Deny)),
        InteractionKind::Question { .. } | InteractionKind::HostCoordination { .. } => None,
    };
    if let Some(denial) = denial {
        let _ = request.respond(denial);
    }
}

async fn forward_interactions(
    tab_id: usize,
    mut receiver: InteractionReceiver,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    while let Some(event) = receiver.recv().await {
        let event = match event {
            InteractionEvent::Request(request) => {
                UiEvent::Interaction(UiInteractionRequest::Local(request))
            }
            InteractionEvent::Withdrawn(id) => UiEvent::InteractionWithdrawn(id),
        };
        if event_tx.send((tab_id, event)).is_err() {
            break;
        }
    }
}

/// Opens a new session in a tab of its own: the new-tab key and the tab strip's `+` both land
/// here.
///
/// A local session opens at once and becomes the active tab. A remote host opens it in the
/// background, and the tab arrives once the host answers; the requesting tab shows the wait.
pub(crate) async fn open_new_tab(
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    mode: &SessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    next_tab_id: &mut usize,
) {
    match mode {
        SessionMode::Remote(remote) => {
            let tab = &mut tabs[*active_tab];
            tab.app.status = RESUME_LOADING_STATUS.to_owned();
            remote.request_tab(RemoteTabTarget::New, tab, next_tab_id, event_tx);
        }
        SessionMode::Local(_) => {
            let workspace = tabs[*active_tab].local_workspace();
            match mode
                .create_tab(*next_tab_id, workspace, event_tx.clone())
                .await
            {
                Ok(tab) => {
                    tabs.push(tab);
                    *active_tab = tabs.len() - 1;
                    *next_tab_id += 1;
                }
                Err(error) => {
                    tabs[*active_tab].app.status = format!(
                        "Could not open session · {}",
                        sanitize_terminal_text(&format!("{error:#}"))
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn close_tab_at(
    index: usize,
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    mode: &SessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
    next_tab_id: &mut usize,
) -> Result<bool> {
    if tabs.is_empty() {
        return Ok(false);
    }
    *active_tab = index.min(tabs.len() - 1);
    let closing_local_sessions = mode.closing_local_sessions();

    if tabs.len() == 1 {
        if matches!(&mode, SessionMode::Remote(_)) {
            let tab = tabs.remove(*active_tab);
            detach_tab(tab, closing_local_sessions, event_rx, deferred_events);
            return Ok(true);
        }
        let workspace = tabs[*active_tab].local_workspace();
        match mode
            .create_tab(*next_tab_id, workspace, event_tx.clone())
            .await
        {
            Ok(replacement) => {
                let old_tab = tabs.remove(*active_tab);
                detach_tab(old_tab, closing_local_sessions, event_rx, deferred_events);
                tabs.push(replacement);
                *next_tab_id += 1;
                *active_tab = 0;
            }
            Err(error) => {
                let message = format!("Cannot open replacement session: {error:#}");
                tabs[*active_tab].app.transcript.push_str(&format!(
                    "\n[tab not closed] {}\n",
                    sanitize_terminal_text(&message)
                ));
                tabs[*active_tab].app.status = "Could not open a replacement session".to_owned();
            }
        }
    } else {
        let tab = tabs.remove(*active_tab);
        let host = tab.host.clone();
        let remote_session_id = tab.remote_session_id.clone();
        let pending_setting = tab
            .app
            .pending_remote_agent_setting()
            .filter(|pending| pending.owner_tab_id == tab.id);
        detach_tab(tab, closing_local_sessions, event_rx, deferred_events);
        if let (Some(session_id), Some(pending)) = (remote_session_id.as_deref(), pending_setting) {
            for sibling in tabs
                .iter_mut()
                .filter(|sibling| sibling.is_remote_session(host.as_deref(), session_id))
            {
                let refresh_setting =
                    sibling
                        .app
                        .shared_agent_setting_pending
                        .as_mut()
                        .and_then(|shared| {
                            if shared.sync_id == pending.sync_id {
                                shared.uncertain = true;
                                Some(shared.setting)
                            } else {
                                None
                            }
                        });
                if let Some(setting) = refresh_setting {
                    sibling.app.status = format!(
                        "{} result uncertain · waiting for remote state refresh",
                        setting.label()
                    );
                    let _ = sibling
                        .setting_tx
                        .send(SessionSettingRequest::RefreshAgentSettings {
                            sync_id: pending.sync_id,
                        });
                }
            }
        }
        *active_tab = (*active_tab).min(tabs.len() - 1);
    }
    if let Some(tab) = tabs.get_mut(*active_tab) {
        reset_double_key_timers(&mut tab.app);
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_title_truncates_by_grapheme_display_width() {
        assert_eq!(tab_title("123456789012345678", 1), "123456789012345678");
        let ascii_long = tab_title("1234567890123456789", 1);
        assert_eq!(ascii_long, "12345678901234567…");
        assert!(display_width(&ascii_long) <= 18);

        // Nine full-width CJK characters occupy exactly 18 columns and fit untouched.
        let nine_cjk = "日本語日本語日本語";
        assert_eq!(tab_title(nine_cjk, 1), nine_cjk);
        assert_eq!(display_width(&tab_title(nine_cjk, 1)), 18);

        // Eighteen CJK characters must not expand to 36 columns.
        let eighteen_cjk = "日本語日本語日本語日本語日本語日本語";
        let truncated_cjk = tab_title(eighteen_cjk, 1);
        assert_eq!(truncated_cjk, "日本語日本語日本…");
        assert!(display_width(&truncated_cjk) <= 18);

        // ZWJ emoji sequences and combining marks stay intact as whole grapheme clusters.
        let family = "👨\u{200d}👩\u{200d}👧\u{200d}👦";
        let mixed = format!("{family}e\u{0301}日本語テスト{family}末尾");
        let truncated_mixed = tab_title(&mixed, 2);
        assert!(truncated_mixed.ends_with('…'));
        assert!(
            display_width(&truncated_mixed) <= 18,
            "width={} for {truncated_mixed:?}",
            display_width(&truncated_mixed)
        );
        let kept = truncated_mixed.trim_end_matches('…');
        let kept_graphemes = kept.graphemes(true).collect::<Vec<_>>();
        let source_graphemes = mixed.graphemes(true).collect::<Vec<_>>();
        assert_eq!(kept_graphemes, &source_graphemes[..kept_graphemes.len()]);
        assert_eq!(kept_graphemes[0], family);
        assert_eq!(kept_graphemes[1], "e\u{0301}");
    }
}
