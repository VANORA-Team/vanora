//! Request and response channel for headless frontend interactions.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

const MAX_INTERACTION_ID: u64 = (1 << 53) - 1;

/// An interaction a frontend must resolve before the agent can continue.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionKind {
    /// Ask the user a question, optionally offering a fixed set of choices.
    Question {
        question: String,
        choices: Vec<String>,
    },
    /// Ask whether a tool call is allowed to run.
    Permission { tool_name: String, input: Value },
    /// Ask the user to approve a plan before the agent acts on it.
    PlanApproval { plan: String },
}

/// A frontend's answer to an interaction request.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum InteractionResponse {
    Answer(String),
    Permission(PermissionDecision),
    Plan(PlanDecision),
}

/// The outcome of a tool permission prompt.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

/// The user's answer to a plan approval prompt.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanDecision {
    /// Run the plan without further prompts.
    Execute,
    /// Run the plan but keep approving each edit.
    AcceptEdits,
    /// Do not run the plan; stay in the planning turn.
    KeepPlanning,
    Deny,
}

/// The agent-side handle for requesting decisions from a frontend.
#[derive(Clone, Debug)]
pub struct InteractionClient {
    sender: mpsc::Sender<PendingInteraction>,
    withdrawn: mpsc::UnboundedSender<u64>,
    id_allocator: InteractionIdAllocator,
}

/// Session-scoped source of unique interaction IDs.
///
/// A headless server can create a fresh interaction channel for each prompt
/// while keeping IDs unique across prompts, so a delayed reply cannot resolve
/// a request from a later prompt.
#[derive(Clone, Debug)]
pub struct InteractionIdAllocator {
    next_id: Arc<AtomicU64>,
}

impl InteractionIdAllocator {
    /// Create an allocator whose first generated ID is 1.
    pub fn new() -> Self {
        Self::starting_at(1)
    }

    /// Start a remote worker's sequence from a fresh random seed. The sequence
    /// has room to advance while keeping IDs exactly representable in JavaScript.
    pub fn for_remote(seed: u64) -> Self {
        Self::starting_at((seed & (MAX_INTERACTION_ID >> 1)) + 1)
    }

    fn starting_at(first_id: u64) -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(first_id)),
        }
    }

    fn allocate(&self) -> Result<u64> {
        self.next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| match id {
                ..=MAX_INTERACTION_ID => Some(id + 1),
                _ => None,
            })
            .map_err(|_| anyhow!("interaction IDs exhausted"))
    }
}

impl Default for InteractionIdAllocator {
    fn default() -> Self {
        Self::new()
    }
}

/// The frontend-side end of an interaction channel.
pub struct InteractionReceiver {
    receiver: mpsc::Receiver<PendingInteraction>,
    withdrawn: mpsc::UnboundedReceiver<u64>,
}

/// One event delivered to a frontend interaction receiver.
#[derive(Debug)]
pub enum InteractionEvent {
    /// A new request the frontend must resolve.
    Request(InteractionRequest),
    /// The agent stopped waiting for this request, for example because the
    /// turn was cancelled. The frontend should remove the pending prompt.
    Withdrawn(u64),
}

/// A pending request delivered to the frontend.
pub struct InteractionRequest {
    id: u64,
    kind: InteractionKind,
    responder: oneshot::Sender<InteractionResponse>,
}

impl std::fmt::Debug for InteractionRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InteractionRequest")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

struct PendingInteraction {
    id: u64,
    kind: InteractionKind,
    responder: oneshot::Sender<InteractionResponse>,
}

impl InteractionClient {
    /// Create a bounded interaction channel between an agent and a frontend.
    pub fn channel() -> (Self, InteractionReceiver) {
        Self::channel_with_allocator(InteractionIdAllocator::new())
    }

    /// Create a channel that draws request IDs from a shared allocator.
    pub fn channel_with_allocator(
        id_allocator: InteractionIdAllocator,
    ) -> (Self, InteractionReceiver) {
        let (sender, receiver) = mpsc::channel(32);
        let (withdrawn, withdrawn_receiver) = mpsc::unbounded_channel();
        (
            Self {
                sender,
                withdrawn,
                id_allocator,
            },
            InteractionReceiver {
                receiver,
                withdrawn: withdrawn_receiver,
            },
        )
    }

    /// Send an interaction to the frontend and wait for its response.
    pub async fn request(&self, kind: InteractionKind) -> Result<InteractionResponse> {
        let id = self.id_allocator.allocate()?;
        let expected_kind = kind.clone();
        let (responder, response) = oneshot::channel();

        self.sender
            .send(PendingInteraction {
                id,
                kind,
                responder,
            })
            .await
            .map_err(|_| {
                anyhow!("cannot deliver interaction request {id}: no receiver is available")
            })?;

        // A cancelled tool call drops this future while the frontend may still
        // show the prompt. Tell the frontend to withdraw it instead of leaving
        // a prompt whose answer can no longer be used.
        let mut withdraw = WithdrawOnDrop {
            sender: self.withdrawn.clone(),
            id,
            armed: true,
        };
        let response = response
            .await
            .map_err(|_| anyhow!("interaction request {id} was dropped without a response"))?;
        withdraw.armed = false;

        ensure_response_matches(id, &expected_kind, &response)?;
        Ok(response)
    }
}

