//! Request and response channel for headless frontend interactions.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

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
}

/// A frontend's answer to an interaction request.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum InteractionResponse {
    Answer(String),
    Permission(PermissionDecision),
}

/// The outcome of a tool permission prompt.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

/// The agent-side handle for requesting decisions from a frontend.
#[derive(Clone, Debug)]
pub struct InteractionClient {
    sender: mpsc::Sender<PendingInteraction>,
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
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
        }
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
}

/// A pending request delivered to the frontend.
pub struct InteractionRequest {
    id: u64,
    kind: InteractionKind,
    responder: oneshot::Sender<InteractionResponse>,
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
        (
            Self {
                sender,
                id_allocator,
            },
            InteractionReceiver { receiver },
        )
    }

    /// Send an interaction to the frontend and wait for its response.
    pub async fn request(&self, kind: InteractionKind) -> Result<InteractionResponse> {
        let id = self.id_allocator.next_id.fetch_add(1, Ordering::Relaxed);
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

        let response = response
            .await
            .map_err(|_| anyhow!("interaction request {id} was dropped without a response"))?;

        ensure_response_matches(id, &expected_kind, &response)?;
        Ok(response)
    }
}

impl InteractionReceiver {
    /// Wait for the next interaction request. Returns `None` after all clients
    /// have been dropped.
    pub async fn recv(&mut self) -> Option<InteractionRequest> {
        self.receiver
            .recv()
            .await
            .map(|pending| InteractionRequest {
                id: pending.id,
                kind: pending.kind,
                responder: pending.responder,
            })
    }
}

impl InteractionRequest {
    /// Return this request's unique channel-local identifier.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Return the interaction to present to the user.
    pub fn kind(&self) -> &InteractionKind {
        &self.kind
    }

    /// Resolve this request. Dropping a request without calling this method
    /// closes its response channel, which makes the waiting client return an
    /// error instead of treating the missing decision as permission.
    pub fn respond(self, response: InteractionResponse) -> Result<()> {
        ensure_response_matches(self.id, &self.kind, &response)?;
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
