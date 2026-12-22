//! Owner-only diagnostics for local Core queue pressure.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};

use crate::server::ServerState;
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};
use crate::service::connection::{
    ConnectionQueueTotals, OUTBOUND_CAPACITY, OUTBOUND_CONTROL_RESERVE_RECORDS, OUTBOUND_MAX_BYTES,
};

/// The capacities apply to each connection's queue and the counts to all of
/// them together.
fn queue_report(totals: ConnectionQueueTotals) -> Value {
    json!({
        "protocolVersion": crate::protocol::PROTOCOL_VERSION,
        // Clients that share a connection attach more sessions than they open
        // sockets.
        "sessionConnections": {
            "open": totals.open_connections,
            "attachedSessions": totals.attached_sessions,
        },
        "wsOutbound": {
            "capacityRecords": OUTBOUND_CAPACITY,
            "maxBytes": OUTBOUND_MAX_BYTES,
            "controlReserveRecords": OUTBOUND_CONTROL_RESERVE_RECORDS,
            "currentRecords": totals.current_records,
            "peakRecords": totals.peak_records,
            "currentBytes": totals.current_bytes,
            "peakBytes": totals.peak_bytes,
            "totalRecords": totals.total_records,
            "totalBytes": totals.total_bytes,
        },
        "eventHub": {
            "broadcastCapacity": 256,
            "journalCapacity": 256,
            "journalMaxBytes": 8 * 1024 * 1024,
            "liveMaxRecordBytes": crate::protocol::MAX_WEBSOCKET_MESSAGE_BYTES - 1024,
        },
    })
}

pub(crate) async fn queue_diagnostics(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    match authenticate_host(&headers, &state)? {
        AuthenticatedPrincipal::Owner => {}
        AuthenticatedPrincipal::Paired(_) | AuthenticatedPrincipal::Grant { .. } => {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(Json(queue_report(state.ws_queues.totals())))
}
