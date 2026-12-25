//! Session state and history reads at the worker's current event cursor.

use std::num::NonZeroUsize;

use crate::protocol::{
    GetEntriesResult, PROTOCOL_VERSION, RpcCommand, RpcResponse, RpcSessionState,
    SessionRecentHistory, SessionSnapshotResponse, TARGET_SESSION_HISTORY_PAGE_BYTES,
};
use crate::runtime::{
    AgentQueueHandle, AgentQueueSnapshot, AgentQueueStatus, SessionReadHandle, SessionReadSnapshot,
    session_rpc::{SessionHistoryFormat, public_model_info, session_history_response},
};
use anyhow::{Context, Result};
use serde_json::json;

use crate::service::sessions::SessionEventHub;

use super::{rpc_queue_mode, rpc_thinking_level};

pub(crate) fn capture_session_snapshot(
    reader: Option<&SessionReadHandle>,
    queue: &AgentQueueHandle,
    events: &SessionEventHub,
    recent_limit: Option<NonZeroUsize>,
    idle_agent: Option<&crate::runtime::AgentSession>,
) -> Result<SessionSnapshotResponse> {
    // Persistent writes and cursor-bearing events originate in this worker.
    // Its other futures cannot advance while this synchronous read runs.
    // Pending interactions are cursorless and sent separately on attach.
    let reader = reader.context("session snapshot requires a persistent session")?;
    let (snapshot, recent_history) = match recent_limit {
        Some(limit) => {
            let (snapshot, older_before) =
                reader.load_recent_active(limit, TARGET_SESSION_HISTORY_PAGE_BYTES)?;
            (
                snapshot,
                Some(SessionRecentHistory {
                    older_before: older_before.map(|id| id.to_string()),
                }),
            )
        }
        // The response carries state and entries only, so the messages and
        // statistics of a full projection would be built and discarded.
        None => (reader.load_state_with_entries()?, None),
    };
    let queue = queue.snapshot();
    events.publish_queue_state(queue_status_from_snapshot(&queue));
    let activity = events.snapshot_activity();
    // The prompt owns the agent during a run. Keep its last usage event at the
    // snapshot cursor even after transient message deltas have been committed.
    let context_usage = activity
        .live_context
        .map(|(tokens, window)| {
            json!({
                "tokens": tokens,
                "contextWindow": window,
                "percent": tokens as f64 / window as f64 * 100.0,
            })
        })
        .or_else(|| idle_agent.and_then(crate::runtime::AgentSession::context_usage));
    let state = session_state_from_snapshot(
        &snapshot,
        Some(&queue),
        activity.active_bash.is_some(),
        activity.active_compaction.is_some(),
        activity.model_speed,
        reader,
        (activity.permission_preset, activity.permission),
        events.participants(),
    );
    Ok(SessionSnapshotResponse {
        protocol_version: PROTOCOL_VERSION,
        cursor: activity.cursor,
        context_usage,
        state,
        entries: GetEntriesResult {
            entries: snapshot
                .entries
                .into_iter()
                .map(|entry| SessionHistoryFormat::VanoraWebSocket.encode_entry(entry))
                .collect(),
            leaf_id: snapshot.active_leaf,
        },
        active_run: activity.active_run,
        last_run: activity.last_run,
        active_bash: activity.active_bash,
        last_bash: activity.last_bash,
        active_compaction: activity.active_compaction,
        last_compaction: activity.last_compaction,
        recent_history,
    })
}

/// Counts, modes, and running state of one queue read, so a session state never
/// pairs counts with texts from a different queue moment.
pub(super) fn queue_status_from_snapshot(snapshot: &AgentQueueSnapshot) -> AgentQueueStatus {
    AgentQueueStatus {
        running: snapshot.running,
        steering_count: snapshot.steering.len(),
        follow_up_count: snapshot.follow_up.len(),
        steering_mode: snapshot.steering_mode,
        follow_up_mode: snapshot.follow_up_mode,
    }
}

