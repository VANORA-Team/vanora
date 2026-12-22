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
        assert_eq!(
            value,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "protocolRange": {
                    "min": PROTOCOL_VERSION,
                    "max": PROTOCOL_VERSION,
                },
                "coreVersion": env!("CARGO_PKG_VERSION"),
                "coreIdentity": crate::runtime::daemon::core_identity(),
                "principal": "owner",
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
                    "durable": false,
                    "im": false,
                    "lanPairing": true,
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
            })
        );
        sessions.shutdown_workers().await.unwrap();
    }

    fn accepts_v4_capability_document(document: &Value) -> bool {
        let version = document.get("protocolVersion");
        let range = document.get("protocolRange");
        if version.is_none() && range.is_none() {
            return false;
        }
        if let Some(version) = version
            && version.as_u64() != Some(u64::from(PROTOCOL_VERSION))
        {
            return false;
        }
        if let Some(range) = range {
            let Some(min) = range.get("min").and_then(Value::as_u64) else {
                return false;
            };
            let Some(max) = range.get("max").and_then(Value::as_u64) else {
                return false;
            };
            if min > max || !(min..=max).contains(&u64::from(PROTOCOL_VERSION)) {
                return false;
            }
        }
        true
    }

    #[tokio::test]
    async fn capability_document_accepts_basic_v4_and_rejects_incompatible_protocol() {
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

        assert!(accepts_v4_capability_document(&value));
        let basic = json!({"protocolVersion": PROTOCOL_VERSION});
        assert!(basic.get("features").is_none());
        assert!(accepts_v4_capability_document(&basic));
        let basic_with_partial_features = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "features": {"capabilities": true},
        });
        assert!(accepts_v4_capability_document(&basic_with_partial_features));

        let mut incompatible_version = value.clone();
        incompatible_version["protocolVersion"] = json!(PROTOCOL_VERSION + 1);
        assert!(!accepts_v4_capability_document(&incompatible_version));
        let mut incompatible_range = value;
        incompatible_range["protocolRange"] = json!({
            "min": PROTOCOL_VERSION + 1,
            "max": PROTOCOL_VERSION + 2,
        });
        assert!(!accepts_v4_capability_document(&incompatible_range));

        for document in [
            json!({"protocolVersion": PROTOCOL_VERSION - 1}),
            json!({"protocolVersion": PROTOCOL_VERSION + 1}),
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "protocolRange": {
                    "min": PROTOCOL_VERSION + 1,
                    "max": PROTOCOL_VERSION + 2,
                },
            }),
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "protocolRange": {
                    "min": 0,
                    "max": PROTOCOL_VERSION - 1,
                },
            }),
        ] {
            assert!(
                !accepts_v4_capability_document(&document),
                "accepted incompatible capability document: {document}"
            );
        }
        sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn local_identity_requires_trusted_local_channel() {
        assert_eq!(
            local_identity(None).await.unwrap_err(),
            StatusCode::NOT_FOUND
        );
        let expected = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "coreVersion": env!("CARGO_PKG_VERSION"),
            "coreIdentity": crate::runtime::daemon::core_identity(),
        });
        for channel in [
            crate::server::ipc::LocalChannel::TrustedUnix,
            crate::server::ipc::LocalChannel::TrustedWindowsPipe,
        ] {
            assert!(channel.is_trusted());
            let Json(value) = local_identity(Some(axum::Extension(channel)))
                .await
                .expect("trusted local channel is accepted");
            assert_eq!(value, expected);
        }
    }

    #[tokio::test]
    async fn local_identity_route_requires_trusted_channel_marker() {
        use crate::server::ipc::LocalChannel;
        use axum::Router;
        use axum::routing::get;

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
        let untrusted_app = Router::new()
            .route("/v2/local/identity", get(local_identity))
            .route("/v2/capabilities", get(capabilities))
            .with_state(state.clone());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let tcp = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = tcp.local_addr().unwrap();
        let untrusted = tokio::spawn(async move {
            let _ = axum::serve(tcp, untrusted_app).await;
        });
        let url = format!("http://{address}");
        let response = client
            .get(format!("{url}/v2/local/identity"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), StatusCode::NOT_FOUND.as_u16());
        let response = client
            .get(format!("{url}/v2/local/identity"))
            .bearer_auth(state.owner_token.as_ref())
            .header("x-vanora-local-channel", "unix")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), StatusCode::NOT_FOUND.as_u16());
        let response = client
            .get(format!("{url}/v2/capabilities"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status().as_u16(),
            StatusCode::UNAUTHORIZED.as_u16()
        );

        let trusted_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let trusted_address = trusted_listener.local_addr().unwrap();
        let trusted_app = Router::new()
            .route("/v2/local/identity", get(local_identity))
            .route("/v2/capabilities", get(capabilities))
            .with_state(state.clone())
            .layer(axum::Extension(LocalChannel::TrustedUnix));
        let trusted = tokio::spawn(async move {
            let _ = axum::serve(trusted_listener, trusted_app).await;
        });
        let trusted_url = format!("http://{trusted_address}");
        let response = client
            .get(format!("{trusted_url}/v2/local/identity"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let value: Value = response.json().await.unwrap();
        assert_eq!(
            value,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "coreVersion": env!("CARGO_PKG_VERSION"),
                "coreIdentity": crate::runtime::daemon::core_identity(),
            })
        );
        let response = client
            .get(format!("{trusted_url}/v2/capabilities"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status().as_u16(),
            StatusCode::UNAUTHORIZED.as_u16()
        );

        untrusted.abort();
        trusted.abort();
        let _ = untrusted.await;
        let _ = trusted.await;
        sessions.shutdown_workers().await.unwrap();
    }

    #[cfg(unix)]
    async fn unix_http(path: &std::path::Path, request: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_identity_route_over_unix_socket_is_unauthenticated() {
        use axum::Router;
        use axum::routing::get;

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
        let socket_path = directory.path().join("local.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let app = Router::new()
            .route("/v2/local/identity", get(local_identity))
            .route("/v2/capabilities", get(capabilities))
            .with_state(state)
            .layer(axum::Extension(
                crate::server::ipc::LocalChannel::TrustedUnix,
            ));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let response = unix_http(
            &socket_path,
            "GET /v2/local/identity HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        let value: Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(value["coreVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            value["coreIdentity"],
            crate::runtime::daemon::core_identity()
        );
        let response = unix_http(
            &socket_path,
            "GET /v2/capabilities HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 401"), "{response}");

        server.abort();
        let _ = server.await;
        sessions.shutdown_workers().await.unwrap();
    }
}
