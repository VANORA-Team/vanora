//! Session tabs: construction, worker event dispatch, titles and shutdown.

use super::*;

/// One conversation, shown and driven through the Core that runs it.
pub(crate) struct Tab {
    pub(crate) id: usize,
    pub(crate) title: String,
    pub(crate) app: App,
    /// The conversation's folder, when its Core runs on this machine, for
    /// path completion and the status line.
    pub(crate) autocomplete_root: Option<PathBuf>,
    pub(crate) git_branch: Option<String>,
    /// The conversation's ID, when its Core shares this machine's session store.
    pub(crate) session_id: Option<SessionId>,
    pub(crate) host: Option<Arc<str>>,
    /// Canonical working directory reported by the Core.
    pub(crate) remote_workspace: Option<Arc<str>>,
    pub(crate) remote_session_id: Option<String>,
    pub(crate) prompt_tx: Option<mpsc::UnboundedSender<TuiPrompt>>,
    pub(crate) queue_tx: mpsc::UnboundedSender<QueuedInputRequest>,
    pub(crate) dequeue_tx: mpsc::UnboundedSender<()>,
    pub(crate) setting_tx: mpsc::UnboundedSender<SessionSettingRequest>,
    pub(crate) remote_interaction_tx: Option<mpsc::UnboundedSender<RemoteInteractionReply>>,
    pub(crate) cancel_tx: tokio::sync::watch::Sender<CancelCommand>,
    pub(crate) worker: Option<JoinHandle<Result<()>>>,
    pub(crate) interaction_worker: Option<JoinHandle<()>>,
    /// The conversation runs in a Core this process hosts (`--no-daemon`),
    /// which no other client reaches: closing the tab ends what it started.
    pub(crate) private_core: bool,
    /// This tab shows the history search page instead of a conversation; it borrows the source
    /// tab's host and session scope but is not a view of that session.
    pub(crate) history_search_tab: bool,
}

impl Tab {
    pub(crate) fn branch_source_id(&self) -> Option<SessionId> {
        if self.history_search_tab {
            return None;
        }
        self.session_id.or_else(|| {
            self.remote_session_id
                .as_deref()
                .and_then(|id| id.parse().ok())
        })
    }

