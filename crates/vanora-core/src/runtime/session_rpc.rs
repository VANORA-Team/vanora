//! Shared session commands for the JSONL and WebSocket RPC frontends.

pub mod permissions;

use std::num::NonZeroUsize;

use crate::protocol::{
    GetEntriesResult, GetForkMessagesResult, GetHtmlPreviewResult, GetLastAssistantTextResult,
    GetMessagesResult, GetSessionStatsResult, GetTreeResult, MAX_RPC_TREE_JSON_DEPTH,
    MAX_SESSION_HISTORY_PAGE_ENTRIES, RpcCommand, RpcResponse, SessionStatsTokens,
    TARGET_SESSION_HISTORY_PAGE_BYTES,
};
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::runtime::pi_events::pi_usage;
use crate::runtime::{
    ProviderUsage, SessionReadHandle, SessionReadSnapshot, SessionTreeOrder, pi_iso_timestamp,
};

/// The state `get_state` reports to a client reading Pi's JSONL RPC, such
/// as `vanora --mode rpc`: Pi's fields with Vanora's additions.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PiSessionState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<Value>,
    pub thinking_level: crate::protocol::RpcThinkingLevel,
    pub is_streaming: bool,
    pub is_compacting: bool,
    pub steering_mode: crate::protocol::RpcQueueMode,
    pub follow_up_mode: crate::protocol::RpcQueueMode,
    /// An unsaved session has no identifier; Pi's field stays, as null.
    pub session_id: Option<String>,
    /// Absolute JSONL path of a saved session; omitted for an unsaved one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    pub auto_compaction_enabled: bool,
    pub message_count: usize,
    pub pending_message_count: usize,
    // Vanora's additions, which existing clients read.
    pub is_busy: bool,
    pub auto_retry_enabled: bool,
    #[serde(default)]
    pub ultracode_enabled: bool,
    pub auto_resize_images: bool,
    pub goal: Value,
    pub todos: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_preset: Option<crate::protocol::PermissionPreset>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission: Option<crate::protocol::PermissionSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_capabilities: Option<Value>,
}

/// The thinking level Pi reports for `selection`: an unspecified one is the
/// default medium level when `model` supports reasoning, and off otherwise.
pub fn pi_thinking_level(
    selection: crate::runtime::ThinkingSelection,
    model: Option<&Value>,
) -> crate::protocol::RpcThinkingLevel {
    use crate::protocol::RpcThinkingLevel;
    use crate::runtime::{ThinkingLevel, ThinkingSelection};
    match selection {
        ThinkingSelection::Unspecified => {
            if model
                .and_then(|model| model.get("reasoning"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                RpcThinkingLevel::Medium
            } else {
                RpcThinkingLevel::Off
            }
        }
        ThinkingSelection::Off => RpcThinkingLevel::Off,
        ThinkingSelection::Level(ThinkingLevel::Minimal) => RpcThinkingLevel::Minimal,
        ThinkingSelection::Level(ThinkingLevel::Low) => RpcThinkingLevel::Low,
        ThinkingSelection::Level(ThinkingLevel::Medium) => RpcThinkingLevel::Medium,
        ThinkingSelection::Level(ThinkingLevel::High) => RpcThinkingLevel::High,
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => RpcThinkingLevel::Xhigh,
        ThinkingSelection::Level(ThinkingLevel::Max) => RpcThinkingLevel::Max,
        ThinkingSelection::Level(ThinkingLevel::Persistent) => RpcThinkingLevel::Persistent,
    }
}

/// The wire representation of messages, entries, and absent fields on each transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionHistoryFormat {
    PiJsonl,
    VanoraWebSocket,
}

impl SessionHistoryFormat {
    /// Encode one owned session entry for this transport.
    pub fn encode_entry(self, entry: Value) -> Value {
        match self {
            Self::PiJsonl => pi_session_entry(&entry),
            Self::VanoraWebSocket => vanora_websocket_entry(entry),
        }
    }

    fn encode_tree_entry(self, entry: &Value) -> Value {
        match self {
            Self::PiJsonl => pi_session_entry(entry),
            Self::VanoraWebSocket => vanora_websocket_entry(entry.clone()),
        }
    }

    fn reader(self, reader: Option<&SessionReadHandle>) -> Result<&SessionReadHandle> {
        reader.ok_or_else(|| {
            anyhow::anyhow!(match self {
                Self::PiJsonl => "session history is unavailable",
                Self::VanoraWebSocket => "session history requires a persistent session",
            })
        })
    }
}

/// Public model metadata for a remote catalog and shared model scope reads.
pub fn public_model_info(mut model: Value) -> Value {
    const PUBLIC_FIELDS: &[&str] = &[
        "provider",
        "id",
        "name",
        "api",
        "modelSpeed",
        "supportsFast",
        "supportsPersistent",
        "fastDescription",
        "reasoning",
        "thinkingLevelMap",
        "input",
        "contextWindow",
        "maxTokens",
        "cost",
        "promptCache",
        "inputLimits",
    ];
    let Some(object) = model.as_object_mut() else {
        return Value::Null;
    };
    object.retain(|field, _| PUBLIC_FIELDS.contains(&field.as_str()));
    model
}

/// Resolve the catalog for each read, including while a turn owns the session.
pub async fn model_catalog_response(
    command: &RpcCommand,
    scope: &[crate::protocol::RpcScopedModel],
    catalog: &crate::runtime::SessionModelCatalog,
    format: SessionHistoryFormat,
) -> Option<RpcResponse> {
    let (id, name, scoped) = match command {
        RpcCommand::GetAvailableThinkingLevels { id } => {
            return Some(RpcResponse::success(
                id.clone(),
                "get_available_thinking_levels",
                Some(json!({"levels":catalog.thinking_levels()})),
            ));
        }
        RpcCommand::GetScopedModels { id } => {
            (id.clone(), crate::protocol::COMMAND_GET_SCOPED_MODELS, true)
        }
        RpcCommand::GetAvailableModels { id } => (id.clone(), "get_available_models", false),
        _ => return None,
    };
    let mut available = match catalog.available_models().await {
        Ok(models) => models,
        Err(error) => return Some(RpcResponse::failure(id, name, format!("{error:#}"))),
    };
    if scoped || format == SessionHistoryFormat::VanoraWebSocket {
        available = available.into_iter().map(public_model_info).collect();
    }
    let data = if scoped {
        json!({"models": scope, "available": available})
    } else {
        json!({"models": available})
    };
    Some(RpcResponse::success(id, name, Some(data)))
}

