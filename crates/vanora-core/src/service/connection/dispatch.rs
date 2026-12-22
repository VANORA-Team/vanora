//! Ordered command dispatch for one attached connection.

use std::sync::Arc;

use anyhow::{Result, bail};
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::sync::mpsc;

use super::events::SessionSwitcher;
use super::output::{ConnectionOutbound, Output};
use super::{INBOUND_CAPACITY, TaskSessions, rpc_correlation};
use crate::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse, SideQuestionControlRequest,
};
use crate::runtime::{EntryId, SessionForkPosition, SessionId};
use crate::service::grants::SessionGrantStore;
use crate::service::participants::ParticipantLease;
use crate::service::rpc_ledger::{enqueue_socket_request, resolve_socket_reply};
use crate::service::sessions::{
    HostCoordinationTicket, WorkerRequestAuth, fork_rpc_response, fork_session_error_text,
};
use crate::service::side_questions::ConnectionSideQuestions;
use crate::service::{SessionHandle, SessionManager};

pub(super) struct RpcRequest {
    pub(super) record: RpcInputRecord,
    pub(super) request_id: Option<String>,
    pub(super) isolated: bool,
}

/// One record a connection sends to its dispatcher, in arrival order.
#[allow(clippy::large_enum_variant)]
pub(super) enum Input {
    Rpc(RpcRequest),
    /// Answered by the connection itself; see [`ConnectionSideQuestions`].
    SideQuestion(SideQuestionControlRequest),
}

pub(super) struct DispatchAccess {
    pub(super) host_coordination: Option<HostCoordinationTicket>,
    pub(super) grants: Arc<SessionGrantStore>,
    pub(super) paired_input_store: Option<Arc<SessionGrantStore>>,
    pub(super) auth: WorkerRequestAuth,
    pub(super) participant_lease: ParticipantLease,
}

