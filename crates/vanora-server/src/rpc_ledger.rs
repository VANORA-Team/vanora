//! Idempotent RPC request ledger and socket request lifecycle.

use anyhow::Result;
use sha2::Sha256;
use std::{collections::HashMap, sync::Arc, sync::Mutex, time::Instant};
use tokio::{sync::oneshot, sync::watch};
use vanora_core::SessionId;
use vanora_protocol::{RpcInputRecord, RpcOutputRecord, RpcResponse, serialized_json_size};

use crate::rpc_request_store::{
    ExistingRequestState, PersistentClaim, RPC_REQUEST_LEDGER_CAPACITY, RPC_REQUEST_LEDGER_TTL,
    RpcRequestStore,
};
use crate::sessions::{SessionHandle, WorkerReply, enqueue_worker_request};
use crate::sync::mutex_lock;

use crate::sessions::receive_worker_reply;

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
    pub(crate) store: Arc<RpcRequestStore>,
}

#[derive(Default)]
pub(crate) struct RpcRequestLedgerState {
    entries: HashMap<String, RpcRequestEntry>,
    cached_response_bytes: usize,
}

struct RpcRequestEntry {
    fingerprint: [u8; 32],
    completed_at: Option<Instant>,
    response_bytes: usize,
    completion: watch::Sender<Option<CachedRpcOutcome>>,
}

#[derive(Clone, Debug)]
pub(crate) enum CachedRpcOutcome {
    Response(Option<RpcOutputRecord>),
    Failure(String),
}

pub(crate) enum RpcRequestClaim {
    New,
    Existing(watch::Receiver<Option<CachedRpcOutcome>>),
    Conflict,
    Full,
}

impl RpcRequestLedger {
    pub(crate) fn claim(
        &self,
        request_id: &str,
        fingerprint: [u8; 32],
    ) -> std::result::Result<RpcRequestClaim, String> {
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
            return Ok(if entry.fingerprint == fingerprint {
                RpcRequestClaim::Existing(entry.completion.subscribe())
            } else {
                RpcRequestClaim::Conflict
            });
        }

        match &self.persistent {
            Some(persistent) => match persistent
                .store
                .claim(persistent.session_id, request_id, fingerprint)
                .map_err(|error| format!("{error:#}"))?
            {
                PersistentClaim::New => {}
                PersistentClaim::Conflict => return Ok(RpcRequestClaim::Conflict),
                PersistentClaim::Full => return Ok(RpcRequestClaim::Full),
                PersistentClaim::Existing {
                    fingerprint: stored_fingerprint,
                    state: existing_state,
                } => {
                    if stored_fingerprint != fingerprint {
                        return Ok(RpcRequestClaim::Conflict);
                    }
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
                    return Ok(RpcRequestClaim::Existing(receiver));
                }
            },
            None if state.entries.len() >= RPC_REQUEST_LEDGER_CAPACITY => {
                return Ok(RpcRequestClaim::Full);
            }
            None => {}
        }

        let (completion, _) = watch::channel(None);
        state.entries.insert(
            request_id.to_owned(),
            RpcRequestEntry {
                fingerprint,
                completed_at: None,
                response_bytes: 0,
                completion,
            },
        );
        Ok(RpcRequestClaim::New)
    }

    fn complete(
        &self,
        request_id: &str,
        result: std::result::Result<Option<RpcOutputRecord>, String>,
    ) -> std::result::Result<Option<RpcOutputRecord>, String> {
        let mut state = mutex_lock(&self.state);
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

        let result = match &self.persistent {
            Some(persistent) => {
                match persistent.store.complete(persistent.session_id, request_id) {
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
                    (CachedRpcOutcome::Response(response), response_bytes)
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

        if state.cached_response_bytes.saturating_add(response_bytes)
            > RPC_REQUEST_LEDGER_MAX_RESPONSE_BYTES
        {
            cached = CachedRpcOutcome::Failure(
                "request already completed and was not re-executed, but the response replay cache is full; reconnect and recover the result from session events/history, or issue a read-only query with a new requestId"
                    .to_owned(),
            );
            response_bytes = 0;
        }

        let entry = state
            .entries
            .get_mut(request_id)
            .expect("pending RPC request remains in ledger");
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

fn rpc_request_fingerprint(record: &RpcInputRecord) -> Result<[u8; 32], String> {
    let mut value = serde_json::to_value(record)
        .map_err(|error| format!("serialize RPC request for deduplication: {error}"))?;
    if let Some(object) = value.as_object_mut() {
        object.remove("id");
    }
    let payload = serde_json::to_vec(&value)
        .map_err(|error| format!("encode RPC request for deduplication: {error}"))?;
    Ok(Sha256::digest(payload).into())
}

pub(crate) enum PendingSocketReply {
    Worker(oneshot::Receiver<WorkerReply>),
    Replay(watch::Receiver<Option<CachedRpcOutcome>>),
}

pub(crate) async fn enqueue_socket_request(
    session: &SessionHandle,
    request_id: Option<String>,
    record: RpcInputRecord,
) -> Result<PendingSocketReply, String> {
    // Reserve capacity before recording the claim. Then enqueue without an
    // await so losing the connection cannot strand a claim between the
    // durable write and the worker queue.
    let permit = session
        .commands
        .reserve()
        .await
        .map_err(|_| "session worker is no longer available".to_owned())?;
    let Some(request_id) = request_id else {
        return Ok(PendingSocketReply::Worker(enqueue_worker_request(
            permit, record,
        )));
    };
    let fingerprint = rpc_request_fingerprint(&record)?;
    match session.rpc_requests.claim(&request_id, fingerprint)? {
        RpcRequestClaim::Conflict => Err(format!(
            "requestId {request_id:?} was already used for a different RPC payload"
        )),
        RpcRequestClaim::Full => Err(format!(
            "the session retains {RPC_REQUEST_LEDGER_CAPACITY} idempotent RPC requests; retry after a retained request expires"
        )),
        RpcRequestClaim::Existing(completion) => Ok(PendingSocketReply::Replay(completion)),
        RpcRequestClaim::New => {
            let worker_reply = enqueue_worker_request(permit, record);
            let (response, reply) = oneshot::channel();
            let ledger = session.rpc_requests.clone();
            // Finish the claim even if the socket drops its reply receiver.
            tokio::spawn(async move {
                let result = receive_worker_reply(worker_reply).await;
                let result = ledger.complete(&request_id, result);
                let _ = response.send(result);
            });
            Ok(PendingSocketReply::Worker(reply))
        }
    }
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
                CachedRpcOutcome::Response(response) => Ok(response),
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
