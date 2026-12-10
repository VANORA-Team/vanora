//! Idempotent RPC request ledger and socket request lifecycle.

use crate::protocol::{RpcInputRecord, RpcOutputRecord, RpcResponse, serialized_json_size};
use crate::runtime::SessionId;
use anyhow::Result;
use sha2::Sha256;
use std::{collections::HashMap, sync::Arc, sync::Mutex, time::Instant};
use tokio::{sync::oneshot, sync::watch};

use crate::server::rpc_request_store::{
    ExistingRequestState, PersistentClaim, RPC_REQUEST_LEDGER_CAPACITY, RPC_REQUEST_LEDGER_TTL,
    RpcRequestStore,
};
use crate::server::sessions::{
    HostCoordinationTicket, SessionHandle, WorkerReply, WorkerRequestAuth,
    enqueue_owned_worker_request, enqueue_worker_request,
};
use crate::server::sync::mutex_lock;

use crate::server::sessions::receive_worker_reply;

use sha2::Digest;

const RPC_REQUEST_RESPONSE_MAX_BYTES: usize = 64 * 1024;
const RPC_REQUEST_LEDGER_MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Default)]
pub(crate) struct RpcRequestLedger {
    pub(crate) state: Arc<Mutex<RpcRequestLedgerState>>,
    pub(crate) persistent: Option<SessionRuntimeStore>,
}

#[derive(Clone)]
pub(crate) struct SessionRuntimeStore {
    pub(crate) session_id: SessionId,
    pub(super) store: Arc<RpcRequestStore>,
}

#[derive(Default)]
pub(crate) struct RpcRequestLedgerState {
    entries: HashMap<String, RpcRequestEntry>,
    cached_response_bytes: usize,
    /// Source of [`RpcRequestEntry::claim`] identifiers.
    next_claim: u64,
}

struct RpcRequestEntry {
    fingerprint: [u8; 32],
    /// The claim that created this entry, so a claim the database rejects
    /// removes only its own placeholder.
    claim: u64,
    completed_at: Option<Instant>,
    response_bytes: usize,
    completion: watch::Sender<Option<CachedRpcOutcome>>,
}

/// The in-memory half of a claim.
enum MemoryClaim {
    Decided(RpcRequestClaim),
    /// A placeholder now reserves the request ID while the database decides.
    Pending(u64),
}

#[derive(Clone, Debug)]
pub(crate) enum CachedRpcOutcome {
    /// Keep the larger response record out of entries that have no response.
    Response(Option<Box<RpcOutputRecord>>),
    Failure(String),
}

pub(crate) enum RpcRequestClaim {
    New,
    Existing(watch::Receiver<Option<CachedRpcOutcome>>),
    Conflict,
    Full,
}