/// Validate and apply an ordered scope against the current session catalog.
/// Persisting the default must succeed before the active scope changes.
pub async fn replace_session_model_scope(
    session: &mut crate::runtime::AgentSession,
    models: &[crate::protocol::RpcScopedModel],
    save_default: bool,
    defaults: Option<&std::sync::Arc<crate::runtime::ScopedModelDefaults>>,
) -> Result<bool> {
    use std::collections::HashSet;
    anyhow::ensure!(models.len() <= 4_096, "model scope exceeds 4096 entries");
    if !models.is_empty() {
        let available = session.available_models().await?;
        let identities = available
            .iter()
            .filter_map(|model| Some((model["provider"].as_str()?, model["id"].as_str()?)))
            .collect::<HashSet<_>>();
        let mut seen = HashSet::new();
        for model in models {
            let key = (model.provider.as_str(), model.model_id.as_str());
            anyhow::ensure!(
                identities.contains(&key),
                "model is unavailable on this session's Core"
            );
            anyhow::ensure!(seen.insert(key), "model scope contains a duplicate model");
        }
    }

    let scope = models.iter().cloned().map(Into::into).collect::<Vec<_>>();
    if save_default {
        let defaults = defaults
            .cloned()
            .context("host model defaults are unavailable")?;
        let saved_scope = scope.clone();
        tokio::task::spawn_blocking(move || defaults.save(&saved_scope)).await??;
    }
    let changed = session.scoped_models() != scope;
    if changed {
        session.set_scoped_models(scope);
    }
    Ok(changed)
}

/// Build the event shared by JSONL and WebSocket scope observers.
pub fn model_scope_changed_event(models: &[crate::protocol::RpcScopedModel]) -> Value {
    json!({
        "type": crate::protocol::EVENT_SCOPED_MODELS_CHANGED,
        "models": models,
    })
}

/// Run a session tree mutation through the shared runtime. `cancellation`
/// stops a navigation that is still summarizing the abandoned branch.
pub async fn session_tree_mutation_response(
    command: &RpcCommand,
    session: &mut crate::runtime::AgentSession,
    cancellation: &crate::runtime::CancellationToken,
) -> Option<RpcResponse> {
    let result = match command {
        RpcCommand::SetEntryLabel {
            entry_id, label, ..
        } => entry_id
            .parse()
            .context("invalid session entry ID")
            .and_then(|id| session.set_entry_label_with_result(id, label.clone()))
            .and_then(|result| Ok(serde_json::to_value(result)?)),
        RpcCommand::NavigateTree {
            entry_id, options, ..
        } => match entry_id.parse().context("invalid session entry ID") {
            Ok(id) => session
                .navigate_tree_with_cancel(id, options.clone(), cancellation)
                .await
                .and_then(|result| {
                    Ok(serde_json::to_value(crate::protocol::NavigateTreeReply {
                        changed: result.changed,
                        editor_text: result.editor_text,
                    })?)
                }),
            Err(error) => Err(error),
        },
        RpcCommand::Checkpoint { options, .. } => session
            .checkpoint(options.clone())
            .await
            .and_then(|reply| Ok(serde_json::to_value(reply)?)),
        _ => return None,
    };
    let id = command.id().map(str::to_owned);
    let name = command.command_name();
    Some(match result {
        Ok(data) => RpcResponse::success(id, name, Some(data)),
        Err(error) => RpcResponse::failure(id, name, format!("{error:#}")),
    })
}

/// Whether a request needs access to the idle agent's team or workflow state.
pub fn is_session_runtime_request(command: &RpcCommand) -> bool {
    matches!(
        command,
        RpcCommand::GetTeam { .. }
            | RpcCommand::GetWorkflows { .. }
            | RpcCommand::GetProcesses { .. }
            | RpcCommand::GetSubagents { .. }
            | RpcCommand::SendTeamMessage { .. }
            // A preference change applies from the next turn, like it did
            // when a terminal ran the session itself.
            | RpcCommand::SetSubagentRoleModel { .. }
            | RpcCommand::SetTransport { .. }
            | RpcCommand::SetInstallTelemetry { .. }
            | RpcCommand::SetCompactionTrigger { .. }
    )
}

/// Whether a request watches or manages the agents and background tasks a
/// session orchestrates: it steers, stops or reads the history of a subagent
/// run, lists or stops workflow runs and background shell processes, or reads
/// the team. A Core answers these from the session's registries at once,
/// without waiting for the session's turn to end.
pub fn is_subagent_control_request(command: &RpcCommand) -> bool {
    matches!(
        command,
        RpcCommand::SendSubagentMessage { .. }
            | RpcCommand::StopSubagent { .. }
            | RpcCommand::GetSubagentHistory { .. }
            | RpcCommand::GetWorkflows { .. }
            | RpcCommand::StopWorkflow { .. }
            | RpcCommand::GetProcesses { .. }
            | RpcCommand::StopProcess { .. }
            | RpcCommand::GetTeam { .. }
            | RpcCommand::JoinTeam { .. }
            | RpcCommand::LeaveTeam { .. }
            | RpcCommand::GetTeamSession { .. }
    )
}

