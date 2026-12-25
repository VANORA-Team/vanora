use super::*;
use crate::remote_events::RemoteEventDecoder;
use vanora_core::protocol::{
    COMMAND_REPLY_INTERACTION, InteractionReplyStatus, ReplyInteractionResult,
};

fn interaction_ack(
    response: vanora_core::protocol::RpcResponse,
    interaction_id: u64,
) -> std::result::Result<(), String> {
    if response.command != COMMAND_REPLY_INTERACTION {
        return Err("Core did not acknowledge the Host approval".to_owned());
    }
    let result: ReplyInteractionResult = remote_response_data(response)?;
    if result.interaction_id != interaction_id || result.status != InteractionReplyStatus::Accepted
    {
        return Err("Core did not accept this Host approval".to_owned());
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum GoalReplyKind {
    Read(u64),
    Edit(u64),
    Create,
    Change,
}

impl GoalReplyKind {
    fn from_input(input: &Value) -> Self {
        match (input["action"].as_str(), input["expected_goal_id"].as_u64()) {
            (Some("read_objective"), Some(id)) => Self::Read(id),
            (Some("edit"), Some(id)) => Self::Edit(id),
            (Some("set" | "replace"), _) => Self::Create,
            _ => Self::Change,
        }
    }

    fn event(self, result: std::result::Result<(String, Option<String>), String>) -> UiEvent {
        match self {
            Self::Read(goal_id) => UiEvent::GoalObjectiveLoaded {
                goal_id,
                result: result.and_then(|(_, text)| {
                    text.ok_or_else(|| "Host did not return the goal objective".to_owned())
                }),
            },
            Self::Edit(goal_id) => UiEvent::GoalEditFinished {
                goal_id,
                result: result.map(|(message, _)| message),
            },
            Self::Create => UiEvent::GoalCreationFinished {
                result: result.map(|(message, _)| message),
            },
            Self::Change => match result {
                Ok((message, _)) => UiEvent::GoalChanged { message },
                Err(message) => UiEvent::GoalChangeFailed { message },
            },
        }
    }
}

fn decode_remote_model_scope(
    response: vanora_core::protocol::RpcResponse,
) -> std::result::Result<(Vec<ScopedModel>, RemoteModelCatalog), String> {
    if !response.success {
        return Err(response
            .error
            .unwrap_or_else(|| "host did not return its model scope".to_owned()));
    }
    let result: vanora_core::protocol::RpcModelScope =
        serde_json::from_value(response.data.unwrap_or(Value::Null))
            .map_err(|error| error.to_string())?;
    let available = result
        .available
        .into_iter()
        .map(serde_json::from_value::<vanora_core::remote::RemoteModel>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok((
        result.models.into_iter().map(Into::into).collect(),
        remote_model_catalog(available),
    ))
}

pub(crate) async fn run_remote_session_worker(params: RemoteSessionWorkerParams) -> Result<()> {
    let RemoteSessionWorkerParams {
        tab_id,
        mut session_id,
        history_anchor,
        mut peer,
        writer,
        reader,
        mut prompt_rx,
        mut queue_rx,
        mut dequeue_rx,
        mut setting_rx,
        mut interaction_rx,
        mut cancel_rx,
        event_tx,
        local_core,
        shared_core,
        replacement,
    } = params;
    const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(250);
    const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5);

    let prompt_id_namespace = uuid::Uuid::new_v4().simple().to_string();
    let mut connection = Some((writer, reader));
    let mut next_command_id = 1_u64;
    let mut active_prompt = ActiveRemotePrompt::default();
    let mut interactions_open = true;
    let mut history_loaded_once = false;
    let mut abort_pending = false;
    let mut pending_abort_id: Option<String> = None;
    let mut clear_queue_pending = false;
    let mut pending_queue_clear_id: Option<String> = None;
    let mut queue_clear_reason = QueueRestoreReason::Interrupted;
    let mut queue_clear_uncertain = false;
    let mut cancel_event_reported = false;
    let mut ignored_prompt_settlements = HashSet::new();
    let mut pending_settlements = HashMap::<String, PendingRemoteSettlement>::new();
    let mut event_decoder = RemoteEventDecoder::default();
    let mut event_cursors = HashMap::<String, u64>::new();
    let mut pending_settings = HashMap::<String, SessionSettingRequest>::new();
    let mut tracked_queue_inputs = Vec::<QueuedInputRequest>::new();
    let mut pending_agent_settings_refreshes = HashSet::<u64>::new();
    let mut setting_channel_open = true;
    let mut queue_channel_open = true;
    let mut dequeue_channel_open = true;
    let mut reconnecting = false;
    let mut reconnect_delay = INITIAL_RECONNECT_DELAY;
    let mut side_questions = SideQuestionsInFlight::new();

    loop {
        let (writer, reader) = if let Some(connection) = connection.take() {
            connection
        } else {
            if reconnecting {
                let status = remote_reconnect_status(
                    &active_prompt,
                    format!("retrying in {:.1}s", reconnect_delay.as_secs_f32()),
                );
                let _ = event_tx.send((tab_id, UiEvent::RemoteReconnecting(status)));
                tokio::select! {
                    _ = time::sleep(reconnect_delay) => {}
                    command = cancel_rx.changed() => {
                        let command = if command.is_ok() {
                            *cancel_rx.borrow_and_update()
                        } else {
                            CancelCommand::Shutdown
                        };
                        match command {
                            CancelCommand::Shutdown | CancelCommand::Close => return Ok(()),
                            CancelCommand::User => {
                                drain_queued_remote_prompts(&mut prompt_rx);
                                if active_prompt.id.is_some() {
                                    active_prompt.cancelled = true;
                                }
                                clear_queue_pending = true;
                                queue_clear_reason = QueueRestoreReason::Interrupted;
                                abort_pending = true;
                                cancel_event_reported = false;
                            }
                            CancelCommand::Idle => {}
                        }
                    }
                }
            }

            // A restarted shared Core publishes a new endpoint and owner token.
            // New tabs and `/login` use them at once, whether or not this
            // tab's conversation can attach again.
            let mut refreshed = false;
            if reconnecting && let Some(shared) = &shared_core {
                match shared.peer().await {
                    Ok(fresh) => {
                        peer = fresh;
                        refreshed = true;
                        let _ =
                            event_tx.send((tab_id, UiEvent::SharedCorePeerChanged(peer.clone())));
                    }
                    Err(error) => {
                        let status = remote_reconnect_status(
                            &active_prompt,
                            format!(
                                "waiting for the shared Core · {}",
                                sanitize_terminal_text(&format!("{error:#}"))
                            ),
                        );
                        let _ = event_tx.send((tab_id, UiEvent::RemoteReconnecting(status)));
                        reconnect_delay =
                            reconnect_delay.saturating_mul(2).min(MAX_RECONNECT_DELAY);
                        continue;
                    }
                }
            }
            let connection = {
                let connect = peer.connect_session_with_subagents(
                    &session_id,
                    event_cursors.get(&session_id).copied(),
                );
                tokio::pin!(connect);
                loop {
                    tokio::select! {
                        result = &mut connect => break result,
                        command = cancel_rx.changed() => {
                            let command = if command.is_ok() {
                                *cancel_rx.borrow_and_update()
                            } else {
                                CancelCommand::Shutdown
                            };
                            match command {
                                CancelCommand::Shutdown | CancelCommand::Close => return Ok(()),
                                CancelCommand::User => {
                                    drain_queued_remote_prompts(&mut prompt_rx);
                                    if active_prompt.id.is_some() {
                                        active_prompt.cancelled = true;
                                    }
                                    clear_queue_pending = true;
                                    queue_clear_reason = QueueRestoreReason::Interrupted;
                                    abort_pending = true;
                                    cancel_event_reported = false;
                                }
                                CancelCommand::Idle => {}
                            }
                        }
                    }
                }
            };
            match connection {
                Ok(connection) => {
                    if reconnecting {
                        let has_uncertain_prompt =
                            active_prompt.id.is_some() && !active_prompt.failure_reported;
                        let status = if has_uncertain_prompt {
                            if active_prompt.acknowledged {
                                "Turn state uncertain · active prompt was not resubmitted · Ctrl+C to abort/recover"
                            } else {
                                "Turn state uncertain · prompt delivery is unknown and it was not resubmitted · Ctrl+C to abort/recover"
                            }
                        } else {
                            "Connection restored · replaying missed session events…"
                        };
                        let _ = event_tx.send((
                            tab_id,
                            UiEvent::RemoteReconnected {
                                status: status.to_owned(),
                                active_prompt: has_uncertain_prompt,
                            },
                        ));
                    }
                    connection.into_parts()
                }
                Err(error) => {
                    // A conversation lives in its Core's memory until its first
                    // message saves it, so a restarted shared Core does not know
                    // a fresh one. Nothing of it is lost: continue in a new
                    // conversation in the same folder, opened the same way.
                    if refreshed
                        && is_remote_session_not_found(&error)
                        && let Some(replacement) = &replacement
                    {
                        match peer
                            .create_workspace_session_with_launch(
                                &replacement.workspace,
                                &replacement.launch,
                            )
                            .await
                        {
                            Ok(replaced) => {
                                session_id = replaced.clone();
                                event_cursors.clear();
                                history_loaded_once = false;
                                active_prompt.clear();
                                let _ = event_tx.send((
                                    tab_id,
                                    UiEvent::ConversationReplaced {
                                        session_id: replaced,
                                        overrides: replacement.overrides.clone(),
                                    },
                                ));
                                continue;
                            }
                            Err(error) => {
                                let status = remote_reconnect_status(
                                    &active_prompt,
                                    format!(
                                        "could not open a new conversation · {}",
                                        sanitize_terminal_text(&format!("{error:#}"))
                                    ),
                                );
                                let _ =
                                    event_tx.send((tab_id, UiEvent::RemoteReconnecting(status)));
                                reconnect_delay =
                                    reconnect_delay.saturating_mul(2).min(MAX_RECONNECT_DELAY);
                                continue;
                            }
                        }
                    }
                    let protocol_mismatch = is_remote_protocol_version_mismatch(&error);
                    // A restarted shared Core rejects the old owner token; the next attempt
                    // reads the new one.
                    let stale_shared_token =
                        shared_core.is_some() && is_remote_authentication_failure(&error);
                    if (is_remote_authentication_failure(&error) || protocol_mismatch)
                        && !stale_shared_token
                    {
                        let message = format!("{error:#}");
                        let event = if protocol_mismatch {
                            UiEvent::RemoteProtocolMismatch(message)
                        } else {
                            UiEvent::RemoteAuthorizationFailed(message)
                        };
                        let _ = event_tx.send((tab_id, event));
                        loop {
                            let command = cancel_rx.changed().await;
                            let command = if command.is_ok() {
                                *cancel_rx.borrow_and_update()
                            } else {
                                CancelCommand::Shutdown
                            };
                            if matches!(command, CancelCommand::Shutdown | CancelCommand::Close) {
                                return Ok(());
                            }
                        }
                    }
                    reconnecting = true;
                    let status = remote_reconnect_status(
                        &active_prompt,
                        format!(
                            "retrying in {:.1}s · {}",
                            reconnect_delay.as_secs_f32(),
                            sanitize_terminal_text(&format!("{error:#}"))
                        ),
                    );
                    let _ = event_tx.send((tab_id, UiEvent::RemoteReconnecting(status)));
                    reconnect_delay = reconnect_delay.saturating_mul(2).min(MAX_RECONNECT_DELAY);
                    continue;
                }
            }
        };

        match run_remote_session_connection(RemoteConnectionParams {
            tab_id,
            session_id: &session_id,
            peer: &peer,
            local_core,
            writer,
            reader,
            prompt_rx: &mut prompt_rx,
            setting_rx: &mut setting_rx,
            interaction_rx: &mut interaction_rx,
            cancel_rx: &mut cancel_rx,
            event_tx: &event_tx,
            active_prompt: &mut active_prompt,
            next_command_id: &mut next_command_id,
            interactions_open: &mut interactions_open,
            history_loaded_once: &mut history_loaded_once,
            history_anchor,
            abort_pending: &mut abort_pending,
            pending_abort_id: &mut pending_abort_id,
            clear_queue_pending: &mut clear_queue_pending,
            pending_queue_clear_id: &mut pending_queue_clear_id,
            queue_clear_reason: &mut queue_clear_reason,
            queue_clear_uncertain: &mut queue_clear_uncertain,
            cancel_event_reported: &mut cancel_event_reported,
            ignored_prompt_settlements: &mut ignored_prompt_settlements,
            pending_settlements: &mut pending_settlements,
            event_decoder: &mut event_decoder,
            event_cursors: &mut event_cursors,
            pending_settings: &mut pending_settings,
            tracked_queue_inputs: &mut tracked_queue_inputs,
            pending_agent_settings_refreshes: &mut pending_agent_settings_refreshes,
            queue_rx: &mut queue_rx,
            dequeue_rx: &mut dequeue_rx,
            queue_channel_open: &mut queue_channel_open,
            dequeue_channel_open: &mut dequeue_channel_open,
            setting_channel_open: &mut setting_channel_open,
            prompt_id_namespace: &prompt_id_namespace,
            side_questions: &mut side_questions,
        })
        .await
        {
            Ok(()) => return Ok(()),
            Err(error) => {
                reconnecting = true;
                reconnect_delay = INITIAL_RECONNECT_DELAY;
                if pending_abort_id.take().is_some() {
                    abort_pending = false;
                    cancel_event_reported = false;
                }
                if pending_queue_clear_id.take().is_some() {
                    queue_clear_uncertain = true;
                    clear_queue_pending = false;
                }
                if std::mem::take(&mut queue_clear_uncertain) {
                    let _ = event_tx.send((tab_id, UiEvent::QueueClearUncertain));
                }
                side_questions.connection_lost(tab_id, &event_tx);
                for (_, request) in pending_settings.drain() {
                    match request {
                        SessionSettingRequest::AskSideQuestion { .. } => {}
                        SessionSettingRequest::Workflows
                        | SessionSettingRequest::StopWorkflow { .. }
                        | SessionSettingRequest::Processes
                        | SessionSettingRequest::Team
                        | SessionSettingRequest::TeamJoin { .. }
                        | SessionSettingRequest::TeamLeave
                        | SessionSettingRequest::TeamMessage { .. }
                        | SessionSettingRequest::SubagentMessage { .. }
                        | SessionSettingRequest::StopSubagent { .. } => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::SessionRuntimeError(
                                    "Connection lost before the Core replied".to_owned(),
                                ),
                            ));
                        }
                        // The page asks again once the connection is back.
                        SessionSettingRequest::TeamHistory { session, .. } => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::TeamHistory {
                                    session,
                                    result: Err(
                                        "Connection lost before the Core replied".to_owned()
                                    ),
                                },
                            ));
                        }
                        SessionSettingRequest::SubagentHistory { task_id, step, .. } => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::SubagentHistory {
                                    task_id,
                                    step,
                                    result: Err(
                                        "Connection lost before the Core replied".to_owned()
                                    ),
                                },
                            ));
                        }
                        SessionSettingRequest::RefreshAgentSettings { sync_id } => {
                            pending_agent_settings_refreshes.insert(sync_id);
                        }
                        SessionSettingRequest::Name(request) => {
                            let changed = request.name.is_some();
                            let action = if changed { "setting" } else { "reading" };
                            let _ = event_tx.send((tab_id, UiEvent::SessionNameFinished {
                                command: request.command,
                                name: None,
                                error: Some(format!(
                                    "connection was lost while {action} the session name; the current value will be refreshed after reconnect"
                                )),
                                uncertain: true,
                                changed,
                            }));
                        }
                        SessionSettingRequest::SessionInfo(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::SessionInfoFinished {
                                session_name: request.session_name,
                                session_file: None,
                                stats: None,
                                error: Some(
                                    "connection was lost while reading session information; reconnect and request it again"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::Model(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::ModelSwitchFinished {
                                command: request.command,
                                model_info: None,
                                error: Some(format!(
                                    "connection was lost while setting {}/{}; the session state will be refreshed after reconnect",
                                    request.provider, request.model_id
                                )),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::Thinking(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::ThinkingLevelFinished {
                                command: request.command,
                                selection: None,
                                error: Some(format!(
                                    "connection was lost while setting thinking level to {}; the session state will be refreshed after reconnect",
                                    thinking_selection_label(request.selection)
                                )),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::CycleModel(_) => {
                            let _ = event_tx.send((tab_id, UiEvent::ModelCycleFinished {
                                model_info: None,
                                thinking_level: None,
                                error: Some(
                                    "connection was lost while cycling the model; the session state will be refreshed after reconnect"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::Goal(input) => {
                            let event = GoalReplyKind::from_input(&input).event(Err(
                                "Connection lost while processing the goal command".to_owned(),
                            ));
                            let _ = event_tx.send((tab_id, event));
                        }
                        SessionSettingRequest::Plan(_) => {
                            let _ = event_tx.send((tab_id, UiEvent::PlanChangeFailed {
                                message: "connection was lost while changing plan mode; the session state will be refreshed after reconnect"
                                    .to_owned(),
                            }));
                        }
                        SessionSettingRequest::PermissionPreset(_)
                        | SessionSettingRequest::LaunchPermissions(_) => {
                            let _ = event_tx.send((tab_id, UiEvent::PermissionPresetChangeFailed {
                                message: "connection was lost while changing the permission preset; the session state will be refreshed after reconnect"
                                    .to_owned(),
                            }));
                        }
                        SessionSettingRequest::CycleThinkingLevel => {
                            let _ = event_tx.send((tab_id, UiEvent::ThinkingCycleFinished {
                                level: None,
                                error: Some(
                                    "connection was lost while cycling the thinking level; the session state will be refreshed after reconnect"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::Agent(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::AgentSettingFinished {
                                command: request.command,
                                sync_id: request.sync_id,
                                setting: request.setting,
                                enabled: None,
                                error: Some(format!(
                                    "connection was lost while changing {}; the session state will be refreshed after reconnect",
                                    request.setting.label()
                                )),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::Bash { command, .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::BashFinished {
                                command,
                                result: None,
                                error: Some(
                                    "Connection lost while running the command · the result is unknown"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::AbortBash => {}
                        SessionSettingRequest::Compact(_) => {
                            let _ = event_tx.send((tab_id, UiEvent::ManualCompactionFinished {
                                result: None,
                                error: Some(
                                    "connection was lost while compacting; reconnect and press Ctrl+C to reconcile the session"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::LoadOlderHistory { before } => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::RemoteOlderHistoryFailed {
                                    before,
                                    error: "connection was lost while loading older history"
                                        .to_owned(),
                                },
                            ));
                        }
                        SessionSettingRequest::TrimLiveHistory => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::RemoteLiveHistoryTrimmed {
                                    history: None,
                                    older_before: None,
                                },
                            ));
                        }
                        SessionSettingRequest::QueueInput(request) => {
                            tracked_queue_inputs.push(request.clone());
                            let _ = event_tx.send((tab_id, UiEvent::QueueInputFinished {
                                request,
                                error: Some(
                                    "connection was lost while queueing; the input was not resent"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::QueueMode { .. } => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::QueueModesInfo {
                                    steering: None,
                                    follow_up: None,
                                    error: Some(
                                        "connection was lost while changing the queue mode"
                                            .to_owned(),
                                    ),
                                    announce: true,
                                },
                            ));
                        }
                        SessionSettingRequest::EntryLabel { target, .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::EntryLabelFinished {
                                target,
                                label: None,
                                label_timestamp: None,
                                error: Some(
                                    "connection was lost while saving the label; reopen the tree and retry"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::NavigateTree { .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::TreeNavigationFinished {
                                editor_text: None,
                                error: Some(
                                    "connection was lost while navigating the session tree; reconnect and retry"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::Checkpoint(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::CheckpointFinished {
                                request,
                                result: Err(
                                    "connection was lost before the Core replied; reopen /checkpoint to see the current state"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::LoadTree => {
                            let _ = event_tx.send((tab_id, UiEvent::RemoteTreeLoaded {
                                entries: Vec::new(),
                                leaf_id: None,
                                error: Some(
                                    "connection was lost while loading the session tree; retry after reconnect"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::CopyLastAssistant => {
                            finish_last_assistant_copy(
                                &event_tx,
                                tab_id,
                                Err("Connection lost before the Core replied".to_owned()),
                            );
                        }
                        SessionSettingRequest::LoadForkTargets(session_id) => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::ForkTargetsLoaded {
                                    session_id,
                                    messages: Err(
                                        "Connection lost while loading fork points".to_owned()
                                    ),
                                },
                            ));
                        }
                        SessionSettingRequest::ReloadWorkspaceResources => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::RemoteWorkspaceReloadFinished(Err(
                                    "Connection lost before the host reported the result"
                                        .to_owned(),
                                )),
                            ));
                        }
                        SessionSettingRequest::ImageAutoResize { .. } => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::ImageAutoResizeFinished {
                                    enabled: None,
                                    error: Some(
                                        "connection was lost while changing auto-resize images"
                                            .to_owned(),
                                    ),
                                },
                            ));
                        }
                        SessionSettingRequest::LoadScopedModels => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::RemoteScopedModelsLoaded {
                                    result: Err(
                                        "connection lost while loading the model scope".to_owned()
                                    ),
                                    open_editor: true,
                                },
                            ));
                        }
                        SessionSettingRequest::ScopedModels {
                            models,
                            save_default,
                        } => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::ScopedModelsFinished {
                                    result: Err(
                                        "connection lost before the Core confirmed the model scope"
                                            .to_owned(),
                                    ),
                                    saved: save_default.then_some(models),
                                },
                            ));
                        }
                        SessionSettingRequest::SubagentRoleModel { .. }
                        | SessionSettingRequest::Transport(_)
                        | SessionSettingRequest::CompactionTriggerPercent(_)
                        | SessionSettingRequest::InstallTelemetry(_) => {}
                    }
                }
                let status = remote_reconnect_status(
                    &active_prompt,
                    format!(
                        "retrying in {:.1}s · {}",
                        reconnect_delay.as_secs_f32(),
                        sanitize_terminal_text(&format!("{error:#}"))
                    ),
                );
                let _ = event_tx.send((tab_id, UiEvent::RemoteReconnecting(status)));
            }
        }
    }
}

fn remote_runtime_command(id: String, request: &SessionSettingRequest) -> Option<RpcCommand> {
    let id = Some(id);
    Some(match request {
        SessionSettingRequest::Team => RpcCommand::GetTeam { id },
        SessionSettingRequest::TeamJoin { team } => RpcCommand::JoinTeam {
            id,
            team: team.clone(),
        },
        SessionSettingRequest::TeamLeave => RpcCommand::LeaveTeam { id },
        SessionSettingRequest::Workflows => RpcCommand::GetWorkflows { id },
        SessionSettingRequest::StopWorkflow { run_id } => RpcCommand::StopWorkflow {
            id,
            run_id: run_id.clone(),
        },
        SessionSettingRequest::Processes => RpcCommand::GetProcesses { id },
        SessionSettingRequest::TeamMessage {
            session,
            message,
            mode,
        } => RpcCommand::SendTeamMessage {
            id,
            session: session.clone(),
            message: message.clone(),
            mode: mode.clone(),
        },
        SessionSettingRequest::SubagentMessage {
            task_id,
            message,
            follow_up,
        } => RpcCommand::SendSubagentMessage {
            id,
            task_id: task_id.clone(),
            message: message.clone(),
            mode: follow_up.then_some(vanora_core::protocol::SubagentMessageMode::FollowUp),
        },
        SessionSettingRequest::StopSubagent { task_id } => RpcCommand::StopSubagent {
            id,
            task_id: task_id.clone(),
        },
        SessionSettingRequest::SubagentHistory {
            task_id,
            step,
            after,
        } => RpcCommand::GetSubagentHistory {
            id,
            task_id: task_id.clone(),
            step: *step,
            after: *after,
        },
        SessionSettingRequest::TeamHistory { session, known } => RpcCommand::GetTeamSession {
            id,
            session: session.clone(),
            known: *known,
        },
        _ => return None,
    })
}

/// Whether `command` names the reply to a request that [`remote_runtime_command`] builds.
fn is_runtime_reply(command: &str) -> bool {
    use vanora_core::protocol::*;
    matches!(
        command,
        COMMAND_GET_TEAM
            | COMMAND_JOIN_TEAM
            | COMMAND_LEAVE_TEAM
            | COMMAND_GET_WORKFLOWS
            | COMMAND_STOP_WORKFLOW
            | COMMAND_GET_PROCESSES
            | COMMAND_STOP_PROCESS
            | COMMAND_SEND_TEAM_MESSAGE
            | COMMAND_SEND_SUBAGENT_MESSAGE
            | COMMAND_STOP_SUBAGENT
            | COMMAND_GET_SUBAGENT_HISTORY
            | COMMAND_GET_TEAM_SESSION
    )
}

fn remote_runtime_event(
    request: SessionSettingRequest,
    response: vanora_core::protocol::RpcResponse,
) -> UiEvent {
    let result = match request {
        SessionSettingRequest::Team => {
            remote_response_data::<vanora_core::runtime::TeamSnapshot>(response)
                .map(UiEvent::TeamSnapshot)
        }
        SessionSettingRequest::TeamJoin { .. } | SessionSettingRequest::TeamLeave => {
            remote_response_data::<vanora_core::runtime::TeamSnapshot>(response)
                .map(UiEvent::TeamChanged)
        }
        SessionSettingRequest::Workflows => {
            remote_response_data::<Vec<WorkflowRunSnapshot>>(response).map(UiEvent::WorkflowRuns)
        }
        SessionSettingRequest::Processes => {
            remote_response_data::<Vec<BackgroundProcessSnapshot>>(response)
                .map(UiEvent::BackgroundProcesses)
        }
        SessionSettingRequest::TeamMessage { .. }
        | SessionSettingRequest::SubagentMessage { .. }
        | SessionSettingRequest::StopSubagent { .. }
        | SessionSettingRequest::StopWorkflow { .. } => {
            remote_response_data::<vanora_core::protocol::SessionMessageReply>(response)
                .map(|reply| UiEvent::SessionMessageResult(reply.message))
        }
        // A failed read still reaches the page, which stops waiting for it.
        SessionSettingRequest::TeamHistory { session, .. } => {
            return UiEvent::TeamHistory {
                session,
                result: remote_response_data::<vanora_core::runtime::TeamSessionHistory>(response),
            };
        }
        SessionSettingRequest::SubagentHistory { task_id, step, .. } => {
            return UiEvent::SubagentHistory {
                task_id,
                step,
                result: remote_response_data::<vanora_core::runtime::SubagentHistoryPage>(response),
            };
        }
        _ => return UiEvent::SessionRuntimeError("Unexpected session response".to_owned()),
    };
    result.unwrap_or_else(UiEvent::SessionRuntimeError)
}

fn remote_response_data<T: serde::de::DeserializeOwned>(
    response: vanora_core::protocol::RpcResponse,
) -> std::result::Result<T, String> {
    if !response.success {
        return Err(response
            .error
            .unwrap_or_else(|| format!("{} failed", response.command)));
    }
    let data = response
        .data
        .ok_or_else(|| format!("Core returned no data for {}", response.command))?;
    serde_json::from_value(data)
        .map_err(|error| format!("Invalid {} response: {error}", response.command))
}

pub(crate) fn remote_reconnect_status(active_prompt: &ActiveRemotePrompt, retry: String) -> String {
    if active_prompt.id.is_some() && !active_prompt.failure_reported {
        let delivery = if active_prompt.acknowledged {
            "active prompt will not be resubmitted"
        } else {
            "prompt delivery is uncertain; it will not be resubmitted"
        };
        format!("Connection lost · {delivery} · {retry}")
    } else {
        format!("Connection lost · reconnecting · {retry}")
    }
}

/// The HTTP answer that refused a session, whether the Core refused the
/// upgrade or a subscription on the shared connection. It is attached as
/// context, which only the error itself can look up; `chain()` hides it.
fn remote_refusal(error: &anyhow::Error) -> Option<&vanora_core::remote::RemoteServerHttpError> {
    error.downcast_ref()
}

pub(crate) fn is_remote_authentication_failure(error: &anyhow::Error) -> bool {
    remote_refusal(error).is_some_and(|refusal| matches!(refusal.status(), 401 | 403))
}

pub(crate) fn is_remote_session_not_found(error: &anyhow::Error) -> bool {
    remote_refusal(error).is_some_and(|refusal| {
        refusal.code() == Some(vanora_core::remote::RemoteServerHttpErrorCode::SessionNotFound)
    })
}

pub(crate) fn is_remote_protocol_version_mismatch(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .to_string()
            .contains("Vanora protocol version mismatch")
    })
}

pub(crate) fn drain_queued_remote_prompts(prompt_rx: &mut mpsc::UnboundedReceiver<TuiPrompt>) {
    while prompt_rx.try_recv().is_ok() {}
}

pub(crate) fn rpc_image_values(images: &[RawImageContent]) -> Vec<Value> {
    images.iter().map(RawImageContent::to_rpc_value).collect()
}

pub(crate) fn remote_record_size_error(record: &RpcInputRecord) -> Option<String> {
    let size = match serialized_record_size(record) {
        Ok(size) => size,
        Err(error) => {
            return Some(format!(
                "Could not measure remote request size: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            ));
        }
    };
    if size > MAX_WEBSOCKET_MESSAGE_BYTES {
        Some(format!(
            "Remote request is {size} bytes; the WebSocket limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes. Shorten the prompt or remove attachments."
        ))
    } else {
        None
    }
}

pub(crate) fn remote_prompt_size_error(
    message: &str,
    images: &[RawImageContent],
) -> Option<String> {
    if message.len() > MAX_WEBSOCKET_MESSAGE_BYTES {
        return Some(format!(
            "Remote prompt exceeds the {} MiB WebSocket request limit; shorten the prompt or remove attachments.",
            MAX_WEBSOCKET_MESSAGE_BYTES / (1024 * 1024)
        ));
    }
    let record = RpcInputRecord::Command(RpcCommand::Prompt {
        id: Some("x".repeat(MAX_TUI_RPC_CORRELATION_ID_BYTES)),
        message: message.to_owned(),
        images: rpc_image_values(images),
        streaming_behavior: None,
        intent: None,
    });
    remote_record_size_error(&record)
}

async fn request_remote_prompt_commands(
    tab_id: usize,
    writer: &mut RemoteSessionWriter,
    next_command_id: &mut u64,
) -> Result<String> {
    let id = format!("t{tab_id}-commands-{next_command_id}");
    *next_command_id += 1;
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetCommands {
            id: Some(id.clone()),
        }))
        .await?;
    Ok(id)
}

/// Ask the Core for the account quota of the session's provider. The request's number is the
/// fetch token, so the tab drops a reply that a newer fetch or a live report superseded.
async fn request_plan_quota(
    tab_id: usize,
    writer: &mut RemoteSessionWriter,
    next_command_id: &mut u64,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<()> {
    let token = *next_command_id;
    *next_command_id += 1;
    let _ = event_tx.send((tab_id, UiEvent::PlanQuotaFetchStarted(token)));
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetPlanQuota {
            id: Some(format!("t{tab_id}-quota-{token}")),
        }))
        .await?;
    Ok(())
}

/// The fetch token of a plan quota reply, read back from its request ID.
fn plan_quota_token(tab_id: usize, response_id: Option<&str>) -> Option<u64> {
    response_id?
        .strip_prefix(&format!("t{tab_id}-quota-"))?
        .parse()
        .ok()
}

pub(crate) async fn request_remote_session_stats(
    tab_id: usize,
    writer: &mut RemoteSessionWriter,
    next_command_id: &mut u64,
    latest_stats_id: &mut Option<String>,
) -> Result<()> {
    let id = format!("t{tab_id}-stats-{}", *next_command_id);
    *next_command_id += 1;
    *latest_stats_id = Some(id.clone());
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetSessionStats {
            id: Some(id),
        }))
        .await?;
    Ok(())
}

/// Whether a subagent snapshot carries usage or a terminal state the last
/// stats request did not include.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SubagentUsageMarker {
    tokens: u64,
    cache_prompt: u64,
    cache_read: u64,
    cache_write: u64,
    cost_bits: u64,
    terminal: bool,
}

fn subagent_usage_changed(
    known: &mut HashMap<(String, usize), SubagentUsageMarker>,
    runs: &[vanora_core::runtime::BackgroundSubagentSnapshot],
) -> bool {
    let mut changed = false;
    for run in runs {
        let run_terminal = matches!(
            run.status,
            vanora_core::runtime::BackgroundSubagentStatus::Completed
                | vanora_core::runtime::BackgroundSubagentStatus::Failed
                | vanora_core::runtime::BackgroundSubagentStatus::Cancelled
                | vanora_core::runtime::BackgroundSubagentStatus::Interrupted
        );
        for (index, step) in run.steps.iter().enumerate() {
            let marker = SubagentUsageMarker {
                tokens: step.tokens,
                cache_prompt: step.cache.prompt,
                cache_read: step.cache.read,
                cache_write: step.cache.write,
                cost_bits: step.cost.to_bits(),
                terminal: run_terminal || step.status.is_terminal(),
            };
            let key = (run.task_id.clone(), index);
            if known.get(&key) != Some(&marker) {
                known.insert(key, marker);
                changed = true;
            }
        }
    }
    changed
}

pub(crate) async fn send_remote_queue_input(
    tab_id: usize,
    writer: &mut RemoteSessionWriter,
    next_command_id: &mut u64,
    pending_settings: &mut HashMap<String, SessionSettingRequest>,
    request: QueuedInputRequest,
) -> Result<()> {
    let id = format!("t{tab_id}-queue-{}", *next_command_id);
    *next_command_id += 1;
    let images = rpc_image_values(&request.images);
    let command = match request.mode {
        QueueInputMode::Steer => RpcCommand::Steer {
            id: Some(id.clone()),
            message: request.message.clone(),
            images,
        },
        QueueInputMode::FollowUp => RpcCommand::FollowUp {
            id: Some(id.clone()),
            message: request.message.clone(),
            images,
            intent: None,
        },
    };
    pending_settings.insert(id, SessionSettingRequest::QueueInput(request));
    writer.send_record(RpcInputRecord::Command(command)).await?;
    Ok(())
}

pub(crate) async fn request_agent_settings_refresh(
    tab_id: usize,
    writer: &mut RemoteSessionWriter,
    next_command_id: &mut u64,
    sync_id: u64,
    pending_refreshes: &mut HashSet<u64>,
    refresh_state_ids: &mut HashMap<String, u64>,
) -> Result<()> {
    pending_refreshes.insert(sync_id);
    if refresh_state_ids
        .values()
        .any(|pending_sync_id| *pending_sync_id == sync_id)
    {
        return Ok(());
    }
    let id = format!("t{tab_id}-settings-refresh-{}", *next_command_id);
    *next_command_id += 1;
    refresh_state_ids.insert(id.clone(), sync_id);
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some(id),
        }))
        .await?;
    Ok(())
}

pub(crate) async fn run_remote_session_connection(
    params: RemoteConnectionParams<'_>,
) -> Result<()> {
    let RemoteConnectionParams {
        tab_id,
        session_id,
        peer,
        local_core,
        mut writer,
        mut reader,
        prompt_rx,
        setting_rx,
        interaction_rx,
        cancel_rx,
        event_tx,
        active_prompt,
        next_command_id,
        interactions_open,
        history_loaded_once,
        history_anchor,
        abort_pending,
        pending_abort_id,
        clear_queue_pending,
        pending_queue_clear_id,
        queue_clear_reason,
        queue_clear_uncertain,
        cancel_event_reported,
        ignored_prompt_settlements,
        pending_settlements,
        event_decoder,
        event_cursors,
        pending_settings,
        tracked_queue_inputs,
        pending_agent_settings_refreshes,
        queue_rx,
        dequeue_rx,
        queue_channel_open,
        dequeue_channel_open,
        setting_channel_open,
        prompt_id_namespace,
        side_questions,
    } = params;
    let mut reconciling_after_reconnect = *history_loaded_once;
    let mut reconnect_prompt_id = reconciling_after_reconnect
        .then(|| active_prompt.id.clone())
        .flatten();
    let history_id = format!("t{tab_id}-history");
    let mut recovery_history_id: Option<String> = None;
    let mut recovery_prompt_id: Option<String> = None;
    let mut resync_history_id: Option<String> = None;
    let mut resync_state_id: Option<String> = None;
    let mut resync_in_progress = false;
    let mut host_scope = uuid::Uuid::new_v4();
    // These belong to this stream only. Disconnect or resync drops the senders; nothing can
    // acknowledge an approval from a different stream or cause it to be retried automatically.
    let mut interaction_acks = HashMap::new();
    let mut latest_stats_id: Option<String> = None;
    let mut trim_history_id: Option<String> = None;
    let mut subagent_usage = HashMap::new();
    let mut refresh_state_ids = HashMap::<String, u64>::new();
    if *clear_queue_pending {
        *queue_clear_reason = QueueRestoreReason::Interrupted;
        while let Ok(request) = queue_rx.try_recv() {
            send_remote_queue_input(
                tab_id,
                &mut writer,
                next_command_id,
                pending_settings,
                request,
            )
            .await?;
        }
        let id = format!("t{tab_id}-clear-{}", *next_command_id);
        *next_command_id += 1;
        *pending_queue_clear_id = Some(id.clone());
        *clear_queue_pending = false;
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::ClearQueue {
                id: Some(id.clone()),
            }))
            .await?;
    }
    if *abort_pending {
        if pending_abort_id.is_none() {
            *pending_abort_id = Some(format!("t{tab_id}-{}", *next_command_id));
            *next_command_id += 1;
        }
        let id = pending_abort_id
            .clone()
            .expect("abort ID is assigned before sending the command");
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::Abort { id: Some(id) }))
            .await?;
        *abort_pending = false;
    }
    if !reconciling_after_reconnect {
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                id: Some(history_id.clone()),
                limit: Some(INITIAL_TUI_HISTORY_PAGE_ENTRIES),
            }))
            .await?;
    }
    // `/btw` lists the questions the conversation kept. The tab keeps its own
    // list when this one is the conversation it already loaded.
    writer
        .send_side_question(
            &vanora_core::protocol::SideQuestionControlRequest::GetHistory {
                id: Some(format!("t{tab_id}-side-questions")),
            },
        )
        .await?;
    let initial_state_id = format!("t{tab_id}-{}", *next_command_id);
    *next_command_id += 1;
    let mut goal_snapshot_request = Some(initial_state_id.clone());
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some(initial_state_id),
        }))
        .await?;
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetScopedModels {
            id: None,
        }))
        .await?;
    for sync_id in pending_agent_settings_refreshes
        .iter()
        .copied()
        .collect::<Vec<_>>()
    {
        request_agent_settings_refresh(
            tab_id,
            &mut writer,
            next_command_id,
            sync_id,
            pending_agent_settings_refreshes,
            &mut refresh_state_ids,
        )
        .await?;
    }
    request_remote_session_stats(tab_id, &mut writer, next_command_id, &mut latest_stats_id)
        .await?;
    // The quota of this machine's own provider account shows in the status band, a new
    // conversation takes its title from its first message, and the model can search the
    // saved sessions and use this machine's desktop, as when the terminal ran the session
    // itself.
    if local_core {
        request_plan_quota(tab_id, &mut writer, next_command_id, event_tx).await?;
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::EnableAutomaticTitle {
                id: None,
            }))
            .await?;
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::EnableTerminalTools {
                id: None,
            }))
            .await?;
    }
    let mut latest_commands_id =
        request_remote_prompt_commands(tab_id, &mut writer, next_command_id).await?;
    let mut history_loaded = false;
    let mut tree_interrupt_pending = false;
    let mut tree_navigation_after_abort: Option<String> = None;

    loop {
        tokio::select! {
            command = async {
                if tree_interrupt_pending {
                    match *cancel_rx.borrow_and_update() {
                        command @ (CancelCommand::Shutdown | CancelCommand::Close) => command,
                        _ => CancelCommand::User,
                    }
                } else if cancel_rx.changed().await.is_ok() {
                    *cancel_rx.borrow_and_update()
                } else {
                    CancelCommand::Shutdown
                }
            } => {
                tree_interrupt_pending = false;
                match command {
                    CancelCommand::User => {
                        drain_queued_remote_prompts(prompt_rx);
                        if active_prompt.id.is_some() {
                            active_prompt.cancelled = true;
                        }
                        *cancel_event_reported = false;
                        while let Ok(request) = queue_rx.try_recv() {
                            send_remote_queue_input(
                                tab_id,
                                &mut writer,
                                next_command_id,
                                pending_settings,
                                request,
                            )
                            .await?;
                        }
                        let clear_id = format!("t{tab_id}-clear-{}", *next_command_id);
                        *next_command_id += 1;
                        *queue_clear_reason = QueueRestoreReason::Interrupted;
                        *pending_queue_clear_id = Some(clear_id.clone());
                        writer
                            .send_record(RpcInputRecord::Command(RpcCommand::ClearQueue {
                                id: Some(clear_id.clone()),
                            }))
                            .await?;
                        *clear_queue_pending = false;
                        *abort_pending = true;
                        if pending_abort_id.is_none() {
                            *pending_abort_id = Some(format!("t{tab_id}-{}", *next_command_id));
                            *next_command_id += 1;
                        }
                        let id = pending_abort_id
                            .clone()
                            .expect("abort ID is assigned before sending the command");
                        writer.send_record(RpcInputRecord::Command(RpcCommand::Abort {
                            id: Some(id),
                        })).await?;
                        *abort_pending = false;
                    }
                    CancelCommand::Shutdown => {
                        let _ = writer.close().await;
                        return Ok(());
                    }
                    CancelCommand::Close => {
                        // Nothing could answer or follow what keeps running
                        // in a private Core once its only tab is gone.
                        const CLOSE_REPLY_WAIT: Duration = Duration::from_secs(2);
                        let mut waiting = HashSet::new();
                        for command in [
                            RpcCommand::ClearQueue {
                                id: Some(format!("t{tab_id}-close-clear")),
                            },
                            RpcCommand::Abort {
                                id: Some(format!("t{tab_id}-close-abort")),
                            },
                            RpcCommand::AbortBash {
                                id: Some(format!("t{tab_id}-close-abort-bash")),
                            },
                        ] {
                            let id = command.id().map(str::to_owned);
                            if writer
                                .send_record(RpcInputRecord::Command(command))
                                .await
                                .is_ok()
                            {
                                waiting.extend(id);
                            }
                        }
                        // A Core drops the records of a connection that closed
                        // before it read them, so the tab waits for the replies.
                        let _ = time::timeout(CLOSE_REPLY_WAIT, async {
                            while !waiting.is_empty() {
                                match reader.receive_record().await {
                                    Ok(Some(RpcOutputRecord::Response(response))) => {
                                        if let Some(id) = response.id {
                                            waiting.remove(&id);
                                        }
                                    }
                                    Ok(Some(_)) => {}
                                    Ok(None) | Err(_) => break,
                                }
                            }
                        })
                        .await;
                        let _ = writer.close().await;
                        return Ok(());
                    }
                    CancelCommand::Idle => {}
                }
            }
            prompt = prompt_rx.recv(), if history_loaded => {
                let Some(prompt) = prompt else {
                    let _ = writer.close().await;
                    return Ok(());
                };
                let id = format!(
                    "{prompt_id_namespace}-t{tab_id}-{}",
                    *next_command_id
                );
                *next_command_id += 1;
                pending_settlements.clear();
                active_prompt.begin(id.clone());
                let images = rpc_image_values(&prompt.images);
                writer.send_record(RpcInputRecord::Command(RpcCommand::Prompt {
                    id: Some(id),
                    message: prompt.text,
                    images,
                    streaming_behavior: None,
                    intent: None,
                })).await?;
            }
            Some(question_id) = side_questions.cancel_rx.recv() => {
                if side_questions.open.contains_key(&question_id) {
                    writer
                        .send_side_question(
                            &vanora_core::protocol::SideQuestionControlRequest::Cancel {
                                id: None,
                                question_id: Some(question_id),
                            },
                        )
                        .await?;
                }
            }
            setting = async {
                match tree_navigation_after_abort.take() {
                    Some(id) => pending_settings.remove(&id),
                    None => setting_rx.recv().await,
                }
            }, if history_loaded && (*setting_channel_open || tree_navigation_after_abort.is_some()) => {
                if let Some(setting) = setting {
                    let id = format!("t{tab_id}-set-{}", *next_command_id);
                    *next_command_id += 1;
                    match setting {
                        SessionSettingRequest::AskSideQuestion {
                            id,
                            question,
                            cancellation,
                        } => {
                            side_questions
                                .ask(&mut writer, tab_id, id, question, cancellation)
                                .await?;
                        }
                        request @ (SessionSettingRequest::Workflows
                        | SessionSettingRequest::StopWorkflow { .. }
                        | SessionSettingRequest::Processes
                        | SessionSettingRequest::Team
                        | SessionSettingRequest::TeamJoin { .. }
                        | SessionSettingRequest::TeamLeave
                        | SessionSettingRequest::TeamMessage { .. }
                        | SessionSettingRequest::SubagentMessage { .. }
                        | SessionSettingRequest::StopSubagent { .. }
                        | SessionSettingRequest::SubagentHistory { .. }
                        | SessionSettingRequest::TeamHistory { .. }) => {
                            let command = remote_runtime_command(id.clone(), &request)
                                .expect("matched session runtime request");
                            pending_settings.insert(id, request);
                            writer.send_record(RpcInputRecord::Command(command)).await?;
                        }
                        SessionSettingRequest::RefreshAgentSettings { sync_id } => {
                            request_agent_settings_refresh(
                                tab_id,
                                &mut writer,
                                next_command_id,
                                sync_id,
                                pending_agent_settings_refreshes,
                                &mut refresh_state_ids,
                            )
                            .await?;
                        }
                        SessionSettingRequest::Name(request) => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::Name(request.clone()));
                            let command = match request.name {
                                Some(name) => RpcCommand::SetSessionName {
                                    id: Some(id),
                                    name,
                                },
                                None => RpcCommand::GetState { id: Some(id) },
                            };
                            writer
                                .send_record(RpcInputRecord::Command(command))
                                .await?;
                        }
                        SessionSettingRequest::EntryLabel { target, label } => {
                            pending_settings.insert(id.clone(), SessionSettingRequest::EntryLabel { target, label: None });
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::SetEntryLabel {
                                    id: Some(id),
                                    entry_id: target.to_string(),
                                    label,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::NavigateTree {
                            target,
                            summarize,
                            custom_instructions,
                            interrupt_running,
                        } => {
                            if interrupt_running {
                                // Core acknowledges abort after the running turn settles.
                                let abort_id = pending_abort_id.get_or_insert_with(|| {
                                    tree_interrupt_pending = true;
                                    let id = format!("t{tab_id}-{}", *next_command_id);
                                    *next_command_id += 1;
                                    id
                                });
                                pending_settings.insert(abort_id.clone(), SessionSettingRequest::NavigateTree {
                                    target,
                                    summarize,
                                    custom_instructions,
                                    interrupt_running: false,
                                });
                                continue;
                            }
                            let command = RpcCommand::NavigateTree {
                                id: Some(id.clone()),
                                entry_id: target.to_string(),
                                options: NavigateTreeOptions {
                                    summarize,
                                    custom_instructions,
                                    ..NavigateTreeOptions::default()
                                },
                            };
                            pending_settings.insert(id, SessionSettingRequest::NavigateTree {
                                target,
                                summarize,
                                custom_instructions: None,
                                interrupt_running: false,
                            });
                            writer.send_record(RpcInputRecord::Command(command)).await?;
                        }
                        SessionSettingRequest::Checkpoint(request) => {
                            pending_settings.insert(id.clone(), SessionSettingRequest::Checkpoint(request.clone()));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::Checkpoint {
                                    id: Some(id),
                                    options: request,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::LoadTree => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::LoadTree);
                            // Flat entries: a nested tree is as deep as the
                            // session is long, past what JSON can carry.
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetEntries {
                                    id: Some(id),
                                    since: None,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::CopyLastAssistant => {
                            pending_settings.insert(id.clone(), setting);
                            writer
                                .send_record(RpcInputRecord::Command(
                                    RpcCommand::GetLastAssistantText { id: Some(id) },
                                ))
                                .await?;
                        }
                        SessionSettingRequest::LoadForkTargets(session_id) => {
                            pending_settings.insert(id.clone(), SessionSettingRequest::LoadForkTargets(session_id));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetForkMessages {
                                    id: Some(id),
                                    active_branch_only: true,
                                    include_images: Some(false),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::ReloadWorkspaceResources => {
                            // A previous catalog read may still be in flight.
                            latest_commands_id.clear();
                            pending_settings.insert(id.clone(), SessionSettingRequest::ReloadWorkspaceResources);
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::ReloadWorkspaceResources {
                                    id: Some(id),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::SessionInfo(request) => {
                            pending_settings.insert(
                                id.clone(),
                                SessionSettingRequest::SessionInfo(request.clone()),
                            );
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetSessionStats {
                                    id: Some(id),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::Model(request) => {
                            pending_settings.insert(id.clone(), SessionSettingRequest::Model(request.clone()));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::SetModel {
                                    id: Some(id),
                                    provider: request.provider,
                                    model_id: request.model_id,
                                    fast: (request.speed == ModelSpeed::Fast).then_some(true),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::Agent(request) => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::Agent(request.clone()));
                            let command = match request.setting {
                                AutoAgentSetting::Compaction => RpcCommand::SetAutoCompaction {
                                    id: Some(id),
                                    enabled: request.enabled,
                                },
                                AutoAgentSetting::Retry => RpcCommand::SetAutoRetry {
                                    id: Some(id),
                                    enabled: request.enabled,
                                },
                                AutoAgentSetting::Ultracode => RpcCommand::SetUltracode {
                                    id: Some(id),
                                    enabled: request.enabled,
                                },
                            };
                            writer
                                .send_record(RpcInputRecord::Command(command))
                                .await?;
                        }
                        SessionSettingRequest::Thinking(request) => {
                            let level = rpc_thinking_level(request.selection)
                                .context("TUI cannot set an unspecified thinking level")?;
                            pending_settings.insert(id.clone(), SessionSettingRequest::Thinking(request));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::SetThinkingLevel {
                                    id: Some(id),
                                    level: level.into(),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::CycleModel(direction) => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::CycleModel(direction));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::CycleModel {
                                    id: Some(id),
                                    direction: match direction {
                                        ModelCycleDirection::Forward => {
                                            RpcCycleDirection::Forward
                                        }
                                        ModelCycleDirection::Backward => {
                                            RpcCycleDirection::Backward
                                        }
                                    },
                                }))
                                .await?;
                        }
                        SessionSettingRequest::Goal(input) => {
                            let correlation = json!({ "action": input["action"], "expected_goal_id": input["expected_goal_id"] });
                            let record = RpcInputRecord::Command(RpcCommand::SetGoal { id: Some(id.clone()), input });
                            if vanora_core::remote::serialized_record_size(&record)? > vanora_core::protocol::MAX_WEBSOCKET_MESSAGE_BYTES {
                                let event = GoalReplyKind::from_input(&correlation).event(Err("Goal and attachments exceed the WebSocket message limit".to_owned()));
                                event_tx.send((tab_id, event)).map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                continue;
                            }
                            pending_settings.insert(id, SessionSettingRequest::Goal(correlation));
                            writer.send_record(record).await?;
                        }
                        SessionSettingRequest::Plan(input) => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::Plan(input.clone()));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::SetPlan {
                                    id: Some(id),
                                    input,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::PermissionPreset(preset) => {
                            pending_settings.insert(
                                id.clone(),
                                SessionSettingRequest::PermissionPreset(preset),
                            );
                            writer
                                .send_record(RpcInputRecord::Command(
                                    RpcCommand::SetPermissionPreset {
                                        id: Some(id),
                                        preset: vanora_core::runtime::session_rpc::permissions::rpc_permission_preset(preset),
                                    },
                                ))
                                .await?;
                        }
                        SessionSettingRequest::LaunchPermissions(permissions) => {
                            let command = RpcCommand::SetPermissions {
                                id: Some(id.clone()),
                                preset: permissions.preset,
                                sandbox_mode: permissions.sandbox_mode,
                                approval_policy: permissions.approval_policy,
                                auto_review: permissions.auto_review,
                                network_access: permissions.network_access,
                            };
                            pending_settings
                                .insert(id, SessionSettingRequest::LaunchPermissions(permissions));
                            writer.send_record(RpcInputRecord::Command(command)).await?;
                        }
                        SessionSettingRequest::QueueMode { mode, value } => {
                            pending_settings.insert(
                                id.clone(),
                                SessionSettingRequest::QueueMode { mode, value },
                            );
                            let command = match mode {
                                QueueInputMode::Steer => RpcCommand::SetSteeringMode {
                                    id: Some(id),
                                    mode: rpc_queue_mode(value),
                                },
                                QueueInputMode::FollowUp => RpcCommand::SetFollowUpMode {
                                    id: Some(id),
                                    mode: rpc_queue_mode(value),
                                },
                            };
                            writer
                                .send_record(RpcInputRecord::Command(command))
                                .await?;
                        }
                        SessionSettingRequest::LoadScopedModels => {
                            pending_settings.insert(id.clone(), SessionSettingRequest::LoadScopedModels);
                            writer.send_record(RpcInputRecord::Command(RpcCommand::GetScopedModels { id: Some(id) })).await?;
                        }
                        // A Core on another machine reads its own settings, so
                        // this terminal's preferences only reach a Core on this
                        // machine, which reads the same settings.
                        SessionSettingRequest::SubagentRoleModel { .. }
                        | SessionSettingRequest::Transport(_)
                        | SessionSettingRequest::CompactionTriggerPercent(_)
                        | SessionSettingRequest::InstallTelemetry(_)
                            if !local_core => {}
                        SessionSettingRequest::SubagentRoleModel { role, model } => {
                            let command = RpcCommand::SetSubagentRoleModel {
                                id: Some(id.clone()),
                                role: role.clone(),
                                model: model.clone(),
                            };
                            pending_settings
                                .insert(id, SessionSettingRequest::SubagentRoleModel { role, model });
                            writer.send_record(RpcInputRecord::Command(command)).await?;
                        }
                        SessionSettingRequest::Transport(transport) => {
                            let command = RpcCommand::SetTransport {
                                id: Some(id.clone()),
                                transport: rpc_transport(transport),
                            };
                            pending_settings.insert(id, SessionSettingRequest::Transport(transport));
                            writer.send_record(RpcInputRecord::Command(command)).await?;
                        }
                        SessionSettingRequest::CompactionTriggerPercent(percent) => {
                            let command = RpcCommand::SetCompactionTrigger {
                                id: Some(id.clone()),
                                percent,
                            };
                            pending_settings
                                .insert(id, SessionSettingRequest::CompactionTriggerPercent(percent));
                            writer.send_record(RpcInputRecord::Command(command)).await?;
                        }
                        SessionSettingRequest::InstallTelemetry(enabled) => {
                            let command = RpcCommand::SetInstallTelemetry {
                                id: Some(id.clone()),
                                enabled,
                            };
                            pending_settings.insert(id, SessionSettingRequest::InstallTelemetry(enabled));
                            writer.send_record(RpcInputRecord::Command(command)).await?;
                        }
                        SessionSettingRequest::ScopedModels { models, save_default } => {
                            let command = RpcCommand::SetScopedModels {
                                id: Some(id.clone()),
                                models: models.iter().map(Into::into).collect(),
                                save_default,
                            };
                            pending_settings.insert(id, SessionSettingRequest::ScopedModels { models, save_default });
                            writer.send_record(RpcInputRecord::Command(command)).await?;
                        }
                        request @ SessionSettingRequest::ImageAutoResize { enabled, save_default } => {
                            pending_settings.insert(id.clone(), request);
                            writer.send_record(RpcInputRecord::Command(RpcCommand::SetImageAutoResize {
                                id: Some(id), enabled, save_default,
                            })).await?;
                        }
                        SessionSettingRequest::CycleThinkingLevel => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::CycleThinkingLevel);
                            writer
                                .send_record(RpcInputRecord::Command(
                                    RpcCommand::CycleThinkingLevel { id: Some(id) },
                                ))
                                .await?;
                        }
                        SessionSettingRequest::Bash { command, exclude_from_context } => {
                            let id = format!("{prompt_id_namespace}-{id}");
                            pending_settings.insert(id.clone(), SessionSettingRequest::Bash {
                                command: command.clone(),
                                exclude_from_context,
                            });
                            event_tx.send((tab_id, UiEvent::BashStarted {
                                command: command.clone(),
                                exclude_from_context,
                            })).map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::Bash {
                                    id: Some(id),
                                    command,
                                    exclude_from_context,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::AbortBash => {
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::AbortBash {
                                    id: Some(id),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::Compact(request) => {
                            pending_settings.insert(
                                id.clone(),
                                SessionSettingRequest::Compact(request.clone()),
                            );
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::Compact {
                                    id: Some(id),
                                    custom_instructions: request.custom_instructions,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::LoadOlderHistory { before } => {
                            let peer = peer.clone();
                            let session_id = session_id.to_owned();
                            let event_tx = event_tx.clone();
                            tokio::spawn(async move {
                                let event = match peer
                                    .session_history_before(
                                        &session_id,
                                        &before,
                                        INITIAL_TUI_HISTORY_PAGE_ENTRIES,
                                    )
                                    .await
                                {
                                    Ok(page) => {
                                        let entries = page
                                            .entries
                                            .into_iter()
                                            .map(serde_json::from_value::<
                                                vanora_core::runtime::SessionEntry,
                                            >)
                                            .collect::<std::result::Result<Vec<_>, _>>();
                                        match entries {
                                            Ok(entries) => {
                                                let prompts = user_prompts_from_messages(
                                                    entries
                                                        .iter()
                                                        .filter(|entry| entry.kind == "message")
                                                        .map(|entry| &entry.data),
                                                );
                                                let older_before = page.older_before;
                                                let (history, _) =
                                                    transcript_from_entries_with_older(
                                                        &entries,
                                                        None,
                                                        older_before.is_some(),
                                                    );
                                                UiEvent::RemoteOlderHistoryLoaded {
                                                    before,
                                                    history,
                                                    prompts,
                                                    older_before,
                                                }
                                            }
                                            Err(error) => UiEvent::RemoteOlderHistoryFailed {
                                                before,
                                                error: format!("{error:#}"),
                                            },
                                        }
                                    }
                                    Err(error) => UiEvent::RemoteOlderHistoryFailed {
                                        before,
                                        error: format!("{error:#}"),
                                    },
                                };
                                let _ = event_tx.send((tab_id, event));
                            });
                        }
                        SessionSettingRequest::TrimLiveHistory => {
                            if trim_history_id.is_none()
                                && !resync_in_progress
                                && active_prompt.id.is_none()
                            {
                                let trim_id = format!("t{tab_id}-trim-history-{}", *next_command_id);
                                *next_command_id += 1;
                                trim_history_id = Some(trim_id.clone());
                                writer
                                    .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                                        id: Some(trim_id),
                                        limit: Some(INITIAL_TUI_HISTORY_PAGE_ENTRIES),
                                    }))
                                    .await?;
                            } else {
                                event_tx
                                    .send((
                                        tab_id,
                                        UiEvent::RemoteLiveHistoryTrimmed {
                                            history: None,
                                            older_before: None,
                                        },
                                    ))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                        }
                        SessionSettingRequest::QueueInput(request) => {
                            let images = rpc_image_values(&request.images);
                            pending_settings.insert(
                                id.clone(),
                                SessionSettingRequest::QueueInput(request.clone()),
                            );
                            let command = match request.mode {
                                QueueInputMode::Steer => RpcCommand::Steer {
                                    id: Some(id),
                                    message: request.message,
                                    images,
                                },
                                QueueInputMode::FollowUp => RpcCommand::FollowUp {
                                    id: Some(id),
                                    message: request.message,
                                    images,
                                    intent: None,
                                },
                            };
                            writer
                                .send_record(RpcInputRecord::Command(command))
                                .await?;
                        }
                    }
                } else {
                    *setting_channel_open = false;
                }
            }
            request = queue_rx.recv(), if *queue_channel_open && history_loaded => {
                if let Some(request) = request {
                    send_remote_queue_input(
                        tab_id,
                        &mut writer,
                        next_command_id,
                        pending_settings,
                        request,
                    )
                    .await?;
                } else {
                    *queue_channel_open = false;
                }
            }
            request = dequeue_rx.recv(), if *dequeue_channel_open => {
                if request.is_some() {
                    if pending_queue_clear_id.is_none() {
                        let id = format!("t{tab_id}-clear-{}", *next_command_id);
                        *next_command_id += 1;
                        *queue_clear_reason = QueueRestoreReason::Dequeue;
                        *pending_queue_clear_id = Some(id.clone());
                        writer
                            .send_record(RpcInputRecord::Command(RpcCommand::ClearQueue {
                                id: Some(id),
                            }))
                            .await?;
                    }
                } else {
                    *dequeue_channel_open = false;
                }
            }
            response = interaction_rx.recv(), if *interactions_open => {
                match response {
                    Some(response) => {
                        let host_reply = matches!(&response.response, RpcInteractionResponse::HostCoordination(_));
                        if host_reply && response.host_scope != Some(host_scope) {
                            if let Some(ack) = response.ack {
                                let _ = ack.send(Err("the source connection changed".to_owned()));
                            }
                            continue;
                        }
                        let record = if let Some(ack) = response.ack {
                            if ack.is_closed() {
                                continue;
                            }
                            interaction_acks.retain(|_, (_, ack): &mut (_, tokio::sync::oneshot::Sender<_>)| !ack.is_closed());
                            let id = format!("t{tab_id}-interaction-{next_command_id}");
                            *next_command_id += 1;
                            interaction_acks.insert(id.clone(), (response.id, ack));
                            RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                                id: Some(id),
                                interaction_id: response.id,
                                response: response.response,
                            })
                        } else {
                            RpcInputRecord::InteractionResponse(InteractionResponseMessage {
                                message_type: InteractionResponseType::Response,
                                id: response.id,
                                response: response.response,
                            })
                        };
                        writer.send_record(record).await?;
                    }
                    None => *interactions_open = false,
                }
            }
            record = reader.receive_record() => {
                let record = record
                    .context("remote server sent an invalid or unsupported protocol record")?;
                let Some(record) = record else {
                    bail!("remote session WebSocket closed");
                };
                let Some(record) =
                    side_questions.handle_record(tab_id, session_id, record, event_tx)
                else {
                    continue;
                };
                let record = match record {
                    RpcOutputRecord::SessionEvent(envelope) => {
                        let previous = event_cursors.get(&envelope.session_id).copied();
                        let control_type = envelope
                            .event
                            .get("type")
                            .and_then(serde_json::Value::as_str);
                        let server_resync = control_type == Some("server_resync_required");
                        if control_type == Some("server_event_stream_ready") {
                            let cursor_regressed =
                                previous.is_some_and(|cursor| envelope.cursor < cursor);
                            event_cursors.insert(envelope.session_id, envelope.cursor);
                            if cursor_regressed {
                                RpcOutputRecord::Event(json!({
                                    "type": "server_resync_required"
                                }))
                            } else {
                                if reconciling_after_reconnect {
                                    history_loaded = true;
                                }
                                continue;
                            }
                        } else {
                        let cursor_reset = server_resync
                            && previous.is_some_and(|cursor| envelope.cursor < cursor);
                        if previous.is_some_and(|cursor| envelope.cursor <= cursor)
                            && !cursor_reset
                        {
                            continue;
                        }
                        let cursor_gap = previous.is_some_and(|cursor| {
                            envelope.cursor > cursor.saturating_add(1)
                        });
                        event_cursors.insert(envelope.session_id, envelope.cursor);
                        if (cursor_gap || cursor_reset) && !server_resync {
                            RpcOutputRecord::Event(json!({ "type": "server_resync_required" }))
                        } else {
                            RpcOutputRecord::Event(envelope.event)
                        }
                        }
                    }
                    record => record,
                };
                let control_type = match &record {
                    RpcOutputRecord::Event(event) => event.get("type").and_then(Value::as_str),
                    _ => None,
                };
                if control_type == Some("goal_todo_state_changed") {
                    // This event carries both full states. A snapshot requested earlier can now be stale.
                    goal_snapshot_request = None;
                }
                if control_type == Some(vanora_core::protocol::EVENT_SCOPED_MODELS_CHANGED) {
                    if let RpcOutputRecord::Event(Value::Object(mut event)) = record
                        && let Some(models) = event.remove("models")
                        && let Ok(models) = serde_json::from_value::<Vec<vanora_core::protocol::RpcScopedModel>>(models)
                    {
                        event_tx
                            .send((tab_id, UiEvent::ScopedModelsObserved(models.into_iter().map(Into::into).collect())))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                    continue;
                }
                if control_type == Some(vanora_core::protocol::EVENT_IMAGE_AUTO_RESIZE_CHANGED) {
                    if let RpcOutputRecord::Event(event) = record
                        && let Some(enabled) = event.get("enabled").and_then(Value::as_bool)
                    {
                        event_tx
                            .send((tab_id, UiEvent::RemoteImageAutoResizeInfo(Some(enabled))))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                    continue;
                }
                if control_type == Some("session_queue_changed") {
                    if let RpcOutputRecord::Event(event) = record {
                        let steering = event
                            .get("steeringCount")
                            .and_then(Value::as_u64)
                            .unwrap_or_default();
                        let follow_up = event
                            .get("followUpCount")
                            .and_then(Value::as_u64)
                            .unwrap_or_default();
                        if steering == 0 && follow_up == 0 {
                            tracked_queue_inputs.clear();
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::RemoteQueueTexts {
                                        steering: Vec::new(),
                                        follow_up: Vec::new(),
                                    },
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        } else if !resync_in_progress {
                            let state_id = format!("t{tab_id}-queue-state-{}", *next_command_id);
                            *next_command_id += 1;
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetState {
                                    id: Some(state_id),
                                }))
                                .await?;
                        }
                    }
                    continue;
                }
                if control_type == Some(vanora_core::protocol::EVENT_SUBAGENT_RUNS) {
                    if let RpcOutputRecord::Event(Value::Object(mut event)) = record
                        && let Some(runs) = event.remove("runs")
                        && let Ok(runs) = serde_json::from_value::<
                            Vec<vanora_core::runtime::BackgroundSubagentSnapshot>,
                        >(runs)
                    {
                        let refresh_stats = subagent_usage_changed(&mut subagent_usage, &runs);
                        event_tx
                            .send((tab_id, UiEvent::SubagentRuns(runs)))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        if refresh_stats {
                            request_remote_session_stats(
                                tab_id,
                                &mut writer,
                                next_command_id,
                                &mut latest_stats_id,
                            )
                            .await?;
                        }
                    }
                    continue;
                }
                if control_type == Some(vanora_core::protocol::EVENT_WORKSPACE_RESOURCES_RELOADED) {
                    latest_commands_id = request_remote_prompt_commands(tab_id, &mut writer, next_command_id).await?;
                    continue;
                }
                if control_type == Some(vanora_core::protocol::EVENT_SESSION_ENTRY_LABEL_CHANGED) {
                    if let RpcOutputRecord::Event(event) = record
                        && let Some(label) = event.get("entryLabel")
                        && let Ok(label) = serde_json::from_value(label.clone())
                    {
                        event_tx
                            .send((tab_id, UiEvent::EntryLabelObserved(label)))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                    continue;
                }
                if control_type == Some("bash_execution_update") {
                    if let RpcOutputRecord::Event(event) = record
                        && let Some(id) = event.get("id").and_then(Value::as_str)
                        && matches!(pending_settings.get(id), Some(SessionSettingRequest::Bash { .. }))
                        && let Some(delta) = event.get("delta").and_then(Value::as_str)
                    {
                        event_tx.send((tab_id, UiEvent::BashOutput { chunk: delta.to_owned() }))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                    continue;
                }
                let history_changed = control_type == Some(vanora_core::protocol::EVENT_SESSION_HISTORY_CHANGED);
                if history_changed || control_type == Some("server_resync_required") {
                    if history_changed || !resync_in_progress {
                        // A changed history arrives in cursor order: no event
                        // was lost, so the run in progress (which may be the
                        // one this tab just started, as when Core rereads a
                        // conversation another Core wrote or a retry drops the
                        // failed reply) keeps streaming and settles as usual.
                        // Only a gap leaves the run's outcome uncertain.
                        if !history_changed {
                            host_scope = uuid::Uuid::new_v4();
                            interaction_acks.clear();
                        }
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::RemoteEventsResyncing {
                                    active_prompt: !history_changed
                                        && active_prompt.id.is_some()
                                        && !active_prompt.failure_reported,
                                    history_changed,
                                },
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        history_loaded = false;
                        let history_id = format!("t{tab_id}-resync-history-{}", *next_command_id);
                        *next_command_id += 1;
                        let state_id = format!("t{tab_id}-resync-state-{}", *next_command_id);
                        *next_command_id += 1;
                        writer
                            .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                                id: Some(history_id.clone()),
                                limit: Some(INITIAL_TUI_HISTORY_PAGE_ENTRIES),
                            }))
                            .await?;
                        writer
                            .send_record(RpcInputRecord::Command(RpcCommand::GetState {
                                id: Some(state_id.clone()),
                            }))
                            .await?;
                        request_remote_session_stats(
                            tab_id,
                            &mut writer,
                            next_command_id,
                            &mut latest_stats_id,
                        )
                        .await?;
                        resync_history_id = Some(history_id);
                        goal_snapshot_request = Some(state_id.clone());
                        resync_state_id = Some(state_id);
                        resync_in_progress = true;
                        if !history_changed {
                            reconciling_after_reconnect = true;
                            reconnect_prompt_id = active_prompt
                                .id
                                .as_ref()
                                .filter(|_| !active_prompt.failure_reported)
                                .cloned();
                        }
                    }
                    continue;
                }
                match record {
                    RpcOutputRecord::Response(response)
                        if let Some((interaction_id, ack)) = response.id.as_deref()
                            .and_then(|id| interaction_acks.remove(id)) =>
                    {
                        let _ = ack.send(interaction_ack(response, interaction_id));
                    }
                    RpcOutputRecord::InteractionRequest(request)
                        if matches!(&request.kind, InteractionKind::HostCoordination { .. }) =>
                    {
                        event_tx
                            .send((tab_id, UiEvent::Interaction(UiInteractionRequest::RemoteHost {
                                id: request.id,
                                kind: request.kind,
                                deferred: request.deferred,
                                scope: host_scope,
                            })))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "get_messages"
                            && trim_history_id.as_deref().is_some_and(|id| {
                                response.id.as_deref() == Some(id)
                            }) =>
                    {
                        trim_history_id = None;
                        let (history, older_before) = if response.success
                            && let Some(data) = response.data.as_ref()
                            && let Ok((messages, older_before)) = remote_history_messages(data)
                        {
                            (
                                Some(remote_transcript_from_messages_with_older(
                                    &messages,
                                    older_before.is_some(),
                                )),
                                older_before,
                            )
                        } else {
                            (None, None)
                        };
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::RemoteLiveHistoryTrimmed {
                                    history,
                                    older_before,
                                },
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "get_messages"
                            && (response.id.as_deref() == Some(history_id.as_str())
                                || recovery_history_id.as_deref().is_some_and(|id| {
                                    response.id.as_deref() == Some(id)
                                })
                                || resync_history_id.as_deref().is_some_and(|id| {
                                    response.id.as_deref() == Some(id)
                                })) =>
                    {
                        let is_resync_history = resync_history_id
                            .as_deref()
                            .is_some_and(|id| response.id.as_deref() == Some(id));
                        let is_recovery_history = recovery_history_id
                            .as_deref()
                            .is_some_and(|id| response.id.as_deref() == Some(id));
                        if is_resync_history {
                            resync_history_id = None;
                        }
                        if is_recovery_history {
                            recovery_history_id = None;
                        }
                        if resync_history_id.is_none() && resync_state_id.is_none() {
                            resync_in_progress = false;
                        }
                        let anchored = if response.success && !*history_loaded_once
                            && let Some(anchor) = history_anchor
                        {
                            remote_history_at(peer, session_id, anchor).await.ok()
                        } else {
                            None
                        };
                        let history = if let Some(history) = anchored {
                            Ok(history)
                        } else if response.success {
                            match response.data.as_ref() {
                                Some(data) => remote_history_messages(data).map(
                                    |(messages, older_before)| {
                                        (
                                            remote_transcript_from_messages_with_older(
                                                &messages,
                                                older_before.is_some(),
                                            ),
                                            None,
                                            user_prompts_from_messages(&messages),
                                            older_before,
                                        )
                                    },
                                ),
                                None => Err(anyhow::anyhow!(
                                    "server returned an unsupported get_messages response"
                                )),
                            }
                        } else {
                            Err(anyhow::anyhow!(
                                "server could not load session history: {}",
                                response.error.unwrap_or_else(|| "unknown error".into())
                            ))
                        };
                        let recovery_history_succeeded = history.is_ok();
                        let history_event = match history {
                            Ok((history, _, _, older_before)) if *history_loaded_once => {
                                UiEvent::RemoteHistoryReloaded {
                                    history,
                                    older_before,
                                }
                            }
                            Ok((history, anchor_at, prompts, older_before)) => {
                                UiEvent::RemoteHistoryLoaded {
                                    history,
                                    anchor_at,
                                    prompts,
                                    older_before,
                                }
                            }
                            Err(error) => UiEvent::RemoteHistoryFailed(format!("{error:#}")),
                        };
                        event_tx
                            .send((tab_id, history_event))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        request_remote_session_stats(
                            tab_id,
                            &mut writer,
                            next_command_id,
                            &mut latest_stats_id,
                        )
                        .await?;
                        history_loaded = true;
                        *history_loaded_once = true;
                        if is_recovery_history
                            && recovery_history_succeeded
                            && recovery_prompt_id
                                .as_deref()
                                .is_some_and(|id| active_prompt.id.as_deref() == Some(id))
                            && pending_abort_id.is_none()
                            && !*abort_pending
                        {
                            active_prompt.clear();
                            recovery_prompt_id = None;
                            event_tx
                                .send((tab_id, UiEvent::RemotePromptRecovered))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_RELOAD_WORKSPACE_RESOURCES =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && matches!(pending_settings.remove(id), Some(SessionSettingRequest::ReloadWorkspaceResources))
                        {
                            let result = remote_response_data(response);
                            event_tx
                                .send((tab_id, UiEvent::RemoteWorkspaceReloadFinished(result)))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "get_commands" =>
                    {
                        if response.id.as_deref() == Some(latest_commands_id.as_str()) {
                            let event = if response.success {
                                UiEvent::PromptCommandsLoaded(response.data.unwrap_or_default())
                            } else {
                                UiEvent::CommandRefreshFailed(format!(
                                    "Could not load remote commands · {}",
                                    response.error.unwrap_or_else(|| "Unknown error".to_owned())
                                ))
                            };
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response) if response.command == "get_state" => {
                        let name_request = response.id.as_deref().and_then(|id| {
                            if matches!(
                                pending_settings.get(id),
                                Some(SessionSettingRequest::Name(_))
                            ) {
                                match pending_settings.remove(id) {
                                    Some(SessionSettingRequest::Name(request)) => Some(request),
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        });
                        let refresh_sync_id = response
                            .id
                            .as_deref()
                            .and_then(|id| refresh_state_ids.get(id).copied());
                        if !response.success
                            && let Some(id) = response.id.as_deref()
                        {
                            refresh_state_ids.remove(id);
                            if let Some(sync_id) = refresh_sync_id {
                                event_tx
                                    .send((
                                        tab_id,
                                        UiEvent::AgentSettingsRefreshFailed { sync_id },
                                    ))
                                    .map_err(|_| {
                                        anyhow::anyhow!("TUI event receiver closed")
                                    })?;
                            }
                        }
                        let is_resync_state = resync_state_id
                            .as_deref()
                            .is_some_and(|id| response.id.as_deref() == Some(id));
                        if is_resync_state {
                            resync_state_id = None;
                        }
                        if resync_history_id.is_none() && resync_state_id.is_none() {
                            resync_in_progress = false;
                        }
                        if response.success {
                            let data = response.data.as_ref().context(
                                "server returned get_state without session state",
                            )?;
                            if data
                                .get("pendingMessageCount")
                                .and_then(serde_json::Value::as_u64)
                                == Some(0)
                            {
                                tracked_queue_inputs.clear();
                            }
                            let queued_texts = |key: &str| {
                                data.get(key)
                                    .and_then(serde_json::Value::as_array)
                                    .map(|items| {
                                        items
                                            .iter()
                                            .filter_map(serde_json::Value::as_str)
                                            .map(str::to_owned)
                                            .collect::<Vec<_>>()
                                    })
                                    .unwrap_or_default()
                            };
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::RemoteQueueTexts {
                                        steering: queued_texts("pendingSteering"),
                                        follow_up: queued_texts("pendingFollowUp"),
                                    },
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            let session_name = data
                                .get("sessionName")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned);
                            let participants = data
                                .get("participants")
                                .and_then(|value| {
                                    serde_json::from_value::<Vec<vanora_core::protocol::SessionParticipant>>(
                                        value.clone(),
                                    )
                                    .ok()
                                })
                                .unwrap_or_default();
                            event_tx
                                .send((tab_id, UiEvent::ParticipantsChanged(participants)))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            event_tx
                                .send((tab_id, UiEvent::SessionNameInfo(session_name.clone())))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if let Some(request) = name_request {
                                event_tx
                                    .send((tab_id, UiEvent::SessionNameFinished {
                                        command: request.command,
                                        name: session_name,
                                        error: None,
                                        uncertain: false,
                                        changed: false,
                                    }))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                            if let Some(model_info) = data.get("model").cloned() {
                                event_tx
                                    .send((tab_id, UiEvent::ModelInfo(model_info)))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                            let thinking_level = match data.get("thinkingLevel") {
                                None | Some(serde_json::Value::Null) => None,
                                Some(level) => Some(
                                    serde_json::from_value::<RpcThinkingLevel>(level.clone())
                                        .context("decode remote session thinking level")?,
                                ),
                            };
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::ThinkingInfo(rpc_thinking_selection(thinking_level)),
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            let auto_resize = data.get("autoResizeImages").and_then(Value::as_bool);
                            event_tx
                                .send((tab_id, UiEvent::RemoteImageAutoResizeInfo(auto_resize)))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            let auto_compaction_enabled = data
                                .get("autoCompactionEnabled")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(true);
                            let auto_retry_enabled = data
                                .get("autoRetryEnabled")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(true);
                            let ultracode_enabled = data
                                .get("ultracodeEnabled")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::AgentSettingsInfo {
                                        auto_compaction_enabled,
                                        auto_retry_enabled,
                                        ultracode_enabled,
                                        refresh_sync_id: if response.success {
                                            refresh_sync_id
                                        } else {
                                            None
                                        },
                                    },
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            let steering = data
                                .get("steeringMode")
                                .filter(|value| !value.is_null())
                                .cloned()
                                .map(|value| {
                                    serde_json::from_value::<RpcQueueMode>(value)
                                        .map(queue_mode_from_rpc)
                                })
                                .transpose()
                                .context("decode remote steering mode")?;
                            let follow_up = data
                                .get("followUpMode")
                                .filter(|value| !value.is_null())
                                .cloned()
                                .map(|value| {
                                    serde_json::from_value::<RpcQueueMode>(value)
                                        .map(queue_mode_from_rpc)
                                })
                                .transpose()
                                .context("decode remote follow-up mode")?;
                            if steering.is_some() || follow_up.is_some() {
                                event_tx
                                    .send((tab_id, UiEvent::QueueModesInfo {
                                        steering,
                                        follow_up,
                                        error: None,
                                        announce: false,
                                    }))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                            if let (Some(sync_id), Some(id)) =
                                (refresh_sync_id, response.id.as_deref())
                            {
                                pending_agent_settings_refreshes.remove(&sync_id);
                                refresh_state_ids.remove(id);
                            }
                            let goal_and_todos = if goal_snapshot_request.is_some() && response.id == goal_snapshot_request {
                                goal_snapshot_request = None;
                                let goal = serde_json::from_value(
                                    data.get("goal").cloned().unwrap_or_else(|| json!({})),
                                ).context("decode remote session goal state")?;
                                let todos = serde_json::from_value(
                                    data.get("todos").cloned().unwrap_or_else(|| json!({})),
                                ).context("decode remote session TODO state")?;
                                Some((goal, todos))
                            } else {
                                None
                            };
                            let plan_active = data
                                .get("plan")
                                .and_then(|plan| plan.get("active"))
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            let permission_preset = data
                                .get("permissionPreset")
                                .and_then(serde_json::Value::as_str)
                                .and_then(|preset| preset.parse().ok());
                            let permission = data
                                .get("permission")
                                .cloned()
                                .map(serde_json::from_value)
                                .transpose()
                                .context("decode remote session permission settings")?;
                            event_tx
                                .send((tab_id, UiEvent::AgentState {
                                    goal_and_todos,
                                    plan_active,
                                    permission_preset,
                                    permission,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if reconciling_after_reconnect
                                && reconnect_prompt_id
                                    .as_deref()
                                    .is_some_and(|id| active_prompt.id.as_deref() == Some(id))
                                && recovery_history_id.is_none()
                                && pending_abort_id.is_none()
                                && !*abort_pending
                            {
                                match data.get("isBusy").and_then(serde_json::Value::as_bool) {
                                    Some(false) => {
                                        let id = format!("t{tab_id}-recovery-history-{}", *next_command_id);
                                        *next_command_id += 1;
                                        recovery_history_id = Some(id.clone());
                                        recovery_prompt_id = reconnect_prompt_id.clone();
                                        writer
                                            .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                                                id: Some(id),
                                                limit: Some(INITIAL_TUI_HISTORY_PAGE_ENTRIES),
                                            }))
                                            .await?;
                                    }
                                    // A prompt that may never have arrived stays uncertain: the
                                    // run can be another client's.
                                    Some(true) if active_prompt.delivered() => {
                                        event_tx
                                            .send((tab_id, UiEvent::RemoteTurnResumed))
                                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                    }
                                    _ => {}
                                }
                            }
                        } else {
                            let error = response
                                .error
                                .unwrap_or_else(|| "unknown error".into());
                            if let Some(request) = name_request {
                                event_tx
                                    .send((tab_id, UiEvent::SessionNameFinished {
                                        command: request.command,
                                        name: None,
                                        error: Some(error),
                                        uncertain: false,
                                        changed: false,
                                    }))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            } else {
                                event_tx
                                    .send((
                                        tab_id,
                                        UiEvent::RemoteProtocolError(format!(
                                            "server could not load session state: {error}"
                                        )),
                                    ))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if matches!(
                            response.command.as_str(),
                            "set_steering_mode" | "set_follow_up_mode"
                        ) =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::QueueMode { mode, value }) =
                                pending_settings.remove(id)
                        {
                            let expected = match mode {
                                QueueInputMode::Steer => "set_steering_mode",
                                QueueInputMode::FollowUp => "set_follow_up_mode",
                            };
                            let (steering, follow_up, error) = if response.command != expected {
                                (
                                    None,
                                    None,
                                    Some(format!(
                                        "server replied to {expected} with {}",
                                        response.command
                                    )),
                                )
                            } else if !response.success {
                                (
                                    None,
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote queue mode error".to_owned()
                                    })),
                                )
                            } else {
                                match mode {
                                    QueueInputMode::Steer => (Some(value), None, None),
                                    QueueInputMode::FollowUp => (None, Some(value), None),
                                }
                            };
                            event_tx
                                .send((tab_id, UiEvent::QueueModesInfo {
                                    steering,
                                    follow_up,
                                    error,
                                    announce: true,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_session_name" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Name(request)) =
                                pending_settings.remove(id)
                        {
                            let name = if response.success {
                                request.name.clone()
                            } else {
                                None
                            };
                            let error = (!response.success).then(|| {
                                response
                                    .error
                                    .unwrap_or_else(|| "unknown remote session name error".into())
                            });
                            event_tx
                                .send((tab_id, UiEvent::SessionNameFinished {
                                    command: request.command,
                                    name,
                                    error,
                                    uncertain: false,
                                    changed: true,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_goal" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Goal(input)) = pending_settings.remove(id)
                        {
                            let result = if response.success {
                                let data = response.data.unwrap_or(Value::Null);
                                Ok((data["message"].as_str().unwrap_or("Goal updated").to_owned(), data["objectiveText"].as_str().map(str::to_owned)))
                            } else {
                                Err(response.error.unwrap_or_else(|| "Unknown goal error".to_owned()))
                            };
                            let event = GoalReplyKind::from_input(&input).event(result);
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_plan" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Plan(_)) =
                                pending_settings.remove(id)
                        {
                            let event = if response.success {
                                let active = response
                                    .data
                                    .as_ref()
                                    .and_then(|data| data.get("active"))
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(false);
                                UiEvent::PlanChanged {
                                    active,
                                    message: if active {
                                        "Plan mode on · read-only research".to_owned()
                                    } else {
                                        "Plan mode off".to_owned()
                                    },
                                }
                            } else {
                                UiEvent::PlanChangeFailed {
                                    message: response
                                        .error
                                        .unwrap_or_else(|| "unknown plan error".to_owned()),
                                }
                            };
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if matches!(
                            response.command.as_str(),
                            vanora_core::protocol::COMMAND_SET_SUBAGENT_ROLE_MODEL
                                | vanora_core::protocol::COMMAND_SET_TRANSPORT
                                | vanora_core::protocol::COMMAND_SET_INSTALL_TELEMETRY
                                | vanora_core::protocol::COMMAND_SET_COMPACTION_TRIGGER
                        ) =>
                    {
                        let request = response
                            .id
                            .as_deref()
                            .and_then(|id| pending_settings.remove(id));
                        let event = match (response.success, request) {
                            (false, Some(_)) => Some(UiEvent::SessionRuntimeError(
                                response.error.unwrap_or_else(|| {
                                    format!("the Core refused {}", response.command)
                                }),
                            )),
                            (true, Some(SessionSettingRequest::Transport(transport))) => {
                                Some(UiEvent::TransportFinished { transport })
                            }
                            (true, Some(SessionSettingRequest::InstallTelemetry(enabled))) => {
                                Some(UiEvent::InstallTelemetryFinished { enabled })
                            }
                            _ => None,
                        };
                        if let Some(event) = event {
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    // The Core publishes the resulting permissions with the
                    // session state, so only a refusal needs reporting.
                    RpcOutputRecord::Response(response)
                        if response.command == "set_permissions" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::LaunchPermissions(_)) =
                                pending_settings.remove(id)
                            && !response.success
                        {
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::PermissionPresetChangeFailed {
                                        message: response.error.unwrap_or_else(|| {
                                            "the Core refused the permission options".to_owned()
                                        }),
                                    },
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_permission_preset" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::PermissionPreset(preset)) =
                                pending_settings.remove(id)
                        {
                            let event = if response.success {
                                UiEvent::PermissionPresetChanged {
                                    preset,
                                    message: format!(
                                        "Permission preset set to {}",
                                        permission_preset_label(preset)
                                    ),
                                }
                            } else {
                                UiEvent::PermissionPresetChangeFailed {
                                    message: response.error.unwrap_or_else(|| {
                                        "unknown permission preset error".to_owned()
                                    }),
                                }
                            };
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_model" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Model(request)) =
                                pending_settings.remove(id)
                        {
                            let (model_info, error) = if response.success {
                                match response.data {
                                    Some(model_info)
                                        if request.speed == ModelSpeed::Fast
                                            && model_info["modelSpeed"].as_str() != Some("fast") =>
                                    {
                                        (None, Some("Server did not confirm Fast speed".to_owned()))
                                    }
                                    Some(model_info) => (Some(model_info), None),
                                    None => (
                                        None,
                                        Some("server returned no selected model".to_owned()),
                                    ),
                                }
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote model selection error".to_owned()
                                    })),
                                )
                            };
                            let switched = model_info
                                .as_ref()
                                .is_some_and(|info| info["pending"].as_bool() != Some(true));
                            event_tx
                                .send((tab_id, UiEvent::ModelSwitchFinished {
                                    command: request.command,
                                    model_info,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if local_core && switched {
                                request_plan_quota(tab_id, &mut writer, next_command_id, event_tx)
                                    .await?;
                            }
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_GET_PLAN_QUOTA =>
                    {
                        if let Some(token) = plan_quota_token(tab_id, response.id.as_deref())
                            && response.success
                            && let Some(quota) = response
                                .data
                                .and_then(|data| serde_json::from_value(data["quota"].clone()).ok())
                        {
                            let _ = event_tx.send((tab_id, UiEvent::PlanQuotaFetched { token, quota }));
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_thinking_level" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Thinking(request)) =
                                pending_settings.remove(id)
                        {
                            let (selection, error) = if response.success {
                                (Some(request.selection), None)
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote thinking level error".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::ThinkingLevelFinished {
                                    command: request.command,
                                    selection,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "cycle_model" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::CycleModel(_)) =
                                pending_settings.remove(id)
                        {
                            let (model_info, thinking_level, error) = if response.success {
                                match response.data {
                                    Some(data) => match data.get("model").cloned() {
                                        Some(model) => (
                                            Some(model),
                                            data.get("thinkingLevel")
                                                .and_then(serde_json::Value::as_str)
                                                .map(str::to_owned),
                                            None,
                                        ),
                                        None => (
                                            None,
                                            None,
                                            Some("server returned no cycled model".to_owned()),
                                        ),
                                    },
                                    None => (None, None, None),
                                }
                            } else {
                                (
                                    None,
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote model cycle error".to_owned()
                                    })),
                                )
                            };
                            let switched = model_info.is_some();
                            event_tx
                                .send((tab_id, UiEvent::ModelCycleFinished {
                                    model_info,
                                    thinking_level,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if local_core && switched {
                                request_plan_quota(tab_id, &mut writer, next_command_id, event_tx)
                                    .await?;
                            }
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "cycle_thinking_level" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::CycleThinkingLevel) =
                                pending_settings.remove(id)
                        {
                            let (level, error) = if response.success {
                                match response.data {
                                    Some(data) => match data
                                        .get("level")
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::to_owned)
                                    {
                                        Some(level) => (Some(level), None),
                                        None => (
                                            None,
                                            Some(
                                                "server returned no cycled thinking level"
                                                    .to_owned(),
                                            ),
                                        ),
                                    },
                                    None => (None, None),
                                }
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote thinking level cycle error".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::ThinkingCycleFinished {
                                    level,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_GET_SCOPED_MODELS =>
                    {
                        let open_editor = response.id.as_deref().is_some_and(|id| {
                            matches!(pending_settings.remove(id), Some(SessionSettingRequest::LoadScopedModels))
                        });
                        let result = decode_remote_model_scope(response);
                        if open_editor || result.is_ok() {
                            event_tx.send((tab_id, UiEvent::RemoteScopedModelsLoaded { result, open_editor }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_SET_SCOPED_MODELS =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::ScopedModels { models, save_default }) =
                                pending_settings.remove(id)
                        {
                            let result = if response.success { Ok(()) } else {
                                Err(response.error.unwrap_or_else(|| "host rejected the model scope".to_owned()))
                            };
                            let refresh = result.is_err();
                            event_tx.send((tab_id, UiEvent::ScopedModelsFinished { result, saved: save_default.then_some(models) }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if refresh {
                                writer.send_record(RpcInputRecord::Command(RpcCommand::GetScopedModels { id: None })).await?;
                            }
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_SET_IMAGE_AUTO_RESIZE =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::ImageAutoResize { enabled, .. }) =
                                pending_settings.remove(id)
                        {
                            event_tx.send((tab_id, UiEvent::ImageAutoResizeFinished {
                                enabled: response.success.then_some(enabled),
                                error: response.error,
                            })).map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if matches!(
                            response.command.as_str(),
                            "set_auto_compaction" | "set_auto_retry" | "set_ultracode"
                        ) =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Agent(request)) =
                                pending_settings.remove(id)
                        {
                            let (enabled, error) = if response.success {
                                (Some(request.enabled), None)
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote session setting error".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::AgentSettingFinished {
                                    command: request.command,
                                    sync_id: request.sync_id,
                                    setting: request.setting,
                                    enabled,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response) if response.command == "compact" => {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Compact(_)) =
                                pending_settings.remove(id)
                        {
                            let (result, error) = if !response.success {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote compaction error".to_owned()
                                    })),
                                )
                            } else {
                                match response.data {
                                    Some(data) => match serde_json::from_value::<CompactResult>(data) {
                                        Ok(result) => (Some(result), None),
                                        Err(error) => (
                                            None,
                                            Some(format!("decode remote compaction result: {error}")),
                                        ),
                                    },
                                    None => (
                                        None,
                                        Some("server returned no compaction result".to_owned()),
                                    ),
                                }
                            };
                            event_tx
                                .send((tab_id, UiEvent::ManualCompactionFinished {
                                    result,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            request_remote_session_stats(
                                tab_id,
                                &mut writer,
                                next_command_id,
                                &mut latest_stats_id,
                            )
                            .await?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "clear_queue"
                            && pending_queue_clear_id.as_deref() == response.id.as_deref() =>
                    {
                        *pending_queue_clear_id = None;
                        if !response.success {
                            *queue_clear_uncertain = true;
                        } else if let Some(data) = response.data {
                            let read_messages = |key: &str| {
                                data.get(key)
                                    .and_then(serde_json::Value::as_array)
                                    .map(|items| {
                                        items
                                            .iter()
                                            .filter_map(serde_json::Value::as_str)
                                            .map(str::to_owned)
                                            .collect::<Vec<_>>()
                                    })
                            };
                            let steering = read_messages("steering");
                            let follow_up = read_messages("followUp")
                                .or_else(|| read_messages("follow_up"));
                            if let (Some(steering), Some(follow_up)) = (steering, follow_up) {
                                let restore = restore_queue_draft(
                                    tracked_queue_inputs,
                                    &steering,
                                    &follow_up,
                                    *queue_clear_reason,
                                );
                                *queue_clear_uncertain = false;
                                let report_empty = restore.reason == QueueRestoreReason::Dequeue;
                                tracked_queue_inputs.clear();
                                if report_empty
                                    || !restore.messages.is_empty()
                                    || !restore.images.is_empty()
                                {
                                    event_tx
                                        .send((tab_id, UiEvent::QueueDraftRestored(restore)))
                                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                }
                            } else {
                                *queue_clear_uncertain = true;
                            }
                        } else {
                            *queue_clear_uncertain = true;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if matches!(response.command.as_str(), "steer" | "follow_up") =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::QueueInput(request)) =
                                pending_settings.remove(id)
                        {
                            if response.success {
                                tracked_queue_inputs.push(request.clone());
                            }
                            let expected_command = match request.mode {
                                QueueInputMode::Steer => "steer",
                                QueueInputMode::FollowUp => "follow_up",
                            };
                            let (error, uncertain) = if response.command != expected_command {
                                (
                                    Some(format!(
                                        "server replied to {expected_command} with {}",
                                        response.command
                                    )),
                                    true,
                                )
                            } else if !response.success {
                                (
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote queue request error".to_owned()
                                    })),
                                    false,
                                )
                            } else {
                                match response.data {
                                    Some(data) => match serde_json::from_value::<QueuedInputResult>(data) {
                                        Ok(_) => (None, false),
                                        Err(error) => (
                                            Some(format!(
                                                "decode remote queue result: {error}"
                                            )),
                                            true,
                                        ),
                                    },
                                    None => (
                                        Some("server returned no queue result".to_owned()),
                                        true,
                                    ),
                                }
                            };
                            event_tx
                                .send((tab_id, UiEvent::QueueInputFinished {
                                    request,
                                    error,
                                    uncertain,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_BASH =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Bash { command, .. }) =
                                pending_settings.remove(id)
                        {
                            let result = remote_response_data::<BashExecutionResult>(response);
                            let (result, error) = match result {
                                Ok(mut result) => {
                                    // The Core owns the transcript and its overflow files.
                                    result.full_output_path = None;
                                    (Some(result), None)
                                }
                                Err(error) => (None, Some(error)),
                            };
                            event_tx.send((tab_id, UiEvent::BashFinished { command, result, error }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if is_runtime_reply(&response.command) =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(request) = pending_settings.remove(id)
                        {
                            let event = remote_runtime_event(request, response);
                            event_tx.send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_SET_ENTRY_LABEL =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::EntryLabel { target, .. }) =
                                pending_settings.remove(id)
                        {
                            let result = remote_response_data::<vanora_core::protocol::EntryLabelResult>(response);
                            let (label, label_timestamp, error) = match result {
                                Ok(result) => (result.label, result.label_timestamp, None),
                                Err(error) => (None, None, Some(error)),
                            };
                            event_tx.send((tab_id, UiEvent::EntryLabelFinished {
                                target,
                                label,
                                label_timestamp,
                                error,
                            })).map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_NAVIGATE_TREE =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && matches!(pending_settings.remove(id), Some(SessionSettingRequest::NavigateTree { .. }))
                        {
                            let result = remote_response_data::<vanora_core::protocol::NavigateTreeReply>(response);
                            let (editor_text, error) = match result {
                                Ok(result) => (result.editor_text, None),
                                Err(error) => (None, Some(error)),
                            };
                            event_tx.send((tab_id, UiEvent::TreeNavigationFinished {
                                editor_text,
                                error,
                            })).map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_GET_LAST_ASSISTANT_TEXT =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && matches!(pending_settings.remove(id), Some(SessionSettingRequest::CopyLastAssistant))
                        {
                            let result = remote_response_data::<vanora_core::protocol::GetLastAssistantTextResult>(response);
                            finish_last_assistant_copy(event_tx, tab_id, result.map(|reply| reply.text));
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == vanora_core::protocol::COMMAND_CHECKPOINT =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Checkpoint(request)) =
                                pending_settings.remove(id)
                        {
                            let result = remote_response_data::<vanora_core::protocol::CheckpointReply>(response);
                            event_tx.send((tab_id, UiEvent::CheckpointFinished { request, result }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "get_entries" =>
                    {
                        let requested = response.id.as_deref().is_some_and(|id| {
                            matches!(
                                pending_settings.remove(id),
                                Some(SessionSettingRequest::LoadTree)
                            )
                        });
                        if requested {
                            let (entries, leaf_id, error) = if response.success {
                                match response.data {
                                    Some(mut data) => {
                                        let entries = match data.get_mut("entries").map(serde_json::Value::take) {
                                            Some(serde_json::Value::Array(entries)) => Some(entries),
                                            _ => None,
                                        };
                                        let leaf_id = data
                                            .get("leafId")
                                            .and_then(serde_json::Value::as_str)
                                            .map(str::to_owned);
                                        match entries {
                                            Some(entries) => (entries, leaf_id, None),
                                            None => (
                                                Vec::new(),
                                                None,
                                                Some(
                                                    "server returned an unsupported get_entries response"
                                                        .to_owned(),
                                                ),
                                            ),
                                        }
                                    }
                                    None => (
                                        Vec::new(),
                                        None,
                                        Some("server returned an empty session tree".to_owned()),
                                    ),
                                }
                            } else {
                                (
                                    Vec::new(),
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "server could not read the session tree".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::RemoteTreeLoaded {
                                    entries,
                                    leaf_id,
                                    error,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "get_fork_messages" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::LoadForkTargets(session_id)) =
                                pending_settings.remove(id)
                        {
                            let messages = if response.success {
                                response.data.ok_or_else(|| "Core returned no fork points".to_owned())
                                    .and_then(|data| serde_json::from_value::<vanora_core::protocol::GetForkMessagesResult>(data)
                                        .map(|result| result.messages)
                                        .map_err(|error| format!("Could not read fork points: {error}")))
                            } else {
                                Err(response.error.unwrap_or_else(|| "Core could not read fork points".to_owned()))
                            };
                            event_tx
                                .send((tab_id, UiEvent::ForkTargetsLoaded { session_id, messages }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "get_session_stats" =>
                    {
                        let info_request = response.id.as_deref().and_then(|id| {
                            match pending_settings.remove(id) {
                                Some(SessionSettingRequest::SessionInfo(request)) => Some(request),
                                Some(other) => {
                                    pending_settings.insert(id.to_owned(), other);
                                    None
                                }
                                None => None,
                            }
                        });
                        if let Some(request) = info_request {
                            let (stats, error) = if response.success {
                                match response.data {
                                    Some(data) => match serde_json::from_value::<
                                        vanora_core::runtime::SessionStatsSnapshot,
                                    >(data) {
                                        Ok(stats) => (Some(stats), None),
                                        Err(error) => (
                                            None,
                                            Some(format!(
                                                "could not decode session statistics: {error}"
                                            )),
                                        ),
                                    },
                                    None => (
                                        None,
                                        Some("server returned no session statistics".to_owned()),
                                    ),
                                }
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "server could not read session information".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::SessionInfoFinished {
                                    session_name: request.session_name,
                                    session_file: None,
                                    stats,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        } else if response.id.as_deref() == latest_stats_id.as_deref()
                            && response.success
                            && let Some(data) = response.data
                            && let Ok(stats) = serde_json::from_value::<
                                vanora_core::runtime::SessionStatsSnapshot,
                            >(data)
                        {
                            event_tx
                                .send((tab_id, UiEvent::SessionStats(Some(stats))))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    record => {
                        let refresh_state = matches!(
                            &record,
                            RpcOutputRecord::Event(event)
                                if event.get("type").and_then(serde_json::Value::as_str)
                                    == Some("session_settled")
                        );
                        if refresh_state {
                            let state_id = format!("t{tab_id}-{}", *next_command_id);
                            *next_command_id += 1;
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetState {
                                    id: Some(state_id),
                                }))
                                .await?;
                            request_remote_session_stats(
                                tab_id,
                                &mut writer,
                                next_command_id,
                                &mut latest_stats_id,
                            )
                            .await?;
                        }
                        match record {
                            RpcOutputRecord::Response(response)
                                if response.command == "abort"
                                    && pending_abort_id.is_some()
                                    && response.id.as_deref() == pending_abort_id.as_deref() =>
                            {
                                if response.success {
                                    tree_navigation_after_abort = response.id.filter(|id| pending_settings.contains_key(id));
                                    if let Some(prompt_id) = active_prompt.id.clone() {
                                        ignored_prompt_settlements.insert(prompt_id);
                                        active_prompt.clear();
                                    }
                                    if !*cancel_event_reported {
                                        event_tx
                                            .send((tab_id, UiEvent::RemoteTurnInterrupted))
                                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                    }
                                } else {
                                    let error = response.error.unwrap_or_else(|| "unknown error".into());
                                    let event = if response.id.as_deref().and_then(|id| pending_settings.remove(id)).is_some() {
                                        UiEvent::TreeNavigationFinished {
                                            editor_text: None,
                                            error: Some(format!("could not interrupt the remote turn: {error}")),
                                        }
                                    } else {
                                        UiEvent::RemoteProtocolError(format!(
                                            "server could not abort the remote turn: {error}",
                                        ))
                                    };
                                    event_tx
                                        .send((tab_id, event))
                                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                }
                                if *queue_clear_uncertain {
                                    event_tx
                                        .send((tab_id, UiEvent::QueueClearUncertain))
                                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                    *queue_clear_uncertain = false;
                                }
                                *pending_abort_id = None;
                                *abort_pending = false;
                                *cancel_event_reported = false;
                                // Hold outgoing prompts, queue inputs, and post-abort tree
                                // navigation until the post-abort history refresh completes so
                                // `RemoteHistoryReloaded` cannot overwrite a newly started turn.
                                history_loaded = false;
                                let history_id = format!("t{tab_id}-history");
                                writer
                                    .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                                        id: Some(history_id),
                                        limit: Some(INITIAL_TUI_HISTORY_PAGE_ENTRIES),
                                    }))
                                    .await?;
                                let state_id = format!("t{tab_id}-{}", *next_command_id);
                                *next_command_id += 1;
                                writer
                                    .send_record(RpcInputRecord::Command(RpcCommand::GetState {
                                        id: Some(state_id),
                                    }))
                                    .await?;
                                request_remote_session_stats(
                                    tab_id,
                                    &mut writer,
                                    next_command_id,
                                    &mut latest_stats_id,
                                )
                                .await?;
                            }
                            record => {
                                if matches!(
                                    &record,
                                    RpcOutputRecord::Event(event)
                                        if event.get("type").and_then(serde_json::Value::as_str)
                                            == Some("session_settled")
                                )
                                    && pending_abort_id.is_some()
                                    && active_prompt.id.as_deref().is_some_and(|active_id| {
                                        matches!(
                                            &record,
                                            RpcOutputRecord::Event(event)
                                                if event
                                                    .get("promptId")
                                                    .and_then(serde_json::Value::as_str)
                                                    == Some(active_id)
                                        )
                                    })
                                {
                                    *cancel_event_reported = true;
                                }
                                handle_remote_record(
                                    tab_id,
                                    record,
                                    active_prompt,
                                    event_tx,
                                    ignored_prompt_settlements,
                                    pending_settlements,
                                    event_decoder,
                                )?;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Page size requested when opening, resyncing, trimming, or scrolling up through session history.
pub(crate) const INITIAL_TUI_HISTORY_PAGE_ENTRIES: usize = 32;

/// Read linked entries for a tab opened from a search match, stopping as soon as the page holding
/// `anchor` is reached so older entries stay on disk until the reader scrolls above them.
async fn remote_history_at(
    peer: &RemotePeer,
    session_id: &str,
    anchor: EntryId,
) -> Result<(Transcript, Option<usize>, Vec<String>, Option<String>)> {
    let anchor_id = anchor.to_string();
    let page_contains_anchor = |entries: &[serde_json::Value]| {
        entries
            .iter()
            .any(|entry| entry.get("id").and_then(serde_json::Value::as_str) == Some(&anchor_id))
    };
    let recent = peer
        .session_snapshot_recent(session_id, INITIAL_TUI_HISTORY_PAGE_ENTRIES)
        .await?;
    let mut older = recent.recent_history.and_then(|page| page.older_before);
    let mut found_anchor = page_contains_anchor(&recent.entries.entries);
    let mut pages = vec![recent.entries.entries];
    while !found_anchor && let Some(before) = older {
        let page = peer
            .session_history_before(session_id, &before, INITIAL_TUI_HISTORY_PAGE_ENTRIES)
            .await?;
        found_anchor = page_contains_anchor(&page.entries);
        pages.push(page.entries);
        older = page.older_before;
    }
    let entries = pages
        .into_iter()
        .rev()
        .flatten()
        .map(serde_json::from_value::<vanora_core::runtime::SessionEntry>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let prompts = user_prompts_from_messages(
        entries
            .iter()
            .filter(|entry| entry.kind == "message")
            .map(|entry| &entry.data),
    );
    let (transcript, anchor_at) =
        transcript_from_entries_with_older(&entries, Some(anchor), older.is_some());
    Ok((transcript, anchor_at, prompts, older))
}

/// Extract the recent page of active-branch messages and its `olderBefore` cursor without eagerly
/// draining older pages; the TUI fetches older pages lazily as the reader scrolls up.
pub(crate) fn remote_history_messages(
    history: &serde_json::Value,
) -> Result<(Vec<serde_json::Value>, Option<String>)> {
    let messages = history
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .context("server returned an unsupported get_messages response")?;
    let older = history
        .get("olderBefore")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok((messages.clone(), older))
}

#[cfg(test)]
pub(crate) fn remote_page_messages(entries: &[serde_json::Value]) -> Vec<serde_json::Value> {
    entries
        .iter()
        .filter_map(|entry| {
            let data = entry.get("data")?;
            match entry["kind"].as_str()? {
                "message" => Some(data.clone()),
                "custom_message"
                    if data["customType"] == vanora_core::runtime::RUNTIME_NOTIFICATION_TYPE
                        && data["display"] != false =>
                {
                    Some(json!({"type": "notification", "payload": {"text": data["content"]}}))
                }
                _ => None,
            }
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn order_remote_history(
    older_pages: Vec<Vec<serde_json::Value>>,
    recent: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    let mut ordered = Vec::new();
    for mut page in older_pages.into_iter().rev() {
        ordered.append(&mut page);
    }
    ordered.extend(recent.iter().cloned());
    ordered
}

/// Like `transcript_from_entries_with_older`, preserving orphan `tool_result` entries at the start
/// of a paginated window as placeholder cards when `has_older_before` indicates their `assistant`
/// call lies in an older page.
pub(crate) fn remote_transcript_from_messages_with_older(
    messages: &[serde_json::Value],
    has_older_before: bool,
) -> Transcript {
    let mut transcript = Transcript::default();
    let mut tool_names = std::collections::HashMap::new();
    for message in messages {
        let Some(kind) = message.get("type").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let payload = message.get("payload");
        match kind {
            "notification" => {
                if let Some(text) = message["payload"]["text"].as_str() {
                    append_runtime_notification(&mut transcript, text);
                }
            }
            "user" | "user_with_images" | "user_at" => {
                let text = payload.and_then(serde_json::Value::as_str).or_else(|| {
                    payload
                        .and_then(|value| value.get("text"))
                        .and_then(serde_json::Value::as_str)
                });
                let has_images = kind == "user_with_images"
                    && payload
                        .and_then(|value| value.get("images"))
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|images| !images.is_empty());
                if text.is_some() || has_images {
                    let text = text.map(sanitize_terminal_text).unwrap_or_default();
                    let image_marker = if has_images { " [image]" } else { "" };
                    if has_images || !append_deferred_answers(&mut transcript, &text) {
                        let author = payload
                            .and_then(|value| value.get("author"))
                            .and_then(|author| author.get("name"))
                            .and_then(serde_json::Value::as_str);
                        let is_chitchat = payload
                            .and_then(|value| {
                                value.get("room_class").or_else(|| value.get("roomClass"))
                            })
                            .and_then(serde_json::Value::as_str)
                            == Some("chitchat");
                        append_authored_user_transcript_message(
                            &mut transcript,
                            author,
                            is_chitchat,
                            &text,
                            image_marker,
                        );
                    }
                    if has_images && let Some(payload) = payload {
                        transcript.record_persisted_user_images(payload);
                    }
                }
            }
            "assistant" => {
                let Some(payload) = payload else {
                    continue;
                };
                transcript.interrupted_notice_shown = false;
                append_assistant_content(&mut transcript, payload);
                if let Some(calls) = payload
                    .get("tool_calls")
                    .and_then(serde_json::Value::as_array)
                {
                    for call in calls {
                        let id = call
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let name = call
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("tool");
                        let input = call.get("input").cloned().unwrap_or_else(|| json!({}));
                        let (name, input) = crate::session_transcript::displayed_tool(name, input);
                        tool_names.insert(id.to_owned(), name.clone());
                        transcript.record_tool_start(id.to_owned(), name, input);
                    }
                }
                if payload
                    .get("stop_reason")
                    .and_then(serde_json::Value::as_str)
                    == Some("aborted")
                {
                    append_interrupted_notice(
                        &mut transcript,
                        payload
                            .get("error_message")
                            .and_then(serde_json::Value::as_str),
                    );
                }
            }
            "tool_result" => {
                let Some(payload) = payload else {
                    continue;
                };
                let is_error = payload
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let id = payload
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let name = tool_names.get(id).map(String::as_str).unwrap_or("tool");
                let content = payload
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let duration_ms = payload
                    .get("duration_ms")
                    .or_else(|| {
                        payload
                            .get("replay")
                            .and_then(|replay| replay.get("duration_ms"))
                    })
                    .and_then(serde_json::Value::as_u64);
                let result_details = payload
                    .get("replay")
                    .and_then(|replay| replay.get("details"))
                    .or_else(|| payload.get("details"))
                    .cloned();
                if has_older_before
                    && !id.is_empty()
                    && !transcript.call_detail_ids.contains_key(id)
                {
                    let placeholder_name = payload
                        .get("replay")
                        .and_then(|replay| {
                            replay.get("toolName").or_else(|| replay.get("tool_name"))
                        })
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(name);
                    transcript.record_orphan_tool_result_placeholder(
                        id.to_owned(),
                        placeholder_name.to_owned(),
                    );
                }
                if !transcript.record_tool_end(
                    id,
                    content.to_owned(),
                    is_error,
                    duration_ms,
                    result_details,
                ) {
                    let label = if is_error {
                        "tool error"
                    } else {
                        "tool result"
                    };
                    transcript.push_str(&format!(
                        "[{label}: {}] {}\n",
                        sanitize_terminal_text(name),
                        sanitize_terminal_text(content)
                    ));
                }
                transcript.record_persisted_tool_result_images(payload);
            }
            _ => {}
        }
    }
    transcript.compact_aged_tool_details();
    transcript
}

pub(crate) fn settle_active_remote_prompt(
    tab_id: usize,
    active_prompt: &mut ActiveRemotePrompt,
    success: bool,
    event_error: Option<String>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<()> {
    let error = event_error.or_else(|| active_prompt.error.clone());
    let was_cancelled = active_prompt.cancelled;
    let failure_reported = active_prompt.failure_reported;
    active_prompt.clear();
    if failure_reported {
        return Ok(());
    }
    if success {
        event_tx
            .send((tab_id, UiEvent::RemotePromptSucceeded))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    } else if was_cancelled && error.is_none() {
        event_tx
            .send((tab_id, UiEvent::RemoteTurnInterrupted))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    } else {
        event_tx
            .send((
                tab_id,
                UiEvent::RemotePromptFailed(
                    error.unwrap_or_else(|| "remote session settled unsuccessfully".to_owned()),
                ),
            ))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    }
    Ok(())
}

pub(crate) fn handle_remote_record(
    tab_id: usize,
    record: RpcOutputRecord,
    active_prompt: &mut ActiveRemotePrompt,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ignored_prompt_settlements: &mut HashSet<String>,
    pending_settlements: &mut HashMap<String, PendingRemoteSettlement>,
    event_decoder: &mut RemoteEventDecoder,
) -> Result<()> {
    match record {
        RpcOutputRecord::Response(response) => {
            if response.command == "prompt" && response.id.as_ref() == active_prompt.id.as_ref() {
                let mut buffered_settlement = None;
                let response_run_id = response
                    .data
                    .as_ref()
                    .and_then(|data| data.get("runId"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                if let Some(run_id) = response_run_id {
                    if active_prompt
                        .run_id
                        .as_deref()
                        .is_some_and(|active_run_id| active_run_id != run_id)
                    {
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::RemoteProtocolError(
                                    "prompt response runId did not match its runtime events"
                                        .to_owned(),
                                ),
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    } else {
                        active_prompt.run_id = Some(run_id.clone());
                        buffered_settlement = pending_settlements.remove(&run_id);
                    }
                }
                if response.success {
                    active_prompt.acknowledged = true;
                } else {
                    let message = response.error.unwrap_or_else(|| {
                        "server rejected the prompt without an error message".into()
                    });
                    active_prompt.error = Some(message.clone());
                    if !active_prompt.agent_started {
                        // A rejected command may not produce a settled event. Report
                        // the refusal now, but keep its id until settlement if one follows.
                        active_prompt.failure_reported = true;
                        event_tx
                            .send((tab_id, UiEvent::RemotePromptFailed(message)))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                }
                if let Some(settlement) = buffered_settlement {
                    settle_active_remote_prompt(
                        tab_id,
                        active_prompt,
                        settlement.success,
                        settlement.error,
                        event_tx,
                    )?;
                }
            } else if !response.success {
                let message = format!(
                    "server rejected {}: {}",
                    response.command,
                    response.error.unwrap_or_else(|| "unknown error".into())
                );
                event_tx
                    .send((tab_id, UiEvent::RemoteProtocolError(message)))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
        }
        RpcOutputRecord::InteractionRequest(request) => {
            event_tx
                .send((
                    tab_id,
                    UiEvent::Interaction(UiInteractionRequest::Remote {
                        deferred: request.deferred,
                        id: request.id,
                        kind: request.kind,
                    }),
                ))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
        }
        RpcOutputRecord::InteractionResolved(resolved) => {
            event_tx
                .send((tab_id, UiEvent::RemoteInteractionResolved(resolved.id)))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
        }
        RpcOutputRecord::SessionEvent(envelope) => {
            handle_remote_record(
                tab_id,
                RpcOutputRecord::Event(envelope.event),
                active_prompt,
                event_tx,
                ignored_prompt_settlements,
                pending_settlements,
                event_decoder,
            )?;
        }
        RpcOutputRecord::Event(event) => {
            let event_type = event
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            if event_type == vanora_core::protocol::EVENT_SESSION_PARTICIPANTS_CHANGED {
                if let Some(participants) = event.get("participants").and_then(|value| {
                    serde_json::from_value::<Vec<vanora_core::protocol::SessionParticipant>>(
                        value.clone(),
                    )
                    .ok()
                }) {
                    event_tx
                        .send((tab_id, UiEvent::ParticipantsChanged(participants)))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                return Ok(());
            }
            if event_type == "session_model_changed" {
                let model_info = event.get("model").filter(|model| {
                    model
                        .get("provider")
                        .and_then(serde_json::Value::as_str)
                        .is_some()
                        && model
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .is_some()
                });
                if let Some(model_info) = model_info {
                    event_tx
                        .send((tab_id, UiEvent::ModelInfo(model_info.clone())))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                } else {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(
                                "session_model_changed event is missing a model provider or id"
                                    .to_owned(),
                            ),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                return Ok(());
            }
            if event_type == "session_thinking_level_changed" {
                let level = event.get("level").and_then(serde_json::Value::as_str);
                match level {
                    Some(level) => {
                        let level = serde_json::from_value::<RpcThinkingLevel>(
                            serde_json::Value::String(level.to_owned()),
                        )
                        .context("decode remote thinking level change")?;
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::ThinkingInfo(rpc_thinking_selection(Some(level))),
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                    None => {
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::RemoteProtocolError(
                                    "session_thinking_level_changed event is missing a level"
                                        .to_owned(),
                                ),
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                }
                return Ok(());
            }
            // Another client renamed the conversation, or the Core titled it
            // from its first message. The tab follows, as it would its own rename.
            if event_type == "session_info_changed" {
                let name = event
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                event_tx
                    .send((tab_id, UiEvent::SessionNameInfo(name)))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                return Ok(());
            }
            if event_type == "session_queue_changed" {
                let steering = event
                    .get("steeringCount")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default();
                let follow_up = event
                    .get("followUpCount")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default();
                if steering == 0 && follow_up == 0 {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteQueueTexts {
                                steering: Vec::new(),
                                follow_up: Vec::new(),
                            },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                return Ok(());
            }
            if event_type == "session_settled" {
                if event
                    .get("promptId")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|prompt_id| ignored_prompt_settlements.remove(prompt_id))
                {
                    return Ok(());
                }
                let Some(prompt_id_value) = event.get("promptId") else {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(
                                "session_settled event is missing promptId".to_owned(),
                            ),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                };
                let prompt_id = prompt_id_value.as_str();
                if !prompt_id_value.is_null() && prompt_id.is_none() {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(
                                "session_settled promptId must be a string or null".to_owned(),
                            ),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                }
                let Some(success) = event.get("success").and_then(serde_json::Value::as_bool)
                else {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(
                                "session_settled event is missing a boolean success".to_owned(),
                            ),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                };
                let run_id_value = event.get("runId");
                let run_id = match run_id_value {
                    Some(value) => match value.as_str() {
                        Some(run_id) => Some(run_id.to_owned()),
                        None => {
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::RemoteProtocolError(
                                        "session_settled runId must be a string".to_owned(),
                                    ),
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            return Ok(());
                        }
                    },
                    None => None,
                };
                let prompt_matches = active_prompt
                    .id
                    .as_deref()
                    .is_some_and(|active_id| prompt_id == Some(active_id));
                let run_matches = match (active_prompt.run_id.as_deref(), run_id.as_deref()) {
                    (Some(active_run_id), Some(event_run_id)) => active_run_id == event_run_id,
                    (None, Some(_)) => prompt_matches,
                    (_, None) => prompt_matches,
                };
                let is_local_prompt = active_prompt.id.is_some() && run_matches;
                let event_error = event
                    .get("error")
                    .and_then(|value| {
                        value
                            .as_str()
                            .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
                    })
                    .or_else(|| event.get("message").and_then(serde_json::Value::as_str))
                    .map(str::to_owned);
                if !is_local_prompt {
                    if active_prompt.id.is_some()
                        && active_prompt.run_id.is_none()
                        && let Some(run_id) = run_id.as_ref()
                    {
                        // The settlement producer may win the race with the
                        // prompt response. Retain a bounded set so the response
                        // can bind this run and complete the local prompt.
                        if pending_settlements.len() >= 64
                            && !pending_settlements.contains_key(run_id)
                            && let Some(oldest_key) = pending_settlements.keys().next().cloned()
                        {
                            pending_settlements.remove(&oldest_key);
                        }
                        pending_settlements.insert(
                            run_id.clone(),
                            PendingRemoteSettlement {
                                success,
                                error: event_error.clone(),
                            },
                        );
                    }
                    // Keep shared session observers informed without treating
                    // another peer's settlement as this peer's result.
                    let automatic = event
                        .get("automatic")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteObservedSettlement {
                                success,
                                automatic,
                                error: event_error,
                            },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                }

                if active_prompt.run_id.is_none() {
                    active_prompt.run_id = run_id;
                }
                settle_active_remote_prompt(tab_id, active_prompt, success, event_error, event_tx)?;
                return Ok(());
            }
            if event_type == "server_resync_required" {
                let dropped = event
                    .get("droppedEvents")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default();
                event_tx
                    .send((
                        tab_id,
                        UiEvent::RemoteProtocolError(format!(
                            "server dropped {dropped} event(s); this TUI cannot resynchronize the transcript"
                        )),
                    ))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                return Ok(());
            }

            let event_prompt_id = if let Some(prompt_id_value) = event.get("promptId") {
                let prompt_id = prompt_id_value.as_str();
                if !prompt_id_value.is_null() && prompt_id.is_none() {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(format!(
                                "{event_type} promptId must be a string or null"
                            )),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                }
                prompt_id
            } else {
                None
            };
            let event_run_id = if let Some(run_id_value) = event.get("runId") {
                match run_id_value.as_str() {
                    Some(run_id) => Some(run_id),
                    None => {
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::RemoteProtocolError(format!(
                                    "{event_type} runId must be a string"
                                )),
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        return Ok(());
                    }
                }
            } else {
                None
            };
            let prompt_matches =
                event_prompt_id.is_some() && event_prompt_id == active_prompt.id.as_deref();
            let correlated_to_active_prompt = match (active_prompt.run_id.as_deref(), event_run_id)
            {
                (Some(active_run_id), Some(event_run_id)) => active_run_id == event_run_id,
                (None, Some(event_run_id)) if prompt_matches => {
                    active_prompt.run_id = Some(event_run_id.to_owned());
                    true
                }
                (_, None) => prompt_matches,
                _ => false,
            };

            match event_decoder.decode(event) {
                Ok(AgentEvent::AgentEnd) => {
                    if correlated_to_active_prompt {
                        active_prompt.agent_started = true;
                    }
                    if event_tx
                        .send((tab_id, UiEvent::Agent(AgentEvent::AgentEnd)))
                        .is_err()
                        || event_tx.send((tab_id, UiEvent::RemotePassEnded)).is_err()
                    {
                        bail!("TUI event receiver closed");
                    }
                }
                Ok(AgentEvent::AgentCancelled) => {
                    if correlated_to_active_prompt {
                        active_prompt.agent_started = true;
                        active_prompt.cancelled = true;
                    }
                    event_tx
                        .send((tab_id, UiEvent::Agent(AgentEvent::AgentCancelled)))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                Ok(AgentEvent::AgentError { message }) => {
                    if correlated_to_active_prompt {
                        active_prompt.agent_started = true;
                        active_prompt.error = Some(message);
                    } else {
                        event_tx
                            .send((tab_id, UiEvent::Agent(AgentEvent::AgentError { message })))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                }
                Ok(AgentEvent::AgentStart) => {
                    if correlated_to_active_prompt {
                        active_prompt.agent_started = true;
                    }
                    event_tx
                        .send((tab_id, UiEvent::Agent(AgentEvent::AgentStart)))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                Ok(event) => event_tx
                    .send((tab_id, UiEvent::Agent(event)))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?,
                Err(error) => {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(format!(
                                "unsupported event type {event_type:?}: {error}"
                            )),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn restore_queue_draft(
    tracked: &[QueuedInputRequest],
    steering: &[String],
    follow_up: &[String],
    reason: QueueRestoreReason,
) -> QueueDraftRestore {
    fn match_mode(
        tracked: &[QueuedInputRequest],
        mode: QueueInputMode,
        messages: &[String],
    ) -> Vec<Option<QueuedInputRequest>> {
        let inputs = tracked
            .iter()
            .filter(|request| request.mode == mode)
            .collect::<Vec<_>>();
        let start = inputs.len().saturating_sub(messages.len());
        let suffix = &inputs[start..];
        if messages.len() > inputs.len()
            || suffix
                .iter()
                .zip(messages)
                .any(|(request, message)| request.message.as_str() != message.as_str())
        {
            return vec![None; messages.len()];
        }
        suffix
            .iter()
            .map(|request| Some((**request).clone()))
            .collect()
    }

    let steering_inputs = match_mode(tracked, QueueInputMode::Steer, steering);
    let follow_up_inputs = match_mode(tracked, QueueInputMode::FollowUp, follow_up);
    let unmatched_messages = steering_inputs
        .iter()
        .chain(&follow_up_inputs)
        .filter(|input| input.is_none())
        .count();
    let matched_requests = steering_inputs
        .iter()
        .chain(&follow_up_inputs)
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    let mut images = Vec::new();
    let mut image_source_bytes = 0usize;
    for request in &matched_requests {
        images.extend(request.images.clone());
        image_source_bytes = image_source_bytes.saturating_add(request.image_source_bytes);
    }
    QueueDraftRestore {
        messages: steering.iter().chain(follow_up).cloned().collect(),
        matched_requests,
        images,
        image_source_bytes,
        unmatched_messages,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_runtime_request_recognizes_its_reply() {
        let task_id = "task".to_owned();
        let session = "member".to_owned();
        let message = "go on".to_owned();
        for request in [
            SessionSettingRequest::Team,
            SessionSettingRequest::TeamJoin { team: None },
            SessionSettingRequest::TeamLeave,
            SessionSettingRequest::TeamMessage {
                session: session.clone(),
                message: message.clone(),
                mode: "steer".to_owned(),
            },
            SessionSettingRequest::TeamHistory {
                session,
                known: None,
            },
            SessionSettingRequest::Workflows,
            SessionSettingRequest::StopWorkflow {
                run_id: "run".to_owned(),
            },
            SessionSettingRequest::Processes,
            SessionSettingRequest::SubagentMessage {
                task_id: task_id.clone(),
                message,
                follow_up: false,
            },
            SessionSettingRequest::StopSubagent {
                task_id: task_id.clone(),
            },
            SessionSettingRequest::SubagentHistory {
                task_id,
                step: 0,
                after: None,
            },
        ] {
            let command = remote_runtime_command("1".to_owned(), &request)
                .expect("the request has a command")
                .command_name();
            assert!(is_runtime_reply(command), "{command}");
        }
    }
}