impl RpcRequestLedger {
    /// Claim `request_id` for one execution.
    ///
    /// The ledger lock is released while the database records the claim, so
    /// a slow durable write never blocks this session's other claims or
    /// completions. A placeholder reserves the ID meanwhile: a concurrent
    /// duplicate waits on it and receives the same outcome as this claim.
    pub(crate) async fn claim(
        &self,
        request_id: &str,
        fingerprint: [u8; 32],
    ) -> std::result::Result<RpcRequestClaim, String> {
        let claim = match self.claim_in_memory(request_id, fingerprint) {
            MemoryClaim::Decided(claim) => return Ok(claim),
            MemoryClaim::Pending(claim) => claim,
        };
        let Some(persistent) = self.persistent.clone() else {
            return Ok(RpcRequestClaim::New);
        };
        let persisted_request_id = request_id.to_owned();
        let persisted = crate::server::store_thread::run(move || {
            persistent
                .store
                .claim(persistent.session_id, &persisted_request_id, fingerprint)
        })
        .await
        .and_then(|claim| claim)
        .map_err(|error| format!("{error:#}"));
        let (decided, waiter_failure) = match persisted {
            Ok(PersistentClaim::New) => return Ok(RpcRequestClaim::New),
            Ok(PersistentClaim::Conflict) => (
                Ok(RpcRequestClaim::Conflict),
                rpc_request_conflict_message(request_id),
            ),
            Ok(PersistentClaim::Full) => (Ok(RpcRequestClaim::Full), rpc_request_full_message()),
            Ok(PersistentClaim::Existing {
                fingerprint: stored_fingerprint,
                ..
            }) if stored_fingerprint != fingerprint => (
                Ok(RpcRequestClaim::Conflict),
                rpc_request_conflict_message(request_id),
            ),
            Ok(PersistentClaim::Existing {
                state: existing_state,
                ..
            }) => {
                let reason = match existing_state {
                    ExistingRequestState::CompletedWithoutCachedResponse => {
                        "this request already completed; its response is no longer cached, and it was not re-executed; inspect session history or issue a read-only query with a new requestId"
                    }
                    ExistingRequestState::OutcomeUnknownAfterRestart => {
                        "this request was in flight before a server restart; its outcome is unknown and it was not re-executed; inspect session history before submitting new work"
                    }
                };
                let (completion, receiver) =
                    watch::channel(Some(CachedRpcOutcome::Failure(reason.to_owned())));
                drop(completion);
                (Ok(RpcRequestClaim::Existing(receiver)), reason.to_owned())
            }
            Err(error) => (Err(error.clone()), error),
        };
        self.reject_pending_claim(request_id, claim, waiter_failure);
        decided
    }

    /// Drop the placeholder of a claim the database refused, so it does not
    /// outlive the claim, and give duplicates that waited on it the same answer.
    fn reject_pending_claim(&self, request_id: &str, claim: u64, failure: String) {
        let mut state = mutex_lock(&self.state);
        if state
            .entries
            .get(request_id)
            .is_some_and(|entry| entry.claim == claim)
            && let Some(entry) = state.entries.remove(request_id)
        {
            entry
                .completion
                .send_replace(Some(CachedRpcOutcome::Failure(failure)));
        }
    }

    fn claim_in_memory(&self, request_id: &str, fingerprint: [u8; 32]) -> MemoryClaim {
        let now = Instant::now();
        let mut state = mutex_lock(&self.state);
        let expired = state
            .entries
            .iter()
            .filter_map(|(request_id, entry)| {
                entry
                    .completed_at
                    .is_some_and(|completed| {
                        now.duration_since(completed) >= RPC_REQUEST_LEDGER_TTL
                    })
                    .then_some(request_id.clone())
            })
            .collect::<Vec<_>>();
        for expired_id in expired {
            remove_rpc_request_entry(&mut state, &expired_id);
        }

        if let Some(entry) = state.entries.get(request_id) {
            return MemoryClaim::Decided(if entry.fingerprint == fingerprint {
                RpcRequestClaim::Existing(entry.completion.subscribe())
            } else {
                RpcRequestClaim::Conflict
            });
        }
        if self.persistent.is_none() && state.entries.len() >= RPC_REQUEST_LEDGER_CAPACITY {
            return MemoryClaim::Decided(RpcRequestClaim::Full);
        }

        state.next_claim = state.next_claim.wrapping_add(1);
        let claim = state.next_claim;
        let (completion, _) = watch::channel(None);
        state.entries.insert(
            request_id.to_owned(),
            RpcRequestEntry {
                fingerprint,
                claim,
                completed_at: None,
                response_bytes: 0,
                completion,
            },
        );
        MemoryClaim::Pending(claim)
    }