    /// A tab that hosts the history search page opened from `source`, leaving `source` itself
    /// untouched.
    pub(crate) fn new_history_search(source: &Tab, id: usize) -> Self {
        let mut app = App::new(
            "Remote server",
            None,
            "server-configured model",
            String::new(),
            source.remote_session_id.clone(),
        );
        app.keymap = source.app.keymap.clone();
        app.remote_access = source.app.remote_access.clone();
        app.workspace_root = source.app.workspace_root.clone();
        app.local_core = source.app.local_core;
        app.host_autocomplete_items = Arc::clone(&source.app.host_autocomplete_items);
        let (queue_tx, _) = mpsc::unbounded_channel();
        let (dequeue_tx, _) = mpsc::unbounded_channel();
        let (setting_tx, _) = mpsc::unbounded_channel();
        let (cancel_tx, _) = tokio::sync::watch::channel(CancelCommand::Idle);
        Self {
            id,
            title: "Search history".to_owned(),
            app,
            autocomplete_root: source.autocomplete_root.clone(),
            git_branch: source.git_branch.clone(),
            session_id: None,
            host: source.host.clone(),
            remote_workspace: source.remote_workspace.clone(),
            remote_session_id: source.remote_session_id.clone(),
            prompt_tx: None,
            queue_tx,
            dequeue_tx,
            setting_tx,
            remote_interaction_tx: None,
            cancel_tx,
            worker: None,
            interaction_worker: None,
            private_core: false,
            history_search_tab: true,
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
        // A folder on this machine was reviewed in the terminal before the Core opened it, and
        // `/workspace-trust` manages it. Another host's folder can only be reviewed there.
        if let Some(workspace) = &workspace
            && workspace.trusted.is_none()
            && remote.local.is_none()
        {
            hosts::report_unreviewed_workspace(&mut app, remote.host.as_deref(), &workspace.path);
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
            event_tx: event_tx.clone(),
            local_core: remote.local.is_some(),
            shared_core: remote.local.as_ref().and_then(|local| local.shared.clone()),
            replacement: remote
                .local
                .as_ref()
                .filter(|local| local.shared.is_some())
                .zip(workspace.as_ref())
                .map(|(local, workspace)| ConversationReplacement {
                    workspace: workspace.path.clone(),
                    launch: local.launch.clone(),
                    overrides: local.overrides.clone(),
                }),
        }));
        // A Core on this machine works in folders this terminal can read, so
        // the prompt completes their paths and the status line shows their
        // branch directly, as it did when the terminal ran the session.
        let local_folder = remote
            .local
            .as_ref()
            .and(workspace.as_ref())
            .map(|workspace| PathBuf::from(&workspace.path));
        if let Some(folder) = &local_folder {
            apply_local_settings(&mut app, id, folder, &event_tx);
        }
        Self {
            id,
            title: host_tab_title(
                remote.host.as_deref(),
                workspace.as_ref().map(|workspace| workspace.path.as_str()),
                format!("Session {id}"),
            ),
            app,
            git_branch: local_folder.as_deref().and_then(read_git_branch),
            autocomplete_root: local_folder,
            session_id: remote.local.as_ref().and_then(|_| session_id.parse().ok()),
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
            private_core: remote
                .local
                .as_ref()
                .is_some_and(|local| local.shared.is_none()),
            history_search_tab: false,
        }
    }

    pub(crate) fn is_remote_session(&self, host: Option<&str>, session_id: &str) -> bool {
        !self.history_search_tab
            && self.host.as_deref() == host
            && self.remote_session_id.as_deref() == Some(session_id)
    }

    pub(crate) fn set_session_title(&mut self, name: &str) {
        self.title = host_tab_title(
            self.host.as_deref(),
            self.remote_workspace.as_deref(),
            tab_title(name, self.id),
        );
    }
}

/// Apply this machine's settings for `directory` to a conversation on this machine's Core,
/// as when the terminal ran the session itself: the settings page shows them, tool cards show
/// paths relative to the folder, and the startup header lists what the session loads.
fn apply_local_settings(
    app: &mut App,
    tab_id: usize,
    directory: &Path,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    app.local_core = true;
    let Ok(user_config) = user_config_dir() else {
        return;
    };
    let (settings, trusted) = read_local_settings(directory, &user_config);
    app.workspace_root = directory
        .canonicalize()
        .ok()
        .or_else(|| Some(directory.to_path_buf()));
    app.model_catalog_refresh_sink = Some(ModelCatalogRefreshSink {
        tab_id,
        event_tx: event_tx.clone(),
    });
    app.http_idle_timeout_ms = settings.http_idle_timeout_ms;
    app.preferred_transport = settings.preferred_transport;
    app.install_telemetry = settings.enable_install_telemetry;
    app.anthropic_extra_usage_warning = settings.anthropic_extra_usage_warning;
    app.branch_summary_skip_prompt = settings.branch_summary_skip_prompt;
    app.model_thinking_levels = settings.model_thinking_levels.clone();
    app.compaction_trigger_percent = settings.compaction_trigger_percent;
    app.compaction_threshold_path = Some(
        if trusted && settings.compaction_trigger_percent_from_project {
            directory.join(".vanora/settings.json")
        } else {
            user_config.join("settings.json")
        },
    );
    app.startup_context = Some(startup_context_files(trusted.then_some(directory)));
    app.refresh_prompt_resource_items();
}

/// This machine's settings for conversations in `directory`, as its Core reads them for a new
/// session there.
pub(crate) fn local_settings(directory: &Path) -> Option<VanoraSettings> {
    let user_config = user_config_dir().ok()?;
    Some(read_local_settings(directory, &user_config).0)
}

