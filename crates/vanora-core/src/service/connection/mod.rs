//! One client attached to one session, whatever carries the connection.
//!
//! A transport authenticates the client, opens the session and starts an
//! [`Attachment`]. From then on it passes in the JSON text records it
//! receives ([`ConnectionInput`]), sends the ones it takes from the queue
//! ([`ConnectionOutput`]), and closes once the service ends the attachment
//! ([`ConnectionGuard`]). Command admission and ordering, idempotent
//! requests, event replay and resync, pending interactions, presence, Host
//! coordination and grant revocation are the same for every transport.

mod dispatch;
mod events;
mod output;
mod subagents;

use std::sync::Arc;

use futures_util::future::BoxFuture;
use tokio::{
    sync::{broadcast, mpsc, watch},
    task::JoinSet,
    time::{Instant, Interval, MissedTickBehavior},
};

pub(crate) use output::{
    ConnectionOutbound, ConnectionOutput, ConnectionQueueMetrics, ConnectionQueueTotals,
    NextOutput, OUTBOUND_CAPACITY, OUTBOUND_CONTROL_RESERVE_RECORDS, OUTBOUND_MAX_BYTES,
    output_queue,
};

use crate::protocol::commands::parse_websocket_input;
use crate::protocol::connection::SubscriptionOptions;
use crate::protocol::{
    MAX_RPC_REQUEST_ID_BYTES, MessageAuthor, RpcCommand, RpcInputRecord, RpcRequestType,
    RpcResponse, RpcWebSocketInput,
};
use crate::runtime::{SessionId, session_rpc::SessionHistoryFormat};
use crate::service::access::{
    AuthenticatedPrincipal, RpcAccess, active_grant_for_connection, authorize_rpc_input,
    grant_recheck_delay,
};
use crate::service::grants::{SessionGrantId, SessionGrantPermission, SessionGrantStore};
use crate::service::session_worker::{is_host_coordination_reply, wait_for_worker_shutdown};
use crate::service::sessions::{HostCoordinationTicket, WorkerRequestAuth};
use crate::service::{SessionHandle, SessionManager};
use dispatch::{DispatchAccess, Input, RpcRequest, dispatch_requests};
use events::EventDelivery;
use output::Audience;

/// Records one connection may have waiting for its dispatcher.
pub(crate) const INBOUND_CAPACITY: usize = 64;

/// Knows which sessions a delegated Host task owns. Their conversation takes
/// only the task's own controls.
pub(crate) trait TaskSessions: Send + Sync + 'static {
    /// Whether `session` belongs to a task, or that cannot be ruled out.
    fn owns(&self, session: SessionId) -> BoxFuture<'_, bool>;
}

/// Everything the service needs to attach an authenticated client.
pub(crate) struct Attachment {
    pub(crate) session: SessionHandle,
    pub(crate) sessions: SessionManager,
    pub(crate) task_sessions: Arc<dyn TaskSessions>,
    pub(crate) grants: Arc<SessionGrantStore>,
    pub(crate) principal: Arc<AuthenticatedPrincipal>,
    pub(crate) author: MessageAuthor,
    /// Subscribed before the client was authorized, so no revocation is lost.
    pub(crate) revocations: broadcast::Receiver<SessionGrantId>,
    pub(crate) options: SubscriptionOptions,
}

struct HostCoordinationLease(HostCoordinationTicket);

impl Drop for HostCoordinationLease {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl Attachment {
    /// Register the client with its session and start delivering records to
    /// `outbound`. The attachment ends when the guard is dropped.
    pub(crate) fn start(self, outbound: ConnectionOutbound) -> (ConnectionInput, ConnectionGuard) {
        let Self {
            session,
            sessions,
            task_sessions,
            grants,
            principal,
            author,
            revocations,
            options,
        } = self;
        let session_id = session.session_id();
        // Register presence before subscribing so peers see the join and snapshots
        // include this connection immediately.
        let participant_lease = session.participants.attach(author.clone());
        // Install the new owner before subscribing so its initial snapshot
        // includes interactions left pending on the previous connection.
        let lease = options
            .host_coordination
            .then(|| HostCoordinationLease(session.host_coordination.attach()));
        let host_coordination = lease.as_ref().map(|lease| lease.0.clone());
        let stream_subagents = options.subagents
            && !matches!(
                &*principal,
                AuthenticatedPrincipal::Grant { grant, .. }
                    if matches!(
                        grant.permission,
                        SessionGrantPermission::View | SessionGrantPermission::Message
                    )
            );
        outbound.set_audience(Audience {
            session_id,
            host_coordination: host_coordination.clone(),
            vanora_extensions: options.vanora_extensions,
        });

        let mut tasks = JoinSet::new();
        let (delivery, switcher, shutdown) =
            EventDelivery::subscribe(&session, options.after, stream_subagents, outbound.clone());
        tasks.spawn(delivery.run());

        let (requests, receiver) = mpsc::channel(INBOUND_CAPACITY);
        tasks.spawn(dispatch_requests(
            receiver,
            session,
            outbound.clone(),
            sessions,
            task_sessions,
            switcher,
            DispatchAccess {
                host_coordination: host_coordination.clone(),
                paired_input_store: matches!(&*principal, AuthenticatedPrincipal::Paired(_))
                    .then(|| Arc::clone(&grants)),
                grants: Arc::clone(&grants),
                auth: WorkerRequestAuth {
                    author: Some(author),
                    is_owner: matches!(&*principal, AuthenticatedPrincipal::Owner),
                    history_format: if options.pi_history {
                        SessionHistoryFormat::PiJsonl
                    } else {
                        SessionHistoryFormat::VanoraWebSocket
                    },
                },
                participant_lease,
            },
        ));

        let mut recheck = tokio::time::interval_at(
            Instant::now() + grant_recheck_delay(&principal),
            std::time::Duration::from_secs(1),
        );
        recheck.set_missed_tick_behavior(MissedTickBehavior::Delay);
        (
            ConnectionInput {
                requests,
                outbound,
                principal: Arc::clone(&principal),
                grants: Arc::clone(&grants),
                session_id,
                host_coordination,
            },
            ConnectionGuard {
                principal,
                grants,
                session_id,
                revocations,
                recheck,
                shutdown,
                _tasks: tasks,
                _lease: lease,
            },
        )
    }
}

/// Why the service ended an attachment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConnectionEnd {
    /// The device or grant lost its access.
    Revoked,
    /// The session's worker stopped.
    WorkerStopped,
}

