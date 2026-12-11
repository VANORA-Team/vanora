//! Long-lived, transport-independent session workers for Vanora server mode.
//!
//! A worker owns exactly one [`crate::runtime::AgentSession`]. Requests for that
//! session are serialized through its command queue, while runtime events are
//! broadcast to all connected clients. Network transports authenticate clients
//! and enforce session grants before calling [`SessionHandle::request`].

mod access;
mod active_bash;
mod active_run;
mod compaction_activity;
mod durable;
mod grants;
mod host_capacity;
mod host_tasks;
mod http;
mod pairing;
mod participants;
mod plugins_http;
mod provider_auth;
mod remote;
mod rpc_ledger;
mod rpc_request_store;
mod session_export;
mod session_history;
mod session_requests;
mod session_search;
mod session_worker;
mod sessions;
mod store_thread;
mod sync;
mod workspace;

pub use durable::{
    AGENT_TASK_KIND, DurableManager, DurableSubmission, DurableTaskKind, WAIT_FOR_SIGNAL_TASK_KIND,
};
pub use host_tasks::read_local_host_tasks;
pub use http::{
    TlsConfig, serve, serve_lan, serve_tls, serve_tls_without_durable, serve_without_durable,
    validate_owner_token,
};
pub use sessions::{
    ForkSessionError, SessionHandle, SessionManager, SessionSubscription, SessionSupervisor,
};