/// The folder's project settings join the user's only once the folder is trusted; the flag says
/// whether they did.
fn read_local_settings(directory: &Path, user_config: &Path) -> (VanoraSettings, bool) {
    let trusted =
        vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(user_config.to_path_buf())
            .status(directory)
            .is_ok_and(|status| status.allows_project_resources());
    let settings = if trusted {
        VanoraSettings::read_for_workspace(directory, user_config)
    } else {
        VanoraSettings::read_for_user(user_config)
    };
    (settings, trusted)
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

fn dispatch_worker_event(tabs: &mut [Tab], tab_id: usize, event: UiEvent) {
    // The tab now shows a new conversation the worker opened in place of one
    // a restarted shared Core never saw saved, configured like the first.
    if let UiEvent::ConversationReplaced {
        session_id,
        overrides,
    } = &event
        && let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id)
    {
        tab.session_id = session_id.parse().ok();
        tab.remote_session_id = Some(session_id.clone());
        overrides.apply(tab);
    }
    // A Core keeps its host's paths from its clients; a conversation of this
    // machine's Core is saved in the store this terminal reads too, so
    // `/session` names its file, as it did when the terminal ran it.
    let event = match event {
        UiEvent::SessionInfoFinished {
            session_name,
            session_file: None,
            stats,
            error,
            uncertain,
        } => UiEvent::SessionInfoFinished {
            session_name,
            session_file: tabs
                .iter()
                .find(|tab| tab.id == tab_id)
                .and_then(local_session_file),
            stats,
            error,
            uncertain,
        },
        event => event,
    };
    let source = tabs.iter().find(|tab| tab.id == tab_id);
    let host = source.and_then(|tab| tab.host.clone());
    let remote_session_id = source.and_then(|tab| tab.remote_session_id.clone());
    let matches_remote = |tab: &Tab, session_id| tab.is_remote_session(host.as_deref(), session_id);
    let session_name_update = match &event {
        UiEvent::SessionNameInfo(name) => Some(name.clone()),
        UiEvent::SessionNameFinished {
            name, error: None, ..
        } => Some(name.clone()),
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
            ultracode_enabled,
            refresh_sync_id,
        } => Some((
            *auto_compaction_enabled,
            *auto_retry_enabled,
            *ultracode_enabled,
            *refresh_sync_id,
        )),
        _ => None,
    };
    let failed_agent_settings_refresh = match &event {
        UiEvent::AgentSettingsRefreshFailed { sync_id } => Some(*sync_id),
        _ => None,
    };

    if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id) {
        match event {
            UiEvent::PluginPanelLoaded(request, result) => {
                crate::plugin_panel::deliver(tab, request, result)
            }
            event => tab.app.handle_worker_event(event),
        }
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
        Some((
            auto_compaction_enabled,
            auto_retry_enabled,
            ultracode_enabled,
            Some(refresh_sync_id),
        )),
    ) = (remote_session_id.as_deref(), agent_settings_info)
    {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && matches_remote(tab, session_id))
        {
            tab.app.apply_agent_settings_info(
                auto_compaction_enabled,
                auto_retry_enabled,
                ultracode_enabled,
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
) {
    let notification_outcome = match &event {
        UiEvent::RemotePromptSucceeded => Some(TaskCompletionOutcome::Completed),
        UiEvent::RemotePromptFailed(_) => Some(TaskCompletionOutcome::Failed),
        UiEvent::RemoteTurnInterrupted => Some(TaskCompletionOutcome::Aborted),
        _ => None,
    };
    dispatch_worker_event(tabs, tab_id, event);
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

/// Opens the conversation search of the tab at `position` on the history search match the tab
/// `requester` picked, when that tab is the pick's session. The search lands on the match once
/// the tab is laid out (see `App::pending_search_anchor`). A session picked from the empty-query
/// list opens without a conversation search. A tab opened for the pick goes back to the search on
/// Esc at its root; a tab that was already open stays the reader's own.
pub(crate) fn open_search_pick(tabs: &mut [Tab], requester: usize, position: usize, opened: bool) {
    let Some(requesting) = tabs.iter_mut().find(|tab| tab.id == requester) else {
        return;
    };
    let Some(pick) = requesting.app.search_open.take() else {
        return;
    };
    let host = requesting.host.clone();
    let Some(tab) = tabs.get_mut(position) else {
        return;
    };
    if !tab.is_remote_session(host.as_deref(), &pick.session_id.to_string()) {
        return;
    }
    if !pick.query.is_empty() {
        input::open_transcript_search(&mut tab.app, &pick.query);
    }
    if opened {
        tab.app.return_to_search = Some(requester);
    }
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

/// The file a tab's conversation is saved in, when its Core runs on this
/// machine and has saved it.
fn local_session_file(tab: &Tab) -> Option<PathBuf> {
    let id = tab.session_id?;
    let folder = tab.autocomplete_root.as_deref()?;
    let config_dir = user_config_dir().ok()?;
    let path = VanoraSettings::load(folder, &config_dir)
        .session_store()
        .ok()?
        .session_path(id);
    path.exists().then_some(path)
}

/// A tab reconnected to a restarted shared Core, which has a new address and
/// owner token: tabs opened later and the tab's `/login` use them from now on.
pub(crate) fn shared_core_peer_changed(
    tabs: &mut [Tab],
    hosts: &mut hosts::Hosts,
    tab_id: usize,
    peer: RemotePeer,
) {
    if let Some(auth) = tabs
        .iter_mut()
        .find(|tab| tab.id == tab_id)
        .and_then(|tab| tab.app.remote_provider_auth.as_mut())
    {
        auth.set_peer(peer.clone());
    }
    hosts.set_shared_core_peer(peer);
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
            new_conversation,
            imported,
            resumes_fresh_tab,
        }) => {
            let mut tab = Tab::new_remote(
                id,
                connection,
                &remote,
                workspace,
                history_anchor,
                event_tx.clone(),
            );
            if let Some(local) = &remote.local {
                if new_conversation {
                    local.overrides.apply(&tab);
                } else if imported {
                    local.overrides.apply_to_imported(&tab);
                }
            }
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
            place_opened_tab(tabs, active_tab, requester, tab, resumes_fresh_tab);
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

/// Places a tab opened for the requester: a resume picked from a fresh new tab replaces that tab
/// in place, so the reader stays where they already are; every other request opens a new tab.
pub(crate) fn place_opened_tab(
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    requester: usize,
    tab: Tab,
    resumes_fresh_tab: bool,
) {
    let requester_is_active = tabs
        .get(*active_tab)
        .is_some_and(|active| active.id == requester);
    if resumes_fresh_tab
        && let Some(position) = tabs
            .iter()
            .position(|candidate| candidate.id == requester && is_fresh_new_tab(candidate))
    {
        let previous = std::mem::replace(&mut tabs[position], tab);
        detach_replaced_tab(previous);
        return;
    }
    finish_resume_loading(tabs, requester);
    tabs.push(tab);
    let position = tabs.len() - 1;
    open_search_pick(tabs, requester, position, true);
    if requester_is_active {
        if *active_tab != position
            && let Some(previous) = tabs.get_mut(*active_tab)
        {
            evict_inactive_tab_caches(previous);
        }
        *active_tab = position;
    }
}

/// A tab that still shows the fresh conversation it was opened with: nothing was typed, sent, or
/// run in it yet. A resume picked from such a tab replaces it instead of opening another tab.
fn is_fresh_new_tab(tab: &Tab) -> bool {
    !tab.history_search_tab
        && tab.remote_session_id.is_some()
        && tab.app.state == RunState::Editing
        && tab.app.transcript.text.is_empty()
        && tab.app.prompt.is_empty()
        && tab.app.pending_images.is_empty()
        && tab.app.pending_queue_inputs.is_empty()
        && tab.app.agent_tabs.is_empty()
        && tab.app.agent_view.is_none()
        && !tab.app.bash_running
        && tab.app.session_name.is_none()
        && tab.app.history_search.is_none()
        && tab.app.return_to_search.is_none()
        && tab.app.search.is_none()
        && tab.app.host_picker.is_none()
        && tab.app.session_picker.is_none()
        && tab.app.current_interaction().is_none()
        && !tab.app.has_pending_session_operation()
}

/// Closes the fresh tab a resume replaced in place, without waiting for its workers.
fn detach_replaced_tab(tab: Tab) {
    let (_, worker, interaction_worker) = begin_tab_shutdown(tab);
    tokio::spawn(async move {
        if let Some(worker) = worker {
            let _ = time::timeout(SHUTDOWN_WORKER_GRACE, worker).await;
        }
        if let Some(interaction_worker) = interaction_worker {
            let _ = time::timeout(SHUTDOWN_WORKER_GRACE, interaction_worker).await;
        }
    });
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

/// Release the laid-out render rows and open card viewport row caches of a background tab.
pub(crate) fn evict_inactive_tab_caches(tab: &mut Tab) {
    tab.app.transcript.drop_render_cache();
    tab.app.transcript.card_viewport_rows.borrow_mut().clear();
}

pub(crate) fn select_tab(
    tabs: &mut [Tab],
    active: &mut usize,
    index: usize,
    agent: Option<AgentKey>,
) {
    if index >= tabs.len() {
        return;
    }
    if let Some(key) = &agent
        && !tabs[index].app.agent_tabs.contains_key(key)
    {
        // A team member may have left since the frame that supplied the hit.
        return;
    }
    if *active != index
        && let Some(previous) = tabs.get_mut(*active)
    {
        evict_inactive_tab_caches(previous);
    }
    let tab = &mut tabs[index];
    if let Some(key) = agent {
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
        private_core,
        ..
    } = tab;
    app.abandon_interactions();
    cancel_tx.send_replace(if private_core {
        CancelCommand::Close
    } else {
        CancelCommand::Shutdown
    });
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
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
) {
    let (tab_id, worker, interaction_worker) = begin_tab_shutdown(tab);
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

/// Drops the queued events that name a tab that no longer exists. The Core keeps any request
/// they carried and offers it again to the next client that opens the conversation.
fn drain_tab_events(
    tab_id: usize,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
) {
    deferred_events.retain(|(event_tab_id, _)| *event_tab_id != tab_id);
    while let Ok((event_tab_id, event)) = event_rx.try_recv() {
        if event_tab_id != tab_id {
            deferred_events.push_back((event_tab_id, event));
        }
    }
}

/// Opens a new session in a tab of its own: the new-tab key and the tab strip's `+` both land
/// here.
///
/// The Core opens it in the background, and the tab arrives once the Core answers; the
/// requesting tab shows the wait.
pub(crate) async fn open_new_tab(
    tabs: &mut [Tab],
    active_tab: &mut usize,
    mode: &SessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    next_tab_id: &mut usize,
) {
    let tab = &mut tabs[*active_tab];
    tab.app.status = RESUME_LOADING_STATUS.to_owned();
    mode.request_tab(RemoteTabTarget::New, tab, next_tab_id, event_tx);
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
    if tabs.len() == 1 {
        // A terminal working on this machine keeps a fresh conversation open
        // in the same folder, as it always did; a named host's last tab ends
        // the client.
        if mode.local.is_none() {
            let tab = tabs.remove(*active_tab);
            detach_tab(tab, event_rx, deferred_events);
            return Ok(true);
        }
        let workspace = tabs[*active_tab].remote_workspace.clone();
        match mode
            .create_tab(*next_tab_id, workspace.as_deref(), event_tx.clone())
            .await
        {
            Ok(replacement) => {
                let old_tab = tabs.remove(*active_tab);
                detach_tab(old_tab, event_rx, deferred_events);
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
        detach_tab(tab, event_rx, deferred_events);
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
