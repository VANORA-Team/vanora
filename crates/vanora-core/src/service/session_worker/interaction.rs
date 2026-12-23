//! Session interactions, reply authorization, and Host coordination handoff.

use std::{collections::hash_map::Entry, sync::Arc};

use crate::protocol::{
    InteractionKind, InteractionReplyStatus, InteractionRequestMessage, InteractionRequestType,
    InteractionResolvedMessage, InteractionResolvedType, InteractionResponse, RpcCommand,
    RpcInputRecord, RpcOutputRecord, RpcResponse,
};
use crate::runtime::{
    InteractionEvent, InteractionReceiver, InteractionRequest, SessionNameHandle,
    TaskCompletionNotificationMode, VanoraSettings, notification::summarize,
};

use crate::service::{
    sessions::{
        PendingInteraction, PendingInteractions, SessionEventHub, WorkerRequestAuth,
        WorkerRpcRequest,
    },
    sync::mutex_lock,
    task_reports::{InputRequestKind, InputRequestReport, TaskReporter},
};

/// Tells the account's other devices that this session waits for the user.
pub(crate) struct InputReporter {
    reports: Arc<TaskReporter>,
    session: SessionNameHandle,
    enabled: bool,
}

impl InputReporter {
    pub(crate) fn new(
        reports: Arc<TaskReporter>,
        session: SessionNameHandle,
        settings: Option<&VanoraSettings>,
    ) -> Self {
        let mode = settings
            .map(|settings| settings.input_request_notification_mode)
            .unwrap_or_default();
        Self {
            reports,
            session,
            enabled: mode != TaskCompletionNotificationMode::Off,
        }
    }

    fn report(&self, id: u64, kind: &InteractionKind) {
        if !self.enabled {
            return;
        }
        let (kind, request) = match kind {
            // A question for one participant of a shared session is not the owner's to answer.
            InteractionKind::Question {
                target: Some(target),
                ..
            } if !target.is_any() => return,
            InteractionKind::Question { question, .. } => {
                (InputRequestKind::Question, question.clone())
            }
            // Extra sandbox access and other grants only the owner may give.
            permission @ InteractionKind::Permission {
                tool_name,
                input,
                reason,
                ..
            } if permission.is_owner_only() => (
                InputRequestKind::Authorization,
                permission_summary(tool_name, input, reason.as_deref()),
            ),
            InteractionKind::Permission {
                tool_name,
                input,
                reason,
                ..
            } => (
                InputRequestKind::Approval,
                permission_summary(tool_name, input, reason.as_deref()),
            ),
            InteractionKind::PlanApproval { plan } => (InputRequestKind::Plan, plan.clone()),
            // Hosts coordinate delegated tasks among themselves.
            InteractionKind::HostCoordination { .. } => return,
        };
        self.reports.submit(InputRequestReport {
            session_id: self.session.session_id().to_string(),
            interaction_id: id,
            kind,
            request: summarize(Some(&request)),
            session_name: summarize(self.session.get().as_deref()),
        });
    }
}

/// The tool and the command or path it acts on, or else the reason Core gives
/// for asking, as for a language server or extra sandbox access.
fn permission_summary(tool_name: &str, input: &serde_json::Value, reason: Option<&str>) -> String {
    let target = ["command", "path", "file_path", "url"]
        .into_iter()
        .find_map(|key| input.get(key).and_then(serde_json::Value::as_str))
        .or(reason);
    match target {
        Some(target) => format!("{tool_name}: {target}"),
        None => tool_name.to_owned(),
    }
}

fn emit_interaction(
    events: &SessionEventHub,
    pending: &PendingInteractions,
    reporter: &InputReporter,
    request: InteractionRequest,
) {
    let id = request.id();
    let kind = request.kind().clone();
    // Read the submission reference from the request, not the currently active run.
    let submission_ref = request.submission_ref().map(str::to_owned);
    let mut pending = mutex_lock(pending);
    if pending.closed || !request.is_pending() {
        return;
    }
    let record = InteractionRequestMessage {
        tool_call_id: request.tool_call_id().map(str::to_owned),
        message_type: InteractionRequestType::Request,
        id,
        kind,
        deferred: request.is_deferred(),
        submission_ref,
    };
    reporter.report(id, &record.kind);
    pending.requests.insert(
        id,
        PendingInteraction {
            request,
            record: record.clone(),
        },
    );
    let _ = events.publish(RpcOutputRecord::InteractionRequest(record));
}