/// Answer a request [`is_subagent_control_request`] accepts through the
/// session's registries.
pub fn subagent_control_response(
    command: &RpcCommand,
    control: &crate::runtime::SubagentControl,
) -> Option<RpcResponse> {
    use crate::runtime::subagent_runtime::BackgroundSubagentMessageOutcome as Outcome;
    let read: Option<Result<Value>> = match command {
        RpcCommand::GetSubagentHistory {
            task_id,
            step,
            after,
            ..
        } => Some(
            control
                .history(task_id, *step, *after)
                .and_then(|page| Ok(serde_json::to_value(page)?)),
        ),
        RpcCommand::GetWorkflows { .. } => {
            Some(serde_json::to_value(control.workflow_runs()).map_err(anyhow::Error::from))
        }
        RpcCommand::GetProcesses { .. } => {
            Some(serde_json::to_value(control.background_processes()).map_err(anyhow::Error::from))
        }
        RpcCommand::GetTeam { .. } => Some(
            control
                .team_snapshot()
                .and_then(|team| Ok(serde_json::to_value(team)?)),
        ),
        // Joining and leaving answer with the team as the session now reads it.
        RpcCommand::JoinTeam { team, .. } => Some(
            control
                .join_team(team.as_deref())
                .and_then(|_| control.team_snapshot())
                .and_then(|team| Ok(serde_json::to_value(team)?)),
        ),
        RpcCommand::LeaveTeam { .. } => Some(
            control
                .leave_team()
                .and_then(|_| control.team_snapshot())
                .and_then(|team| Ok(serde_json::to_value(team)?)),
        ),
        RpcCommand::GetTeamSession { session, known, .. } => Some(
            control
                .team_history(session, *known)
                .and_then(|history| Ok(serde_json::to_value(history)?)),
        ),
        _ => None,
    };
    if let Some(read) = read {
        let id = command.id().map(str::to_owned);
        let name = command.command_name();
        return Some(match read {
            Ok(value) => RpcResponse::success(id, name, Some(value)),
            Err(error) => RpcResponse::failure(id, name, format!("{error:#}")),
        });
    }
    let result = match command {
        RpcCommand::SendSubagentMessage {
            task_id,
            message,
            mode,
            ..
        } => {
            let behavior = match mode.unwrap_or_default() {
                crate::protocol::SubagentMessageMode::Steer => {
                    crate::runtime::PromptBehavior::Steer
                }
                crate::protocol::SubagentMessageMode::FollowUp => {
                    crate::runtime::PromptBehavior::FollowUp
                }
            };
            control
                .message(task_id, message.as_str(), behavior)
                .map(|outcome| match outcome {
                    Outcome::Accepted => "Subagent message queued.".to_owned(),
                    Outcome::NotRunning(status) => {
                        format!("Subagent run is {}.", status.as_str())
                    }
                    Outcome::Interrupted => "Subagent run was interrupted.".to_owned(),
                })
        }
        RpcCommand::StopSubagent { task_id, .. } => {
            control.stop(task_id).map(|snapshot| match snapshot.status {
                crate::runtime::BackgroundSubagentStatus::Cancelling => {
                    "Stopping subagent run.".to_owned()
                }
                status => format!("Subagent run is {}.", status.as_str()),
            })
        }
        RpcCommand::StopWorkflow { run_id, .. } => control.stop_workflow(run_id).map(|stopping| {
            if stopping {
                "Stopping workflow run.".to_owned()
            } else {
                "Workflow run has already finished.".to_owned()
            }
        }),
        RpcCommand::StopProcess { session_id, .. } => {
            control.stop_process(session_id).map(|stopping| {
                if stopping {
                    "Stopping background process.".to_owned()
                } else {
                    "Background process has already exited.".to_owned()
                }
            })
        }
        _ => return None,
    };
    let id = command.id().map(str::to_owned);
    let name = command.command_name();
    Some(match result {
        Ok(message) => RpcResponse::success(
            id,
            name,
            Some(json!(crate::protocol::SessionMessageReply { message })),
        ),
        Err(error) => RpcResponse::failure(id, name, format!("{error:#}")),
    })
}

/// Reload a session's catalogs and return the same command metadata as
/// `get_commands` for the requesting frontend.
pub async fn reload_workspace_response(
    session: &mut crate::runtime::AgentSession,
    id: Option<String>,
    include_host_paths: bool,
) -> RpcResponse {
    use crate::protocol::{COMMAND_RELOAD_WORKSPACE_RESOURCES, ReloadWorkspaceResourcesResult};

    match session.reload_workspace_resources().await {
        Ok(context_changed) => {
            let result = ReloadWorkspaceResourcesResult {
                context_changed,
                command_catalog: session
                    .queue_handle()
                    .prompt_command_metadata(include_host_paths),
            };
            RpcResponse::success(id, COMMAND_RELOAD_WORKSPACE_RESOURCES, Some(json!(result)))
        }
        Err(error) => {
            RpcResponse::failure(id, COMMAND_RELOAD_WORKSPACE_RESOURCES, format!("{error:#}"))
        }
    }
}

/// Read a runtime view or deliver a message through the connected Core.
pub fn session_runtime_response(
    command: &RpcCommand,
    session: &crate::runtime::AgentSession,
) -> Option<RpcResponse> {
    let result = match command {
        RpcCommand::GetTeam { .. } => {
            serde_json::to_value(session.team_snapshot()).map_err(anyhow::Error::from)
        }
        RpcCommand::GetWorkflows { .. } => {
            serde_json::to_value(session.workflow_runs()).map_err(anyhow::Error::from)
        }
        RpcCommand::GetProcesses { .. } => {
            serde_json::to_value(session.background_processes()).map_err(anyhow::Error::from)
        }
        RpcCommand::GetSubagents { .. } => session
            .subagent_catalog()
            .and_then(|catalog| serde_json::to_value(catalog).map_err(anyhow::Error::from)),
        RpcCommand::SendTeamMessage {
            session: target,
            message,
            mode,
            ..
        } => session
            .team_message_receipt(target, message, mode)
            .and_then(|message| {
                Ok(serde_json::to_value(
                    crate::protocol::SessionMessageReply { message },
                )?)
            }),
        RpcCommand::SendSubagentMessage { .. }
        | RpcCommand::StopSubagent { .. }
        | RpcCommand::StopWorkflow { .. }
        | RpcCommand::StopProcess { .. }
        | RpcCommand::GetSubagentHistory { .. }
        | RpcCommand::JoinTeam { .. }
        | RpcCommand::LeaveTeam { .. }
        | RpcCommand::GetTeamSession { .. } => {
            return subagent_control_response(command, &session.subagent_control());
        }
        _ => return None,
    };
    let id = command.id().map(str::to_owned);
    let name = command.command_name();
    Some(match result {
        Ok(data) => RpcResponse::success(id, name, Some(data)),
        Err(error) => RpcResponse::failure(id, name, format!("{error:#}")),
    })
}