/// Names that sibling modules refer to through `crate::server::`. Re-exporting
/// them here keeps those paths working after the implementation was split
/// across modules.
pub(crate) use access::authenticate;
pub(crate) use host_tasks::HeadlessCircles;
pub(crate) use http::{
    ServeOptions, ServerState, SessionHttpError, authorize_http_session_id,
    created_session_response, fork_session_http_error, forked_session_response,
    read_http_session_snapshot, read_saved_http_session, saved_session_access_error, serve_inner,
    session_http_error_response,
};
pub(crate) use sessions::{EVENT_JOURNAL_MAX_RECORD_BYTES, SessionAccessError, select_fork_target};

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::runtime::{EntryId, ManualCompactionResult, SessionId};
    use axum::http::{StatusCode, header};
    use serde_json::json;
    use tokio::sync::{mpsc, watch};

    use crate::runtime::session_rpc::SessionHistoryFormat;
    use crate::server::http::{SESSION_ERROR_CODE_HEADER, session_access_error_response};
    use crate::server::remote::{
        SocketOutput, WEBSOCKET_IDLE_TIMEOUT, WEBSOCKET_PING_AFTER, parse_websocket_input,
        wait_for_websocket_idle,
    };
    use crate::server::session_worker::compact_result_value;
    use crate::server::sessions::SessionAccessError;

    #[test]
    fn websocket_unknown_command_keeps_its_request_id_and_name() {
        let response = parse_websocket_input(r#"{"type":"set_theme","id":"req-1"}"#)
            .expect_err("unknown command must fail");
        assert!(!response.success);
        assert_eq!(response.id.as_deref(), Some("req-1"));
        assert_eq!(response.command, "set_theme");
        assert_eq!(
            response.error.as_deref(),
            Some("unknown command: set_theme")
        );
    }

    #[test]
    fn websocket_malformed_json_returns_an_uncorrelated_parse_failure() {
        let response = parse_websocket_input(r#"{"type":"set_model","id":"req-1""#)
            .expect_err("malformed JSON must fail");
        assert!(!response.success);
        assert!(response.id.is_none());
        assert_eq!(response.command, "parse");
        assert!(response.error.is_some());
    }

    #[test]
    fn websocket_known_command_with_bad_fields_keeps_the_parse_error() {
        let response = parse_websocket_input(r#"{"type":"set_model","id":"req-1"}"#)
            .expect_err("missing model fields must fail");
        assert!(!response.success);
        assert!(response.id.is_none());
        assert_eq!(response.command, "parse");
    }

    #[test]
    fn compact_usage_uses_pi_token_names() {
        let value = compact_result_value(ManualCompactionResult {
            summary: Some("summary".to_owned()),
            tokens_before: 100,
            estimated_tokens_after: 20,
            first_kept_entry_id: None,
            retained_messages: 1,
            usage: Some(crate::runtime::ProviderUsage {
                input_tokens: 95,
                output_tokens: 5,
                cache_read_tokens: 3,
                cache_write_tokens: 2,
                total_tokens: 105,
                ..crate::runtime::ProviderUsage::default()
            }),
        })
        .expect("compact result value");
        let usage = &value["usage"];
        assert_eq!(usage["input"], 95);
        assert_eq!(usage["output"], 5);
        assert_eq!(usage["cacheRead"], 3);
        assert_eq!(usage["cacheWrite"], 2);
        assert_eq!(usage["totalTokens"], 105);
        assert_eq!(usage["cost"]["total"], 0.0);
        assert!(usage.get("inputTokens").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn websocket_activity_restarts_the_probe_and_timeout() {
        let started = tokio::time::Instant::now();
        let (received, activity) = watch::channel(started);
        let (outbound, mut messages) = mpsc::channel(1);
        let watchdog =
            tokio::spawn(async move { wait_for_websocket_idle(activity, &outbound).await });
        let ping_timeout = WEBSOCKET_PING_AFTER + Duration::from_secs(1);

        let first = tokio::time::timeout(ping_timeout, messages.recv())
            .await
            .expect("first probe deadline");
        assert!(matches!(first, Some(SocketOutput::Ping)));
        assert!(started.elapsed() >= WEBSOCKET_PING_AFTER);

        let received_at = tokio::time::Instant::now();
        received.send_replace(received_at);
        let second = tokio::time::timeout(ping_timeout, messages.recv())
            .await
            .expect("rearmed probe deadline");
        assert!(matches!(second, Some(SocketOutput::Ping)));
        assert!(received_at.elapsed() >= WEBSOCKET_PING_AFTER);

        tokio::time::timeout(
            WEBSOCKET_IDLE_TIMEOUT - WEBSOCKET_PING_AFTER + Duration::from_secs(1),
            watchdog,
        )
        .await
        .expect("idle close deadline")
        .expect("watchdog task");
        assert!(received_at.elapsed() >= WEBSOCKET_IDLE_TIMEOUT);
        assert!(
            messages.recv().await.is_none(),
            "only one probe per idle period"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn websocket_idle_deadline_does_not_wait_for_outbound_capacity() {
        let started = tokio::time::Instant::now();
        let (_received, activity) = watch::channel(started);
        let (outbound, _messages) = mpsc::channel(1);
        assert!(outbound.try_send(SocketOutput::Flush).is_ok());

        tokio::time::timeout(
            WEBSOCKET_IDLE_TIMEOUT + Duration::from_secs(1),
            wait_for_websocket_idle(activity, &outbound),
        )
        .await
        .expect("idle close with a full writer queue");
        assert!(started.elapsed() >= WEBSOCKET_IDLE_TIMEOUT);
    }

    #[tokio::test]
    async fn session_access_errors_are_structured_and_retryable() {
        let response = session_access_error_response(SessionAccessError::Failed(anyhow::anyhow!(
            "model is temporarily unavailable"
        )));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()[SESSION_ERROR_CODE_HEADER],
            "session_restore_failed"
        );
        assert_eq!(
            response.headers()[header::RETRY_AFTER].to_str().unwrap(),
            "1"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read error body");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("decode error body");
        assert_eq!(body["error"]["code"], "session_restore_failed");
        assert_eq!(body["error"]["retryable"], true);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("model is temporarily unavailable")
        );

        let response =
            session_access_error_response(SessionAccessError::NotFound(SessionId::new()));
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers()[SESSION_ERROR_CODE_HEADER],
            "session_not_found"
        );
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read error body");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("decode error body");
        assert_eq!(body["error"]["code"], "session_not_found");
        assert_eq!(body["error"]["retryable"], false);
    }

    #[test]
    fn label_entries_keep_server_fields_and_add_pi_shape() {
        let id = EntryId::new();
        let target = EntryId::new();
        let entry = json!({
            "id": id.to_string(),
            "parent_id": target.to_string(),
            "created_at_ms": 0,
            "kind": "label",
            "data": {"targetId": target.to_string(), "label": "checkpoint"},
        });

        let mapped = SessionHistoryFormat::VanoraWebSocket.encode_entry(entry);
        assert_eq!(mapped["kind"], json!("label"));
        assert_eq!(mapped["type"], json!("label"));
        assert_eq!(mapped["id"], json!(id.to_string()));
        assert_eq!(mapped["parentId"], json!(target.to_string()));
        assert_eq!(mapped["targetId"], json!(target.to_string()));
        assert_eq!(mapped["label"], json!("checkpoint"));
        assert_eq!(mapped["timestamp"], json!("1970-01-01T00:00:00.000Z"));

        let cleared = json!({
            "id": id.to_string(),
            "parent_id": null,
            "created_at_ms": 0,
            "kind": "label",
            "data": {"targetId": target.to_string()},
        });
        let mapped = SessionHistoryFormat::VanoraWebSocket.encode_entry(cleared);
        assert_eq!(mapped["type"], json!("label"));
        assert!(mapped.get("label").is_none());
        assert!(mapped.get("parentId").is_none());
    }

    #[test]
    fn branch_summary_entries_keep_server_fields_and_add_pi_shape() {
        let id = EntryId::new();
        let target = EntryId::new();
        let entry = json!({
            "id": id.to_string(),
            "parent_id": target.to_string(),
            "created_at_ms": 0,
            "kind": "branch_summary",
            "data": {
                "fromId": "old-leaf",
                "summary": "branch context",
                "details": {"readFiles": ["src/lib.rs"], "modifiedFiles": []},
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_read_tokens": 0,
                    "cache_write_tokens": 0,
                    "total_tokens": 120,
                },
                "fromHook": true,
            },
        });

        let mapped = SessionHistoryFormat::VanoraWebSocket.encode_entry(entry);
        assert_eq!(mapped["kind"], json!("branch_summary"));
        assert_eq!(mapped["type"], json!("branch_summary"));
        assert_eq!(mapped["id"], json!(id.to_string()));
        assert_eq!(mapped["parentId"], json!(target.to_string()));
        assert_eq!(mapped["fromId"], json!("old-leaf"));
        assert_eq!(mapped["summary"], json!("branch context"));
        assert_eq!(mapped["details"]["readFiles"], json!(["src/lib.rs"]));
        assert_eq!(mapped["usage"]["input"], json!(100));
        assert_eq!(mapped["usage"]["totalTokens"], json!(120));
        assert_eq!(mapped["fromHook"], json!(true));
        assert_eq!(mapped["timestamp"], json!("1970-01-01T00:00:00.000Z"));
    }

    #[test]
    fn compaction_entries_keep_server_fields_and_add_pi_shape() {
        let id = EntryId::new();
        let first_kept = EntryId::new();
        let entry = json!({
            "id": id.to_string(),
            "parent_id": first_kept.to_string(),
            "created_at_ms": 0,
            "kind": "compaction",
            "data": {
                "summary": "compacted context",
                "firstKeptEntryId": first_kept.to_string(),
                "tokensBefore": 50_000,
                "details": {"kind": "vanora_compaction_checkpoint"},
                "fromHook": false,
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_read_tokens": 0,
                    "cache_write_tokens": 0,
                    "total_tokens": 120,
                },
            },
        });

        let mapped = SessionHistoryFormat::VanoraWebSocket.encode_entry(entry);
        assert_eq!(mapped["kind"], json!("compaction"));
        assert_eq!(mapped["type"], json!("compaction"));
        assert_eq!(mapped["id"], json!(id.to_string()));
        assert_eq!(mapped["parentId"], json!(first_kept.to_string()));
        assert_eq!(mapped["summary"], json!("compacted context"));
        assert_eq!(mapped["firstKeptEntryId"], json!(first_kept.to_string()));
        assert_eq!(mapped["tokensBefore"], json!(50_000));
        assert_eq!(
            mapped["details"]["kind"],
            json!("vanora_compaction_checkpoint")
        );
        assert_eq!(mapped["usage"]["input"], json!(100));
        assert_eq!(mapped["usage"]["totalTokens"], json!(120));
        assert_eq!(mapped["fromHook"], json!(false));
        assert_eq!(mapped["timestamp"], json!("1970-01-01T00:00:00.000Z"));
    }
}