pub(super) async fn dispatch_requests(
    mut requests: mpsc::Receiver<Input>,
    mut session: SessionHandle,
    outbound: ConnectionOutbound,
    sessions: SessionManager,
    task_sessions: Arc<dyn TaskSessions>,
    switcher: SessionSwitcher,
    access: DispatchAccess,
) {
    let DispatchAccess {
        host_coordination,
        grants,
        paired_input_store,
        auth,
        mut participant_lease,
    } = access;
    let mut replies = FuturesUnordered::new();
    let mut side_questions = ConnectionSideQuestions::default();
    loop {
        let input = tokio::select! {
            biased;
            Some(reply) = replies.next() => {
                if !send_reply(&outbound, reply).await {
                    return;
                }
                continue;
            }
            input = requests.recv(), if replies.len() < INBOUND_CAPACITY => input,
        };
        let Some(input) = input else {
            return;
        };
        let RpcRequest {
            record,
            request_id,
            isolated,
        } = match input {
            Input::Rpc(input) => input,
            Input::SideQuestion(request) => {
                if !side_questions.handle(request, &session, &outbound).await {
                    return;
                }
                continue;
            }
        };
        let (id, command) = rpc_correlation(&record);
        let refuse = |reason: String| RpcResponse::failure(id.clone(), command.clone(), reason);
        if !host_task_rpc_allowed(&record) && task_sessions.owns(session.session_id()).await {
            let refusal = refuse(
                "This session belongs to a Host task. Use its task controls to act on the run."
                    .to_owned(),
            );
            if !outbound.respond(refusal).await {
                return;
            }
            continue;
        }
        // A session its embedder registered replaces the conversation in its
        // worker instead, the way `vanora --mode rpc` does.
        let switches_session = !session.in_place_sessions
            && matches!(
                &record,
                RpcInputRecord::Command(
                    RpcCommand::NewSession { .. }
                        | RpcCommand::Fork { .. }
                        | RpcCommand::Clone { .. }
                )
            );
        if switches_session {
            let refusal = if host_coordination.is_some() {
                Some("Open a new session connection to switch the Host-coordinating frontend.")
            } else if request_id.is_some() {
                Some(
                    "requestId is not supported for new_session, fork, or clone; use the raw command form",
                )
            } else {
                None
            };
            if let Some(refusal) = refusal {
                if !outbound.respond(refuse(refusal.to_owned())).await {
                    return;
                }
                continue;
            }
            // These commands change what subsequent records refer to. Send
            // replies from the old session before rebinding the connection.
            while let Some(reply) = replies.next().await {
                if !send_reply(&outbound, reply).await {
                    return;
                }
            }
        }
        if let RpcInputRecord::Command(RpcCommand::NewSession { parent_session, .. }) = &record
            && switches_session
        {
            let new_session =
                match prepare_new_session(&sessions, &session, parent_session.as_deref()).await {
                    Ok(session) => session,
                    Err(error) => {
                        if !outbound.respond(refuse(error)).await {
                            return;
                        }
                        continue;
                    }
                };
            if !switcher.switch(&new_session, &outbound).await {
                return;
            }
            session = new_session;
            if let Some(author) = auth.author.clone() {
                drop(participant_lease);
                participant_lease = session.participants.attach(author);
            }
            let response = RpcResponse::success(
                id.clone(),
                "new_session",
                Some(
                    serde_json::to_value(crate::protocol::NewSessionResult {
                        cancelled: false,
                        session_id: Some(session.session_id().to_string()),
                    })
                    .expect("new session result is serializable"),
                ),
            );
            if !outbound.respond(response).await {
                return;
            }
            continue;
        }

        if let Some(grants) = paired_input_store.as_ref()
            && can_influence_prompt(&record)
        {
            session.computer_use.disable_for_shared_session();
            if !record_shared_session(grants, session.session_id()).await {
                let refusal =
                    refuse("Could not record the shared session's desktop restrictions".to_owned());
                if !outbound.respond(refusal).await {
                    return;
                }
                continue;
            }
        }
        if let RpcInputRecord::Command(RpcCommand::SendTeamMessage {
            session: target, ..
        }) = &record
        {
            let source_id = session.session_id();
            let source_restricted =
                paired_input_store.is_some() || !session.computer_use.is_available() || {
                    let grants = Arc::clone(&grants);
                    matches!(
                        tokio::task::spawn_blocking(move || {
                            grants.desktop_access_restricted(source_id)
                        })
                        .await,
                        Ok(Ok(true))
                    )
                };
            if source_restricted
                && let Some(target_id) = session
                    .team
                    .resolve_target_session_id(&source_id.to_string(), target)
            {
                if let Some(target_handle) = sessions.supervisor.get(target_id) {
                    target_handle.computer_use.disable_for_shared_session();
                }
                if !record_shared_session(&grants, target_id).await {
                    let refusal = refuse(
                        "Could not record the team target session's desktop restrictions"
                            .to_owned(),
                    );
                    if !outbound.respond(refusal).await {
                        return;
                    }
                    continue;
                }
            }
        }
        if session.is_busy()
            && matches!(
                &record,
                RpcInputRecord::Command(RpcCommand::Fork { .. } | RpcCommand::Clone { .. })
            )
        {
            let refusal = refuse(format!("{command} requires an idle agent session"));
            if !outbound.respond(refusal).await {
                return;
            }
            continue;
        }
        let fork = match &record {
            _ if session.in_place_sessions => None,
            RpcInputRecord::Command(RpcCommand::Fork { entry_id, .. }) => {
                Some(match entry_id.parse::<EntryId>() {
                    Ok(entry_id) => Ok((Some(entry_id), SessionForkPosition::Before)),
                    Err(error) => Err(error.to_string()),
                })
            }
            RpcInputRecord::Command(RpcCommand::Clone { .. }) => {
                Some(Ok((None, SessionForkPosition::At)))
            }
            _ => None,
        };
        if let Some(target) = fork {
            let forked = match target {
                Ok((entry_id, position)) => sessions
                    .fork_session_restricted(
                        session.session_id(),
                        entry_id,
                        Some(position),
                        &grants,
                        paired_input_store.is_some(),
                    )
                    .await
                    .map_err(fork_session_error_text),
                Err(error) => Err(error),
            };
            let response = match forked {
                Ok((new_session, selected_text, selected_images)) => {
                    // Only a fork before an entry hands its text back to edit.
                    let include_text =
                        matches!(&record, RpcInputRecord::Command(RpcCommand::Fork { .. }));
                    let response = fork_rpc_response(
                        id,
                        command,
                        new_session.session_id(),
                        selected_text,
                        selected_images,
                        include_text,
                    );
                    if !switcher.switch(&new_session, &outbound).await {
                        return;
                    }
                    session = new_session;
                    if let Some(author) = auth.author.clone() {
                        drop(participant_lease);
                        participant_lease = session.participants.attach(author);
                    }
                    response
                }
                Err(error) => refuse(error),
            };
            if !outbound.respond(response).await {
                return;
            }
            continue;
        }
        // Enqueue in arrival order so an immediate abort cannot overtake the
        // work it cancels. Await replies independently so a long request
        // cannot prevent the worker from receiving that abort or a read.
        let reply = enqueue_socket_request(
            &session,
            request_id,
            record,
            host_coordination.clone(),
            auth.clone(),
            isolated,
        )
        .await;
        replies.push(resolve_socket_reply(reply, id, command));
    }
}

/// Settle the current session and create the one that replaces it on this
/// connection.
async fn prepare_new_session(
    sessions: &SessionManager,
    session: &SessionHandle,
    parent_session: Option<&str>,
) -> std::result::Result<SessionHandle, String> {
    request_session_command(session, RpcCommand::Abort { id: None })
        .await
        .map_err(|error| format!("could not settle the current session: {error:#}"))?;
    request_session_command(session, RpcCommand::ClearQueue { id: None })
        .await
        .map_err(|error| format!("could not clear the current session queue: {error:#}"))?;
    sessions
        .create_workspace_session_with_parent(
            SessionId::new(),
            session.session_reader.working_directory(),
            parent_session,
        )
        .await
        .map_err(|error| format!("could not create a new session: {error:#}"))
}