#[allow(clippy::too_many_arguments)]
fn session_state_from_snapshot(
    snapshot: &SessionReadSnapshot,
    queue: Option<&AgentQueueSnapshot>,
    bash_running: bool,
    compacting: bool,
    model_speed: crate::runtime::ModelSpeed,
    reader: &SessionReadHandle,
    permissions: (
        Option<crate::protocol::PermissionPreset>,
        Option<crate::protocol::PermissionSettings>,
    ),
    participants: Vec<crate::protocol::SessionParticipant>,
) -> RpcSessionState {
    let (permission_preset, permission) = permissions;
    let queue_status = queue.map(queue_status_from_snapshot);
    RpcSessionState {
        session_id: snapshot.session_id.map(|session_id| session_id.to_string()),
        session_name: snapshot.session_name.clone(),
        model: snapshot.model.clone().map(|model| {
            let mut model = public_model_info(model);
            if let Some(model) = model.as_object_mut() {
                model.insert("modelSpeed".to_owned(), json!(model_speed.as_str()));
            }
            model
        }),
        message_count: snapshot.message_count,
        is_busy: queue_status.map(|status| session_is_busy(status, bash_running, compacting)),
        is_bash_running: queue_status.map(|_| bash_running),
        is_compacting: queue_status.map(|_| compacting),
        pending_message_count: queue_status
            .map(|status| status.steering_count.saturating_add(status.follow_up_count)),
        pending_steering_count: queue_status.map(|status| status.steering_count),
        pending_follow_up_count: queue_status.map(|status| status.follow_up_count),
        pending_steering: queue.map(|queue| queue.steering.clone()),
        pending_follow_up: queue.map(|queue| queue.follow_up.clone()),
        steering_mode: queue_status.map(|status| rpc_queue_mode(status.steering_mode)),
        follow_up_mode: queue_status.map(|status| rpc_queue_mode(status.follow_up_mode)),
        thinking_level: rpc_thinking_level(snapshot.thinking_selection),
        auto_compaction_enabled: snapshot.auto_compaction_enabled,
        auto_retry_enabled: snapshot.auto_retry_enabled,
        ultracode_enabled: snapshot.ultracode_enabled,
        auto_resize_images: Some(reader.image_auto_resize().enabled()),
        goal: snapshot.goal.clone(),
        todos: snapshot.todos.clone(),
        plan: snapshot.plan.clone(),
        permission_preset,
        permission,
        sandbox_capabilities: reader.sandbox_capabilities(),
        participants: (!participants.is_empty()).then_some(participants),
    }
}

pub(crate) fn session_is_busy(
    queue: AgentQueueStatus,
    bash_running: bool,
    compacting: bool,
) -> bool {
    bash_running
        || compacting
        || queue.running
        || queue.steering_count > 0
        || queue.follow_up_count > 0
}

pub(super) fn session_read_response(
    command: &RpcCommand,
    reader: Option<&SessionReadHandle>,
    queue: &AgentQueueHandle,
    events: &SessionEventHub,
    context_usage: Option<serde_json::Value>,
    format: SessionHistoryFormat,
) -> Option<RpcResponse> {
    let (id, command_name, result) = match command {
        RpcCommand::GetCommands { id } => (
            id.clone(),
            "get_commands",
            Ok(queue.prompt_command_metadata(format == SessionHistoryFormat::PiJsonl)),
        ),
        RpcCommand::GetState { id } => (
            id.clone(),
            "get_state",
            session_read_with_handle(reader, |reader| {
                let snapshot = reader.load_state()?;
                let queue = queue.snapshot();
                events.publish_queue_state(queue_status_from_snapshot(&queue));
                let permissions = events.permissions();
                if format == SessionHistoryFormat::PiJsonl {
                    let (permission_preset, permission) = permissions;
                    let thinking_level = crate::runtime::session_rpc::pi_thinking_level(
                        snapshot.thinking_selection,
                        snapshot.model.as_ref(),
                    );
                    return Ok(serde_json::to_value(
                        crate::runtime::session_rpc::PiSessionState {
                            model: snapshot.model,
                            thinking_level,
                            is_streaming: queue.streaming,
                            is_compacting: events.is_compacting() || reader.is_compacting(),
                            steering_mode: super::rpc_queue_mode(queue.steering_mode),
                            follow_up_mode: super::rpc_queue_mode(queue.follow_up_mode),
                            session_id: snapshot.session_id.map(|id| id.to_string()),
                            session_file: reader
                                .session_file()
                                .map(|path| path.to_string_lossy().into_owned()),
                            session_name: snapshot.session_name,
                            auto_compaction_enabled: snapshot.auto_compaction_enabled,
                            message_count: snapshot.message_count,
                            pending_message_count: queue
                                .steering
                                .len()
                                .saturating_add(queue.follow_up.len()),
                            is_busy: queue.running
                                || !queue.steering.is_empty()
                                || !queue.follow_up.is_empty(),
                            auto_retry_enabled: snapshot.auto_retry_enabled,
                            ultracode_enabled: snapshot.ultracode_enabled,
                            auto_resize_images: reader.image_auto_resize().enabled(),
                            goal: snapshot.goal,
                            todos: snapshot.todos,
                            permission_preset,
                            permission,
                            sandbox_capabilities: reader.sandbox_capabilities(),
                        },
                    )?);
                }
                Ok(serde_json::to_value(session_state_from_snapshot(
                    &snapshot,
                    Some(&queue),
                    events.is_bash_running(),
                    events.is_compacting(),
                    events.model_speed(),
                    reader,
                    permissions,
                    events.participants(),
                ))?)
            }),
        ),
        _ => {
            return session_history_response(command, reader, context_usage, format);
        }
    };
    Some(match result {
        Ok(data) => RpcResponse::success(id, command_name, Some(data)),
        Err(error) => RpcResponse::failure(id, command_name, format!("{error:#}")),
    })
}

fn session_read_with_handle(
    reader: Option<&SessionReadHandle>,
    build: impl FnOnce(&SessionReadHandle) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    let reader =
        reader.ok_or_else(|| anyhow::anyhow!("session history requires a persistent session"))?;
    build(reader)
}