    async fn complete(
        &self,
        request_id: &str,
        result: std::result::Result<Option<RpcOutputRecord>, String>,
    ) -> std::result::Result<Option<RpcOutputRecord>, String> {
        {
            let state = mutex_lock(&self.state);
            let Some(entry) = state.entries.get(request_id) else {
                return Err(
                    "the server dropped the idempotent request record before completion".to_owned(),
                );
            };
            if entry.completed_at.is_some() {
                return Err(
                    "the server completed the idempotent request record more than once".to_owned(),
                );
            }
        }

        // Only this completion settles the entry, and the expiry sweep keeps
        // unsettled entries, so it is still present once the mark is written.
        let result = match self.persistent.clone() {
            Some(persistent) => {
                let persisted_request_id = request_id.to_owned();
                let persisted = crate::server::store_thread::run(move || {
                    persistent
                        .store
                        .complete(persistent.session_id, &persisted_request_id)
                })
                .await
                .and_then(|completed| completed);
                match persisted {
                    Ok(()) => result,
                    Err(error) => Err(format!(
                        "the RPC may have completed, but the server could not persist its idempotency outcome ({error:#}); inspect session history before retrying"
                    )),
                }
            }
            None => result,
        };
        let (mut cached, mut response_bytes) = match result.clone() {
            Ok(response) => {
                let response_bytes = match response.as_ref() {
                    Some(response) => serialized_json_size(response).unwrap_or(usize::MAX),
                    None => 0,
                };
                if response_bytes > RPC_REQUEST_RESPONSE_MAX_BYTES {
                    (
                        CachedRpcOutcome::Failure(format!(
                            "request already completed and was not re-executed, but its response exceeds the {} byte replay-cache limit; reconnect and recover the result from session events/history, or issue a read-only query with a new requestId",
                            RPC_REQUEST_RESPONSE_MAX_BYTES
                        )),
                        0,
                    )
                } else {
                    (CachedRpcOutcome::Response(response.map(Box::new)), response_bytes)
                }
            }
            Err(error)
                if error.len().saturating_add(256) > RPC_REQUEST_RESPONSE_MAX_BYTES =>
            {
                (
                    CachedRpcOutcome::Failure(
                        "request completed with an error too large to replay; inspect session state and logs"
                            .to_owned(),
                    ),
                    0,
                )
            }
            Err(error) => {
                let response_bytes = error.len().saturating_add(256);
                (CachedRpcOutcome::Failure(error), response_bytes)
            }
        };

        let mut state = mutex_lock(&self.state);
        if state.cached_response_bytes.saturating_add(response_bytes)
            > RPC_REQUEST_LEDGER_MAX_RESPONSE_BYTES
        {
            cached = CachedRpcOutcome::Failure(
                "request already completed and was not re-executed, but the response replay cache is full; reconnect and recover the result from session events/history, or issue a read-only query with a new requestId"
                    .to_owned(),
            );
            response_bytes = 0;
        }

        let Some(entry) = state.entries.get_mut(request_id) else {
            return result;
        };
        entry.completed_at = Some(Instant::now());
        entry.response_bytes = response_bytes;
        entry.completion.send_replace(Some(cached));
        state.cached_response_bytes = state.cached_response_bytes.saturating_add(response_bytes);
        result
    }
}

fn remove_rpc_request_entry(state: &mut RpcRequestLedgerState, request_id: &str) {
    if let Some(entry) = state.entries.remove(request_id) {
        state.cached_response_bytes = state
            .cached_response_bytes
            .saturating_sub(entry.response_bytes);
    }
}

async fn wait_for_rpc_request(
    mut completion: watch::Receiver<Option<CachedRpcOutcome>>,
) -> CachedRpcOutcome {
    loop {
        if let Some(outcome) = completion.borrow_and_update().clone() {
            return outcome;
        }
        if completion.changed().await.is_err() {
            return CachedRpcOutcome::Failure(
                "the server dropped the idempotent request record before it completed".to_owned(),
            );
        }
    }
}

/// Identify one retryable RPC by its payload.
///
/// The command `id` is correlation, not payload, so it is excluded. The
/// isolation of a prompt run is part of the payload: an ordinary prompt and an
/// isolated one must not replay each other's cached outcome. Ordinary requests
/// hash exactly the bytes they hashed before isolation existed.
fn rpc_request_fingerprint(record: &RpcInputRecord, isolated: bool) -> Result<[u8; 32], String> {
    let mut value = serde_json::to_value(record)
        .map_err(|error| format!("serialize RPC request for deduplication: {error}"))?;
    if let Some(object) = value.as_object_mut() {
        object.remove("id");
        if isolated {
            object.insert("isolated".to_owned(), serde_json::Value::Bool(true));
        }
    }
    let payload = serde_json::to_vec(&value)
        .map_err(|error| format!("encode RPC request for deduplication: {error}"))?;
    Ok(Sha256::digest(payload).into())
}

