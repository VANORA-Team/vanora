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

    fn local(self, result: anyhow::Result<vanora_core::runtime::GoalActionResult>) -> UiEvent {
        self.event(
            result
                .map(|result| (result.message, result.objective_text))
                .map_err(|error| format!("{error:#}")),
        )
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
        session_id,
        history_anchor,
        peer,
        writer,
        reader,
        mut prompt_rx,
        mut queue_rx,
        mut dequeue_rx,
        mut setting_rx,
        mut interaction_rx,
        mut cancel_rx,
        event_tx,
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
                            CancelCommand::Shutdown => return Ok(()),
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

            let connect = peer.connect_session_with_subagents(
                &session_id,
                event_cursors.get(&session_id).copied(),
            );
            tokio::pin!(connect);
            let connection = loop {
                tokio::select! {
                    result = &mut connect => break result,
                    command = cancel_rx.changed() => {
                        let command = if command.is_ok() {
                            *cancel_rx.borrow_and_update()
                        } else {
                            CancelCommand::Shutdown
                        };
                        match command {
                            CancelCommand::Shutdown => return Ok(()),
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
                    let protocol_mismatch = is_remote_protocol_version_mismatch(&error);
                    if is_remote_authentication_failure(&error) || protocol_mismatch {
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
                            if command == CancelCommand::Shutdown {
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
        })
        .await
        {
            Ok(()) => return Ok(()),
            Err(error) => {
                reconnecting = true;
                reconnect_delay = INITIAL_RECONNECT_DELAY;
                abort_pending |= pending_abort_id.is_some();
                if pending_queue_clear_id.take().is_some() {
                    queue_clear_uncertain = true;
                    clear_queue_pending = false;
                }
                for (_, request) in pending_settings.drain() {
                    match request {
                        // Remote tabs submit prompts on their own channel.
                        SessionSettingRequest::Prompt(_)
                        | SessionSettingRequest::RecordSideQuestion(_)
                        | SessionSettingRequest::RecordSessionTitle(_) => {}
                        SessionSettingRequest::Workflows
                        | SessionSettingRequest::StopWorkflow { .. }
                        | SessionSettingRequest::Processes
                        | SessionSettingRequest::StopProcess { .. }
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
                        SessionSettingRequest::PermissionPreset(_) => {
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
                        SessionSettingRequest::Undo(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::UndoFinished {
                                direction: request.direction,
                                result: Err("Connection was lost during restore. Check session history before retrying.".to_owned()),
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
                        SessionSettingRequest::LoadTree => {
                            let _ = event_tx.send((tab_id, UiEvent::RemoteTreeLoaded {
                                tree: Vec::new(),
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
                        SessionSettingRequest::ReloadResources { .. }
                        | SessionSettingRequest::SubagentRoleModel { .. }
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
        SessionSettingRequest::StopProcess { session_id } => RpcCommand::StopProcess {
            id,
            session_id: session_id.clone(),
        },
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

fn remote_runtime_event(
    request: SessionSettingRequest,
    response: vanora_core::protocol::RpcResponse,
) -> UiEvent {
    let result = match request {
        SessionSettingRequest::Team
        | SessionSettingRequest::TeamJoin { .. }
        | SessionSettingRequest::TeamLeave => {
            remote_response_data::<vanora_core::runtime::TeamSnapshot>(response)
                .map(UiEvent::TeamSnapshot)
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
        | SessionSettingRequest::StopWorkflow { .. }
        | SessionSettingRequest::StopProcess { .. } => {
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

pub(crate) fn is_remote_authentication_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<tokio_tungstenite::tungstenite::Error>()
            .is_some_and(|error| match error {
                tokio_tungstenite::tungstenite::Error::Http(response) => {
                    matches!(response.status().as_u16(), 401 | 403)
                }
                _ => false,
            })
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
                limit: Some(MAX_SESSION_HISTORY_PAGE_ENTRIES),
            }))
            .await?;
    }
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
                        CancelCommand::Shutdown => CancelCommand::Shutdown,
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
                        // Remote tabs submit prompts on their own channel.
                        SessionSettingRequest::Prompt(_)
                        | SessionSettingRequest::RecordSideQuestion(_)
                        | SessionSettingRequest::RecordSessionTitle(_) => {}
                        request @ (SessionSettingRequest::Workflows
                        | SessionSettingRequest::StopWorkflow { .. }
                        | SessionSettingRequest::Processes
                        | SessionSettingRequest::StopProcess { .. }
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
                        SessionSettingRequest::Undo(request) => {
                            let command = request.clone().command(id.clone());
                            pending_settings.insert(id, SessionSettingRequest::Undo(request));
                            writer.send_request(uuid::Uuid::new_v4().to_string(), command).await?;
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
                        SessionSettingRequest::LoadTree => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::LoadTree);
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetTree {
                                    id: Some(id),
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
                                    level,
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
                                        preset: match preset {
                                            PermissionPreset::AskForApproval => {
                                                RpcPermissionPreset::AskForApproval
                                            }
                                            PermissionPreset::ApproveForMe => {
                                                RpcPermissionPreset::ApproveForMe
                                            }
                                            PermissionPreset::FullAccess => {
                                                RpcPermissionPreset::FullAccess
                                            }
                                            PermissionPreset::ReadOnly => {
                                                RpcPermissionPreset::ReadOnly
                                            }
                                            PermissionPreset::Custom => {
                                                RpcPermissionPreset::Custom
                                            }
                                        },
                                    },
                                ))
                                .await?;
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
                        SessionSettingRequest::ReloadResources { .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::QueueModesInfo {
                                steering: None,
                                follow_up: None,
                                error: Some(
                                    "local resource reload is not available for remote tabs".to_owned(),
                                ),
                                announce: true,
                            }));
                        }
                        SessionSettingRequest::LoadScopedModels => {
                            pending_settings.insert(id.clone(), SessionSettingRequest::LoadScopedModels);
                            writer.send_record(RpcInputRecord::Command(RpcCommand::GetScopedModels { id: Some(id) })).await?;
                        }
                        SessionSettingRequest::SubagentRoleModel { .. } => {}
                        SessionSettingRequest::ScopedModels { models, save_default } => {
                            let command = RpcCommand::SetScopedModels {
                                id: Some(id.clone()),
                                models: models.iter().map(Into::into).collect(),
                                save_default,
                            };
                            pending_settings.insert(id, SessionSettingRequest::ScopedModels { models, save_default });
                            writer.send_record(RpcInputRecord::Command(command)).await?;
                        }
                        // The TUI persists the transport locally for remote tabs
                        // and never asks their server session to change it.
                        SessionSettingRequest::Transport(_) => {}
                        SessionSettingRequest::CompactionTriggerPercent(_) => {}
                        // The TUI persists install telemetry locally for remote
                        // tabs and never asks their server session to change it.
                        SessionSettingRequest::InstallTelemetry(_) => {}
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
                        && let Ok(runs) = serde_json::from_value(runs)
                    {
                        event_tx
                            .send((tab_id, UiEvent::SubagentRuns(runs)))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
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
                        host_scope = uuid::Uuid::new_v4();
                        interaction_acks.clear();
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::RemoteEventsResyncing {
                                    active_prompt: active_prompt.id.is_some()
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
                                limit: Some(MAX_SESSION_HISTORY_PAGE_ENTRIES),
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
                        reconciling_after_reconnect = true;
                        reconnect_prompt_id = active_prompt
                            .id
                            .as_ref()
                            .filter(|_| !active_prompt.failure_reported)
                            .cloned();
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
                                Some(data) => remote_history_messages(peer, session_id, data)
                                    .await
                                    .map(|messages| (remote_transcript_from_messages(&messages), None)),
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
                            Ok((history, _)) if *history_loaded_once => UiEvent::RemoteHistoryReloaded(history),
                            Ok((history, anchor_at)) => UiEvent::RemoteHistoryLoaded { history, anchor_at },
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
                                UiEvent::PromptCommandsLoaded(
                                    response.data.as_ref().map(prompt_resource_commands_from_rpc_metadata).unwrap_or_default()
                                )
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
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::AgentSettingsInfo {
                                        auto_compaction_enabled,
                                        auto_retry_enabled,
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
                                && data.get("isBusy").and_then(serde_json::Value::as_bool)
                                    == Some(false)
                            {
                                let id = format!("t{tab_id}-recovery-history-{}", *next_command_id);
                                *next_command_id += 1;
                                recovery_history_id = Some(id.clone());
                                recovery_prompt_id = reconnect_prompt_id.clone();
                                writer
                                    .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                                        id: Some(id),
                                        limit: Some(MAX_SESSION_HISTORY_PAGE_ENTRIES),
                                    }))
                                    .await?;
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
                            event_tx
                                .send((tab_id, UiEvent::ModelSwitchFinished {
                                    command: request.command,
                                    model_info,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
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
                            event_tx
                                .send((tab_id, UiEvent::ModelCycleFinished {
                                    model_info,
                                    thinking_level,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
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
                        if matches!(response.command.as_str(), "set_auto_compaction" | "set_auto_retry") =>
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
                        if matches!(response.command.as_str(),
                            vanora_core::protocol::COMMAND_GET_TEAM
                            | vanora_core::protocol::COMMAND_GET_WORKFLOWS
                            | vanora_core::protocol::COMMAND_STOP_WORKFLOW
                            | vanora_core::protocol::COMMAND_GET_PROCESSES
                            | vanora_core::protocol::COMMAND_STOP_PROCESS
                            | vanora_core::protocol::COMMAND_SEND_TEAM_MESSAGE
                            | vanora_core::protocol::COMMAND_SEND_SUBAGENT_MESSAGE
                            | vanora_core::protocol::COMMAND_STOP_SUBAGENT
                            | vanora_core::protocol::COMMAND_GET_SUBAGENT_HISTORY
                            | vanora_core::protocol::COMMAND_GET_TEAM_SESSION) =>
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
                        if matches!(response.command.as_str(), vanora_core::protocol::COMMAND_UNDO | vanora_core::protocol::COMMAND_REDO) =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Undo(request)) = pending_settings.remove(id)
                        {
                            event_tx.send((tab_id, UiEvent::UndoFinished {
                                direction: request.direction,
                                result: remote_response_data::<vanora_core::protocol::UndoReply>(response),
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
                        if response.command == "get_tree" =>
                    {
                        let requested = response.id.as_deref().is_some_and(|id| {
                            matches!(
                                pending_settings.remove(id),
                                Some(SessionSettingRequest::LoadTree)
                            )
                        });
                        if requested {
                            let (tree, leaf_id, error) = if response.success {
                                match response.data {
                                    Some(data) => {
                                        let tree = data
                                            .get("tree")
                                            .and_then(serde_json::Value::as_array)
                                            .cloned();
                                        let leaf_id = data
                                            .get("leafId")
                                            .and_then(serde_json::Value::as_str)
                                            .map(str::to_owned);
                                        match tree {
                                            Some(tree) => (tree, leaf_id, None),
                                            None => (
                                                Vec::new(),
                                                None,
                                                Some(
                                                    "server returned an unsupported get_tree response"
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
                                    tree,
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
                                let history_id = format!("t{tab_id}-history");
                                writer
                                    .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                                        id: Some(history_id),
                                        limit: Some(MAX_SESSION_HISTORY_PAGE_ENTRIES),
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

/// Read linked entries for a tab opened from a search match. The normal
/// message history omits entry IDs, which are needed to land on the match.
async fn remote_history_at(
    peer: &RemotePeer,
    session_id: &str,
    anchor: EntryId,
) -> Result<(Transcript, Option<usize>)> {
    let recent = peer
        .session_snapshot_recent(session_id, MAX_SESSION_HISTORY_PAGE_ENTRIES)
        .await?;
    let mut older = recent.recent_history.and_then(|page| page.older_before);
    let mut pages = vec![recent.entries.entries];
    while let Some(before) = older {
        let page = peer
            .session_history_before(session_id, &before, MAX_SESSION_HISTORY_PAGE_ENTRIES)
            .await?;
        pages.push(page.entries);
        older = page.older_before;
    }
    let entries = pages
        .into_iter()
        .rev()
        .flatten()
        .map(serde_json::from_value::<vanora_core::runtime::SessionEntry>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(transcript_from_entries(&entries, Some(anchor)))
}

/// Read the active-branch transcript, fetching older pages while the server
/// reports an `olderBefore` anchor. The recent page is authoritative for the
/// branch tail; older pages only contribute message entries.
pub(crate) async fn remote_history_messages(
    peer: &RemotePeer,
    session_id: &str,
    history: &serde_json::Value,
) -> Result<Vec<serde_json::Value>> {
    let messages = history
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .context("server returned an unsupported get_messages response")?;
    let mut older = history
        .get("olderBefore")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    if older.is_none() {
        return Ok(messages.clone());
    }
    let mut older_pages = Vec::new();
    while let Some(before) = older.take() {
        let page = peer
            .session_history_before(session_id, &before, MAX_SESSION_HISTORY_PAGE_ENTRIES)
            .await?;
        older_pages.push(remote_page_messages(&page.entries));
        older = page.older_before;
    }
    Ok(order_remote_history(older_pages, messages))
}

pub(crate) fn remote_page_messages(entries: &[serde_json::Value]) -> Vec<serde_json::Value> {
    entries
        .iter()
        .filter_map(|entry| {
            let data = entry.get("data")?;
            match entry["kind"].as_str()? {
                "message" => Some(data.clone()),
                "custom_message"
                    if data["customType"] == vanora_core::runtime::RUNTIME_NOTIFICATION_TYPE =>
                {
                    Some(json!({"type": "notification", "payload": {"text": data["content"]}}))
                }
                _ => None,
            }
        })
        .collect()
}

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

pub(crate) fn remote_transcript_from_messages(messages: &[serde_json::Value]) -> Transcript {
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
                        tool_names.insert(id.to_owned(), name.to_owned());
                        let input = call.get("input").cloned().unwrap_or_else(|| json!({}));
                        transcript.record_tool_start(id.to_owned(), name.to_owned(), input);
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
                        let error = event
                            .get("error")
                            .and_then(|value| {
                                value.as_str().or_else(|| {
                                    value.get("message").and_then(serde_json::Value::as_str)
                                })
                            })
                            .or_else(|| event.get("message").and_then(serde_json::Value::as_str))
                            .map(str::to_owned);
                        pending_settlements
                            .insert(run_id.clone(), PendingRemoteSettlement { success, error });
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
                            UiEvent::RemoteObservedSettlement { success, automatic },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                }

                if active_prompt.run_id.is_none() {
                    active_prompt.run_id = run_id;
                }
                let event_error = event
                    .get("error")
                    .and_then(|value| {
                        value
                            .as_str()
                            .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
                    })
                    .or_else(|| event.get("message").and_then(serde_json::Value::as_str))
                    .map(str::to_owned);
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

pub(crate) fn compact_result_from_core(
    result: vanora_core::runtime::ManualCompactionResult,
) -> CompactResult {
    let usage = result.usage.map(|usage| {
        json!({
            "inputTokens": usage.input_tokens,
            "outputTokens": usage.output_tokens,
            "cacheReadTokens": usage.cache_read_tokens,
            "cacheWriteTokens": usage.cache_write_tokens,
            "totalTokens": usage.total_tokens,
            "cost": usage.cost,
            "cacheWrite1hTokens": usage.cache_write_1h_tokens,
            "reasoningTokens": usage.reasoning_tokens,
        })
    });
    CompactResult {
        summary: result.summary,
        tokens_before: result.tokens_before,
        estimated_tokens_after: result.estimated_tokens_after,
        first_kept_entry_id: result.first_kept_entry_id,
        retained_messages: result.retained_messages,
        usage,
    }
}

/// One unit of work the local session worker can start.
enum SessionRun {
    Prompt(TuiPrompt),
    Goal,
    Background(vanora_core::runtime::BackgroundInput),
}

/// The shortest gap between two run lists the worker forwards to the tab.
const SUBAGENT_RUNS_INTERVAL: Duration = Duration::from_millis(100);

/// Forwards the session's subagent runs to its tab, during turns as well as between them, and at
/// most once per [`SUBAGENT_RUNS_INTERVAL`]: a run republishes on every turn and tool call of
/// every agent in it, while the sidebar only needs to keep up with a reader.
struct SubagentRunsForwarder {
    control: vanora_core::runtime::SubagentControl,
    receiver: tokio::sync::watch::Receiver<Vec<BackgroundSubagentSnapshot>>,
    open: bool,
    /// A change arrived that the tab has not seen yet.
    pending: bool,
    next_send: tokio::time::Instant,
}

impl SubagentRunsForwarder {
    fn new(control: vanora_core::runtime::SubagentControl) -> Self {
        let receiver = control.subscribe();
        Self {
            control,
            receiver,
            open: true,
            pending: true,
            next_send: tokio::time::Instant::now(),
        }
    }

    fn changed(&mut self, changed: Result<(), tokio::sync::watch::error::RecvError>) {
        if changed.is_ok() {
            self.pending = true;
        } else {
            self.open = false;
        }
    }

    fn send(
        &mut self,
        tab_id: usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<()> {
        self.pending = false;
        self.next_send = tokio::time::Instant::now() + SUBAGENT_RUNS_INTERVAL;
        let runs = self.control.own(self.receiver.borrow_and_update().clone());
        event_tx
            .send((tab_id, UiEvent::SubagentRuns(runs)))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
    }
}

/// Steer, queue a follow-up for, or stop a local subagent run, as the status line reports it.
pub(crate) fn local_subagent_request(
    control: &vanora_core::runtime::SubagentControl,
    request: SessionSettingRequest,
) -> Option<String> {
    use vanora_core::runtime::BackgroundSubagentMessageOutcome as Outcome;
    Some(match request {
        SessionSettingRequest::SubagentMessage {
            task_id,
            message,
            follow_up,
        } => {
            let behavior = if follow_up {
                vanora_core::runtime::PromptBehavior::FollowUp
            } else {
                vanora_core::runtime::PromptBehavior::Steer
            };
            match control.message(&task_id, message, behavior) {
                Ok(Outcome::Accepted) if follow_up => {
                    "Follow-up queued for the subagent".to_owned()
                }
                Ok(Outcome::Accepted) => "Steering sent to the subagent".to_owned(),
                Ok(Outcome::NotRunning(status)) => {
                    format!("The subagent run is {}", run_status_label(status))
                }
                Ok(Outcome::Interrupted) => "The subagent run was interrupted".to_owned(),
                Err(error) => format!("Subagent message failed: {error:#}"),
            }
        }
        SessionSettingRequest::StopSubagent { task_id } => match control.stop(&task_id) {
            Ok(snapshot) if snapshot.status == BackgroundSubagentStatus::Cancelling => {
                "Stopping the subagent run…".to_owned()
            }
            Ok(snapshot) => format!("The subagent run is {}", run_status_label(snapshot.status)),
            Err(error) => format!("Stopping the subagent failed: {error:#}"),
        },
        SessionSettingRequest::StopWorkflow { run_id } => match control.stop_workflow(&run_id) {
            Ok(true) => "Workflow cancelled.".to_owned(),
            Ok(false) => "The workflow has already finished.".to_owned(),
            Err(error) => format!("Stopping the workflow failed: {error:#}"),
        },
        SessionSettingRequest::StopProcess { session_id } => {
            match control.stop_process(&session_id) {
                Ok(true) => format!("Background process {session_id} terminated."),
                Ok(false) => format!("Background process {session_id} is no longer running."),
                Err(error) => format!("Stopping the background process failed: {error:#}"),
            }
        }
        _ => return None,
    })
}

/// Read a page of a local agent's history.
pub(crate) fn local_subagent_history(
    control: &vanora_core::runtime::SubagentControl,
    task_id: &str,
    step: usize,
    after: Option<u64>,
) -> Result<vanora_core::runtime::SubagentHistoryPage, String> {
    control
        .history(task_id, step, after)
        .map_err(|error| format!("{error:#}"))
}

fn permission_change_event(result: Result<PermissionPreset>) -> UiEvent {
    match result {
        Ok(preset) => UiEvent::PermissionPresetChanged {
            preset,
            message: format!(
                "Permission preset set to {}",
                permission_preset_label(preset)
            ),
        },
        Err(error) => UiEvent::PermissionPresetChangeFailed {
            message: format!("{error:#}"),
        },
    }
}

fn handle_live_setting(
    request: Option<SessionSettingRequest>,
    control: &vanora_core::runtime::SessionPermissionControl,
    deferred: &mut std::collections::VecDeque<SessionSettingRequest>,
    settings_open: &mut bool,
    tab_id: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<()> {
    match request {
        Some(SessionSettingRequest::PermissionPreset(preset)) => {
            let event = permission_change_event(
                control.update(|_| preset.axes()).map(|(preset, _)| preset),
            );
            event_tx
                .send((tab_id, event))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
        }
        Some(other) => deferred.push_back(other),
        None => *settings_open = false,
    }
    Ok(())
}

pub(crate) async fn run_session_worker(params: SessionWorkerParams) -> Result<()> {
    let SessionWorkerParams {
        tab_id,
        mut session,
        queue_rx,
        dequeue_rx,
        setting_rx,
        cancel_rx,
        event_tx,
    } = params;
    let result = run_session_worker_loop(
        tab_id,
        &mut session,
        queue_rx,
        dequeue_rx,
        setting_rx,
        cancel_rx,
        event_tx,
    )
    .await;
    session.shutdown_plugins().await;
    result
}

async fn run_session_worker_loop(
    tab_id: usize,
    session: &mut AgentSession,
    mut queue_rx: mpsc::UnboundedReceiver<QueuedInputRequest>,
    mut dequeue_rx: mpsc::UnboundedReceiver<()>,
    mut setting_rx: mpsc::UnboundedReceiver<SessionSettingRequest>,
    mut cancel_rx: tokio::sync::watch::Receiver<CancelCommand>,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<()> {
    let background_queue = session.queue_handle();
    background_queue.enable_background_input();
    send_agent_state(tab_id, session, &event_tx)?;
    let subagent_control = session.subagent_control();
    event_tx
        .send((tab_id, UiEvent::SubagentControl(subagent_control.clone())))
        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    let mut runs = SubagentRunsForwarder::new(subagent_control.clone());
    runs.send(tab_id, &event_tx)?;
    let mut tracked_queue_inputs = Vec::<QueuedInputRequest>::new();
    let mut queue_channel_open = true;
    let mut dequeue_channel_open = true;
    let mut setting_channel_open = true;
    let mut deferred_settings = std::collections::VecDeque::new();
    loop {
        let run = tokio::select! {
            changed = cancel_rx.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                match *cancel_rx.borrow_and_update() {
                    CancelCommand::Shutdown => return Ok(()),
                    CancelCommand::User => {
                        deferred_settings.retain(|request| {
                            !matches!(request, SessionSettingRequest::Prompt(_))
                        });
                        event_tx
                            .send((tab_id, UiEvent::Interrupted))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                    CancelCommand::Idle => {}
                }
                None
            },
            text = background_queue.next_background_input() => Some(SessionRun::Background(text)),
            changed = runs.receiver.changed(), if runs.open && !runs.pending => {
                runs.changed(changed);
                None
            },
            () = tokio::time::sleep_until(runs.next_send), if runs.pending => {
                runs.send(tab_id, &event_tx)?;
                None
            },
            request = queue_rx.recv(), if queue_channel_open => {
                if let Some(request) = request {
                    let queue = session.queue_handle();
                    let event = queue_local_input(&queue, request).await;
                    track_successful_queue_input(&mut tracked_queue_inputs, &event);
                    event_tx
                        .send((tab_id, event))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                } else {
                    queue_channel_open = false;
                }
                None
            },
            request = dequeue_rx.recv(), if dequeue_channel_open => {
                if request.is_some() {
                    let restore = clear_local_queue(
                        &session.queue_handle(),
                        &mut tracked_queue_inputs,
                        QueueRestoreReason::Dequeue,
                    );
                    event_tx
                        .send((tab_id, UiEvent::QueueDraftRestored(restore)))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                } else {
                    dequeue_channel_open = false;
                }
                None
            },
            request = async {
                match deferred_settings.pop_front() {
                    Some(request) => Some(request),
                    None => setting_rx.recv().await,
                }
            }, if setting_channel_open || !deferred_settings.is_empty() => {
                if let Some(request) = request {
                    let mut start_goal = false;
                    let mut queued_prompt = None;
                    match request {
                        SessionSettingRequest::Prompt(prompt) => {
                            queued_prompt = Some(prompt);
                        }
                        SessionSettingRequest::RecordSideQuestion(answer) => {
                            // A record that cannot be written costs only the spend's accuracy;
                            // the answer was already shown.
                            if session.record_side_question(&answer).is_ok() {
                                event_tx
                                    .send((
                                        tab_id,
                                        UiEvent::SessionStats(Some(session.session_stats())),
                                    ))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                        }
                        // Likewise for an automatic title, which already named the session.
                        SessionSettingRequest::RecordSessionTitle(usage) => {
                            if usage.record(session).unwrap_or(false) {
                                event_tx
                                    .send((
                                        tab_id,
                                        UiEvent::SessionStats(Some(session.session_stats())),
                                    ))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                        }
                        SessionSettingRequest::Workflows => {
                            let runs = session.workflow_runs();
                            event_tx
                                .send((tab_id, UiEvent::WorkflowRuns(runs)))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Processes => {
                            let processes = session.background_processes();
                            event_tx
                                .send((tab_id, UiEvent::BackgroundProcesses(processes)))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Team => {
                            let snapshot = session.team_snapshot();
                            event_tx
                                .send((tab_id, UiEvent::TeamSnapshot(snapshot)))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::TeamJoin { team } => {
                            if let Err(error) = session.join_team(team.as_deref()) {
                                event_tx
                                    .send((tab_id, UiEvent::SessionMessageResult(format!(
                                        "Could not join a team: {error:#}"
                                    ))))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                            event_tx
                                .send((tab_id, UiEvent::TeamSnapshot(session.team_snapshot())))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::TeamLeave => {
                            session.leave_team();
                            event_tx
                                .send((tab_id, UiEvent::TeamSnapshot(session.team_snapshot())))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::TeamMessage {
                            session: target,
                            message,
                            mode,
                        } => {
                            let result = session.team_message_receipt(&target, &message, &mode)
                                .unwrap_or_else(|error| format!("Team message failed: {error:#}"));
                            event_tx
                                .send((tab_id, UiEvent::SessionMessageResult(result)))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        request @ (SessionSettingRequest::SubagentMessage { .. }
                        | SessionSettingRequest::StopSubagent { .. }
                        | SessionSettingRequest::StopWorkflow { .. }
                        | SessionSettingRequest::StopProcess { .. }) => {
                            if let Some(result) = local_subagent_request(&subagent_control, request) {
                                event_tx
                                    .send((tab_id, UiEvent::SessionMessageResult(result)))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                        }
                        SessionSettingRequest::SubagentHistory { task_id, step, after } => {
                            let result = local_subagent_history(&subagent_control, &task_id, step, after);
                            event_tx
                                .send((tab_id, UiEvent::SubagentHistory { task_id, step, result }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::TeamHistory { session, known } => {
                            let result = subagent_control
                                .team_history(&session, known)
                                .map_err(|error| format!("{error:#}"));
                            event_tx
                                .send((tab_id, UiEvent::TeamHistory { session, result }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Name(request) => {
                            let changed = request.name.is_some();
                            let result = if let Some(name) = request.name.as_deref() {
                                session
                                    .set_session_name(name)
                                    .map(|()| Some(name.to_owned()))
                            } else {
                                Ok(session.session_name())
                            };
                            let (name, error) = match result {
                                Ok(name) => (name, None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::SessionNameFinished {
                                    command: request.command,
                                    name,
                                    error,
                                    uncertain: false,
                                    changed,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Goal(input) => {
                            let result = session.apply_goal_action(&input);
                            if let Ok(result) = &result && result.objective_text.is_none() {
                                start_goal = vanora_core::runtime::goal_action_starts_run(&input)
                                    && result.goal.active().is_some()
                                    && !session.plan_state().is_active();
                                event_tx.send((tab_id, UiEvent::Agent(AgentEvent::GoalTodoStateChanged {
                                    goal: result.goal.clone(),
                                    todos: session.todo_state().clone(),
                                }))).map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                            let event = GoalReplyKind::from_input(&input).local(result);
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Plan(input) => {
                            let event = match session.apply_plan_action(&input) {
                                Ok(plan) => UiEvent::PlanChanged {
                                    active: plan.is_active(),
                                    message: if plan.is_active() {
                                        "Plan mode on · read-only research".to_owned()
                                    } else {
                                        "Plan mode off".to_owned()
                                    },
                                },
                                Err(error) => UiEvent::PlanChangeFailed {
                                    message: format!("{error:#}"),
                                },
                            };
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::PermissionPreset(preset) => {
                            let event = permission_change_event(session.set_permission_preset(preset).map(|()| session.permission_preset()));
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::EntryLabel { target, label } => {
                            let result = session.set_entry_label_with_result(target, label);
                            let (stored_label, label_timestamp, error) = match result {
                                Ok(result) => (result.label, result.label_timestamp, None),
                                Err(error) => (None, None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::EntryLabelFinished {
                                    target,
                                    label: stored_label,
                                    label_timestamp,
                                    error,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Undo(request) => {
                            let result = session.undo_or_redo(request.direction, request.options).await
                                .map_err(|error| format!("{error:#}"));
                            let changed = matches!(result, Ok(vanora_core::protocol::UndoReply::Applied { .. } | vanora_core::protocol::UndoReply::QueuedPrompt { .. }));
                            event_tx.send((tab_id, UiEvent::UndoFinished {
                                direction: request.direction, result,
                            })).map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if changed {
                                let state = session.queue_handle().snapshot();
                                if let Some(remaining) = retain_queue_inputs_for_snapshot(
                                    &tracked_queue_inputs, &state.steering, &state.follow_up,
                                ) {
                                    tracked_queue_inputs = remaining;
                                }
                                send_agent_state(tab_id, session, &event_tx)?;
                            }
                        }
                        SessionSettingRequest::NavigateTree {
                            target,
                            summarize,
                            custom_instructions,
                            ..
                        } => {
                            let result = session
                                .navigate_tree(
                                    target,
                                    NavigateTreeOptions {
                                        summarize,
                                        custom_instructions,
                                        ..NavigateTreeOptions::default()
                                    },
                                )
                                .await;
                            let (editor_text, error) = match result {
                                Ok(result) => (result.editor_text, None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            let succeeded = error.is_none();
                            event_tx
                                .send((tab_id, UiEvent::TreeNavigationFinished {
                                    editor_text,
                                    error,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if succeeded {
                                send_agent_state(tab_id, session, &event_tx)?;
                            }
                        }
                        SessionSettingRequest::LoadTree
                        | SessionSettingRequest::LoadForkTargets(_)
                        | SessionSettingRequest::CopyLastAssistant => {}
                        SessionSettingRequest::SessionInfo(_request) => {
                            let reader = session.session_read_handle();
                            let session_file = reader
                                .as_ref()
                                .and_then(|reader| reader.session_file());
                            let result = reader.map(|reader| reader.load_flat()).unwrap_or_else(|| {
                                Err(anyhow::anyhow!("session reader is unavailable"))
                            });
                            let (session_name, stats, error) = match result {
                                Ok(snapshot) => {
                                    (snapshot.session_name, Some(session.session_stats()), None)
                                }
                                Err(error) => (None, None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::SessionInfoFinished {
                                    session_name,
                                    session_file,
                                    stats,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Model(request) => {
                            let command = request.command.clone();
                            let result = session
                                .set_model_with_speed(&request.provider, &request.model_id, request.speed)
                                .await;
                            let switched = result.is_ok();
                            let (model_info, error) = match result {
                                Ok(model_info) => (Some(model_info), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ModelSwitchFinished {
                                    command,
                                    model_info,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if switched {
                                spawn_plan_quota_fetch(tab_id, session, &event_tx);
                            }
                        }
                        SessionSettingRequest::Thinking(request) => {
                            let command = request.command.clone();
                            let selection = request.selection;
                            let result = session.set_thinking_selection(selection);
                            let (selection, error) = match result {
                                Ok(()) => (Some(session.thinking_selection()), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ThinkingLevelFinished {
                                    command,
                                    selection,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::CycleModel(direction) => {
                            let result = session.cycle_model_with_direction(direction).await;
                            let (model_info, thinking_level, error) = match result {
                                Ok(Some(value)) => (
                                    value.get("model").cloned(),
                                    value
                                        .get("thinkingLevel")
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::to_owned),
                                    None,
                                ),
                                Ok(None) => (None, None, None),
                                Err(error) => (None, None, Some(format!("{error:#}"))),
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
                            if switched {
                                spawn_plan_quota_fetch(tab_id, session, &event_tx);
                            }
                        }
                        SessionSettingRequest::CycleThinkingLevel => {
                            let result = session.cycle_thinking_level();
                            let (level, error) = match result {
                                Ok(Some(level)) => (Some(level), None),
                                Ok(None) => (None, None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ThinkingCycleFinished {
                                    level,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::AbortBash => {
                            session.bash_control_handle().abort_bash();
                        }
                        SessionSettingRequest::Bash {
                            command,
                            exclude_from_context,
                        } => {
                            let _ = event_tx.send((tab_id, UiEvent::BashStarted {
                                command: command.clone(),
                                exclude_from_context,
                            }));
                            let output_tx = event_tx.clone();
                            let mut on_output = |chunk: &str| -> anyhow::Result<()> {
                                output_tx
                                    .send((tab_id, UiEvent::BashOutput {
                                        chunk: chunk.to_owned(),
                                    }))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
                            };
                            let mut sink = |event: AgentEvent| {
                                event_tx
                                    .send((tab_id, UiEvent::Agent(event)))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
                            };
                            let bash_control = session.bash_control_handle();
                            let permission_control = session.begin_live_permissions();
                            let mut bash_future = Box::pin(session.execute_bash_rpc(
                                &command,
                                exclude_from_context,
                                &mut on_output,
                                &mut sink,
                            ));
                            let result = loop {
                                tokio::select! {
                                    biased;
                                    result = &mut bash_future => break result,
                                    changed = runs.receiver.changed(), if runs.open && !runs.pending => {
                                        runs.changed(changed);
                                    }
                                    () = tokio::time::sleep_until(runs.next_send), if runs.pending => {
                                        runs.send(tab_id, &event_tx)?;
                                    }
                                    request = setting_rx.recv(), if setting_channel_open => {
                                        handle_live_setting(request, &permission_control, &mut deferred_settings, &mut setting_channel_open, tab_id, &event_tx)?;
                                    }
                                    command = cancel_rx.changed() => {
                                        let command = if command.is_ok() {
                                            *cancel_rx.borrow_and_update()
                                        } else {
                                            CancelCommand::Shutdown
                                        };
                                        match command {
                                            // Abort and keep waiting so the caller still
                                            // receives `BashFinished` for an interrupt.
                                            CancelCommand::User => bash_control.abort_bash(),
                                            // Dropping the future kills the command's
                                            // process group, so shutdown does not wait
                                            // for the shell to finish.
                                            CancelCommand::Shutdown => {
                                                bash_control.abort_bash();
                                                return Ok(());
                                            }
                                            CancelCommand::Idle => {}
                                        }
                                    }
                                }
                            };
                            drop(bash_future);
                            session.finish_live_permissions();
                            let (result, error) = match result {
                                Ok(result) => (Some(result), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::BashFinished {
                                    command,
                                    result,
                                    error,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Agent(request) => {
                            let result = match request.setting {
                                AutoAgentSetting::Compaction => {
                                    session.set_auto_compaction_enabled(request.enabled)
                                }
                                AutoAgentSetting::Retry => {
                                    session.set_auto_retry_enabled(request.enabled)
                                }
                            };
                            let (enabled, error) = match result {
                                Ok(()) => (Some(request.enabled), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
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
                        SessionSettingRequest::RefreshAgentSettings { sync_id } => {
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::AgentSettingsInfo {
                                        auto_compaction_enabled: session
                                            .auto_compaction_enabled(),
                                        auto_retry_enabled: session.auto_retry_enabled(),
                                        refresh_sync_id: Some(sync_id),
                                    },
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Compact(request) => {
                            let queue = session.queue_handle();
                            let permission_control = session.begin_live_permissions();
                            let mut compact_future =
                                Box::pin(session.compact(request.custom_instructions.as_deref()));
                            let result = loop {
                                tokio::select! {
                                    biased;
                                    result = &mut compact_future => break result,
                                    request = setting_rx.recv(), if setting_channel_open => {
                                        handle_live_setting(request, &permission_control, &mut deferred_settings, &mut setting_channel_open, tab_id, &event_tx)?;
                                    }
                                    command = cancel_rx.changed() => {
                                        let command = if command.is_ok() {
                                            *cancel_rx.borrow_and_update()
                                        } else {
                                            CancelCommand::Shutdown
                                        };
                                        match command {
                                            CancelCommand::User => queue.abort(),
                                            CancelCommand::Shutdown => {
                                                queue.abort();
                                                let _ = compact_future.as_mut().await;
                                                return Ok(());
                                            }
                                            CancelCommand::Idle => {}
                                        }
                                    }
                                }
                            };
                            drop(compact_future);
                            session.finish_live_permissions();
                            let (result, error) = match result {
                                Ok(result) => (Some(compact_result_from_core(result)), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ManualCompactionFinished {
                                    result,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            send_agent_state(tab_id, session, &event_tx)?;
                        }
                        SessionSettingRequest::QueueInput(request) => {
                            let queue = session.queue_handle();
                            let event = queue_local_input(&queue, request).await;
                            track_successful_queue_input(&mut tracked_queue_inputs, &event);
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::QueueMode { mode, value } => {
                            let queue = session.queue_handle();
                            match mode {
                                QueueInputMode::Steer => queue.set_steering_mode(value),
                                QueueInputMode::FollowUp => queue.set_follow_up_mode(value),
                            }
                            let status = queue.status();
                            event_tx
                                .send((tab_id, UiEvent::QueueModesInfo {
                                    steering: Some(status.steering_mode),
                                    follow_up: Some(status.follow_up_mode),
                                    error: None,
                                    announce: true,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::ReloadResources { templates, skills } => {
                            let (changed, error) = match session.reload_prompt_resources(templates, skills) {
                                Ok(changed) => (changed, None),
                                Err(error) => (false, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ContextReloadFinished { changed, error }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::ReloadWorkspaceResources
                        | SessionSettingRequest::ImageAutoResize { .. }
                        | SessionSettingRequest::LoadScopedModels => {}
                        SessionSettingRequest::Transport(transport) => {
                            session.set_preferred_transport(transport);
                            event_tx
                                .send((tab_id, UiEvent::TransportFinished { transport }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::CompactionTriggerPercent(percent) => {
                            session.set_compaction_trigger_percent(percent);
                        }
                        SessionSettingRequest::InstallTelemetry(enabled) => {
                            session.set_install_telemetry(enabled);
                            event_tx
                                .send((tab_id, UiEvent::InstallTelemetryFinished { enabled }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::ScopedModels { models, .. } => {
                            session.set_scoped_models(models);
                        }
                        SessionSettingRequest::SubagentRoleModel { role, model } => {
                            session.set_user_subagent_role_model(&role, model.as_deref());
                        }
                    }
                    if start_goal {
                        Some(SessionRun::Goal)
                    } else {
                        queued_prompt.map(SessionRun::Prompt)
                    }
                } else {
                    setting_channel_open = false;
                    None
                }
            }
        };
        let Some(run) = run else {
            continue;
        };
        if *cancel_rx.borrow_and_update() == CancelCommand::Shutdown {
            return Ok(());
        }
        // The run borrows the session until it ends, so `/btw` asks with what the session holds
        // as the run starts.
        send_side_question_source(tab_id, session, &event_tx)?;
        // The first message of an unnamed session names it. The title is asked for beside the
        // turn, so the turn waits for nothing.
        if let SessionRun::Prompt(prompt) = &run
            && let Some(source) = session.session_title_source()
        {
            spawn_session_title(tab_id, source, prompt.text.clone(), event_tx.clone());
        }
        let sink_tx = event_tx.clone();
        let mut sink = move |event| {
            sink_tx
                .send((tab_id, UiEvent::Agent(event)))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
        };
        let cancellation = CancellationToken::new();
        let prompt_queue = session.queue_handle();
        let permission_control = session.begin_live_permissions();
        let goal_control = session.begin_live_goals();
        let is_automatic_run = matches!(run, SessionRun::Goal | SessionRun::Background(_));
        let mut prompt_future: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<()>> + Send + '_>,
        > = match run {
            SessionRun::Prompt(prompt) => Box::pin(async {
                session
                    .prompt_with_raw_images_with_cancel(
                        prompt.text,
                        prompt.images,
                        &cancellation,
                        &mut sink,
                    )
                    .await
            }),
            SessionRun::Goal => Box::pin(async {
                session
                    .continue_goal(&cancellation, &mut sink)
                    .await
                    .map(|_| ())
            }),
            SessionRun::Background(text) => Box::pin(async {
                session
                    .prompt_from_background(text, &cancellation, &mut sink)
                    .await
            }),
        };
        let mut queue_admissions = tokio::task::JoinSet::new();
        let mut user_cancelled = false;
        let result = loop {
            tokio::select! {
                result = &mut prompt_future => break Some(result),
                // The turn often waits on the very runs the sidebar shows.
                changed = runs.receiver.changed(), if runs.open && !runs.pending => {
                    runs.changed(changed);
                }
                () = tokio::time::sleep_until(runs.next_send), if runs.pending => {
                    runs.send(tab_id, &event_tx)?;
                }
                request = setting_rx.recv(), if setting_channel_open => {
                    match request {
                        Some(SessionSettingRequest::Goal(input)) => {
                            let event_tx = event_tx.clone();
                            let kind = GoalReplyKind::from_input(&input);
                            goal_control.submit(input, move |result| {
                                let event = kind.local(result);
                                event_tx.send((tab_id, event)).map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
                            });
                        }
                        Some(request @ SessionSettingRequest::NavigateTree { .. }) => {
                            deferred_settings.push_back(request);
                            user_cancelled = true;
                            cancellation.cancel();
                            break None;
                        }
                        Some(SessionSettingRequest::Undo(request)) if request.is_fresh_undo() => {
                            if let Some(prompt) = prompt_queue.take_undo_prompt() {
                                let state = prompt_queue.snapshot();
                                if let Some(remaining) = retain_queue_inputs_for_snapshot(
                                    &tracked_queue_inputs, &state.steering, &state.follow_up,
                                ) {
                                    tracked_queue_inputs = remaining;
                                }
                                event_tx.send((tab_id, UiEvent::UndoFinished {
                                    direction: request.direction,
                                    result: Ok(vanora_core::protocol::UndoReply::QueuedPrompt { prompt }),
                                })).map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            } else {
                                cancellation.cancel();
                                deferred_settings.push_back(SessionSettingRequest::Undo(request));
                            }
                        }
                        request => handle_live_setting(request, &permission_control, &mut deferred_settings, &mut setting_channel_open, tab_id, &event_tx)?,
                    }
                }
                Some(admission) = queue_admissions.join_next(), if !queue_admissions.is_empty() => {
                    let (admission_tab_id, event) = admission
                        .context("queued image admission task failed")?;
                    track_successful_queue_input(&mut tracked_queue_inputs, &event);
                    event_tx
                        .send((admission_tab_id, event))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                request = queue_rx.recv(), if queue_channel_open => {
                    if let Some(request) = request {
                        let queue = prompt_queue.clone();
                        queue_admissions.spawn(async move {
                            let event = queue_local_input(&queue, request).await;
                            (tab_id, event)
                        });
                    } else {
                        queue_channel_open = false;
                    }
                }
                request = dequeue_rx.recv(), if dequeue_channel_open => {
                    if request.is_some() {
                        let restore = clear_local_queue(
                            &prompt_queue,
                            &mut tracked_queue_inputs,
                            QueueRestoreReason::Dequeue,
                        );
                        event_tx
                            .send((tab_id, UiEvent::QueueDraftRestored(restore)))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    } else {
                        dequeue_channel_open = false;
                    }
                }
                command = cancel_rx.changed() => {
                    let command = if command.is_ok() {
                        *cancel_rx.borrow_and_update()
                    } else {
                        CancelCommand::Shutdown
                    };
                    match command {
                        CancelCommand::User => {
                            user_cancelled = true;
                            cancellation.cancel();
                            break None;
                        }
                        CancelCommand::Shutdown => {
                            cancellation.cancel();
                            // Let the agent observe cancellation and persist its aborted turn
                            // before the tab drops the session.
                            let _ = prompt_future.as_mut().await;
                            return Ok(());
                        }
                        CancelCommand::Idle => {}
                    }
                }
            }
        };
        while let Some(admission) = queue_admissions.join_next().await {
            let (admission_tab_id, event) =
                admission.context("queued image admission task failed")?;
            track_successful_queue_input(&mut tracked_queue_inputs, &event);
            event_tx
                .send((admission_tab_id, event))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
        }
        if user_cancelled {
            while let Ok(request) = queue_rx.try_recv() {
                let event = queue_local_input(&prompt_queue, request).await;
                track_successful_queue_input(&mut tracked_queue_inputs, &event);
                event_tx
                    .send((tab_id, event))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
        }
        let outcome = match result {
            Some(result) => PromptOutcome::Finished(result),
            None => {
                let _ = prompt_future.as_mut().await;
                PromptOutcome::Interrupted
            }
        };
        drop(prompt_future);
        drop(goal_control);
        session.finish_live_permissions();
        drop(sink);

        let queue_restore = if user_cancelled {
            let cleared = prompt_queue.clear_queue();
            Some(restore_queue_draft(
                &tracked_queue_inputs,
                &cleared.steering,
                &cleared.follow_up,
                QueueRestoreReason::Interrupted,
            ))
        } else {
            None
        };
        if !matches!(&outcome, PromptOutcome::Finished(Err(_))) {
            let snapshot = session.queue_handle().snapshot();
            if let Some(remaining) = retain_queue_inputs_for_snapshot(
                &tracked_queue_inputs,
                &snapshot.steering,
                &snapshot.follow_up,
            ) {
                tracked_queue_inputs = remaining;
            }
        }

        match outcome {
            PromptOutcome::Finished(Ok(())) => {
                let prompt_waiting = is_automatic_run
                    && deferred_settings
                        .iter()
                        .any(|request| matches!(request, SessionSettingRequest::Prompt(_)));
                if !prompt_waiting {
                    event_tx
                        .send((tab_id, UiEvent::PromptFinished { error: None }))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
            }
            PromptOutcome::Finished(Err(error)) => {
                let message = format!("{error:#}");
                let queue_snapshot = session.queue_handle().snapshot();
                let queued_to_preserve = retain_queue_inputs_for_snapshot(
                    &tracked_queue_inputs,
                    &queue_snapshot.steering,
                    &queue_snapshot.follow_up,
                );
                let mut uncertain_queue_inputs = Vec::new();
                let mut preserved_queue_inputs = Vec::new();
                let mut failed_queue_inputs = Vec::new();
                if let Some(queued_to_preserve) = queued_to_preserve {
                    let queue = session.queue_handle();
                    for request in queued_to_preserve {
                        let result = match request.mode {
                            QueueInputMode::Steer => {
                                queue
                                    .steer_with_raw_images(
                                        request.message.clone(),
                                        request.images.clone(),
                                    )
                                    .await
                            }
                            QueueInputMode::FollowUp => {
                                queue
                                    .follow_up_with_raw_images(
                                        request.message.clone(),
                                        request.images.clone(),
                                    )
                                    .await
                            }
                        };
                        if let Err(error) = result {
                            failed_queue_inputs.push((request, format!("{error:#}")));
                        } else {
                            preserved_queue_inputs.push(request);
                        }
                    }
                    tracked_queue_inputs = preserved_queue_inputs.clone();
                } else {
                    uncertain_queue_inputs = std::mem::take(&mut tracked_queue_inputs);
                }
                event_tx
                    .send((
                        tab_id,
                        UiEvent::PromptFinished {
                            error: Some(message),
                        },
                    ))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                for request in preserved_queue_inputs {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::QueueInputFinished {
                                request,
                                error: None,
                                uncertain: false,
                            },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                for request in uncertain_queue_inputs {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::QueueInputFinished {
                                request,
                                error: Some(
                                    "the failed turn's remaining queue could not be reconciled"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                for (request, error) in failed_queue_inputs {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::QueueInputFinished {
                                request,
                                error: Some(format!("could not preserve queued input: {error}")),
                                uncertain: false,
                            },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
            }
            PromptOutcome::Interrupted => {
                event_tx
                    .send((tab_id, UiEvent::Interrupted))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                if let Some(restore) = queue_restore
                    && (!restore.messages.is_empty() || !restore.images.is_empty())
                {
                    event_tx
                        .send((tab_id, UiEvent::QueueDraftRestored(restore)))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
            }
        }
        send_agent_state(tab_id, session, &event_tx)?;
    }
}

pub(crate) async fn queue_local_input(
    queue: &AgentQueueHandle,
    request: QueuedInputRequest,
) -> UiEvent {
    let result = match request.mode {
        QueueInputMode::Steer => queue
            .steer_with_raw_images(request.message.clone(), request.images.clone())
            .await
            .map(|_| ()),
        QueueInputMode::FollowUp => queue
            .follow_up_with_raw_images(request.message.clone(), request.images.clone())
            .await
            .map(|_| ()),
    };
    UiEvent::QueueInputFinished {
        request,
        error: result.err().map(|error| format!("{error:#}")),
        uncertain: false,
    }
}

pub(crate) fn track_successful_queue_input(tracked: &mut Vec<QueuedInputRequest>, event: &UiEvent) {
    if let UiEvent::QueueInputFinished {
        request,
        error: None,
        ..
    } = event
    {
        tracked.push(request.clone());
    }
}

pub(crate) fn retain_queue_inputs_for_snapshot(
    tracked: &[QueuedInputRequest],
    steering: &[String],
    follow_up: &[String],
) -> Option<Vec<QueuedInputRequest>> {
    fn retain_mode(
        tracked: &[QueuedInputRequest],
        mode: QueueInputMode,
        pending: &[String],
    ) -> Option<Vec<QueuedInputRequest>> {
        let inputs = tracked
            .iter()
            .filter(|request| request.mode == mode)
            .collect::<Vec<_>>();
        if pending.len() > inputs.len() {
            return None;
        }
        let suffix = &inputs[inputs.len().saturating_sub(pending.len())..];
        if suffix
            .iter()
            .zip(pending)
            .any(|(request, message)| request.message.as_str() != message.as_str())
        {
            return None;
        }
        Some(suffix.iter().map(|request| (**request).clone()).collect())
    }

    let mut retained = retain_mode(tracked, QueueInputMode::Steer, steering)?;
    retained.extend(retain_mode(tracked, QueueInputMode::FollowUp, follow_up)?);
    Some(retained)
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

pub(crate) fn clear_local_queue(
    queue: &AgentQueueHandle,
    tracked: &mut Vec<QueuedInputRequest>,
    reason: QueueRestoreReason,
) -> QueueDraftRestore {
    let cleared = queue.clear_queue();
    let restore = restore_queue_draft(tracked, &cleared.steering, &cleared.follow_up, reason);
    tracked.clear();
    restore
}

/// How long an automatic title may take before the session goes without one.
const SESSION_TITLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Asks the session's model for a title of `first_message` in a task of its own, names the
/// session with it, and tells the tab. A request that fails or takes too long leaves the session
/// as it was: the tab already reads the first message as its title.
fn spawn_session_title(
    tab_id: usize,
    source: vanora_core::runtime::SessionTitleSource,
    first_message: String,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    tokio::spawn(async move {
        let cancellation = CancellationToken::new();
        let Ok(Ok(Some(title))) = tokio::time::timeout(
            SESSION_TITLE_TIMEOUT,
            source.generate(&first_message, &cancellation),
        )
        .await
        else {
            cancellation.cancel();
            return;
        };
        let _ = source.apply(&title);
        let _ = event_tx.send((
            tab_id,
            UiEvent::SessionTitled(Arc::new(source.pending_usage(title))),
        ));
    });
}

/// Hands the tab what `/btw` asks with. A session that cannot build it (its tools failed to
/// load) leaves the tab's last one, or none, and `/btw` says so when asked.
pub(crate) fn send_side_question_source(
    tab_id: usize,
    session: &AgentSession,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<()> {
    if let Ok(source) = session.side_question_source() {
        event_tx
            .send((tab_id, UiEvent::SideQuestionSource(Arc::new(source))))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    }
    Ok(())
}

pub(crate) fn send_agent_state(
    tab_id: usize,
    session: &AgentSession,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<()> {
    event_tx
        .send((
            tab_id,
            UiEvent::AgentState {
                goal_and_todos: Some((session.goal_state().clone(), session.todo_state().clone())),
                plan_active: session.plan_state().is_active(),
                permission_preset: Some(session.permission_preset()),
                permission: Some(crate::permission_settings(session.permission_axes())),
            },
        ))
        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    if let Ok(model_info) = session.model_info() {
        event_tx
            .send((tab_id, UiEvent::ModelInfo(model_info)))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    }
    let stats = Some(session.session_stats());
    event_tx
        .send((tab_id, UiEvent::SessionStats(stats)))
        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    send_side_question_source(tab_id, session, event_tx)?;
    event_tx
        .send((
            tab_id,
            UiEvent::SideQuestionHistory {
                session: session.session_id().map(|id| id.to_string()),
                records: session.side_question_history(),
            },
        ))
        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    // The plan's quota shows as soon as the session opens rather than after the first message:
    // a provider that reads it from an endpoint of its own fetches it now, off the worker's loop.
    spawn_plan_quota_fetch(tab_id, session, event_tx);
    Ok(())
}

fn spawn_plan_quota_fetch(
    tab_id: usize,
    session: &AgentSession,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    if let Some(fetch) = session.plan_quota_fetch()
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        let event_tx = event_tx.clone();
        runtime.spawn(async move {
            if let Some(quota) = fetch.await {
                let _ = event_tx.send((tab_id, UiEvent::Agent(AgentEvent::PlanQuota { quota })));
            }
        });
    }
}
