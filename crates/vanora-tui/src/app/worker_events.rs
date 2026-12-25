//! Applying session worker events to the app.

use super::*;

impl App {
    /// Offer the Core's prompt templates, and its skills while skill commands
    /// are on, as slash commands.
    pub(crate) fn refresh_prompt_resource_items(&mut self) {
        self.prompt_resource_items = prompt_resource_commands_from_rpc_metadata(
            &self.command_catalog,
            self.enable_skill_commands,
        );
        if let Some(context) = &self.startup_context {
            self.startup_resources = startup_resources(context, &self.command_catalog);
        }
    }

    pub(super) fn update_goal_state(&mut self, state: GoalState, snapshot: bool) {
        let goal = state.current();
        if self
            .loading_goal_objective
            .is_some_and(|id| goal.is_none_or(|goal| goal.id != id))
        {
            self.loading_goal_objective = None;
        }
        if let Some(prompt) = &self.goal_confirmation
            && goal.is_none_or(|goal| {
                goal.id != prompt.goal_id
                    || matches!(prompt.action, GoalConfirmationAction::Resume)
                        && !goal.status.resumable()
            })
        {
            self.goal_confirmation = None;
        }
        if snapshot
            && !self.plan_active
            && !self.goal_state_received
            && !self.is_view_only()
            && let Some(goal) = goal.filter(|goal| goal.status.resumable())
        {
            self.goal_confirmation = Some(GoalConfirmation {
                goal_id: goal.id,
                action: GoalConfirmationAction::Resume,
                selected: 0,
            });
        }
        self.goal_state_received = true;
        self.goal_state = state;
    }

    fn update_entry_label(
        &mut self,
        target: EntryId,
        label: Option<String>,
        label_timestamp: Option<String>,
    ) {
        if let Some(picker) = self.branch_picker.as_mut()
            && let Some(tree) = picker.tree.as_mut()
            && let Some(node) = tree.nodes.get_mut(&target)
        {
            node.label = label;
            node.label_timestamp = label_timestamp;
            refresh_branch_picker_tree(picker);
        }
    }

    pub(crate) fn handle_worker_event(&mut self, event: UiEvent) {
        // A restored session message must never become a draft addressed to a subagent.
        if matches!(
            event,
            UiEvent::QueueDraftRestored(_)
                | UiEvent::QueueInputFinished { .. }
                | UiEvent::TreeNavigationFinished { .. }
                | UiEvent::GoalCreationFinished { .. }
                | UiEvent::SessionNameFinished { .. }
                | UiEvent::ModelSwitchFinished { .. }
                | UiEvent::ThinkingLevelFinished { .. }
                | UiEvent::AgentSettingFinished { .. }
        ) && let Some(key) = self.agent_view.clone()
        {
            self.swap_agent_draft(&key);
            self.apply_worker_event(event);
            self.swap_agent_draft(&key);
        } else {
            self.apply_worker_event(event);
        }
        // A tab back at its editor has finished its run, so the next run counts its turns afresh
        // however it starts: a prompt, `/goal resume`, or a queued message.
        if self.state == RunState::Editing {
            self.turns_since_message = 0;
            self.turn_open = false;
            self.painted_submitted_prompt = false;
            self.painted_submitted_prompt_text = None;
            self.user_message_open = false;
            self.closed_streaming_text.clear();
        }
    }