pub(crate) enum PendingSocketReply {
    Worker(oneshot::Receiver<WorkerReply>),
    Replay(watch::Receiver<Option<CachedRpcOutcome>>),
}

fn rpc_request_conflict_message(request_id: &str) -> String {
    format!("requestId {request_id:?} was already used for a different RPC payload")
}

fn rpc_request_full_message() -> String {
    format!(
        "the session retains {RPC_REQUEST_LEDGER_CAPACITY} idempotent RPC requests; retry after a retained request expires"
    )
}

pub(crate) async fn enqueue_socket_request(
    session: &SessionHandle,
    request_id: Option<String>,
    record: RpcInputRecord,
    host_coordination: Option<HostCoordinationTicket>,
    auth: WorkerRequestAuth,
    isolated: bool,
) -> Result<PendingSocketReply, String> {
    let Some(request_id) = request_id else {
        if isolated {
            return Err("isolated prompts require a requestId".to_owned());
        }
        let permit = session
            .commands
            .reserve()
            .await
            .map_err(|_| "session worker is no longer available".to_owned())?;
        return Ok(PendingSocketReply::Worker(enqueue_worker_request(
            permit,
            record,
            host_coordination,
            auth,
        )));
    };
    let fingerprint = rpc_request_fingerprint(&record, isolated)?;
    // Reserve capacity before recording the claim. The durable claim is then
    // written off the async workers by a task that owns the reserved slot, so
    // losing the connection cannot strand a claim between the durable write
    // and the worker queue. The caller still waits until the request is
    // queued, which keeps socket order: an immediate abort cannot overtake the
    // work it cancels.
    let permit = session
        .commands
        .clone()
        .reserve_owned()
        .await
        .map_err(|_| "session worker is no longer available".to_owned())?;
    let ledger = session.rpc_requests.clone();
    let (queued, queued_reply) = oneshot::channel();
    tokio::spawn(async move {
        let pending = match ledger.claim(&request_id, fingerprint).await {
            Ok(RpcRequestClaim::New) => {
                let submission_ref = matches!(
                    &record,
                    RpcInputRecord::Command(crate::protocol::RpcCommand::Prompt { .. })
                )
                .then(|| crate::protocol::request_submission_ref(&request_id));
                let worker_reply = enqueue_owned_worker_request(
                    permit,
                    record,
                    host_coordination,
                    auth,
                    submission_ref,
                    isolated,
                );
                let (response, reply) = oneshot::channel();
                let _ = queued.send(Ok(PendingSocketReply::Worker(reply)));
                // Finish the claim even if the socket drops its reply receiver.
                let result = receive_worker_reply(worker_reply).await;
                let result = ledger.complete(&request_id, result).await;
                let _ = response.send(result);
                return;
            }
            Ok(RpcRequestClaim::Conflict) => Err(rpc_request_conflict_message(&request_id)),
            Ok(RpcRequestClaim::Full) => Err(rpc_request_full_message()),
            Ok(RpcRequestClaim::Existing(completion)) => Ok(PendingSocketReply::Replay(completion)),
            Err(error) => Err(error),
        };
        let _ = queued.send(pending);
    });
    queued_reply.await.unwrap_or_else(|_| {
        Err("the server dropped an idempotent request before queuing it".to_owned())
    })
}