/// Keeps an attachment running and tells when the service ends it.
pub(crate) struct ConnectionGuard {
    principal: Arc<AuthenticatedPrincipal>,
    grants: Arc<SessionGrantStore>,
    /// The session the client was admitted to. A grant covers no other, so
    /// owner session switches do not change it.
    session_id: SessionId,
    revocations: broadcast::Receiver<SessionGrantId>,
    recheck: Interval,
    shutdown: watch::Receiver<watch::Receiver<bool>>,
    _tasks: JoinSet<()>,
    _lease: Option<HostCoordinationLease>,
}

impl ConnectionGuard {
    /// Resolves when the client must be disconnected from the session.
    pub(crate) async fn ended(&mut self) -> ConnectionEnd {
        let (owner, grant_id) = match &*self.principal {
            AuthenticatedPrincipal::Owner => (true, None),
            AuthenticatedPrincipal::Paired(_) => (false, None),
            AuthenticatedPrincipal::Grant { grant, .. } => (false, Some(grant.id)),
        };
        loop {
            let active = tokio::select! {
                biased;
                () = attached_worker_stopped(&mut self.shutdown) => {
                    return ConnectionEnd::WorkerStopped;
                }
                revocation = self.revocations.recv(), if grant_id.is_some() => match revocation {
                    Ok(revoked_id) => Some(revoked_id) != grant_id,
                    Err(broadcast::error::RecvError::Lagged(_)) => self.grant_active(),
                    Err(broadcast::error::RecvError::Closed) => false,
                },
                _ = self.recheck.tick(), if !owner => match &*self.principal {
                    AuthenticatedPrincipal::Owner => true,
                    AuthenticatedPrincipal::Paired(id) => {
                        matches!(self.grants.lan_device_active(id), Ok(true))
                    }
                    AuthenticatedPrincipal::Grant { .. } => self.grant_active(),
                },
            };
            if !active {
                return ConnectionEnd::Revoked;
            }
        }
    }

    fn grant_active(&self) -> bool {
        matches!(
            active_grant_for_connection(&self.principal, self.session_id, &self.grants),
            Ok(Some(_))
        )
    }
}

/// Wait for the currently attached worker, following owner session switches.
async fn attached_worker_stopped(shutdown_updates: &mut watch::Receiver<watch::Receiver<bool>>) {
    loop {
        let mut worker_shutdown = shutdown_updates.borrow_and_update().clone();
        tokio::select! {
            biased;
            changed = shutdown_updates.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = wait_for_worker_shutdown(&mut worker_shutdown) => return,
        }
    }
}

/// What the transport does after passing in a record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub(crate) enum InputFlow {
    Continue,
    /// The attachment no longer takes records.
    Closed,
    /// The client lost its access while it sent the record.
    Revoked,
}

impl InputFlow {
    fn open(open: bool) -> Self {
        if open { Self::Continue } else { Self::Closed }
    }
}

/// Admits one client's records in the order it sent them.
pub(crate) struct ConnectionInput {
    requests: mpsc::Sender<Input>,
    outbound: ConnectionOutbound,
    principal: Arc<AuthenticatedPrincipal>,
    grants: Arc<SessionGrantStore>,
    session_id: SessionId,
    host_coordination: Option<HostCoordinationTicket>,
}