    fn apply_worker_event(&mut self, event: UiEvent) {
        match event {
            UiEvent::HistorySearchReady => {
                if let Some(browser) = &mut self.history_search {
                    browser.update();
                }
            }
            UiEvent::TuiPluginResult(result) => tui_plugins::deliver(self, *result),
            UiEvent::PluginPanelLoaded(..) => {}
            UiEvent::RemoteTabReady { .. }
            | UiEvent::HostTabOpened { .. }
            | UiEvent::HostTask(_)
            | UiEvent::HostDirectory(_)
            | UiEvent::SharedCorePeerChanged(_) => {}
            UiEvent::ConversationReplaced { .. } => {
                self.transcript.push_str(
                    "\n[The shared Core restarted before this conversation was saved; continuing in a new conversation in the same folder.]\n",
                );
                self.follow_stream_output();
                self.status = "Shared Core restarted · continuing in a new conversation".to_owned();
            }
            UiEvent::ConfirmCoreRestart {
                active_tasks,
                reason,
                answer,
            } => {
                if let Some(hosts::HostPicker::Switching { selected }) = self.host_picker {
                    self.host_picker = Some(hosts::HostPicker::ConfirmRestart {
                        selected,
                        active_tasks,
                        reason,
                        answer,
                    });
                }
            }
            UiEvent::RemoteSwitchesChanged(result) => {
                if let Some(hosts::HostPicker::Switching { selected }) = self.host_picker {
                    hosts::open_remote(self, selected);
                }
                if let Err(error) = result {
                    self.report_diagnostic(
                        &format!("Could not update Remote · {error}"),
                        Duration::from_secs(5),
                    );
                }
            }
            UiEvent::HostWorkspaceBrowsed { name, path, result } => {
                crate::hosts::finish_workspace_browse(self, name, path, result);
            }
            UiEvent::HostWorkspaceTrust(result) => {
                crate::hosts::finish_workspace_trust(self, result);
            }
            UiEvent::RemoteTabWorkspaceReview(pending) => {
                crate::hosts::review_pending_workspace(self, pending);
            }
            UiEvent::HostInvitationCreated(transport, result, monitor) => {
                hosts::finish_hosting(self, transport, result, monitor)
            }
            UiEvent::PairedDevices(request, update) => {
                if let Some(hosts::HostPicker::PairedDevices(list)) = &mut self.host_picker
                    && list.request == request
                {
                    list.update(*update);
                }
            }
            UiEvent::HostInvitationEnded { code, result } => {
                hosts::finish_invitation(self, code, result);
            }
            UiEvent::RelayPairingPending {
                invitation_id,
                device,
            } => {
                hosts::show_relay_pending(self, invitation_id, device);
            }
            UiEvent::RelayPairingDecided {
                invitation_id,
                result,
            } => {
                hosts::finish_relay_decision(self, invitation_id, result);
            }
            UiEvent::PromptAutocompleteResults {
                request_id,
                key,
                items,
                explicit_tab,
            } => {
                if self.prompt_autocomplete_request_id == request_id
                    && self.prompt_autocomplete_request.as_ref() == Some(&key)
                {
                    self.prompt_autocomplete_task = None;
                    self.apply_prompt_autocomplete_results(&key, items, explicit_tab);
                }
            }
            UiEvent::PromptCommandsLoaded(catalog) => {
                self.command_catalog = catalog;
                self.refresh_prompt_resource_items();
            }
            UiEvent::SessionsLoaded {
                request_id,
                current_dir,
                current_session,
                result,
            } => {
                if request_id != self.session_picker_request_id || self.session_picker.is_some() {
                    return;
                }
                match result {
                    Ok(items) => open_session_picker(self, items, current_dir, current_session),
                    Err(error) => {
                        report_resume_error(self, &format!("Could not list sessions: {error}"));
                    }
                }
            }
            UiEvent::CommandRefreshFailed(message) => {
                self.status = sanitize_terminal_text(&message);
            }
            UiEvent::ModelCatalogWarning(message) => {
                self.append_transcript_notice("warning", message);
            }
            UiEvent::ModelCatalogRefreshed {
                request_id,
                provider,
                result,
            } => {
                self.apply_model_catalog_refresh(request_id, &provider, result);
            }
            UiEvent::SavedSessionMutationFinished {
                session_id,
                mutation,
                result,
            } => {
                finish_saved_session_mutation(self, session_id, mutation, result);
            }
            UiEvent::QueueModesInfo {
                steering,
                follow_up,
                error,
                announce,
            } => {
                if let Some(steering) = steering {
                    self.steering_mode = steering;
                }
                if let Some(follow_up) = follow_up {
                    self.follow_up_mode = follow_up;
                }
                if let Some(error) = error {
                    self.status = format!(
                        "Could not change batch size · {}",
                        sanitize_terminal_text(&error)
                    );
                } else if announce && self.queue_modes_initialized {
                    self.status = format!(
                        "Batch sizes · steering {} · follow-up {}",
                        queue_mode_label(self.steering_mode),
                        queue_mode_label(self.follow_up_mode)
                    );
                }
                self.queue_modes_initialized = true;
            }
            UiEvent::Agent(event) => self.handle_agent_event(event),
            UiEvent::WorkflowRuns(runs) => self.apply_workflow_runs(runs),
            UiEvent::BackgroundProcesses(processes) => self.apply_background_processes(processes),
            UiEvent::ParticipantsChanged(participants) => {
                if let Some(panel) = self.access_panel.as_mut() {
                    panel.participants = participants.clone();
                }
                self.participants = participants;
            }
            UiEvent::SessionMessageResult(message) => {
                self.status = sanitize_terminal_text(&message)
            }
            UiEvent::SessionRuntimeError(status) => {
                self.status = sanitize_terminal_text(&status);
            }
            UiEvent::TeamSnapshot(team) => self.apply_team_snapshot(team),
            UiEvent::TeamChanged(team) => {
                self.apply_team_snapshot(team);
                self.status = match &self.team_name {
                    Some(name) => format!("Joined team {}", sanitize_single_line(name)),
                    None => "Left the team".to_owned(),
                };
            }
            UiEvent::SubagentRuns(runs) => {
                let was_running = self
                    .subagent_runs
                    .iter()
                    .filter(|run| {
                        !matches!(
                            run.status,
                            BackgroundSubagentStatus::Completed
                                | BackgroundSubagentStatus::Failed
                                | BackgroundSubagentStatus::Cancelled
                                | BackgroundSubagentStatus::Interrupted
                        )
                    })
                    .map(|run| run.task_id.clone())
                    .collect::<HashSet<_>>();
                for run in &runs {
                    if matches!(
                        run.status,
                        BackgroundSubagentStatus::Completed
                            | BackgroundSubagentStatus::Failed
                            | BackgroundSubagentStatus::Cancelled
                            | BackgroundSubagentStatus::Interrupted
                    ) && was_running.contains(&run.task_id)
                    {
                        // A run the reader is looking at is not news to them.
                        let viewing = self.agent_view.as_ref().and_then(AgentKey::task_id)
                            == Some(run.task_id.as_str());
                        if !viewing {
                            self.unread_subagent_runs.insert(run.task_id.clone());
                        }
                        self.status = format!(
                            "Subagent {}",
                            crate::widgets::agents::run_status_sentence(run)
                        );
                    }
                }
                // A workflow stays armed: only its own update tells whether it still runs.
                if self.stop_armed.as_ref().is_some_and(|(armed, _)| {
                    !armed.starts_with("wf:") && !was_running.contains(armed)
                }) {
                    self.stop_armed = None;
                }
                self.transcript.sync_subagent_runs(&runs);
                self.subagent_runs = runs;
                self.prune_agent_histories();
            }
            UiEvent::SubagentHistory {
                task_id,
                step,
                result,
            } => self.apply_agent_history(task_id, step, result),
            UiEvent::TeamHistory { session, result } => self.apply_team_history(session, result),
            UiEvent::AgentState {
                goal_and_todos,
                plan_active,
                permission_preset,
                permission,
            } => {
                self.plan_active = plan_active;
                if let Some((goal, todos)) = goal_and_todos {
                    self.update_goal_state(goal, true);
                    self.todo_state = todos;
                }
                if permission_preset.is_some() {
                    self.permission_preset = permission_preset;
                }
                if permission.is_some() {
                    self.permission_settings = permission;
                }
            }
            UiEvent::GoalObjectiveLoaded { goal_id, result } => {
                if self.goal_read_request == Some(goal_id) {
                    self.goal_read_request = None;
                }
                if self.loading_goal_objective == Some(goal_id) {
                    self.loading_goal_objective = None;
                    if self
                        .goal_state
                        .current()
                        .is_some_and(|goal| goal.id == goal_id)
                    {
                        match result {
                            Ok(objective) => open_goal_editor(self, goal_id, objective),
                            Err(error) => {
                                self.status = sanitize_single_line(&error);
                                self.append_transcript_notice("error", error);
                            }
                        }
                    }
                }
            }
            UiEvent::GoalEditFinished { goal_id, result } => {
                if self.goal_edit_request == Some(goal_id) {
                    self.goal_edit_request = None;
                    if result.is_ok()
                        && self
                            .goal_editor
                            .as_ref()
                            .is_some_and(|editor| editor.goal_id == goal_id)
                    {
                        self.goal_editor = None;
                    }
                }
                let (color, message) = match result {
                    Ok(message) => ("dim", message),
                    Err(error) => ("error", error),
                };
                self.status = sanitize_single_line(&message);
                self.append_transcript_notice(color, message);
            }
            UiEvent::GoalCreationFinished { result } => {
                let draft = self.goal_creation_request.take();
                let (color, message) = match result {
                    Ok(message) => {
                        if let Some(draft) = draft {
                            let submitted = self.expanded_prompt();
                            if matches!(crate::slash_commands::slash_input(&submitted), Some(("goal", start)) if submitted[start..].trim() == draft.objective)
                            {
                                self.clear_prompt_text();
                                self.reset_prompt_undo_after_submit();
                            }
                            if self.pending_images == draft.images {
                                self.pending_images.clear();
                                self.pending_image_source_bytes = 0;
                            }
                        }
                        ("dim", message)
                    }
                    Err(message) => ("error", message),
                };
                self.status = sanitize_single_line(&message);
                self.append_transcript_notice(color, message);
            }
            UiEvent::GoalChanged { message } => {
                self.status = sanitize_single_line(&message);
                self.append_transcript_notice("dim", message);
            }
            UiEvent::GoalChangeFailed { message } => {
                self.status = sanitize_single_line(&message);
                self.append_transcript_notice("error", message);
            }
            UiEvent::PlanChanged { active, message } => {
                self.plan_active = active;
                self.status = sanitize_single_line(&message);
            }
            UiEvent::PlanChangeFailed { message } => {
                self.status = sanitize_single_line(&message);
            }
            UiEvent::PermissionPresetChanged { preset, message } => {
                self.permission_preset = Some(preset);
                self.status = sanitize_single_line(&message);
            }
            UiEvent::PermissionPresetChangeFailed { message } => {
                self.status = sanitize_single_line(&message);
            }
            UiEvent::SessionNameInfo(name) => {
                self.session_name = name;
            }
            UiEvent::SandboxCommandFinished { markdown, status } => {
                self.sandbox_command_pending = false;
                if let Some(markdown) = markdown {
                    self.finish_assistant_markdown();
                    self.transcript.push('\n');
                    self.transcript.begin_markdown();
                    self.transcript
                        .push_str(&sanitize_terminal_text(&markdown.replace('\r', "")));
                    self.transcript.end_markdown();
                    self.transcript.push('\n');
                    self.follow_stream_output();
                    self.status = sanitize_single_line(&status);
                } else {
                    let detail = status
                        .strip_prefix("Could not read the Core host's sandbox status:")
                        .map_or(status.as_str(), str::trim);
                    self.report_command_error("Could not read sandbox status", detail);
                }
            }
            UiEvent::SessionInfoFinished {
                session_name,
                session_file,
                stats,
                error,
                uncertain,
            } => {
                self.session_info_pending = false;
                // The page shows what was read; nothing goes into the conversation.
                let error = error.map(|error| {
                    if uncertain {
                        format!("the result is uncertain: {error}")
                    } else {
                        error
                    }
                });
                self.finish_session_page(session_name, session_file, stats, error);
            }
            UiEvent::SideQuestionHistory { session, records } => {
                self.load_side_question_history(session, records);
            }
            UiEvent::SideQuestionText { id, text } => self.push_side_question_text(id, &text),
            UiEvent::SideQuestionFinished { id, result } => self.finish_side_question(id, result),
            UiEvent::ExportFinished { format, result } => match result {
                Ok(path) => {
                    let url = if matches!(format, vanora_core::runtime::SessionExportFormat::Html) {
                        url::Url::from_file_path(&path).ok()
                    } else {
                        None
                    };
                    // The export resolves its destination, which on Windows carries the
                    // verbatim `\\?\` prefix; the reader gets the path as they would type it.
                    let path = widgets::status_line::strip_verbatim_prefix(&path);
                    let label = sanitize_single_line(&path.to_string_lossy());
                    self.status = format!("Exported session to {label}");
                    self.transcript.push_str("\n[session exported: ");
                    if let Some(url) = url
                        && let Some(link) = crate::hyperlinks::osc8_label(url.as_str(), &label)
                    {
                        self.transcript.export_links.insert(url.into());
                        self.transcript.push_theme_style("mdLink", None, &link);
                    } else {
                        self.transcript.push_str(&label);
                    }
                    self.transcript.push_str("]\n");
                    self.follow_stream_output();
                }
                Err(error) => self.report_command_error("Could not export session", &error),
            },
            UiEvent::SessionShareFinished { result } => {
                self.session_share_pending = false;
                match result {
                    Ok(link) => {
                        self.status = "Session shared".to_owned();
                        self.transcript.push_str("\n[session shared] ");
                        if let Some(link) = terminal_hyperlink_target(&link)
                            .and_then(|target| crate::hyperlinks::osc8_label(target, target))
                        {
                            self.transcript.push_theme_style("mdLink", None, &link);
                        } else {
                            self.transcript.push_str(&sanitize_single_line(&link));
                        }
                        self.transcript.push('\n');
                        self.follow_stream_output();
                    }
                    Err(error) => self.report_command_error("Could not share session", &error),
                }
            }
            UiEvent::BugReportFinished { result } => {
                self.bug_report_pending = false;
                match result {
                    Ok(id) => {
                        let id = sanitize_single_line(&id);
                        self.transcript
                            .push_str(&format!("\n[bug report sent] {id}\n"));
                        self.follow_stream_output();
                        self.status = format!("Bug report sent · {id}");
                    }
                    Err(error) => self.report_command_error("Could not send bug report", &error),
                }
            }
            UiEvent::UpdateAvailable(notice) => {
                if self.quiet_startup && self.status.is_empty() {
                    self.status = format!(
                        "Vanora v{} available · run /update",
                        sanitize_single_line(&notice.latest_version)
                    );
                }
                self.available_update = Some(notice);
            }
            UiEvent::UpdateCommandFinished { result } => {
                self.self_update_pending = false;
                match result {
                    Ok(outcome) => {
                        if let Some(notice) = outcome.available_update {
                            self.available_update = Some(notice);
                        } else if outcome.clear_available_update {
                            self.available_update = None;
                        }
                        self.transcript.push_str(&format!(
                            "\n{}\n",
                            sanitize_single_line(&outcome.transcript_line)
                        ));
                        self.follow_stream_output();
                        self.status = sanitize_single_line(&outcome.status);
                    }
                    Err(error) => self.report_command_error("Could not update Vanora", &error),
                }
            }
            UiEvent::HtmlPreviewOpened(result) => {
                self.status = match result {
                    Ok(()) => "Opened HTML preview in the browser".to_owned(),
                    Err(error) => {
                        format!("Could not open preview: {}", sanitize_terminal_text(&error))
                    }
                };
            }
            UiEvent::SessionNameFinished {
                command,
                name,
                error,
                uncertain,
                changed,
            } => {
                self.session_name_pending = false;
                if let Some(name) = name {
                    self.session_name = Some(name.clone());
                    let safe_name = sanitize_terminal_text(&name);
                    let mut status = if changed {
                        format!("Session name set: {safe_name}")
                    } else {
                        format!("Session name: {safe_name}")
                    };
                    if changed
                        && parse_tui_session_name_command(&command)
                            .is_some_and(|request| request.normalized)
                    {
                        status.push_str(" · embedded newlines replaced with spaces");
                    }
                    self.status = status;
                    if self.prompt_matches(&command) {
                        self.clear_prompt_text();
                        self.cursor = 0;
                        self.exit_prompt_history_browsing();
                        self.reset_prompt_undo_after_submit();
                    }
                } else if error.is_none() {
                    self.session_name = None;
                    self.status = if self.is_view_only() {
                        "Session is unnamed".to_owned()
                    } else {
                        "Session is unnamed · /rename opens the name editor".to_owned()
                    };
                    if self.prompt_matches(&command) {
                        self.clear_prompt_text();
                        self.cursor = 0;
                        self.exit_prompt_history_browsing();
                        self.reset_prompt_undo_after_submit();
                    }
                } else {
                    self.status = format!(
                        "{}: {}",
                        if uncertain {
                            "Session name result is uncertain"
                        } else if changed {
                            "Session name change failed"
                        } else {
                            "Could not read session name"
                        },
                        sanitize_terminal_text(
                            error.as_deref().unwrap_or("unknown session name error")
                        )
                    );
                }
            }
            UiEvent::EntryLabelFinished {
                target,
                label,
                label_timestamp,
                error,
            } => {
                if let Some(error) = error {
                    self.status = format!(
                        "Could not save tree label: {}",
                        sanitize_terminal_text(&error)
                    );
                } else {
                    self.update_entry_label(target, label.clone(), label_timestamp);
                    self.status = if let Some(label) = label {
                        format!("Tree label set: {}", sanitize_single_line(&label))
                    } else {
                        "Tree label cleared".to_owned()
                    };
                }
            }
            UiEvent::EntryLabelObserved(label) => {
                if let Ok(target) = label.entry_id.parse() {
                    self.update_entry_label(target, label.label, label.label_timestamp);
                }
            }
            UiEvent::CheckpointFinished { request, result } => {
                self.checkpoint_finished(request, result)
            }
            UiEvent::TreeNavigationFinished { editor_text, error } => {
                if let Some(error) = error {
                    self.status = format!(
                        "Could not navigate the session tree: {}",
                        sanitize_terminal_text(&error)
                    );
                } else {
                    let mut status = "Navigated to selected point".to_owned();
                    if let Some(editor_text) = editor_text {
                        if self.prompt.trim().is_empty() {
                            self.set_prompt(editor_text);
                            status.push_str(" · message loaded into the editor");
                        } else {
                            status.push_str(" · editor already has content");
                        }
                    }
                    self.status = status;
                    self.follow_stream_output();
                }
            }
            UiEvent::ForkTargetsLoaded {
                session_id,
                messages,
            } => install_fork_targets(self, session_id, messages),
            UiEvent::RemoteTreeLoaded {
                entries,
                leaf_id,
                error,
            } => match error {
                Some(error) => {
                    self.status = format!(
                        "Could not load the session tree: {}",
                        sanitize_terminal_text(&error)
                    );
                }
                None => install_session_tree(self, &entries, leaf_id.as_deref()),
            },
            UiEvent::RemoteProjectPluginTrustLoaded(result) => match result {
                Ok(snapshot) => {
                    self.status.clear();
                    let workspace = PathBuf::from(&snapshot.workspace);
                    open_project_plugin_trust_picker(self, workspace, snapshot);
                }
                Err(error) => {
                    self.status = format!(
                        "Could not read Core project trust · {}",
                        sanitize_terminal_text(&error)
                    );
                }
            },
            UiEvent::RemoteProjectPluginTrustSaved { trusted, result } => {
                self.status = match result {
                    Ok(count) => {
                        let label = if trusted { "Trusted" } else { "Untrusted" };
                        format!(
                            "{label} {count} Core project plugin(s) · restart the Core to refresh startup plugins"
                        )
                    }
                    Err(error) => format!(
                        "Could not save Core project trust · {}",
                        sanitize_terminal_text(&error)
                    ),
                };
            }
            UiEvent::RemoteWorkspaceReloadFinished(result) => match result {
                Ok(result) => {
                    self.command_catalog = result.command_catalog.clone();
                    self.refresh_prompt_resource_items();
                    let prefix = self.reload_status_pending.take().unwrap_or_default();
                    self.reload_status_pending = Some(format!(
                        "Reloaded host catalogs · {} command(s) available · {prefix}",
                        self.prompt_resource_items.len(),
                    ));
                    self.handle_worker_event(UiEvent::ContextReloadFinished {
                        changed: result.context_changed,
                        error: None,
                    });
                }
                Err(error) => {
                    let prefix = self.reload_status_pending.take().unwrap_or_default();
                    self.status = format!(
                        "Host resources could not be reloaded · {} · {prefix}",
                        sanitize_terminal_text(&error)
                    );
                }
            },
            UiEvent::ContextReloadFinished { changed, error } => {
                let prefix = self.reload_status_pending.take().unwrap_or_default();
                let context = match error {
                    Some(error) => format!(
                        "context/instruction files were not reloaded: {}",
                        sanitize_terminal_text(&error)
                    ),
                    None if changed => {
                        "context/instruction files reloaded (next turn uses the new prompt)"
                            .to_owned()
                    }
                    None => "context/instruction files unchanged".to_owned(),
                };
                self.status = if prefix.is_empty() {
                    context
                } else {
                    format!("{prefix} · {context}")
                };
            }
            UiEvent::ModelInfo(model_info) => {
                self.update_model_info(&model_info);
                if self.model_switch_uncertain {
                    self.model_switch_uncertain = false;
                    let model = self
                        .current_model_value
                        .as_deref()
                        .map_or_else(|| self.model_label.clone(), model_value_label);
                    self.status = format!("Connection restored · current model: {model}");
                }
            }
            UiEvent::PlanQuotaFetchStarted(token) => self.plan_quota_fetch = Some(token),
            UiEvent::PlanQuotaFetched { token, quota } => {
                if self.plan_quota_fetch == Some(token) {
                    self.plan_quota_fetch = None;
                    self.plan_quota = Some(quota);
                }
            }
            UiEvent::ModelSwitchFinished {
                command,
                model_info,
                error,
                uncertain,
            } => {
                self.model_switch_pending = false;
                let signing_in = std::mem::take(&mut self.signing_in);
                if let Some(model_info) = model_info {
                    self.model_switch_uncertain = false;
                    if model_info["pending"].as_bool() == Some(true) {
                        clear_submitted_command(self, &command);
                        self.status = "Model selection queued for the next turn".to_owned();
                        return;
                    }
                    // Reselecting the same model can replace its credential.
                    self.plan_quota_fetch = None;
                    self.plan_quota = None;
                    self.plan_quota_window = None;
                    // The session only accepts a switch to a model it found a credential for.
                    let was_signed_out = std::mem::take(&mut self.needs_login) || signing_in;
                    self.update_model_info(&model_info);
                    let model = model_info
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("selected model");
                    self.status = if self.on_remote_host() {
                        format!(
                            "Selected {} · other tabs on this remote session share the model",
                            sanitize_terminal_text(model)
                        )
                    } else if was_signed_out {
                        format!(
                            "Signed in · selected {} · ready for your prompt",
                            sanitize_terminal_text(model)
                        )
                    } else {
                        format!("Selected {}", sanitize_terminal_text(model))
                    };
                    if self.prompt_matches(&command) {
                        self.clear_prompt_text();
                        self.cursor = 0;
                        self.exit_prompt_history_browsing();
                        self.reset_prompt_undo_after_submit();
                    }
                } else {
                    self.model_switch_uncertain = uncertain;
                    let message = format!(
                        "{}: {}",
                        if uncertain {
                            "Model switch result is uncertain"
                        } else {
                            "Model switch failed"
                        },
                        sanitize_terminal_text(
                            error.as_deref().unwrap_or("unknown model selection error")
                        )
                    );
                    self.status = message;
                }
            }
            UiEvent::ThinkingInfo(selection) => {
                let was_uncertain = self.thinking_switch_uncertain;
                self.update_thinking_selection(selection);
                if was_uncertain {
                    self.status = format!(
                        "Connection restored · thinking level: {}",
                        thinking_selection_label(selection)
                    );
                }
            }
            UiEvent::ThinkingLevelFinished {
                command,
                selection,
                error,
                uncertain,
            } => {
                self.thinking_switch_pending = false;
                if let Some(selection) = selection {
                    self.update_thinking_selection(selection);
                    self.status = if self.on_remote_host() {
                        format!(
                            "Thinking level set to {} · other tabs on this remote session share it",
                            thinking_selection_label(selection)
                        )
                    } else {
                        format!(
                            "Thinking level set to {}",
                            thinking_selection_label(selection)
                        )
                    };
                    if self.prompt_matches(&command) {
                        self.clear_prompt_text();
                        self.cursor = 0;
                        self.exit_prompt_history_browsing();
                        self.reset_prompt_undo_after_submit();
                    }
                } else {
                    self.thinking_switch_uncertain = uncertain;
                    self.status = format!(
                        "{}: {}",
                        if uncertain {
                            "Thinking level change is uncertain"
                        } else {
                            "Thinking level change failed"
                        },
                        sanitize_terminal_text(
                            error.as_deref().unwrap_or("unknown thinking level error")
                        )
                    );
                }
            }
            UiEvent::ModelCycleFinished {
                model_info,
                thinking_level,
                error,
                uncertain,
            } => {
                self.model_switch_pending = false;
                if let Some(model_info) = model_info {
                    self.model_switch_uncertain = false;
                    // Cycling only visits authenticated models.
                    self.needs_login = false;
                    self.update_model_info(&model_info);
                    if let Some(selection) = thinking_level
                        .as_deref()
                        .and_then(parse_thinking_level_name)
                    {
                        self.update_thinking_selection(selection);
                    }
                    let model = model_info
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| model_info.get("id").and_then(serde_json::Value::as_str))
                        .unwrap_or("selected model");
                    let provider = model_info
                        .get("provider")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let reasoning = model_info
                        .get("reasoning")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    let thinking = thinking_level
                        .as_deref()
                        .filter(|level| reasoning && *level != "off")
                        .map(|level| format!(" (thinking: {level})"))
                        .unwrap_or_default();
                    self.status = format!(
                        "Switched to {}{thinking}",
                        model_with_provider(provider, model)
                    );
                } else if let Some(error) = error {
                    self.model_switch_uncertain = uncertain;
                    self.status = format!(
                        "{}: {}",
                        if uncertain {
                            "Model cycle result is uncertain"
                        } else {
                            "Model cycle failed"
                        },
                        sanitize_terminal_text(&error)
                    );
                } else {
                    self.status = "Only one model available".to_owned();
                }
            }
            UiEvent::ThinkingCycleFinished {
                level,
                error,
                uncertain,
            } => {
                self.thinking_switch_pending = false;
                if let Some(level) = level {
                    self.thinking_switch_uncertain = false;
                    if let Some(selection) = parse_thinking_level_name(&level) {
                        self.update_thinking_selection(selection);
                    }
                    self.status = format!("Thinking level: {}", sanitize_terminal_text(&level));
                } else if let Some(error) = error {
                    self.thinking_switch_uncertain = uncertain;
                    self.status = format!(
                        "{}: {}",
                        if uncertain {
                            "Thinking level cycle result is uncertain"
                        } else {
                            "Thinking level cycle failed"
                        },
                        sanitize_terminal_text(&error)
                    );
                } else {
                    self.status = "Current model does not support thinking".to_owned();
                }
            }
            UiEvent::BashStarted {
                command,
                exclude_from_context,
            } => {
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
                let cancel_key = crate::widgets::overlays::primary_display_keys(
                    &self.keymap.current(),
                    crate::keymap::SELECT_CANCEL,
                );
                let replacement = self.transcript.start_live_bash(
                    command,
                    exclude_from_context,
                    cancel_key,
                    self.spinner_frame,
                );
                if let Some((old_end, new_end)) = replacement {
                    self.shift_assistant_stream_offsets(old_end, new_end);
                }
                self.follow_stream_output();
            }
            UiEvent::BashOutput { chunk } => {
                self.transcript.append_live_bash_output(&chunk);
                self.follow_stream_output();
            }
            UiEvent::BashFinished {
                command,
                result,
                error,
            } => {
                self.bash_running = false;
                let exclude_from_context = self
                    .transcript
                    .live_bash
                    .as_ref()
                    .is_some_and(|bash| bash.exclude_from_context);
                if let Some(result) = result {
                    self.finish_streaming_thinking();
                    self.finish_assistant_markdown();
                    let replacement = self.transcript.finish_live_bash(BashBlock {
                        command: command.clone(),
                        output: result.output,
                        is_error: result.exit_code.is_some_and(|code| code != 0)
                            && !result.cancelled,
                        cancelled: result.cancelled,
                        exit_code: result.exit_code,
                        full_output_path: result.full_output_path,
                        full_output_error: result.full_output_error,
                        exclude_from_context,
                        truncated: result.truncated,
                    });
                    if let Some((old_end, new_end)) = replacement {
                        self.shift_assistant_stream_offsets(old_end, new_end);
                    }
                    self.status = if result.cancelled {
                        "Command aborted".to_owned()
                    } else if let Some(code) = result.exit_code.filter(|code| *code != 0) {
                        format!("Command failed (exit code {code})")
                    } else {
                        "Command finished".to_owned()
                    };
                } else {
                    if let Some((old_end, new_end)) = self.transcript.cancel_live_bash() {
                        self.shift_assistant_stream_offsets(old_end, new_end);
                    }
                    self.status = format!(
                        "Command failed: {}",
                        sanitize_terminal_text(error.as_deref().unwrap_or("unknown error"))
                    );
                }
                self.follow_stream_output();
            }
            UiEvent::AgentSettingsInfo {
                auto_compaction_enabled,
                auto_retry_enabled,
                ultracode_enabled,
                refresh_sync_id,
            } => {
                self.apply_agent_settings_info(
                    auto_compaction_enabled,
                    auto_retry_enabled,
                    ultracode_enabled,
                    refresh_sync_id,
                );
            }
            UiEvent::AgentSettingsRefreshFailed { sync_id } => {
                self.mark_agent_settings_refresh_failed(sync_id);
            }
            UiEvent::AgentSettingFinished {
                command,
                sync_id,
                setting,
                enabled,
                error,
                uncertain,
            } => {
                if self.agent_setting_sync_id == Some(sync_id) {
                    if uncertain {
                        self.agent_setting_pending = Some(setting);
                        self.agent_setting_uncertain.insert(setting);
                    } else {
                        self.agent_setting_pending = None;
                        self.agent_setting_sync_id = None;
                        self.agent_setting_sync_owner = None;
                        if let Some(enabled) = enabled {
                            self.update_agent_setting(setting, enabled);
                        } else {
                            self.agent_setting_uncertain.remove(&setting);
                        }
                    }
                    if let Some(enabled) = enabled {
                        self.status = format!(
                            "{} set to {}",
                            setting.label(),
                            if enabled { "on" } else { "off" }
                        );
                        if self.on_remote_host() {
                            self.status
                                .push_str(" · shared with other tabs on this remote session");
                        }
                        if self.prompt_matches(&command) {
                            self.clear_prompt_text();
                            self.cursor = 0;
                            self.exit_prompt_history_browsing();
                            self.reset_prompt_undo_after_submit();
                        }
                    } else {
                        self.status = format!(
                            "{}: {}",
                            if uncertain {
                                "Setting result is uncertain"
                            } else {
                                "Setting failed"
                            },
                            sanitize_terminal_text(
                                error.as_deref().unwrap_or("unknown session setting error")
                            )
                        );
                    }
                } else if sync_id == 0
                    && let Some(enabled) = enabled
                {
                    self.update_agent_setting(setting, enabled);
                }
            }
            UiEvent::RemoteScopedModelsLoaded {
                result,
                open_editor,
            } => match result {
                Ok((models, catalog)) => {
                    self.scoped_models = models;
                    self.scoped_model_options = catalog.scoped_options;
                    self.model_autocomplete_items = catalog.items;
                    if open_editor {
                        open_scoped_models_editor(self);
                    }
                }
                Err(error) => {
                    self.status = format!(
                        "Model scope unavailable · {}",
                        sanitize_terminal_text(&error)
                    )
                }
            },
            UiEvent::ScopedModelsObserved(models) => self.scoped_models = models,
            UiEvent::ScopedModelsFinished { result, saved } => match result {
                Ok(()) => {
                    if let Some(models) = saved {
                        let saved = if models.is_empty() {
                            ScopedModelsSave::Clear
                        } else {
                            ScopedModelsSave::Persist(models)
                        };
                        if let Some(editor) = self.scoped_models_editor.as_mut()
                            && scoped_models_save_action(
                                editor.enabled_ids.as_deref(),
                                &self.scoped_model_options,
                                &self.scoped_model_pins,
                            ) == saved
                        {
                            editor.dirty = false;
                        }
                        self.status = "Model scope saved".to_owned();
                    }
                }
                Err(error) => {
                    self.status = format!(
                        "Could not update model scope · {}",
                        sanitize_terminal_text(&error)
                    );
                }
            },
            UiEvent::RemoteImageAutoResizeInfo(enabled) => {
                self.remote_image_auto_resize_known = enabled.is_some();
                if let Some(enabled) = enabled {
                    self.auto_resize_images = enabled;
                }
            }
            UiEvent::ImageAutoResizeFinished { enabled, error } => {
                if let Some(enabled) = enabled {
                    self.auto_resize_images = enabled;
                    self.status = format!("Auto-resize images: {}", bool_value(enabled));
                } else {
                    self.status = format!(
                        "Auto-resize images: {}",
                        sanitize_terminal_text(
                            error.as_deref().unwrap_or("unknown session setting error")
                        )
                    );
                }
            }
            UiEvent::TransportFinished { transport } => {
                self.preferred_transport = transport;
                self.status = format!("Transport: {}", transport.as_str());
            }
            UiEvent::InstallTelemetryFinished { enabled } => {
                self.install_telemetry = enabled;
                self.status = format!("Install telemetry: {}", bool_value(enabled));
            }
            UiEvent::ManualCompactionFinished {
                result,
                error,
                uncertain,
            } => {
                self.manual_compaction_pending = false;
                self.manual_compaction_uncertain = uncertain;
                self.program_outcome = if uncertain {
                    // An aborted or unconfirmed compaction has no outcome to report.
                    ProgramOutcome::Idle
                } else {
                    match &error {
                        Some(message) => ProgramOutcome::error(message),
                        None => ProgramOutcome::Done,
                    }
                };
                if let Some(result) = result {
                    self.state = RunState::Editing;
                    self.manual_compaction_uncertain = false;
                    self.status = format!(
                        "Context compacted · ~{} → ~{} tokens estimated · {} messages retained",
                        format_token_count(result.tokens_before),
                        format_token_count(result.estimated_tokens_after),
                        result.retained_messages
                    );
                    if let Some(summary) = result.summary.as_deref().filter(|s| !s.is_empty()) {
                        let summary = sanitize_terminal_text(summary);
                        self.finish_assistant_markdown();
                        self.transcript.push_str("\n[manual compaction summary]\n");
                        self.transcript.begin_markdown();
                        self.transcript.push_str(&summary);
                        self.transcript.end_markdown();
                        self.transcript.push('\n');
                        self.follow_stream_output();
                    }
                    let compaction_usage = result.usage.as_ref().and_then(|value| {
                        serde_json::from_value::<vanora_core::runtime::ProviderUsage>(value.clone())
                            .ok()
                    });
                    self.maybe_emit_compaction_cost_notice(
                        result.tokens_before,
                        result.estimated_tokens_after,
                        compaction_usage.as_ref(),
                    );
                } else {
                    self.state = if uncertain {
                        RunState::Uncertain
                    } else {
                        RunState::Editing
                    };
                    let label = if uncertain {
                        "Compaction result is uncertain"
                    } else {
                        "Manual compaction failed"
                    };
                    let message = sanitize_terminal_text(
                        error.as_deref().unwrap_or("unknown compaction error"),
                    );
                    self.status = format!("{label} · {message}");
                    let transcript_label = if uncertain {
                        "manual compaction result uncertain"
                    } else {
                        "manual compaction failed"
                    };
                    self.transcript
                        .push_str(&format!("\n[{transcript_label}] {message}\n"));
                    self.follow_stream_output();
                }
            }
            UiEvent::QueueInputFinished {
                request,
                error,
                uncertain,
            } => {
                if let Some(index) = self
                    .pending_queue_inputs
                    .iter()
                    .position(|pending| *pending == request)
                {
                    self.pending_queue_inputs.remove(index);
                }
                if uncertain {
                    self.queue_input_uncertain = true;
                }
                if let Some(error) = error {
                    let prompt_restored = self.prompt.is_empty()
                        && (!uncertain || self.state != RunState::Cancelling);
                    if prompt_restored {
                        self.record_prompt_atomic_edit();
                        self.exit_prompt_history_browsing();
                        self.prompt = request.command.clone();
                        self.cursor = self.prompt.graphemes(true).count();
                        if self.pending_images.is_empty() {
                            self.pending_images = request.images.clone();
                            self.pending_image_source_bytes = request.image_source_bytes;
                        }
                        if uncertain {
                            self.uncertain_queue_drafts.push(request.clone());
                        }
                    }
                    self.status = format!(
                        "{}: {} · {}",
                        if uncertain {
                            "Queued input result is uncertain"
                        } else {
                            "Queue request failed"
                        },
                        sanitize_terminal_text(&error),
                        if prompt_restored {
                            "review before resending"
                        } else {
                            "draft kept; original command remains in prompt history"
                        }
                    );
                    self.status = self.with_uncertain_session_status(self.status.clone());
                } else {
                    let status = match request.mode {
                        QueueInputMode::Steer
                            if self
                                .transcript
                                .tool_details
                                .values()
                                .any(|tool| !tool.finished) =>
                        {
                            "Steering received · waiting for active tools".to_owned()
                        }
                        QueueInputMode::Steer => {
                            "Steering received · updating current task".to_owned()
                        }
                        QueueInputMode::FollowUp => {
                            "Follow-up queued · runs after the current task".to_owned()
                        }
                    };
                    self.status = self.with_uncertain_session_status(status);
                }
            }
            UiEvent::QueueDraftRestored(restore) => {
                let queued_text = restore.messages.join("\n\n");
                let mut current_text = self.prompt.clone();
                for request in &restore.matched_requests {
                    let Some(index) = self.uncertain_queue_drafts.iter().position(|uncertain| {
                        uncertain.mode == request.mode
                            && uncertain.message == request.message
                            && uncertain.images == request.images
                    }) else {
                        continue;
                    };
                    let uncertain = self.uncertain_queue_drafts.remove(index);
                    if current_text == uncertain.command {
                        current_text.clear();
                    } else if let Some(rest) = current_text
                        .strip_prefix(&uncertain.command)
                        .and_then(|rest| rest.strip_prefix("\n\n"))
                    {
                        current_text = rest.to_owned();
                    }
                    if self.pending_images.starts_with(&uncertain.images) {
                        self.pending_images.drain(..uncertain.images.len());
                        self.pending_image_source_bytes = self
                            .pending_image_source_bytes
                            .saturating_sub(uncertain.image_source_bytes);
                    }
                }
                let next_prompt = [queued_text, current_text]
                    .into_iter()
                    .filter(|text| !text.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if next_prompt != self.prompt {
                    self.record_prompt_atomic_edit();
                    self.exit_prompt_history_browsing();
                    self.prompt = next_prompt;
                    self.cursor = self.prompt.graphemes(true).count();
                }
                let mut images = restore.images;
                images.append(&mut self.pending_images);
                self.pending_images = images;
                self.pending_image_source_bytes = self
                    .pending_image_source_bytes
                    .saturating_add(restore.image_source_bytes);
                self.pending_queue_inputs.clear();
                let queued_count = restore.messages.len();
                self.status = match (restore.reason, restore.unmatched_messages, queued_count) {
                    (QueueRestoreReason::Dequeue, _, 0) => {
                        "No queued messages to restore".to_owned()
                    }
                    (QueueRestoreReason::Dequeue, 0, count) => {
                        format!(
                            "Restored {count} queued message{} to prompt",
                            if count == 1 { "" } else { "s" }
                        )
                    }
                    (QueueRestoreReason::Dequeue, unmatched, _) => format!(
                        "Restored queued text to prompt; attachments for {unmatched} unmatched item(s) may be unavailable"
                    ),
                    (QueueRestoreReason::Interrupted, 0, _) => {
                        "Interrupted · queued input restored to prompt".to_owned()
                    }
                    (QueueRestoreReason::Interrupted, unmatched, _) => format!(
                        "Interrupted · queued text restored; attachments for {unmatched} unmatched item(s) may be unavailable"
                    ),
                };
            }
            UiEvent::RemoteQueueTexts {
                steering,
                follow_up,
            } => {
                self.remote_queue_steering = steering;
                self.remote_queue_follow_up = follow_up;
            }
            UiEvent::QueueClearUncertain => {
                self.status = "Interrupted · queue clear is unconfirmed; check the remote queue before resubmitting".to_owned();
            }
            UiEvent::SessionStats(stats) => {
                if let Some(stats) = stats.as_ref() {
                    self.apply_context_usage(stats);
                    // The session's saved responses carry the cache rate and the writing speed,
                    // so a resumed session shows them before its next message.
                    if let Some(rate) = stats.last_cache_hit_rate {
                        self.last_cache_hit_rate = Some(rate);
                    }
                    self.token_speed.adopt(&stats.token_speed);
                }
                self.session_cost = stats.as_ref().map_or(0.0, session_cost);
            }
            UiEvent::Interaction(request) => {
                if self.is_view_only() {
                    self.status = "View-only guest · you cannot answer this request".to_owned();
                    return;
                }
                if self
                    .pending_interactions
                    .iter()
                    .any(|pending| pending.id() == request.id())
                {
                    return;
                }
                // An unavailable tab leaves the request to the Core, which offers it again
                // when the tab attaches.
                if self.state != RunState::Unavailable {
                    let index = if request.is_deferred() {
                        self.pending_interactions.len()
                    } else {
                        self.pending_interactions
                            .iter()
                            .position(UiInteractionRequest::is_deferred)
                            .unwrap_or(self.pending_interactions.len())
                    };
                    self.tool_detail_focus = None;
                    self.reveal_focused_tool_detail = false;
                    self.pending_interactions.insert(index, request);
                    if index == 0 {
                        // Syncing the form puts aside a question this request moved back,
                        // with whatever the reader had typed, and clears the editor for it.
                        self.update_interaction_status();
                    }
                }
            }
            UiEvent::RemoteInteractionResolved(id) => self.resolve_remote_interaction(id),
            UiEvent::ClipboardPasteFinished {
                target,
                focus_version,
                payload,
            } => {
                sync_clipboard_focus(self);
                if self.clipboard_focus_version == focus_version {
                    apply_clipboard_paste(self, target, payload);
                }
            }
            UiEvent::AssistantCopyUnavailable { error } => match error {
                Some(error) => self.report_command_error("Could not read the last message", &error),
                None => {
                    self.report_diagnostic("No assistant message to copy", CLIPBOARD_FLASH_DURATION)
                }
            },
            UiEvent::ClipboardCopyFinished {
                text,
                truncated,
                attempt,
                source,
            } => {
                let subject = match source {
                    ClipboardCopySource::AssistantMessage => "last assistant message",
                    ClipboardCopySource::TranscriptSelection => "transcript selection",
                    ClipboardCopySource::LanPairingCode => "LAN pairing code",
                    ClipboardCopySource::RelayInvitation => "Relay pairing code",
                    ClipboardCopySource::SessionShare => "session share link",
                    ClipboardCopySource::BugReport => "bug report ID",
                    ClipboardCopySource::Feedback => "displayed message",
                    ClipboardCopySource::ImSetup(label) => label,
                };
                let (status, delivery) = clipboard_copy_outcome(subject, &text, truncated, attempt);
                if source == ClipboardCopySource::Feedback {
                    self.set_flash(status, CLIPBOARD_FLASH_DURATION);
                } else {
                    self.report_clipboard_copy(status, delivery);
                }
            }
            UiEvent::RemoteHistoryLoaded {
                history,
                anchor_at,
                prompts,
                older_before,
            } => {
                for prompt in prompts {
                    self.add_prompt_history(&prompt);
                }
                self.processes_stale |= !history.process_commands.is_empty();
                let previous_len = self.transcript.text.len();
                if anchor_at.is_some() {
                    self.pending_search_anchor =
                        self.transcript.prepend_history_at(history, anchor_at);
                } else {
                    self.transcript.prepend_history(history);
                }
                let inserted_len = self.transcript.text.len() - previous_len;
                self.shift_assistant_stream_offsets(0, inserted_len);
                self.older_history_before = older_before;
                self.older_history_loading = false;
                self.older_history_failed = false;
                self.live_trim_in_flight = false;
                self.refresh_live_trim_thresholds();
                if self.pending_interactions.is_empty() && self.state == RunState::Connecting {
                    self.state = RunState::Editing;
                    self.status = String::new();
                }
                self.follow_stream_output();
            }
            UiEvent::RemoteOlderHistoryLoaded {
                before,
                history,
                prompts,
                older_before,
            } => {
                self.older_history_loading = false;
                if self.older_history_before.as_deref() != Some(before.as_str()) {
                    return;
                }
                self.older_history_before = older_before;
                self.older_history_failed = false;
                self.add_older_prompt_history(&prompts);
                self.processes_stale |= !history.process_commands.is_empty();
                let previous_len = self.transcript.text.len();
                self.transcript.prepend_history(history);
                let inserted_len = self.transcript.text.len() - previous_len;
                self.shift_assistant_stream_offsets(0, inserted_len);
                // When the reader has no source-mapped top line, drop the top-relative frozen row
                // so `scroll_from_bottom` keeps the exact lines on screen instead of jumping to
                // the newly prepended top rows.
                if self.transcript_reading_source.is_none() {
                    self.transcript_frozen_row = None;
                }
                self.refresh_live_trim_thresholds();
            }
            UiEvent::RemoteOlderHistoryFailed { before, error } => {
                self.older_history_loading = false;
                if self.older_history_before.as_deref() == Some(before.as_str()) {
                    self.older_history_failed = true;
                    self.status = format!(
                        "Could not load older history · {}",
                        sanitize_single_line(&error)
                    );
                }
            }
            UiEvent::RemoteLiveHistoryTrimmed {
                history,
                older_before,
            } => {
                self.live_trim_in_flight = false;
                if self.can_trim_live_history()
                    && let Some(history) = history
                {
                    self.processes_stale |= !history.process_commands.is_empty();
                    self.reset_transcript_stream();
                    self.transcript.replace_history(history);
                    self.toggled_thinking_runs.clear();
                    self.toggled_summary_cards.clear();
                    self.tool_detail_focus = None;
                    self.reveal_focused_tool_detail = false;
                    self.older_history_before = older_before;
                    self.older_history_failed = false;
                    self.follow_output();
                }
                self.refresh_live_trim_thresholds();
            }
            UiEvent::RemoteHistoryReloaded {
                history,
                older_before,
            } => {
                self.processes_stale |= !history.process_commands.is_empty();
                self.reset_transcript_stream();
                self.transcript.replace_history(history);
                self.expanded_tool_details.clear();
                self.toggled_thinking_runs.clear();
                self.toggled_summary_cards.clear();
                self.tool_detail_focus = None;
                self.reveal_focused_tool_detail = false;
                self.older_history_before = older_before;
                self.older_history_loading = false;
                self.older_history_failed = false;
                self.live_trim_in_flight = false;
                self.refresh_live_trim_thresholds();
                if let Some(prompt) = self.pending_remote_prompt.as_ref() {
                    let prompt_text = sanitize_terminal_text(&prompt.text);
                    let image_marker = if prompt.image_count == 0 {
                        String::new()
                    } else {
                        format!(" [{} image(s) attached]", prompt.image_count)
                    };
                    let persisted_prompt_line = if prompt.image_count == 0 {
                        format!("{prompt_text}\n\n")
                    } else {
                        format!("{prompt_text} [image]\n\n")
                    };
                    if self.transcript.contains(&persisted_prompt_line) {
                        self.painted_submitted_prompt = false;
                    } else {
                        if self.remote_turn_uncertain {
                            self.transcript.push_str(
                                "[prompt delivery was uncertain; it was not found in persisted history]\n",
                            );
                        }
                        append_user_transcript_message(
                            &mut self.transcript,
                            &prompt_text,
                            &image_marker,
                        );
                    }
                }
                if matches!(
                    self.state,
                    RunState::Running
                        | RunState::AwaitingInteraction
                        | RunState::Cancelling
                        | RunState::Uncertain
                ) {
                    self.status = if self.manual_compaction_uncertain {
                        "Compaction result uncertain · Ctrl+C to abort/reconcile the session"
                            .to_owned()
                    } else if self.remote_turn_uncertain {
                        "Turn state uncertain · Ctrl+C to abort/recover · transient output may be missing"
                            .to_owned()
                    } else if self.history_changed_refresh {
                        "Session history refreshed".to_owned()
                    } else {
                        "History refreshed · output produced during disconnection may be missing"
                            .to_owned()
                    };
                } else if self.status.starts_with("Interrupted") {
                    self.status = "Interrupted · session history refreshed".to_owned();
                } else {
                    self.status = "Session history refreshed".to_owned();
                }
                self.history_changed_refresh = false;
                self.follow_stream_output();
            }
            UiEvent::RemoteHistoryFailed(message) => {
                self.older_history_loading = false;
                self.live_trim_in_flight = false;
                self.transcript.push_str(&format!(
                    "\n[remote history unavailable] {}\n",
                    sanitize_terminal_text(&message)
                ));
                if self.pending_interactions.is_empty() && self.state == RunState::Connecting {
                    self.state = RunState::Editing;
                    self.status = "Remote history unavailable · enter a new prompt".to_owned();
                }
                self.follow_stream_output();
            }
            UiEvent::RemotePassEnded => {
                // `agent_end` closes one pass, but queued work may start another.
                self.state = if self.remote_turn_uncertain {
                    RunState::Uncertain
                } else {
                    RunState::Running
                };
                self.status = if self.remote_turn_uncertain {
                    "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
                } else {
                    "Pass ended · awaiting session settlement".to_owned()
                };
            }
            UiEvent::RemoteObservedSettlement {
                success,
                automatic,
                error,
            } => {
                if self.pending_remote_prompt.is_none() {
                    self.remote_turn_uncertain = false;
                    // A settled run is over even when it ended without
                    // `agent_end`, as a cancelled one does.
                    self.end_unfinished_run();
                    if automatic
                        && !success
                        && let Some(message) = error.as_deref()
                        && !(self.status.starts_with("Turn ") && self.status.ends_with(" failed"))
                    {
                        self.transcript.push_str(&format!(
                            "\n[request failed] {}\n",
                            sanitize_terminal_text(message)
                        ));
                        self.follow_stream_output();
                    }
                    if self.pending_interactions.is_empty() {
                        self.state = RunState::Editing;
                        let status = if automatic {
                            if success {
                                Self::completed_status()
                            } else {
                                "Background turn failed · enter another prompt".to_owned()
                            }
                        } else if success {
                            "Shared session idle · another peer completed a prompt".to_owned()
                        } else {
                            "Shared session idle · another peer's prompt failed".to_owned()
                        };
                        self.status = self.with_uncertain_session_status(status);
                    } else {
                        self.update_interaction_status();
                    }
                }
            }
            UiEvent::RemotePromptSucceeded => {
                self.finish_turn_interactions();
                self.pending_remote_prompt = None;
                self.remote_turn_uncertain = false;
                // As for a local prompt: the editor holds only what was typed since sending.
                self.state = RunState::Editing;
                self.program_outcome = ProgramOutcome::Done;
                self.status = self.with_uncertain_session_status(Self::completed_status());
            }
            UiEvent::RemotePromptRecovered => {
                self.pending_remote_prompt = None;
                self.remote_turn_uncertain = false;
                self.manual_compaction_uncertain = false;
                if self.pending_interactions.is_empty() {
                    self.state = RunState::Editing;
                    self.status =
                        "Connection restored · previous turn outcome is unknown; inspect history before retrying"
                            .to_owned();
                } else {
                    self.update_interaction_status();
                }
            }
            UiEvent::RemoteTurnResumed => {
                self.remote_turn_uncertain = false;
                // A request the Core sent again, or a cancel under way, keeps its own state.
                if self.state == RunState::Uncertain && !self.manual_compaction_uncertain {
                    self.state = RunState::Running;
                    self.status =
                        self.with_uncertain_session_status("The agent is still working".to_owned());
                }
            }
            UiEvent::RemoteTurnInterrupted => {
                // The Core reports a cancelled run through its settlement and
                // the abort reply; no `agent_end` or cancel event follows.
                self.end_unfinished_run();
                if crate::append_interrupted_notice(&mut self.transcript, None) {
                    self.follow_stream_output();
                }
                self.finish_turn_interactions();
                self.pending_remote_prompt = None;
                self.remote_turn_uncertain = false;
                self.manual_compaction_uncertain = false;
                self.state = RunState::Editing;
                self.program_outcome = ProgramOutcome::Idle;
                if !self.status.starts_with("Interrupted · queued") && !self.queue_input_uncertain
                {
                    self.status = "Interrupted · enter another prompt".to_owned();
                }
            }
            UiEvent::RemotePromptFailed(message) => {
                self.finish_turn_interactions();
                self.pending_remote_prompt = None;
                self.remote_turn_uncertain = false;
                self.program_outcome = ProgramOutcome::error(&message);
                let turn_failure_already_rendered =
                    self.status.starts_with("Turn ") && self.status.ends_with(" failed");
                if !turn_failure_already_rendered {
                    self.transcript.push_str(&format!(
                        "\n[remote command failed] {}\n",
                        sanitize_terminal_text(&message)
                    ));
                    self.follow_stream_output();
                }
                self.state = RunState::Editing;
                self.status = "Remote request failed · enter another prompt".to_owned();
            }
            UiEvent::RemoteProtocolError(message) => {
                self.transcript.push_str(&format!(
                    "\n[unsupported remote protocol item] {}\n",
                    sanitize_terminal_text(&message)
                ));
                self.follow_stream_output();
                self.status = "Unsupported remote protocol item".to_owned();
            }
            UiEvent::RemoteReconnecting(message) => {
                self.host_tasks.invalidate_remote_proposal();
                let status = if self.remote_turn_uncertain && self.is_view_only() {
                    "Turn state uncertain · view-only access cannot abort · close and reattach or ask an owner to check the session"
                        .to_owned()
                } else if self.remote_turn_uncertain {
                    format!("{message} · Ctrl+C to abort/recover")
                } else {
                    message
                };
                self.status = self.with_uncertain_session_status(status);
            }
            UiEvent::RemoteReconnected {
                status,
                active_prompt,
            } => {
                self.older_history_loading = false;
                self.older_history_failed = false;
                self.live_trim_in_flight = false;
                self.host_tasks.invalidate_remote_proposal();
                self.pending_interactions.clear();
                self.reset_interaction_input();
                self.remote_turn_uncertain = active_prompt;
                if active_prompt {
                    self.state = RunState::Uncertain;
                } else if self.state == RunState::AwaitingInteraction {
                    self.state = RunState::Running;
                }
                let status = if active_prompt && self.is_view_only() {
                    "Turn state uncertain · view-only access cannot abort · close and reattach or ask an owner to check the session"
                        .to_owned()
                } else {
                    status
                };
                self.status = self.with_uncertain_session_status(status);
            }
            UiEvent::RemoteEventsResyncing {
                active_prompt,
                history_changed,
            } => {
                self.older_history_loading = false;
                self.older_history_failed = false;
                self.live_trim_in_flight = false;
                self.host_tasks.invalidate_remote_proposal();
                if history_changed {
                    // The stream is intact: Core withdraws the requests the
                    // change closed, and a run in progress keeps its state.
                    self.history_changed_refresh = true;
                } else {
                    self.pending_interactions.clear();
                    self.reset_interaction_input();
                    self.remote_turn_uncertain = active_prompt;
                }
                if active_prompt {
                    self.state = RunState::Uncertain;
                }
                let status = if active_prompt && self.is_view_only() {
                    "Server event gap · refreshing state; view-only access cannot abort · ask an owner to check the session"
                        .to_owned()
                } else if active_prompt {
                    "Server event gap · refreshing transcript and run state · Ctrl+C to abort/recover"
                        .to_owned()
                } else if history_changed {
                    "Refreshing selected session branch…".to_owned()
                } else {
                    "Server event gap · refreshing transcript and run state…".to_owned()
                };
                self.status = self.with_uncertain_session_status(status);
            }
            UiEvent::RemoteAuthorizationFailed(message) => {
                self.model_switch_pending = false;
                self.thinking_switch_pending = false;
                self.agent_setting_pending = None;
                self.manual_compaction_pending = false;
                self.state = RunState::Unavailable;
                self.status = self.with_uncertain_session_status(format!(
                    "Remote access rejected · refresh the grant/token, then close this tab · {}",
                    sanitize_terminal_text(&message)
                ));
            }
            UiEvent::RemoteProtocolMismatch(message) => {
                self.model_switch_pending = false;
                self.thinking_switch_pending = false;
                self.agent_setting_pending = None;
                self.manual_compaction_pending = false;
                self.state = RunState::Unavailable;
                self.status = self.with_uncertain_session_status(format!(
                    "Incompatible server protocol · update Vanora on the local or remote host · {}",
                    sanitize_terminal_text(&message)
                ));
            }
            UiEvent::DurableTasksLoaded { result } => {
                let Some(panel) = self.durable_panel.as_mut() else {
                    return;
                };
                panel.loading = false;
                match result {
                    Ok(tasks) => {
                        panel.tasks = tasks;
                        panel.selected = panel.selected.min(panel.tasks.len().saturating_sub(1));
                        if panel.detail.is_none() {
                            self.status = format!("Durable tasks · {} task(s)", panel.tasks.len());
                        }
                    }
                    Err(error) => {
                        self.status = format!(
                            "Could not load Durable tasks: {}",
                            sanitize_terminal_text(&error)
                        );
                    }
                }
            }
            UiEvent::DurableTaskDetailLoaded { task_id, result } => {
                let Some(panel) = self.durable_panel.as_mut() else {
                    return;
                };
                if panel.detail.as_ref().map(|detail| detail.task.id) != Some(task_id) {
                    return;
                }
                match result {
                    Ok((task, page)) => {
                        if let Some(detail) = panel.detail.as_mut() {
                            detail.task = task;
                            detail.entries.clear();
                            detail.next_after = page.next_after;
                            detail.loading = false;
                            for entry in page.entries {
                                if !detail
                                    .entries
                                    .iter()
                                    .any(|existing| existing.id == entry.id)
                                {
                                    detail.entries.push(entry);
                                }
                            }
                            self.scroll_from_bottom = 0;
                            self.transcript_frozen_row = None;
                            self.transcript_reading_source = None;
                            self.status = if detail.next_after.is_some() {
                                format!(
                                    "Durable task #{} · {} · {} transcript entr(y/ies)",
                                    detail.task.id,
                                    durable_task_status(&detail.task),
                                    detail.entries.len()
                                )
                            } else {
                                format!(
                                    "Durable task #{} · {} · {} transcript entr(y/ies) · end of transcript",
                                    detail.task.id,
                                    durable_task_status(&detail.task),
                                    detail.entries.len()
                                )
                            };
                        }
                    }
                    Err(error) => {
                        if let Some(detail) = panel.detail.as_mut() {
                            detail.loading = false;
                        }
                        self.status = format!(
                            "Could not load Durable task #{task_id}: {}",
                            sanitize_terminal_text(&error)
                        );
                    }
                }
            }
            UiEvent::DurableEntriesPageLoaded { task_id, result } => {
                let Some(panel) = self.durable_panel.as_mut() else {
                    return;
                };
                if panel.detail.as_ref().map(|detail| detail.task.id) != Some(task_id) {
                    return;
                }
                let Some(detail) = panel.detail.as_mut() else {
                    return;
                };
                match result {
                    Ok(page) => {
                        let more = page.next_after.is_some();
                        durable_detail_append_page(detail, page);
                        self.status = if more {
                            format!("Durable transcript · {} entr(y/ies)", detail.entries.len())
                        } else {
                            format!(
                                "Durable transcript · {} entr(y/ies) · end of transcript",
                                detail.entries.len()
                            )
                        };
                    }
                    Err(error) => {
                        detail.loading = false;
                        self.status = format!(
                            "Could not load the next Durable transcript page: {}",
                            sanitize_terminal_text(&error)
                        );
                    }
                }
            }
        }
        if matches!(self.state, RunState::Editing | RunState::Running)
            && self.current_interaction().is_some()
        {
            self.update_interaction_status();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn export_finished_and_manual_compaction_sanitize_terminal_escapes() {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        app.handle_worker_event(UiEvent::ExportFinished {
            format: vanora_core::runtime::SessionExportFormat::Jsonl,
            result: Ok(PathBuf::from("/tmp/out\x1b]52;c;AAAA\x07\x1b[31m.jsonl")),
        });
        assert!(!app.status.contains('\x1b'));
        assert!(!app.status.contains('\x07'));
        assert!(!app.transcript.text.contains('\x1b'));
        assert!(!app.transcript.text.contains('\x07'));

        app.handle_worker_event(UiEvent::ManualCompactionFinished {
            result: Some(CompactResult {
                summary: Some("Keep\x1b]52;c;AAAA\x07 \x1b[31mclean\nline 2".to_owned()),
                tokens_before: 1000,
                estimated_tokens_after: 400,
                first_kept_entry_id: None,
                retained_messages: 4,
                usage: None,
            }),
            error: None,
            uncertain: false,
        });
        let text = &app.transcript.text;
        assert!(!text.contains('\x1b'));
        assert!(!text.contains('\x07'));
        // A clipboard write and a colour are whole sequences: only their text survives.
        assert!(text.contains("Keep clean\nline 2"));
    }
}
