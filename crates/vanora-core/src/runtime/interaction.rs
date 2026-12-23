//! Request and response channel for headless frontend interactions.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use anyhow::{Result, anyhow};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use crate::runtime::queue::{AgentQueueHandle, BackgroundInputSender};

const MAX_INTERACTION_ID: u64 = (1 << 53) - 1;

pub use crate::protocol::{
    AskAnswer, AskOption, AskQuestion, InteractionKind, InteractionResponse, InteractionTarget,
    PermissionDecision, PlanDecision,
};

/// The agent-side handle for requesting decisions from a frontend.
#[derive(Clone)]
pub struct InteractionClient {
    sender: mpsc::Sender<PendingInteraction>,
    withdrawn: mpsc::UnboundedSender<u64>,
    id_allocator: InteractionIdAllocator,
    queue: Option<AgentQueueHandle>,
    deferred_capacity: Arc<Semaphore>,
    sandbox_review: bool,
    host_coordination: Option<Arc<AtomicBool>>,
    subagent_step: Option<crate::runtime::subagent_runtime::StepProgress>,
    tool_call_id: Option<Arc<str>>,
    background: bool,
    background_author: Option<crate::protocol::MessageAuthor>,
    submission_ref: Option<Arc<str>>,
    multi_user: Option<Arc<crate::runtime::multi_user::MultiUserContext>>,
    redactor: Option<Arc<crate::runtime::privacy::SecretRedactor>>,
}

impl std::fmt::Debug for InteractionClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InteractionClient")
            .finish_non_exhaustive()
    }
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
    kind: Box<InteractionKind>,
    tool_call_id: Option<Arc<str>>,
    background: bool,
    submission_ref: Option<Arc<str>>,
    responder: InteractionResponder,
}

impl std::fmt::Debug for InteractionRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InteractionRequest")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("tool_call_id", &self.tool_call_id)
            .field("background", &self.background)
            .field("submission_ref", &self.submission_ref)
            .finish_non_exhaustive()
    }
}

struct PendingInteraction {
    id: u64,
    kind: InteractionKind,
    tool_call_id: Option<Arc<str>>,
    background: bool,
    submission_ref: Option<Arc<str>>,
    responder: InteractionResponder,
}