/// Apply a preference the user changed in a client to this session.
///
/// Clients save the preference themselves; this makes the live session use it
/// from its next provider request, as a session the client ran itself would.
/// Frontends hold these commands while a turn runs.
pub fn session_preference_response(
    command: &RpcCommand,
    session: &mut crate::runtime::AgentSession,
) -> Option<RpcResponse> {
    match command {
        RpcCommand::SetSubagentRoleModel { role, model, .. } => {
            session.set_user_subagent_role_model(role, model.as_deref());
        }
        RpcCommand::SetTransport { transport, .. } => {
            use crate::protocol::RpcTransport;
            use crate::runtime::provider::request::PreferredTransport;
            session.set_preferred_transport(match transport {
                RpcTransport::Sse => PreferredTransport::Sse,
                RpcTransport::Websocket => PreferredTransport::Websocket,
                RpcTransport::WebsocketCached => PreferredTransport::WebsocketCached,
                RpcTransport::Auto => PreferredTransport::Auto,
            });
        }
        RpcCommand::SetInstallTelemetry { enabled, .. } => {
            session.set_install_telemetry(*enabled);
        }
        RpcCommand::SetCompactionTrigger { percent, .. } => {
            if percent.is_some_and(|value| !(1..=100).contains(&value)) {
                return Some(RpcResponse::failure(
                    command.id().map(str::to_owned),
                    command.command_name(),
                    "the compaction threshold must be a percentage from 1 to 100",
                ));
            }
            session.set_compaction_trigger_percent(*percent);
        }
        _ => return None,
    }
    Some(RpcResponse::success(
        command.id().map(str::to_owned),
        command.command_name(),
        None,
    ))
}

/// Whether a command changes a user preference for one session; see
/// [`session_preference_response`].
pub fn is_session_preference_request(command: &RpcCommand) -> bool {
    matches!(
        command,
        RpcCommand::SetSubagentRoleModel { .. }
            | RpcCommand::SetTransport { .. }
            | RpcCommand::SetInstallTelemetry { .. }
            | RpcCommand::SetCompactionTrigger { .. }
    )
}

/// Publish the effect of a committed tree mutation to other session observers.
pub fn session_tree_change_event(response: &RpcResponse) -> Option<Value> {
    let data = response.data.as_ref().filter(|_| response.success)?;
    match response.command.as_str() {
        crate::protocol::COMMAND_SET_ENTRY_LABEL => Some(json!({
            "type": crate::protocol::EVENT_SESSION_ENTRY_LABEL_CHANGED,
            "entryLabel": data,
        })),
        crate::protocol::COMMAND_NAVIGATE_TREE if data["changed"] == true => Some(json!({
            "type": crate::protocol::EVENT_SESSION_HISTORY_CHANGED,
        })),
        // A restore that applied rewrote the active branch. The conflict,
        // confirmation and unavailable outcomes left it as it was.
        crate::protocol::COMMAND_CHECKPOINT if data["status"] == "applied" => Some(json!({
            "type": crate::protocol::EVENT_SESSION_HISTORY_CHANGED,
        })),
        _ => None,
    }
}

/// Answer history queries that use the same session projection on both transports.
pub fn session_history_response(
    command: &RpcCommand,
    reader: Option<&SessionReadHandle>,
    context_usage: Option<Value>,
    format: SessionHistoryFormat,
) -> Option<RpcResponse> {
    let result = match command {
        RpcCommand::GetMessages { limit, .. } => format
            .reader(reader)
            .and_then(|reader| messages(reader, *limit, format)),
        RpcCommand::GetForkMessages {
            active_branch_only,
            include_images,
            ..
        } => format.reader(reader).and_then(|reader| {
            let messages = reader
                .load_fork_message_choices(*active_branch_only, include_images.unwrap_or(true))?;
            Ok(serde_json::to_value(GetForkMessagesResult { messages })?)
        }),
        RpcCommand::GetEntries { since, .. } => format.reader(reader).and_then(|reader| {
            let snapshot = reader.load_state_with_entries()?;
            let leaf_id = snapshot.active_leaf.clone();
            let entries = snapshot
                .into_entries_since(since.as_deref())?
                .into_iter()
                .map(|entry| format.encode_entry(entry))
                .collect::<Vec<_>>();
            if format == SessionHistoryFormat::PiJsonl {
                Ok(json!({ "entries": entries, "leafId": leaf_id }))
            } else {
                Ok(serde_json::to_value(GetEntriesResult { entries, leaf_id })?)
            }
        }),
        RpcCommand::GetTree { .. } => format.reader(reader).and_then(|reader| {
            let snapshot = reader.load_flat()?;
            let tree = snapshot.nested_tree(
                SessionTreeOrder::Timestamp,
                MAX_RPC_TREE_JSON_DEPTH,
                |entry| format.encode_tree_entry(entry),
            )?;
            let leaf_id = snapshot.active_leaf;
            if format == SessionHistoryFormat::PiJsonl {
                Ok(json!({ "tree": tree, "leafId": leaf_id }))
            } else {
                Ok(serde_json::to_value(GetTreeResult { tree, leaf_id })?)
            }
        }),
        RpcCommand::GetHtmlPreview { preview_id, .. } => format.reader(reader).and_then(|reader| {
            let html = reader.html_preview(preview_id)?;
            Ok(serde_json::to_value(GetHtmlPreviewResult {
                preview_id: preview_id.clone(),
                html,
            })?)
        }),
        RpcCommand::GetLastAssistantText { .. } => format.reader(reader).and_then(|reader| {
            Ok(serde_json::to_value(GetLastAssistantTextResult {
                text: reader.load_last_assistant_text()?,
            })?)
        }),
        RpcCommand::GetSessionStats { .. } => format
            .reader(reader)
            .and_then(|reader| stats(reader, context_usage, format)),
        _ => return None,
    };
    let id = command.id().map(str::to_owned);
    let name = command.command_name();
    Some(match result {
        Ok(data) => RpcResponse::success(id, name, Some(data)),
        Err(error) => RpcResponse::failure(id, name, format!("{error:#}")),
    })
}