struct WithdrawOnDrop {
    sender: mpsc::UnboundedSender<u64>,
    id: u64,
    armed: bool,
}

impl Drop for WithdrawOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.sender.send(self.id);
        }
    }
}

impl InteractionReceiver {
    /// Wait for the next request or withdrawal. Returns `None` after all
    /// clients have been dropped and every queued withdrawal was delivered.
    pub async fn recv(&mut self) -> Option<InteractionEvent> {
        let mut requests_open = true;
        let mut withdrawals_open = true;
        loop {
            if !requests_open && !withdrawals_open {
                return None;
            }
            tokio::select! {
                biased;
                pending = self.receiver.recv(), if requests_open => match pending {
                    Some(pending) => {
                        return Some(InteractionEvent::Request(InteractionRequest {
                            id: pending.id,
                            kind: pending.kind,
                            responder: pending.responder,
                        }));
                    }
                    None => requests_open = false,
                },
                id = self.withdrawn.recv(), if withdrawals_open => match id {
                    Some(id) => return Some(InteractionEvent::Withdrawn(id)),
                    None => withdrawals_open = false,
                },
            }
        }
    }
}

impl InteractionRequest {
    /// Return the identifier assigned by this channel's allocator.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Return the interaction to present to the user.
    pub fn kind(&self) -> &InteractionKind {
        &self.kind
    }

    /// Check a reply without consuming the pending request.
    pub fn validate_response(&self, response: &InteractionResponse) -> Result<()> {
        ensure_response_matches(self.id, &self.kind, response)
    }

    /// Resolve this request. Dropping a request without calling this method
    /// closes its response channel, which makes the waiting client return an
    /// error instead of treating the missing decision as permission.
    pub fn respond(self, response: InteractionResponse) -> Result<()> {
        self.validate_response(&response)?;
        self.responder.send(response).map_err(|_| {
            anyhow!(
                "interaction request {} no longer has a waiting client",
                self.id
            )
        })
    }
}

fn ensure_response_matches(
    id: u64,
    kind: &InteractionKind,
    response: &InteractionResponse,
) -> Result<()> {
    let matches = matches!(
        (kind, response),
        (
            InteractionKind::Question { .. },
            InteractionResponse::Answer(_)
        ) | (
            InteractionKind::Permission { .. },
            InteractionResponse::Permission(_)
        ) | (
            InteractionKind::PlanApproval { .. },
            InteractionResponse::Plan(_)
        )
    );

    if matches {
        Ok(())
    } else {
        Err(anyhow!(
            "interaction request {id} received a response of the wrong kind"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_approval_accepts_only_plan_decisions() {
        let kind = InteractionKind::PlanApproval {
            plan: "1. Port the plan prompt".to_owned(),
        };
        for decision in [
            PlanDecision::Execute,
            PlanDecision::AcceptEdits,
            PlanDecision::KeepPlanning,
            PlanDecision::Deny,
        ] {
            assert!(
                ensure_response_matches(1, &kind, &InteractionResponse::Plan(decision)).is_ok()
            );
        }

        let error = ensure_response_matches(
            1,
            &kind,
            &InteractionResponse::Permission(PermissionDecision::AllowOnce),
        )
        .expect_err("a permission decision must not answer a plan approval");
        assert!(
            error.to_string().contains("wrong kind"),
            "unexpected error: {error:#}"
        );
        assert!(
            ensure_response_matches(1, &kind, &InteractionResponse::Answer("yes".to_owned()))
                .is_err()
        );

        let permission = InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: Value::Null,
        };
        assert!(
            ensure_response_matches(
                2,
                &permission,
                &InteractionResponse::Plan(PlanDecision::Deny)
            )
            .is_err()
        );
    }

    #[test]
    fn interaction_ids_advance_and_stop_at_javascript_safe_limit() {
        assert_eq!(InteractionIdAllocator::new().allocate().unwrap(), 1);
        let remote = InteractionIdAllocator::for_remote(u64::MAX);
        assert_eq!(remote.allocate().unwrap(), 1 << 52);
        assert_eq!(remote.clone().allocate().unwrap(), (1 << 52) + 1);

        let last = InteractionIdAllocator::starting_at(MAX_INTERACTION_ID);
        assert_eq!(last.allocate().unwrap(), MAX_INTERACTION_ID);
        assert!(last.allocate().is_err());
    }
}