enum InteractionResponder {
    Waiting(oneshot::Sender<(InteractionResponse, Option<crate::protocol::MessageAuthor>)>),
    Deferred {
        target: BackgroundInputSender,
        _permit: OwnedSemaphorePermit,
    },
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
                queue: None,
                deferred_capacity: Arc::new(Semaphore::new(16)),
                // Native clients must send AllowScopedOnce to approve additional resources.
                sandbox_review: true,
                host_coordination: None,
                subagent_step: None,
                tool_call_id: None,
                background: false,
                background_author: None,
                submission_ref: None,
                multi_user: None,
                redactor: None,
            },
            InteractionReceiver {
                receiver,
                withdrawn: withdrawn_receiver,
            },
        )
    }

    pub fn with_sandbox_review(mut self, supported: bool) -> Self {
        self.sandbox_review = supported;
        self
    }

    pub(crate) fn supports_sandbox_review(&self) -> bool {
        self.sandbox_review
    }

    pub(crate) fn with_multi_user(
        mut self,
        multi_user: Arc<crate::runtime::multi_user::MultiUserContext>,
        redactor: Arc<crate::runtime::privacy::SecretRedactor>,
    ) -> Self {
        self.multi_user = Some(multi_user);
        self.redactor = Some(redactor);
        self
    }

    pub(crate) fn multi_user(&self) -> Option<&crate::runtime::multi_user::MultiUserContext> {
        self.multi_user.as_deref()
    }

    pub(crate) fn redactor(&self) -> Option<&crate::runtime::privacy::SecretRedactor> {
        self.redactor.as_deref()
    }

    /// Stamp requests with the idempotent submission that started the run.
    ///
    /// The reference is immutable across clones, including background and
    /// subagent clients, so a delayed request cannot acquire a later run's origin.
    pub(crate) fn with_submission_ref(mut self, submission_ref: Option<&str>) -> Self {
        self.submission_ref = submission_ref.filter(|id| !id.is_empty()).map(Arc::from);
        self
    }

    /// Return the submission reference stamped on this client, when any.
    ///
    /// Only a run started by an isolated submission has one. Read-only for the
    /// caller: the value is set once by the Host from the request envelope and
    /// is never derived from conversation content or user-supplied identifiers.
    pub(crate) fn submission_ref(&self) -> Option<&str> {
        self.submission_ref.as_deref()
    }

    pub(crate) fn attach_queue(mut self, queue: AgentQueueHandle) -> Self {
        self.queue = Some(queue);
        self
    }

    /// Enable Host coordination when an authorized frontend can handle its requests.
    pub fn with_host_coordination(mut self, available: Arc<AtomicBool>) -> Self {
        self.host_coordination = Some(available);
        self
    }

    pub(crate) fn host_coordination_available(&self) -> bool {
        self.host_coordination
            .as_ref()
            .is_some_and(|available| available.load(Ordering::Acquire))
    }

    pub(crate) fn blocking_only(&self) -> Self {
        let mut client = self.clone();
        client.queue = None;
        client
    }

    /// Scope an interaction client to a background subagent or workflow run so
    /// foreground turn completion does not discard its pending approvals.
    pub fn for_background(&self) -> Self {
        let mut client = self.blocking_only();
        if !self.background {
            // The initiating turn may end before a child requests approval.
            client.background_author = self
                .multi_user
                .as_ref()
                .and_then(|ctx| ctx.active_trigger_author());
        }
        client.background = true;
        client
    }

    pub(crate) fn for_subagent(
        &self,
        step: Option<&crate::runtime::subagent_runtime::StepProgress>,
    ) -> Self {
        let mut client = self.blocking_only();
        client.subagent_step = step.cloned();
        client.tool_call_id = None;
        client
    }

    pub(crate) fn for_tool_call(&self, id: &str) -> Self {
        let mut client = self.clone();
        if client.tool_call_id.as_deref() != Some(id) {
            client.tool_call_id = Some(Arc::from(id));
        }
        client
    }

    /// Post questions and deliver their answers as a later input to the session.
    pub(crate) fn defer_questions(
        &self,
        questions: Vec<AskQuestion>,
        target: Option<InteractionTarget>,
    ) -> Result<u64> {
        let sender_target = self.queue.as_ref()
            .and_then(AgentQueueHandle::background_sender)
            .ok_or_else(|| anyhow!("this run has no asynchronous answer route; ask in your reply or use blocking: true with an interactive frontend"))?;
        let permit = Arc::clone(&self.deferred_capacity)
            .try_acquire_owned()
            .map_err(|_| anyhow!("too many unanswered questions in this session"))?;
        let id = self.id_allocator.allocate()?;
        self.sender
            .try_send(PendingInteraction {
                id,
                kind: InteractionKind::ask_targeted(questions, target),
                tool_call_id: self.tool_call_id.clone(),
                background: self.background,
                submission_ref: self.submission_ref.clone(),
                responder: InteractionResponder::Deferred {
                    target: sender_target,
                    _permit: permit,
                },
            })
            .map_err(|_| anyhow!("cannot deliver interaction request {id} to the frontend"))?;
        Ok(id)
    }

    /// Send an interaction to the frontend and wait for its response.
    pub async fn request(&self, kind: InteractionKind) -> Result<InteractionResponse> {
        let (response, _) = self.request_authored(kind).await?;
        Ok(response)
    }

    /// Send an interaction to the frontend and wait for both its response and
    /// optional server-authoritative responder identity (for multi-user `ask`).
    pub(crate) async fn request_authored(
        &self,
        mut kind: InteractionKind,
    ) -> Result<(InteractionResponse, Option<crate::protocol::MessageAuthor>)> {
        let scoped = kind.is_scoped_permission() || kind.is_resource_request();
        if let InteractionKind::Permission {
            ref mut input,
            ref mut requested_by,
            ref mut owner_only,
            ..
        } = kind
            && (scoped
                || self
                    .multi_user
                    .as_ref()
                    .is_some_and(|ctx| ctx.is_privacy_enforced()))
        {
            *owner_only = true;
            if requested_by.is_none() {
                *requested_by = if self.background {
                    self.background_author.clone()
                } else {
                    self.multi_user
                        .as_ref()
                        .and_then(|ctx| ctx.active_trigger_author())
                };
            }
            if let Some(redactor) = &self.redactor {
                let original = scoped.then(|| input.clone());
                redactor.redact_json_value(input);
                if original.as_ref().is_some_and(|original| original != input) {
                    return Err(anyhow!(
                        "cannot present the complete sandbox approval without revealing private information"
                    ));
                }
            }
        }
        let _progress = match (&kind, &self.subagent_step) {
            (InteractionKind::Permission { tool_name, .. }, Some(step)) => {
                Some(step.awaiting_approval(tool_name))
            }
            _ => None,
        };
        let id = self.id_allocator.allocate()?;
        let expected_kind = kind.clone();
        let (responder, response) = oneshot::channel();

        self.sender
            .send(PendingInteraction {
                id,
                kind,
                tool_call_id: self.tool_call_id.clone(),
                background: self.background,
                submission_ref: self.submission_ref.clone(),
                responder: InteractionResponder::Waiting(responder),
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
        let (response, responder_author) = response
            .await
            .map_err(|_| anyhow!("interaction request {id} was dropped without a response"))?;
        withdraw.armed = false;

        ensure_response_matches(id, &expected_kind, &response)?;
        if is_dismissal(&expected_kind, &response) {
            return Err(anyhow!("the question was dismissed without an answer"));
        }
        // An answer is input of the active run, whichever tool or plugin asked.
        // A background agent gets its answers itself, whatever run is active.
        if matches!(expected_kind, InteractionKind::Question { .. })
            && !self.background
            && let Some(multi_user) = &self.multi_user
        {
            multi_user.note_run_input(responder_author.as_ref());
        }
        Ok((response, responder_author))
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
                            kind: Box::new(pending.kind),
                            tool_call_id: pending.tool_call_id,
                            background: pending.background,
                            submission_ref: pending.submission_ref,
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

    /// Return the provider tool call that initiated the request, when one exists.
    pub fn tool_call_id(&self) -> Option<&str> {
        self.tool_call_id.as_deref()
    }

    /// Whether the reply is delivered independently of the turn that asked.
    pub fn is_deferred(&self) -> bool {
        matches!(self.responder, InteractionResponder::Deferred { .. })
    }

    /// Whether the request originated from a background subagent or workflow run.
    pub fn is_background(&self) -> bool {
        self.background
    }

    /// Return the idempotent submission reference for this request, when any.
    pub fn submission_ref(&self) -> Option<&str> {
        self.submission_ref.as_deref()
    }

    /// Whether this request can still deliver a reply to its original run or session.
    pub fn is_pending(&self) -> bool {
        match &self.responder {
            InteractionResponder::Waiting(responder) => !responder.is_closed(),
            InteractionResponder::Deferred { target, .. } => target.is_current(),
        }
    }

    /// Check a reply without consuming the pending request.
    pub fn validate_response(&self, response: &InteractionResponse) -> Result<()> {
        ensure_response_matches(self.id, &self.kind, response)
    }

    /// Resolve this request. Dropping a request without calling this method
    /// closes its response channel, which makes the waiting client return an
    /// error instead of treating the missing decision as permission.
    pub fn respond(self, response: InteractionResponse) -> Result<()> {
        self.respond_authored(response, None)
    }

    /// Resolve this request while recording which participant supplied the
    /// answer for asynchronous `ask` replies.
    pub fn respond_authored(
        self,
        response: InteractionResponse,
        author: Option<crate::protocol::MessageAuthor>,
    ) -> Result<()> {
        self.validate_response(&response)?;
        let dismissed = is_dismissal(&self.kind, &response);
        match self.responder {
            InteractionResponder::Waiting(responder) => {
                responder.send((response, author)).map_err(|_| {
                    anyhow!(
                        "interaction request {} no longer has a waiting client",
                        self.id
                    )
                })
            }
            // The agent did not wait for this question, so there is no call to
            // fail and nothing to tell it.
            InteractionResponder::Deferred { .. } if dismissed => Ok(()),
            InteractionResponder::Deferred { target, .. } => {
                let Some(questions) = self.kind.questions() else {
                    return Err(anyhow!("only questions can be answered asynchronously"));
                };
                let answers = response
                    .answers_to(&questions)
                    .map_err(|error| anyhow!(error))?;
                let text =
                    crate::protocol::ask::deferred_answer_message(self.id, &questions, &answers);
                if author.is_some() {
                    target.send(crate::runtime::BackgroundInput::AuthoredAnswer { text, author })
                } else {
                    target.send(crate::runtime::BackgroundInput::Answer(text))
                }
            }
        }
    }
}

/// Whether `response` closes a question without answering it. Its list of
/// answers is empty, which fits no form.
fn is_dismissal(kind: &InteractionKind, response: &InteractionResponse) -> bool {
    matches!(kind, InteractionKind::Question { .. })
        && matches!(response, InteractionResponse::Answers(answers) if answers.is_empty())
}

fn ensure_response_matches(
    id: u64,
    kind: &InteractionKind,
    response: &InteractionResponse,
) -> Result<()> {
    if is_dismissal(kind, response) {
        return Ok(());
    }
    if let (
        InteractionKind::Permission { prefix_rule, .. },
        InteractionResponse::Permission(decision),
    ) = (kind, response)
    {
        let accepted = match decision {
            PermissionDecision::Deny => true,
            PermissionDecision::AllowScopedOnce => kind.is_scoped_permission(),
            PermissionDecision::AllowTurn | PermissionDecision::AllowResourcesSession => {
                kind.is_resource_request()
            }
            PermissionDecision::AllowOnce => {
                !kind.is_scoped_permission() && !kind.is_resource_request()
            }
            PermissionDecision::AllowSession => kind.allows_session(),
            PermissionDecision::AllowPrefix => kind.allows_session() && prefix_rule.is_some(),
        };
        if !accepted {
            return Err(anyhow!(
                "interaction request {id} requires an approval matching its resource scope"
            ));
        }
    }
    if let Some(questions) = kind.questions()
        && matches!(
            response,
            InteractionResponse::Answer(_) | InteractionResponse::Answers(_)
        )
    {
        return response.answers_to(&questions).map(drop).map_err(|error| {
            anyhow!("interaction request {id} received unusable answers: {error}")
        });
    }
    let matches = matches!(
        (kind, response),
        (
            InteractionKind::Permission { .. },
            InteractionResponse::Permission(_)
        ) | (
            InteractionKind::PlanApproval { .. },
            InteractionResponse::Plan(_)
        ) | (
            InteractionKind::HostCoordination { .. },
            InteractionResponse::HostCoordination(_)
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
            reason: None,
            prefix_rule: None,
            tool_name: "bash".to_owned(),
            input: serde_json::Value::Null,
            requested_by: None,
            owner_only: false,
            once_only: false,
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

    #[tokio::test]
    async fn an_empty_list_of_answers_dismisses_a_question() {
        use futures_util::FutureExt as _;

        let queue = AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let (client, mut receiver) = InteractionClient::channel();
        let client = client.attach_queue(queue.clone());
        let questions = vec![AskQuestion::free_text("Which color?")];
        let mut dismiss = async || {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected a question");
            };
            request
                .respond(InteractionResponse::Answers(Vec::new()))
                .expect("a question can be dismissed");
        };

        // A call that waits for the answer fails instead of getting one.
        let (answer, ()) = tokio::join!(
            client.request(InteractionKind::ask(questions.clone())),
            dismiss()
        );
        assert!(answer.is_err(), "{answer:?}");

        // Nobody waits for a posted question, so its session hears nothing.
        client
            .defer_questions(questions, None)
            .expect("post the question");
        dismiss().await;
        assert!(queue.next_background_input().now_or_never().is_none());
    }

    // An answer steers the run that waits for it, but not one that is only
    // active while a background agent asks.
    #[tokio::test]
    async fn a_guests_answer_counts_as_input_of_the_run_that_asked() {
        let multi_user = Arc::new(crate::runtime::multi_user::MultiUserContext::new());
        let redactor = Arc::new(crate::runtime::privacy::SecretRedactor::new());
        let (client, mut receiver) = InteractionClient::channel();
        let client = client.with_multi_user(Arc::clone(&multi_user), redactor);
        let guest = crate::protocol::MessageAuthor::new(
            "grant:alice",
            "Alice",
            crate::protocol::ParticipantRole::Message,
        );
        for (client, steered) in [(client.for_background(), false), (client, true)] {
            let question = InteractionKind::ask(vec![AskQuestion::free_text("Which color?")]);
            let (answer, ()) = tokio::join!(client.request(question), async {
                let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                    panic!("expected a question");
                };
                let answer = InteractionResponse::Answer("Red".to_owned());
                request
                    .respond_authored(answer, Some(guest.clone()))
                    .expect("the question is pending");
            });
            answer.expect("answer to the question");
            assert_eq!(multi_user.is_collaborator_run(), steered);
        }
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