fn messages(
    reader: &SessionReadHandle,
    limit: Option<usize>,
    format: SessionHistoryFormat,
) -> Result<Value> {
    let (messages, older_before) = match limit {
        Some(limit) => {
            let limit = NonZeroUsize::new(limit)
                .filter(|limit| limit.get() <= MAX_SESSION_HISTORY_PAGE_ENTRIES)
                .with_context(|| {
                    format!(
                        "get_messages limit must be between 1 and {MAX_SESSION_HISTORY_PAGE_ENTRIES}"
                    )
                })?;
            let (snapshot, older_before) =
                reader.load_recent_active(limit, TARGET_SESSION_HISTORY_PAGE_BYTES)?;
            (snapshot.messages, older_before.map(|id| id.to_string()))
        }
        None => (reader.load_flat()?.messages, None),
    };
    let messages = match format {
        SessionHistoryFormat::PiJsonl => pi_agent_messages(messages)?,
        SessionHistoryFormat::VanoraWebSocket => messages,
    };
    Ok(serde_json::to_value(GetMessagesResult {
        messages,
        older_before,
    })?)
}

fn stats(
    reader: &SessionReadHandle,
    context_usage: Option<Value>,
    format: SessionHistoryFormat,
) -> Result<Value> {
    let stats = reader.load_stats()?;
    let cache_read_known = stats.cache_read_known();
    let cache_write_known = stats.cache_write_known();
    let result = GetSessionStatsResult {
        session_file: stats.session_file,
        session_id: stats.session_id,
        user_messages: stats.user_messages,
        assistant_messages: stats.assistant_messages,
        tool_calls: stats.tool_calls,
        tool_results: stats.tool_results,
        total_messages: stats.total_messages,
        tokens: SessionStatsTokens {
            input: stats.tokens.input,
            output: stats.tokens.output,
            cache_read: stats.tokens.cache_read,
            cache_write: stats.tokens.cache_write,
            cache_read_known,
            cache_write_known,
            total: stats.tokens.total,
        },
        cost: stats.cost,
        cost_by_model: stats.cost_by_model,
        cache_by_model: stats.cache_by_model,
        cache_by_source: stats.cache_by_source,
        context_usage: context_usage.or(stats.context_usage),
    };
    let mut data = serde_json::to_value(result)?;
    if format == SessionHistoryFormat::PiJsonl {
        let fields = data
            .as_object_mut()
            .context("session stats result must be a JSON object")?;
        for key in ["sessionFile", "contextUsage"] {
            if fields.get(key).is_some_and(Value::is_null) {
                fields.remove(key);
            }
        }
    }
    Ok(data)
}

/// Retain the Vanora record envelope while exposing Pi's projected fields
/// for compatible entries.
fn vanora_websocket_entry(mut entry: Value) -> Value {
    // A new host can accept an explicit retry even for a pre-upgrade session.
    if entry["kind"] == "message"
        && entry["data"]["type"] == "assistant"
        && entry["data"]["payload"]["stop_reason"] == "error"
    {
        entry["canRetry"] = Value::Bool(true);
    }
    // Only label, branch-summary, and compaction entries have Pi fields, and
    // every check happens before the entry is changed.
    let Some((entry_type, fields)) = SessionReadSnapshot::pi_entry_fields(&entry) else {
        return entry;
    };
    let Some(timestamp) = entry
        .get("created_at_ms")
        .and_then(serde_json::Value::as_u64)
        .and_then(pi_iso_timestamp)
    else {
        return entry;
    };
    let parent_id = entry
        .get("parent_id")
        .filter(|parent| !parent.is_null())
        .cloned();
    if let Some(object) = entry.as_object_mut() {
        object.insert("type".to_owned(), json!(entry_type));
        if let Some(parent_id) = parent_id {
            object.insert("parentId".to_owned(), parent_id);
        }
        object.insert("timestamp".to_owned(), json!(timestamp));
        for (key, value) in fields {
            object.insert(key.to_owned(), value);
        }
    }
    entry
}