/// Remember that someone other than the owner's own clients can steer
/// `session_id`, so it never regains access to the owner's desktop.
async fn record_shared_session(grants: &Arc<SessionGrantStore>, session_id: SessionId) -> bool {
    let grants = Arc::clone(grants);
    matches!(
        tokio::task::spawn_blocking(move || grants.record_desktop_shared_session(session_id)).await,
        Ok(Ok(()))
    )
}

fn host_task_rpc_allowed(record: &RpcInputRecord) -> bool {
    matches!(
        record,
        RpcInputRecord::InteractionResponse(_)
            | RpcInputRecord::Command(
                RpcCommand::GetState { .. }
                    | RpcCommand::GetMessages { .. }
                    | RpcCommand::GetForkMessages { .. }
                    | RpcCommand::GetEntries { .. }
                    | RpcCommand::GetTree { .. }
                    | RpcCommand::GetHtmlPreview { .. }
                    | RpcCommand::GetLastAssistantText { .. }
                    | RpcCommand::GetSessionStats { .. }
                    | RpcCommand::GetCommands { .. }
                    | RpcCommand::GetAvailableModels { .. }
                    | RpcCommand::GetScopedModels { .. }
                    | RpcCommand::GetAvailableThinkingLevels { .. }
                    | RpcCommand::ReplyInteraction { .. }
                    | RpcCommand::GetTeam { .. }
                    | RpcCommand::GetWorkflows { .. }
                    | RpcCommand::GetProcesses { .. }
            )
    )
}

fn can_influence_prompt(record: &RpcInputRecord) -> bool {
    if matches!(record, RpcInputRecord::Command(RpcCommand::SetGoal { input, .. })
        if input["action"] == "read_objective")
    {
        return false;
    }
    matches!(
        record,
        RpcInputRecord::InteractionResponse(_)
            | RpcInputRecord::Command(
                RpcCommand::Prompt { .. }
                    | RpcCommand::Steer { .. }
                    | RpcCommand::FollowUp { .. }
                    | RpcCommand::ReplyInteraction { .. }
                    | RpcCommand::SetGoal { .. }
                    | RpcCommand::SetPlan { .. }
                    | RpcCommand::Bash { .. }
                    | RpcCommand::NavigateTree { .. }
                    | RpcCommand::Checkpoint { .. }
                    | RpcCommand::Compact { .. }
                    | RpcCommand::SendSubagentMessage { .. }
                    | RpcCommand::JoinTeam { .. }
                    | RpcCommand::SendTeamMessage { .. }
                    | RpcCommand::ReloadWorkspaceResources { .. }
                    | RpcCommand::SetPermissionPreset { .. }
                    | RpcCommand::SetPermissions { .. }
            )
    )
}

async fn send_reply(outbound: &ConnectionOutbound, reply: Option<RpcOutputRecord>) -> bool {
    match reply {
        Some(reply) => outbound.send(Output::Record(reply)).await.is_ok(),
        None => true,
    }
}

async fn request_session_command(session: &SessionHandle, command: RpcCommand) -> Result<()> {
    if let Some(RpcOutputRecord::Response(response)) =
        session.request(RpcInputRecord::Command(command)).await?
        && !response.success
    {
        bail!(
            "{}",
            response
                .error
                .unwrap_or_else(|| "the session rejected the command".to_owned())
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_influence_prompt_covers_mutating_and_permission_commands() {
        for command in [
            RpcCommand::Compact {
                id: None,
                custom_instructions: Some("summarize".to_owned()),
            },
            RpcCommand::SendSubagentMessage {
                id: None,
                task_id: "sub-1".to_owned(),
                message: "hello".to_owned(),
                mode: None,
            },
            RpcCommand::JoinTeam {
                id: None,
                team: Some("team".to_owned()),
            },
            RpcCommand::SendTeamMessage {
                id: None,
                session: "lead".to_owned(),
                message: "hello".to_owned(),
                mode: "steer".to_owned(),
            },
            RpcCommand::ReloadWorkspaceResources { id: None },
            RpcCommand::SetPermissionPreset {
                id: None,
                preset: crate::protocol::PermissionPreset::FullAccess,
            },
            RpcCommand::SetPermissions {
                id: None,
                preset: None,
                sandbox_mode: None,
                approval_policy: None,
                auto_review: Some(true),
                network_access: None,
            },
        ] {
            assert!(
                can_influence_prompt(&RpcInputRecord::Command(command.clone())),
                "{command:?} must mark paired session as shared"
            );
        }
        assert!(!can_influence_prompt(&RpcInputRecord::Command(
            RpcCommand::GetState { id: None }
        )));
        assert!(!can_influence_prompt(&RpcInputRecord::Command(
            RpcCommand::SetGoal {
                id: None,
                input: serde_json::json!({"action": "read_objective", "expected_goal_id": 1}),
            }
        )));
    }
}