pub(super) fn resolve_interaction(
    interaction_id: u64,
    response: InteractionResponse,
    auth: &WorkerRequestAuth,
    multi_user_privacy: bool,
    pending: &PendingInteractions,
    events: &SessionEventHub,
) -> std::result::Result<InteractionReplyStatus, String> {
    let mut pending = mutex_lock(pending);
    let Entry::Occupied(entry) = pending.requests.entry(interaction_id) else {
        return Ok(InteractionReplyStatus::NotPending);
    };
    match entry.get().request.kind() {
        kind @ InteractionKind::Permission { .. } if kind.is_owner_only() && !auth.is_owner => {
            return Err(
                "permission denied: only the Host Owner may approve this request".to_owned(),
            );
        }
        InteractionKind::PlanApproval { .. } if multi_user_privacy && !auth.is_owner => {
            return Err(
                "permission denied: only the Host Owner may approve plans in a multi-user session"
                    .to_owned(),
            );
        }
        InteractionKind::Question {
            target: Some(target),
            ..
        } if !target.is_any()
            && !auth.is_owner
            && auth.author.as_ref().map(|a| a.id.as_str())
                != Some(target.participant_id.as_str()) =>
        {
            return Err(format!(
                "permission denied: this question is addressed to {}",
                target.participant_name
            ));
        }
        _ => {}
    }
    if entry.get().request.validate_response(&response).is_err() {
        return Ok(InteractionReplyStatus::WrongKind);
    }
    let status = if entry
        .remove()
        .request
        .respond_authored(response, auth.author.clone())
        .is_ok()
    {
        InteractionReplyStatus::Accepted
    } else {
        InteractionReplyStatus::NotPending
    };
    let _ = events.publish(RpcOutputRecord::InteractionResolved(
        InteractionResolvedMessage {
            message_type: InteractionResolvedType::Resolved,
            id: interaction_id,
        },
    ));
    Ok(status)
}

pub(super) fn interaction_reply_response(
    id: Option<String>,
    interaction_id: u64,
    result: std::result::Result<InteractionReplyStatus, String>,
) -> RpcResponse {
    match result {
        Ok(status) => RpcResponse::interaction_reply(id, interaction_id, status),
        Err(error) => RpcResponse::failure(id, "reply_interaction", error),
    }
}

pub(crate) fn is_host_coordination_reply(record: &RpcInputRecord) -> bool {
    let response = match record {
        RpcInputRecord::Command(RpcCommand::ReplyInteraction { response, .. }) => response,
        RpcInputRecord::InteractionResponse(message) => &message.response,
        _ => return false,
    };
    matches!(response, InteractionResponse::HostCoordination(_))
}

pub(super) fn handle_host_coordination_reply(
    request: WorkerRpcRequest,
    pending: &PendingInteractions,
    events: &SessionEventHub,
) -> Option<WorkerRpcRequest> {
    if !is_host_coordination_reply(&request.record) {
        return Some(request);
    }
    let auth = request.auth.clone();
    // The websocket may have queued this response before a reconnect took
    // ownership. Keep the owner locked through resolution to order handoff
    // against acceptance by the waiting tool.
    let answer = request.host_coordination.as_ref().and_then(|ticket| {
        ticket.while_active(|| match request.record {
            RpcInputRecord::InteractionResponse(message) => {
                let _ = resolve_interaction(
                    message.id,
                    message.response,
                    &auth,
                    false,
                    pending,
                    events,
                );
                None
            }
            RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                id,
                interaction_id,
                response,
            }) => Some(RpcOutputRecord::Response(interaction_reply_response(
                id,
                interaction_id,
                resolve_interaction(interaction_id, response, &auth, false, pending, events),
            ))),
            _ => unreachable!("matched a Host coordination response"),
        })
    });
    let _ = request
        .response
        .send(answer.ok_or_else(|| "This connection does not coordinate Host tasks".to_owned()));
    None
}