/// Translate the Vanora entries that have a lossless Pi session-entry shape.
/// Other entries are returned in their original Vanora storage shape so their
/// kind and payload remain explicit instead of being mislabeled as Pi entries.
fn pi_session_entry(entry: &serde_json::Value) -> serde_json::Value {
    let Some(id) = entry.get("id").and_then(serde_json::Value::as_str) else {
        return entry.clone();
    };
    let Some(parent_id) = entry.get("parent_id") else {
        return entry.clone();
    };
    if !parent_id.is_null() && parent_id.as_str().is_none() {
        return entry.clone();
    }
    let Some(created_at_ms) = entry
        .get("created_at_ms")
        .and_then(serde_json::Value::as_u64)
    else {
        return entry.clone();
    };
    let Some(timestamp) = pi_iso_timestamp(created_at_ms) else {
        return entry.clone();
    };
    let Some(kind) = entry.get("kind").and_then(serde_json::Value::as_str) else {
        return entry.clone();
    };
    let Some(data) = entry.get("data") else {
        return entry.clone();
    };

    let base = || {
        json!({
            "id": id,
            "parentId": parent_id,
            "timestamp": timestamp,
        })
    };
    match kind {
        "message" => {
            let Some(message) = pi_session_message(data, created_at_ms) else {
                return entry.clone();
            };
            let mut mapped = base();
            mapped["type"] = json!("message");
            mapped["message"] = message;
            mapped
        }
        "thinking_level_change" => {
            let Some(thinking_level) = data.get("thinkingLevel").and_then(|v| v.as_str()) else {
                return entry.clone();
            };
            let mut mapped = base();
            mapped["type"] = json!("thinking_level_change");
            mapped["thinkingLevel"] = json!(thinking_level);
            mapped
        }
        "model_change" => {
            let Some(provider) = data.get("provider").and_then(|v| v.as_str()) else {
                return entry.clone();
            };
            let Some(model_id) = data.get("modelId").and_then(|v| v.as_str()) else {
                return entry.clone();
            };
            let mut mapped = base();
            mapped["type"] = json!("model_change");
            mapped["provider"] = json!(provider);
            mapped["modelId"] = json!(model_id);
            mapped
        }
        // The server adds the same Pi fields to its Vanora-shaped entries;
        // only the envelope around them differs.
        "custom_message" | "label" | "branch_summary" | "compaction" => {
            let Some((entry_type, fields)) = SessionReadSnapshot::pi_entry_fields(entry) else {
                return entry.clone();
            };
            let mut mapped = base();
            mapped["type"] = json!(entry_type);
            for (key, value) in fields {
                mapped[key] = value;
            }
            mapped
        }
        _ => entry.clone(),
    }
}

