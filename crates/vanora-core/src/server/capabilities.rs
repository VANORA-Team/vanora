//! Authenticated Core capability discovery for local and remote clients.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};

use crate::protocol::{
    MAX_HTML_PREVIEW_BYTES, MAX_RPC_REQUEST_ID_BYTES, MAX_RPC_TREE_JSON_DEPTH,
    MAX_SESSION_IMPORT_BYTES, MAX_WEBSOCKET_MESSAGE_BYTES, MAX_WEBSOCKET_WRITE_BUFFER_BYTES,
    PROTOCOL_VERSION,
};
use crate::server::ServerState;
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};

pub(crate) async fn capabilities(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let principal = authenticate_host(&headers, &state)?;
    let principal_kind = match principal {
        AuthenticatedPrincipal::Owner => "owner",
        AuthenticatedPrincipal::Paired(_) => "paired",
        AuthenticatedPrincipal::Grant { .. } => "grant",
    };
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "protocolRange": {
            "min": PROTOCOL_VERSION,
            "max": PROTOCOL_VERSION,
        },
        "coreVersion": env!("CARGO_PKG_VERSION"),
        "coreIdentity": crate::runtime::daemon::core_identity(),
        "principal": principal_kind,
        "features": {
            "capabilities": true,
            "access": true,
            "models": true,
            "settings": true,
            "settingsPatch": true,
            "subagents": true,
            "subagentCatalog": true,
            "workspaces": true,
            "workspaceTrust": true,
            "workspaceSessions": true,
            "workspaceSessionRequests": true,
            "workspaceSessionRequestId": true,
            "sessions": true,
            "sessionRequests": true,
            "sessionListEvents": true,
            "sessionSnapshots": true,
            "sessionHistory": true,
            "sessionSearch": true,
            "sessionImport": true,
            "sessionExport": true,
            "sessionFork": true,
            "sessionArchive": true,
            "sessionGrants": true,
            "providerAuth": true,
            "hostCapacity": true,
            "hostTasks": true,
            "durable": state.durable.is_some(),
            "im": state.im.is_some(),
            "lanPairing": state.lan_pairing.is_some(),
        },
        "featureVersions": {
            "capabilities": 1,
            "settings": 1,
            "subagents": 1,
            "workspaceSessionRequests": 1,
        },
        "limits": {
            "maxWebSocketMessageBytes": MAX_WEBSOCKET_MESSAGE_BYTES,
            "maxWebSocketWriteBufferBytes": MAX_WEBSOCKET_WRITE_BUFFER_BYTES,
            "maxSessionImportBytes": MAX_SESSION_IMPORT_BYTES,
            "maxHtmlPreviewBytes": MAX_HTML_PREVIEW_BYTES,
            "maxRpcRequestIdBytes": MAX_RPC_REQUEST_ID_BYTES,
            "maxRequestIdBytes": MAX_RPC_REQUEST_ID_BYTES,
            "maxRpcTreeJsonDepth": MAX_RPC_TREE_JSON_DEPTH,
            "maxSettingsBytes": 1024 * 1024,
            "maxRpcLedgerKeys": 1024,
            "rpcRequestTtlMs": 15 * 60 * 1000,
        },
    })))
}

/// Unauthenticated identity probe served only to verified local IPC peers.
/// Clients use this to confirm the service identity published in the daemon
/// discovery file before sending the owner bearer token.
pub(crate) async fn local_identity(
    extensions: Option<axum::Extension<crate::server::ipc::LocalChannel>>,
) -> Result<Json<Value>, StatusCode> {
    let Some(axum::Extension(channel)) = extensions else {
        return Err(StatusCode::NOT_FOUND);
    };
    if !channel.is_trusted() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "coreVersion": env!("CARGO_PKG_VERSION"),
        "coreIdentity": crate::runtime::daemon::core_identity(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{SessionStore, ThinkingSelection};
    use axum::http::header;

    fn owner_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn capabilities_report_identity_features_and_limits() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let sessions = crate::server::SessionManager::new(
            SessionStore::project(workspace),
            crate::server::sessions::test_config::test_config(
                workspace,
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &workspace.join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);
        let Json(value) = capabilities(State(state), headers).await.unwrap();
        assert_eq!(value["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(value["coreVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            value["coreIdentity"],
            crate::runtime::daemon::core_identity()
        );
        assert_eq!(value["features"]["settings"], true);
        assert_eq!(value["features"]["subagents"], true);
        assert_eq!(value["features"]["workspaceSessionRequests"], true);
        assert_eq!(
            value["limits"]["maxWebSocketMessageBytes"],
            MAX_WEBSOCKET_MESSAGE_BYTES
        );
        assert_eq!(
            value["limits"]["maxRpcRequestIdBytes"],
            MAX_RPC_REQUEST_ID_BYTES
        );
        sessions.shutdown_workers().await.unwrap();
    }
}