pub(crate) async fn resolve_socket_reply(
    reply: Result<PendingSocketReply, String>,
    id: Option<String>,
    command: String,
) -> Option<RpcOutputRecord> {
    let result = match reply {
        Ok(PendingSocketReply::Worker(reply)) => receive_worker_reply(reply).await,
        Ok(PendingSocketReply::Replay(completion)) => {
            match wait_for_rpc_request(completion).await {
                CachedRpcOutcome::Response(response) => Ok(response.map(|record| *record)),
                CachedRpcOutcome::Failure(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(Some(RpcOutputRecord::Response(mut response))) => {
            response.id = id;
            Some(RpcOutputRecord::Response(response))
        }
        Ok(response) => response,
        Err(error) => Some(RpcOutputRecord::Response(RpcResponse::failure(
            id, command, error,
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolation_is_part_of_the_idempotency_fingerprint() {
        let record = RpcInputRecord::Command(crate::protocol::RpcCommand::Prompt {
            id: Some("correlated".to_owned()),
            message: "hello".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        });
        let ordinary = rpc_request_fingerprint(&record, false).unwrap();
        let isolated = rpc_request_fingerprint(&record, true).unwrap();
        assert_ne!(ordinary, isolated);
        // The command ID is correlation, not payload.
        let uncorrelated = RpcInputRecord::Command(crate::protocol::RpcCommand::Prompt {
            id: Some("other".to_owned()),
            message: "hello".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        });
        assert_eq!(
            rpc_request_fingerprint(&uncorrelated, false).unwrap(),
            ordinary
        );
        assert_eq!(
            rpc_request_fingerprint(&uncorrelated, true).unwrap(),
            isolated
        );
    }

    #[tokio::test]
    async fn a_rejected_claim_answers_waiting_duplicates_and_frees_its_id() {
        let ledger = RpcRequestLedger::default();
        let MemoryClaim::Pending(claim) = ledger.claim_in_memory("shared", [1; 32]) else {
            panic!("the first claim reserves the request ID");
        };
        let Ok(RpcRequestClaim::Existing(waiter)) = ledger.claim("shared", [1; 32]).await else {
            panic!("a duplicate waits on the placeholder");
        };
        assert!(matches!(
            ledger.claim("shared", [2; 32]).await,
            Ok(RpcRequestClaim::Conflict)
        ));

        ledger.reject_pending_claim("shared", claim.wrapping_add(1), "stale".to_owned());
        assert!(
            mutex_lock(&ledger.state).entries.contains_key("shared"),
            "another claim's rejection leaves the placeholder"
        );
        ledger.reject_pending_claim("shared", claim, "rejected".to_owned());
        assert!(matches!(
            wait_for_rpc_request(waiter).await,
            CachedRpcOutcome::Failure(error) if error == "rejected"
        ));
        assert!(mutex_lock(&ledger.state).entries.is_empty());
    }

    #[tokio::test]
    async fn claims_the_database_refuses_leave_no_placeholder() {
        let directory = tempfile::tempdir().unwrap();
        let store =
            Arc::new(RpcRequestStore::open(directory.path().join("requests.sqlite")).unwrap());
        let session_id = SessionId::new();
        assert!(matches!(
            store.claim(session_id, "shared", [1; 32]).unwrap(),
            PersistentClaim::New
        ));
        let ledger = RpcRequestLedger {
            state: Arc::default(),
            persistent: Some(SessionRuntimeStore { session_id, store }),
        };

        assert!(matches!(
            ledger.claim("shared", [2; 32]).await,
            Ok(RpcRequestClaim::Conflict)
        ));
        assert!(mutex_lock(&ledger.state).entries.is_empty());
        let Ok(RpcRequestClaim::Existing(unknown)) = ledger.claim("shared", [1; 32]).await else {
            panic!("a recorded claim is replayed, not executed");
        };
        assert!(matches!(
            wait_for_rpc_request(unknown).await,
            CachedRpcOutcome::Failure(_)
        ));
        assert!(mutex_lock(&ledger.state).entries.is_empty());

        assert!(matches!(
            ledger.claim("fresh", [3; 32]).await,
            Ok(RpcRequestClaim::New)
        ));
        assert!(matches!(ledger.complete("fresh", Ok(None)).await, Ok(None)));
        let Ok(RpcRequestClaim::Existing(cached)) = ledger.claim("fresh", [3; 32]).await else {
            panic!("a completed claim replays its cached outcome");
        };
        assert!(matches!(
            wait_for_rpc_request(cached).await,
            CachedRpcOutcome::Response(None)
        ));
    }
}