pub(super) async fn forward_interactions(
    mut receiver: InteractionReceiver,
    events: SessionEventHub,
    pending: PendingInteractions,
    reporter: InputReporter,
) {
    while let Some(event) = receiver.recv().await {
        match event {
            InteractionEvent::Request(request) => {
                emit_interaction(&events, &pending, &reporter, request)
            }
            InteractionEvent::Withdrawn(id) => withdraw_interaction(&events, &pending, id),
        }
    }
}

/// Drop a pending request the agent no longer waits for and tell remote
/// peers to remove its prompt.
fn withdraw_interaction(events: &SessionEventHub, pending: &PendingInteractions, id: u64) {
    let mut pending = mutex_lock(pending);
    if pending.requests.remove(&id).is_none() {
        return;
    }
    let _ = events.publish(RpcOutputRecord::InteractionResolved(
        InteractionResolvedMessage {
            message_type: InteractionResolvedType::Resolved,
            id,
        },
    ));
}

/// Drop the pending requests of a turn or conversation that ended. A question
/// that can still be answered later, and a request of background work, outlive
/// their turn but not their conversation.
pub(super) fn close_pending_interactions(
    pending: &PendingInteractions,
    events: &SessionEventHub,
    conversation_ended: bool,
) {
    let mut pending = mutex_lock(pending);
    pending.requests.retain(|id, entry| {
        if !conversation_ended
            && (entry.request.is_deferred() || entry.request.is_background())
            && entry.request.is_pending()
        {
            return true;
        }
        let id = *id;
        let _ = events.publish(RpcOutputRecord::InteractionResolved(
            InteractionResolvedMessage {
                message_type: InteractionResolvedType::Resolved,
                id,
            },
        ));
        false
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{PermissionDecision, PlanDecision};
    use crate::runtime::InteractionClient;
    use crate::runtime::ModelSpeed;
    use crate::service::sessions::PendingInteractionState;
    use std::sync::Mutex;

    async fn pending_permission_request(
        owner_only: bool,
    ) -> (PendingInteractions, SessionEventHub, u64) {
        let (client, mut receiver) = InteractionClient::channel();
        let kind = InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: serde_json::json!({"command": "echo hi"}),
            reason: Some("test".to_owned()),
            prefix_rule: None,
            requested_by: None,
            owner_only,
            once_only: false,
        };
        let task = tokio::spawn(async move { client.request(kind).await });
        let InteractionEvent::Request(request) = receiver.recv().await.expect("request") else {
            panic!("expected interaction request");
        };
        let id = request.id();
        let record = InteractionRequestMessage {
            message_type: InteractionRequestType::Request,
            id,
            kind: request.kind().clone(),
            deferred: false,
            submission_ref: None,
            tool_call_id: None,
        };
        let pending: PendingInteractions = Arc::new(Mutex::new(PendingInteractionState::default()));
        mutex_lock(&pending)
            .requests
            .insert(id, PendingInteraction { request, record });
        let events = SessionEventHub::new(None, ModelSpeed::Standard, None, None).expect("hub");
        // Keep the waiting request task alive until the resolver answers it.
        std::mem::forget(task);
        (pending, events, id)
    }

    #[tokio::test]
    async fn resolve_interaction_enforces_owner_only_wrong_kind_and_not_pending() {
        let (pending, events, id) = pending_permission_request(true).await;
        let non_owner = WorkerRequestAuth {
            is_owner: false,
            ..Default::default()
        };
        let error = resolve_interaction(
            id,
            InteractionResponse::Permission(PermissionDecision::AllowOnce),
            &non_owner,
            false,
            &pending,
            &events,
        )
        .expect_err("owner-only permission must reject non-owner");
        assert!(error.contains("only the Host Owner"), "{error}");

        let owner = WorkerRequestAuth::default();
        let status = resolve_interaction(
            id,
            InteractionResponse::Plan(PlanDecision::Deny),
            &owner,
            false,
            &pending,
            &events,
        )
        .expect("wrong kind should be a status");
        assert_eq!(status, InteractionReplyStatus::WrongKind);
        assert!(mutex_lock(&pending).requests.contains_key(&id));

        let status = resolve_interaction(
            id + 1,
            InteractionResponse::Permission(PermissionDecision::AllowOnce),
            &owner,
            false,
            &pending,
            &events,
        )
        .expect("unknown interaction");
        assert_eq!(status, InteractionReplyStatus::NotPending);
    }
}
