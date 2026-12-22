//! Owner-only diagnostics for local Core queue pressure.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};

use crate::server::ServerState;
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};

/// Tracks the WebSocket outbound queues across all connections in one Core.
///
/// Bytes are estimated from the serialized payload when a record is queued and
/// subtracted when the writer dequeues it. The peak is monotonic for the life
/// of the Core and is never reset by a connection closing.
#[derive(Default)]
pub(crate) struct WsQueueMetrics {
    notified: tokio::sync::Notify,
    current_records: AtomicUsize,
    peak_records: AtomicUsize,
    current_bytes: AtomicUsize,
    peak_bytes: AtomicUsize,
    total_records: AtomicU64,
    total_bytes: AtomicU64,
}

impl WsQueueMetrics {
    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notified.notified()
    }

    pub(crate) fn current_bytes(&self) -> usize {
        self.current_bytes.load(Ordering::Acquire)
    }

    pub(crate) fn enqueued(&self, bytes: usize) {
        let records = self.current_records.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak_records.fetch_max(records, Ordering::AcqRel);
        let current = self.current_bytes.fetch_add(bytes, Ordering::AcqRel) + bytes;
        self.peak_bytes.fetch_max(current, Ordering::AcqRel);
        self.total_records.fetch_add(1, Ordering::Relaxed);
        self.total_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub(crate) fn dequeued(&self, bytes: usize) {
        let _ = self
            .current_records
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                Some(value.saturating_sub(1))
            });
        let _ = self
            .current_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                Some(value.saturating_sub(bytes))
            });
        self.notified.notify_waiters();
    }

    pub(crate) fn snapshot(&self, capacity: usize) -> Value {
        json!({
            "protocolVersion": crate::protocol::PROTOCOL_VERSION,
            "wsOutbound": {
                "capacityRecords": capacity,
                "maxBytes": crate::server::remote::SOCKET_OUTBOUND_MAX_BYTES,
                "controlReserveRecords": crate::server::remote::SOCKET_OUTBOUND_CONTROL_RESERVE_RECORDS,
                "currentRecords": self.current_records.load(Ordering::Acquire),
                "peakRecords": self.peak_records.load(Ordering::Acquire),
                "currentBytes": self.current_bytes.load(Ordering::Acquire),
                "peakBytes": self.peak_bytes.load(Ordering::Acquire),
                "totalRecords": self.total_records.load(Ordering::Relaxed),
                "totalBytes": self.total_bytes.load(Ordering::Relaxed),
            },
            "eventHub": {
                "broadcastCapacity": 256,
                "journalCapacity": 256,
                "journalMaxBytes": 8 * 1024 * 1024,
                "liveMaxRecordBytes": crate::protocol::MAX_WEBSOCKET_MESSAGE_BYTES - 1024,
            },
        })
    }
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
    Ok(Json(
        state
            .ws_queues
            .snapshot(crate::server::remote::SOCKET_OUTBOUND_CAPACITY),
    ))
}

#[cfg(test)]
mod tests {
    use super::WsQueueMetrics;

    #[test]
    fn queue_metrics_track_current_peak_and_totals() {
        let metrics = WsQueueMetrics::default();
        metrics.enqueued(120);
        metrics.enqueued(80);
        assert_eq!(
            metrics
                .current_records
                .load(std::sync::atomic::Ordering::Acquire),
            2
        );
        assert_eq!(
            metrics
                .current_bytes
                .load(std::sync::atomic::Ordering::Acquire),
            200
        );
        assert_eq!(
            metrics
                .peak_bytes
                .load(std::sync::atomic::Ordering::Acquire),
            200
        );
        metrics.dequeued(120);
        assert_eq!(
            metrics
                .current_records
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert_eq!(
            metrics
                .current_bytes
                .load(std::sync::atomic::Ordering::Acquire),
            80
        );
        assert_eq!(
            metrics
                .peak_bytes
                .load(std::sync::atomic::Ordering::Acquire),
            200
        );
        metrics.enqueued(50);
        assert_eq!(
            metrics
                .peak_records
                .load(std::sync::atomic::Ordering::Acquire),
            2
        );
        assert_eq!(
            metrics
                .peak_bytes
                .load(std::sync::atomic::Ordering::Acquire),
            200
        );
        assert_eq!(
            metrics
                .total_records
                .load(std::sync::atomic::Ordering::Relaxed),
            3
        );
        assert_eq!(
            metrics
                .total_bytes
                .load(std::sync::atomic::Ordering::Relaxed),
            250
        );
        let snapshot = metrics.snapshot(crate::server::remote::SOCKET_OUTBOUND_CAPACITY);
        assert_eq!(
            snapshot["wsOutbound"]["maxBytes"],
            serde_json::json!(crate::server::remote::SOCKET_OUTBOUND_MAX_BYTES)
        );
        assert_eq!(
            snapshot["wsOutbound"]["controlReserveRecords"],
            serde_json::json!(crate::server::remote::SOCKET_OUTBOUND_CONTROL_RESERVE_RECORDS)
        );
    }
}