/// Map Vanora's stored conversation envelope to Pi's AgentMessage.
///
/// Newer transcripts carry a Pi replay record for assistant and tool-result
/// messages. Older records fall back to the legacy projections so RPC clients
/// still receive a valid message shape instead of the internal envelope.
fn pi_session_message(data: &serde_json::Value, timestamp: u64) -> Option<serde_json::Value> {
    let kind = data.get("type")?.as_str()?;
    let payload = data.get("payload")?;
    match kind {
        "notification" => {
            let message = crate::runtime::model::Message::deserialize(data).ok()?;
            message.pi_event_value(timestamp).ok()
        }
        "user" => Some(json!({
            "role": "user",
            "content": payload.as_str()?,
            "timestamp": timestamp,
        })),
        "user_at" => {
            let payload = payload.as_object()?;
            let mut message = json!({
                "role": "user",
                "content": payload.get("text")?.as_str()?,
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            });
            if let Some(author) = payload.get("author")
                && !author.is_null()
            {
                message["author"] = author.clone();
            }
            if let Some(room_class) = payload
                .get("roomClass")
                .or_else(|| payload.get("room_class"))
                && !room_class.is_null()
            {
                message["roomClass"] = room_class.clone();
            }
            Some(message)
        }
        "user_with_images" => {
            let payload = payload.as_object()?;
            let text = payload.get("text")?.as_str()?;
            let images = payload.get("images")?.as_array()?;
            let text_block_count = if text.is_empty() { 0 } else { 1 };
            let mut content = Vec::with_capacity(images.len() + text_block_count);
            if !text.is_empty() {
                content.push(json!({ "type": "text", "text": text }));
            }
            for image in images {
                if image.get("type").and_then(serde_json::Value::as_str) != Some("image") {
                    return None;
                }
                let mime_type = image
                    .get("mimeType")
                    .or_else(|| image.get("mime_type"))?
                    .as_str()?;
                content.push(json!({
                    "type": "image",
                    "data": image.get("data")?.as_str()?,
                    "mimeType": mime_type,
                }));
            }
            let mut message = json!({
                "role": "user",
                "content": content,
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            });
            if let Some(author) = payload.get("author")
                && !author.is_null()
            {
                message["author"] = author.clone();
            }
            if let Some(room_class) = payload
                .get("roomClass")
                .or_else(|| payload.get("room_class"))
                && !room_class.is_null()
            {
                message["roomClass"] = room_class.clone();
            }
            Some(message)
        }
        "assistant" => {
            if let Some(replay) = payload.get("replay") {
                return pi_message_with_role(replay, "assistant");
            }
            let mut message = json!({
                "role": "assistant",
                "content": [],
                "api": "",
                "provider": "",
                "model": "",
                "usage": pi_usage(&ProviderUsage::default()),
                "stopReason": "stop",
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            });
            let content = message.get_mut("content")?.as_array_mut()?;
            if let Some(text) = payload.get("text").and_then(serde_json::Value::as_str)
                && !text.is_empty()
            {
                content.push(json!({"type": "text", "text": text}));
            }
            if let Some(tool_calls) = payload
                .get("tool_calls")
                .and_then(serde_json::Value::as_array)
            {
                for call in tool_calls {
                    content.push(json!({
                        "type": "toolCall",
                        "id": call.get("id")?.as_str()?,
                        "name": call.get("name")?.as_str()?,
                        "arguments": call.get("input").cloned().unwrap_or_else(|| json!({})),
                    }));
                }
            }
            if let Some(stop_reason) = payload
                .get("stop_reason")
                .and_then(serde_json::Value::as_str)
            {
                message["stopReason"] = json!(pi_stop_reason(stop_reason));
            }
            if let Some(response_id) = payload
                .get("response_id")
                .and_then(serde_json::Value::as_str)
            {
                message["responseId"] = json!(response_id);
            }
            if let Some(usage) = payload.get("usage")
                && let Ok(usage) = serde_json::from_value::<ProviderUsage>(usage.clone())
            {
                message["usage"] = pi_usage(&usage);
            }
            Some(message)
        }
        "branch_summary" => {
            let from_id = payload.get("fromId")?.as_str()?;
            let summary = payload.get("summary")?.as_str()?;
            Some(json!({
                "role": "branchSummary",
                "summary": summary,
                "fromId": from_id,
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            }))
        }
        "tool_result" => {
            if let Some(replay) = payload.get("replay") {
                return pi_message_with_role(replay, "toolResult");
            }
            Some(json!({
                "role": "toolResult",
                "toolCallId": payload.get("id")?.as_str()?,
                "toolName": payload
                    .get("tool_name")
                    .or_else(|| payload.get("toolName"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
                "content": [{
                    "type": "text",
                    "text": payload.get("content")?.as_str()?,
                }],
                "isError": payload
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            }))
        }
        _ => None,
    }
}

fn pi_stop_reason(reason: &str) -> &str {
    match reason {
        "tool_use" => "toolUse",
        "pending" | "stop" | "length" | "toolUse" | "error" | "aborted" | "deferred" => reason,
        _ => reason,
    }
}

/// Translate every internal message from `get_messages` into Pi's AgentMessage
/// wire shape. A malformed internal envelope is reported instead of leaking it.
pub(crate) fn pi_agent_messages(
    messages: Vec<serde_json::Value>,
) -> Result<Vec<serde_json::Value>> {
    messages
        .into_iter()
        // Runtime instructions such as a goal continuation are model context,
        // not conversation. The event stream leaves them out as well.
        .filter(|message| message["type"] != "developer")
        .map(|message| {
            if message.get("role").is_some() {
                return Ok(message);
            }
            let kind = message
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            pi_session_message(&message, 0)
                .with_context(|| format!("decode persisted {kind} message for RPC output"))
        })
        .collect()
}

fn pi_message_with_role(message: &serde_json::Value, role: &str) -> Option<serde_json::Value> {
    let mut message = message.as_object()?.clone();
    message.insert("role".to_owned(), json!(role));
    Some(serde_json::Value::Object(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::session_read::SessionReadSource;
    use crate::runtime::storage::transcript::SessionEntry;
    use crate::runtime::{EntryId, SessionId, SessionMetadata, SessionSnapshot};
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_subagent_history_read_answers_with_a_page_from_the_run_registry() {
        use crate::runtime::subagent_runtime::{
            BackgroundSubagentKind, BackgroundSubagentManager, BackgroundSubagentStart,
            BackgroundSubagentTaskSpec,
        };
        let manager = BackgroundSubagentManager::new();
        let control =
            crate::runtime::SubagentControl::new(manager.clone(), Arc::new(|| "s".to_owned()));
        let registration = manager
            .begin_run(
                BackgroundSubagentStart {
                    kind: BackgroundSubagentKind::Single,
                    tasks: vec![BackgroundSubagentTaskSpec {
                        agent: "worker".to_owned(),
                        prompt: "inspect".to_owned(),
                        cwd: None,
                        isolation: None,
                        owns: Vec::new(),
                        context: crate::runtime::SubagentContext::Fresh,
                        model: None,
                        model_source: None,
                        schema: None,
                    }],
                    parent_session_id: Some("s".to_owned()),
                    origin: None,
                    report_due: false,
                },
                false,
            )
            .unwrap();
        let task_id = registration.run.task_id().to_owned();
        registration
            .run
            .step(0)
            .observe(&crate::runtime::AgentEvent::MessageEnd {
                message: json!({"role": "user", "content": "inspect"}),
            });

        let command = RpcCommand::GetSubagentHistory {
            id: Some("h".to_owned()),
            task_id: task_id.clone(),
            step: 0,
            after: None,
        };
        assert!(is_subagent_control_request(&command));
        let response = subagent_control_response(&command, &control).unwrap();
        assert!(response.success, "{response:?}");
        let page = response.data.unwrap();
        assert_eq!(page["taskId"], task_id.as_str());
        assert_eq!(page["revision"], 1);
        assert_eq!(page["entries"][0]["kind"], "prompt");
        assert_eq!(page["entries"][0]["text"], "inspect");

        let missing = RpcCommand::GetSubagentHistory {
            id: None,
            task_id,
            step: 3,
            after: None,
        };
        let response = subagent_control_response(&missing, &control).unwrap();
        assert!(!response.success);
    }

    #[test]
    fn rpc_trees_share_sibling_order_and_keep_their_transport_entry_shape() {
        let entry = |parent_id, created_at_ms| SessionEntry {
            id: EntryId::new(),
            parent_id,
            created_at_ms,
            kind: "message".to_owned(),
            data: json!({"type": "user", "payload": "hello"}),
        };
        let root = entry(None, 0);
        let later = entry(Some(root.id), 2);
        let earlier = entry(Some(root.id), 1);
        let later_id = later.id.to_string();
        let earlier_id = earlier.id.to_string();
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::new(json!({})),
            active_leaf: Some(earlier.id),
            entries: vec![root, later, earlier],
        };
        let reader = SessionReadHandle {
            interrupted_goal_entry: Default::default(),
            source: SessionReadSource::Memory {
                snapshot: Arc::new(Mutex::new(snapshot)),
                id: None,
                saved: None,
                store: None,
            },
            working_directory: Default::default(),
            compaction_active: Default::default(),
            image_auto_resize: crate::runtime::ImageAutoResizeHandle::new(true, None),
            selection: None,
            sandbox_capabilities: Default::default(),
        };
        let command = RpcCommand::GetTree {
            id: Some("tree-request".to_owned()),
        };
        for (format, entry_type_field) in [
            (SessionHistoryFormat::PiJsonl, "type"),
            (SessionHistoryFormat::VanoraWebSocket, "kind"),
        ] {
            let response = session_history_response(&command, Some(&reader), None, format).unwrap();
            assert!(response.success, "{:?}", response.error);
            assert_eq!(response.id.as_deref(), Some("tree-request"));
            let data = response.data.unwrap();
            let siblings = &data["tree"][0]["children"];
            assert_eq!(siblings[0]["entry"]["id"], earlier_id);
            assert_eq!(siblings[1]["entry"]["id"], later_id);
            assert_eq!(siblings[0]["entry"][entry_type_field], "message");
            assert_eq!(data["leafId"], earlier_id);
        }
    }

    #[test]
    fn get_messages_converts_every_internal_message_kind() {
        let messages = vec![
            json!({"type": "user", "payload": "plain"}),
            json!({
                "type": "user_at",
                "payload": {"text": "timestamped", "timestamp": 101},
            }),
            json!({
                "type": "user_with_images",
                "payload": {
                    "text": "look",
                    "images": [{
                        "type": "image",
                        "data": "YWJj",
                        "mime_type": "image/png",
                    }],
                    "timestamp": 102,
                },
            }),
            json!({
                "type": "assistant",
                "payload": {
                    "text": "answer",
                    "tool_calls": [],
                    "replay": {
                        "content": [{"type": "text", "text": "answer"}],
                        "api": "openai-responses",
                        "provider": "openai",
                        "model": "fixture",
                        "usage": {
                            "input": 10,
                            "output": 2,
                            "cacheRead": 0,
                            "cacheWrite": 0,
                            "totalTokens": 12,
                            "cost": {
                                "input": 0.0,
                                "output": 0.0,
                                "cacheRead": 0.0,
                                "cacheWrite": 0.0,
                                "total": 0.0,
                            },
                        },
                        "stopReason": "stop",
                        "timestamp": 103,
                    },
                },
            }),
            json!({
                "type": "tool_result",
                "payload": {
                    "id": "call-1",
                    "content": "ok",
                    "is_error": false,
                    "replay": {
                        "toolCallId": "call-1",
                        "toolName": "read",
                        "content": [{"type": "text", "text": "ok"}],
                        "isError": false,
                        "timestamp": 104,
                    },
                },
            }),
            // The hidden instruction that continues a goal has no Pi message.
            json!({
                "type": "developer",
                "payload": {"text": "Continue working toward the goal", "timestamp": 105},
            }),
            json!({
                "type": "branch_summary",
                "payload": {
                    "fromId": "old-leaf",
                    "summary": "abandoned branch",
                    "details": {"readFiles": ["src/lib.rs"]},
                },
            }),
        ];
        let converted = pi_agent_messages(messages).unwrap();
        assert_eq!(converted.len(), 6);
        for message in &converted {
            assert!(message.get("role").is_some());
            assert!(message.get("type").is_none());
            assert!(message.get("payload").is_none());
        }
        assert_eq!(converted[0]["role"], "user");
        assert_eq!(converted[0]["content"], "plain");
        assert_eq!(converted[1]["content"], "timestamped");
        assert_eq!(converted[1]["timestamp"], 101);
        assert_eq!(converted[2]["content"][1]["mimeType"], "image/png");
        assert_eq!(converted[3]["role"], "assistant");
        assert_eq!(converted[3]["content"][0]["text"], "answer");
        assert_eq!(converted[4]["role"], "toolResult");
        assert_eq!(converted[4]["toolCallId"], "call-1");
        assert_eq!(converted[5]["role"], "branchSummary");
        assert_eq!(converted[5]["fromId"], "old-leaf");
        assert_eq!(converted[5]["summary"], "abandoned branch");
        assert_eq!(converted[5]["timestamp"], 0);
    }

    #[test]
    fn session_entries_map_pi_compaction_entries() {
        let id = crate::runtime::EntryId::new();
        let first_kept = crate::runtime::EntryId::new();
        let entry = json!({
            "id": id.to_string(),
            "parent_id": first_kept.to_string(),
            "created_at_ms": 0,
            "kind": "compaction",
            "data": {
                "summary": "compacted context",
                "firstKeptEntryId": first_kept.to_string(),
                "tokensBefore": 50_000,
                "details": {"kind": "vanora_compaction_checkpoint"},
                "fromHook": false,
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_read_tokens": 0,
                    "cache_write_tokens": 0,
                    "total_tokens": 120,
                },
            },
        });

        let mapped = pi_session_entry(&entry);
        assert_eq!(mapped["type"], json!("compaction"));
        assert_eq!(mapped["id"], json!(id.to_string()));
        assert_eq!(mapped["parentId"], json!(first_kept.to_string()));
        assert_eq!(mapped["summary"], json!("compacted context"));
        assert_eq!(mapped["firstKeptEntryId"], json!(first_kept.to_string()));
        assert_eq!(mapped["tokensBefore"], json!(50_000));
        assert_eq!(
            mapped["details"]["kind"],
            json!("vanora_compaction_checkpoint")
        );
        assert_eq!(mapped["usage"]["input"], json!(100));
        assert_eq!(mapped["usage"]["totalTokens"], json!(120));
        assert_eq!(mapped["fromHook"], json!(false));
        assert_eq!(mapped["timestamp"], json!("1970-01-01T00:00:00.000Z"));
        assert!(mapped.get("kind").is_none());
        assert!(mapped.get("data").is_none());

        let without_boundary = json!({
            "id": id.to_string(),
            "parent_id": null,
            "created_at_ms": 0,
            "kind": "compaction",
            "data": {"summary": "", "tokensBefore": 7, "fromHook": false},
        });
        let mapped = pi_session_entry(&without_boundary);
        assert_eq!(mapped["type"], json!("compaction"));
        assert_eq!(mapped["firstKeptEntryId"], json!(id.to_string()));
    }

    // Moved from the stdio frontend with the state it reports: an
    // unspecified level follows whether the model can reason.
    #[test]
    fn unspecified_thinking_uses_the_model_effective_level() {
        use crate::protocol::RpcThinkingLevel;
        use crate::runtime::ThinkingSelection;
        assert_eq!(
            pi_thinking_level(
                ThinkingSelection::Unspecified,
                Some(&json!({"reasoning": false}))
            ),
            RpcThinkingLevel::Off
        );
        assert_eq!(
            pi_thinking_level(
                ThinkingSelection::Unspecified,
                Some(&json!({"reasoning": true}))
            ),
            RpcThinkingLevel::Medium
        );
    }
}
