//! Delivery and resolution of pending stdio interaction requests.

use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{Arc, Mutex},
};

use crate::protocol::{
    InteractionReplyStatus, InteractionRequestMessage, InteractionRequestType,
    InteractionResolvedMessage, InteractionResolvedType, InteractionResponse, RpcOutputRecord,
};
use crate::runtime::{InteractionEvent, InteractionReceiver, InteractionRequest};
use anyhow::Result;

use super::{
    lock,
    stdio::{Output, write_record},
};

pub(super) type PendingInteractions = Arc<Mutex<PendingInteractionState>>;

#[derive(Default)]
pub(super) struct PendingInteractionState {
    requests: HashMap<u64, InteractionRequest>,
}

pub(super) fn spawn_interaction_writer(
    mut receiver: InteractionReceiver,
    output: Output,
    pending: PendingInteractions,
) {
    tokio::spawn(async move {
        while let Some(event) = receiver.recv().await {
            match event {
                InteractionEvent::Request(request) => {
                    if !request.is_pending() {
                        continue;
                    }
                    let id = request.id();
                    let kind = request.kind().clone();
                    let mut state = lock(&pending);
                    let deferred = request.is_deferred();
                    let submission_ref = request.submission_ref().map(str::to_owned);
                    state.requests.insert(id, request);
                    let record = RpcOutputRecord::InteractionRequest(InteractionRequestMessage {
                        message_type: InteractionRequestType::Request,
                        id,
                        kind,
                        deferred,
                        submission_ref,
                    });
                    if let Err(error) = write_record(&output, &record) {
                        state.requests.remove(&id);
                        eprintln!("vanora: could not write RPC interaction: {error:#}");
                        return;
                    }
                }
                InteractionEvent::Withdrawn(id) => {
                    let mut state = lock(&pending);
                    if state.requests.remove(&id).is_none() {
                        continue;
                    }
                    let record = RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
                        message_type: InteractionResolvedType::Resolved,
                        id,
                    });
                    if let Err(error) = write_record(&output, &record) {
                        eprintln!("vanora: could not write RPC interaction withdrawal: {error:#}");
                        return;
                    }
                }
            }
        }
    });
}

pub(super) fn handle_interaction_response(
    interaction_id: u64,
    response: InteractionResponse,
    pending: &PendingInteractions,
    output: &Output,
) -> Result<InteractionReplyStatus> {
    let request = {
        let mut state = lock(pending);
        let Entry::Occupied(entry) = state.requests.entry(interaction_id) else {
            return Ok(InteractionReplyStatus::NotPending);
        };
        if let Err(error) = entry.get().validate_response(&response) {
            eprintln!("vanora: could not deliver RPC interaction response: {error:#}");
            return Ok(InteractionReplyStatus::WrongKind);
        }
        entry.remove()
    };

    let status = match request.respond(response) {
        Ok(()) => InteractionReplyStatus::Accepted,
        Err(error) => {
            eprintln!("vanora: could not deliver RPC interaction response: {error:#}");
            InteractionReplyStatus::NotPending
        }
    };
    write_record(
        output,
        &RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
            message_type: InteractionResolvedType::Resolved,
            id: interaction_id,
        }),
    )?;
    Ok(status)
}

pub(super) fn close_pending_interactions(
    pending: &PendingInteractions,
    output: &Output,
    include_deferred: bool,
) -> Result<()> {
    let ids = {
        let mut state = lock(pending);
        let mut ids = Vec::new();
        state.requests.retain(|id, request| {
            if !include_deferred
                && (request.is_deferred() || request.is_background())
                && request.is_pending()
            {
                return true;
            }
            ids.push(*id);
            false
        });
        ids
    };

    for id in ids {
        write_record(
            output,
            &RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
                message_type: InteractionResolvedType::Resolved,
                id,
            }),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[tokio::test]
    async fn wrong_kind_leaves_stdio_interaction_pending() {
        let (client, mut receiver) = crate::runtime::InteractionClient::channel();
        let waiting = tokio::spawn(async move {
            client
                .request(crate::protocol::InteractionKind::Question {
                    question: "Continue?".to_owned(),
                    choices: vec!["yes".to_owned()],
                    questions: Vec::new(),
                    target: None,
                })
                .await
        });
        let InteractionEvent::Request(request) = receiver.recv().await.unwrap() else {
            panic!("expected an interaction request");
        };
        let id = request.id();
        let pending = Arc::new(Mutex::new(PendingInteractionState::default()));
        lock(&pending).requests.insert(id, request);
        let output = Arc::new(Mutex::new(io::stdout()));

        assert_eq!(
            handle_interaction_response(
                id,
                InteractionResponse::Permission(crate::protocol::PermissionDecision::Deny),
                &pending,
                &output,
            )
            .unwrap(),
            InteractionReplyStatus::WrongKind
        );

        let request = lock(&pending).requests.remove(&id).unwrap();
        let answer = InteractionResponse::Answer("yes".to_owned());
        request.respond(answer.clone()).unwrap();
        assert_eq!(waiting.await.unwrap().unwrap(), answer);
        assert_eq!(
            handle_interaction_response(
                id,
                InteractionResponse::Answer("yes".to_owned()),
                &pending,
                &output,
            )
            .unwrap(),
            InteractionReplyStatus::NotPending
        );
    }
}