impl ConnectionInput {
    /// Admit one JSON text record, or answer why it is refused. Waits while
    /// too many earlier records are still being handled.
    pub(crate) async fn receive(&self, text: &str) -> InputFlow {
        let input = match self.admit(text) {
            Ok(Some(input)) => input,
            Ok(None) => return InputFlow::Revoked,
            Err(refusal) => return InputFlow::open(self.outbound.respond(*refusal).await),
        };
        InputFlow::open(self.requests.send(input).await.is_ok())
    }

    /// Answer a message that carries no JSON text record.
    pub(crate) async fn refuse(&self, reason: &str) -> InputFlow {
        let refusal = RpcResponse::failure(None, "parse", reason);
        InputFlow::open(self.outbound.respond(refusal).await)
    }

    /// The admitted record, its refusal, or `None` when access was revoked.
    fn admit(&self, text: &str) -> Result<Option<Input>, Box<RpcResponse>> {
        let (record, request_id, isolated) = match parse_websocket_input(text)? {
            RpcWebSocketInput::Request(envelope) => (
                RpcInputRecord::Command(envelope.command),
                Some(envelope.request_id),
                envelope.request_type == RpcRequestType::IsolatedPrompt,
            ),
            RpcWebSocketInput::Record(record) => (record, None, false),
            RpcWebSocketInput::SideQuestion(request) => {
                // A side question asks the model with the whole
                // conversation, like a prompt that writes nothing,
                // so guests who cannot prompt cannot ask one.
                let allowed = match &*self.principal {
                    AuthenticatedPrincipal::Owner | AuthenticatedPrincipal::Paired(_) => true,
                    AuthenticatedPrincipal::Grant { grant, .. } => {
                        grant.permission == SessionGrantPermission::Full
                    }
                };
                return if allowed {
                    Ok(Some(Input::SideQuestion(request)))
                } else {
                    Err(Box::new(RpcResponse::failure(
                        request.id().map(str::to_owned),
                        request.command_name(),
                        "permission denied: grant does not allow side questions",
                    )))
                };
            }
        };
        if isolated && !matches!(&record, RpcInputRecord::Command(RpcCommand::Prompt { .. })) {
            return Err(refuse_record(
                &record,
                "an isolated prompt envelope accepts only a prompt command",
            ));
        }
        if is_host_coordination_reply(&record)
            && !self
                .host_coordination
                .as_ref()
                .is_some_and(HostCoordinationTicket::is_active)
        {
            return Err(refuse_record(
                &record,
                "This connection does not coordinate Host tasks",
            ));
        }
        if request_id.as_deref().is_some_and(|request_id| {
            request_id.trim().is_empty() || request_id.len() > MAX_RPC_REQUEST_ID_BYTES
        }) {
            return Err(refuse_record(
                &record,
                format!("requestId must contain 1 to {MAX_RPC_REQUEST_ID_BYTES} UTF-8 bytes"),
            ));
        }
        match authorize_rpc_input(&self.principal, &record, self.session_id, &self.grants) {
            Ok(RpcAccess::Allowed) => {}
            Ok(RpcAccess::Forbidden) => {
                return Err(refuse_record(
                    &record,
                    "permission denied: grant does not allow this RPC",
                ));
            }
            Ok(RpcAccess::Revoked) | Err(_) => return Ok(None),
        }
        // View grants are restricted to read-only RPCs, which are
        // naturally idempotent. Skipping the shared mutating ledger
        // prevents a view-only peer from starving owner/full
        // requests across the 1,024-entry retention window.
        let request_id = request_id.filter(|_| {
            !matches!(
                &*self.principal,
                AuthenticatedPrincipal::Grant { grant, .. }
                    if grant.permission == SessionGrantPermission::View
            )
        });
        Ok(Some(Input::Rpc(RpcRequest {
            record,
            request_id,
            isolated,
        })))
    }
}

/// The failure for a record the transport could not pass in, correlated to it
/// where possible.
pub(crate) fn refuse_text(text: &str, reason: &str) -> Box<RpcResponse> {
    match parse_websocket_input(text) {
        Ok(RpcWebSocketInput::Request(envelope)) => {
            refuse_record(&RpcInputRecord::Command(envelope.command), reason)
        }
        Ok(RpcWebSocketInput::Record(record)) => refuse_record(&record, reason),
        Ok(RpcWebSocketInput::SideQuestion(request)) => Box::new(RpcResponse::failure(
            request.id().map(str::to_owned),
            request.command_name(),
            reason,
        )),
        Err(refusal) => refusal,
    }
}

fn refuse_record(record: &RpcInputRecord, reason: impl Into<String>) -> Box<RpcResponse> {
    let (id, command) = rpc_correlation(record);
    Box::new(RpcResponse::failure(id, command, reason))
}

fn rpc_correlation(record: &RpcInputRecord) -> (Option<String>, String) {
    match record {
        RpcInputRecord::Command(command) => (
            command.id().map(str::to_owned),
            command.command_name().to_owned(),
        ),
        RpcInputRecord::InteractionResponse(_) => (None, "interaction_response".to_owned()),
    }
}
