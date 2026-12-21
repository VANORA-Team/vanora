//! Owner-only session-scoped local plugin registration for the Desktop workbench.
//!
//! The plugin directory is supplied by the owner's local Desktop instance and
//! is never exposed to remote peers. Registration requires an idle session and
//! is revoked explicitly by the owner (or when the Desktop tears down its
//! plugin directory).

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;

use crate::protocol::{PROTOCOL_VERSION, RpcCommand, RpcInputRecord, RpcOutputRecord};
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};
use crate::server::http::{attach_http_session, session_http_error_response};
use crate::server::{ServerState, SessionHttpError};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalPluginRequest {
    plugin_path: String,
}

fn validate_plugin_path(raw: &str) -> Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.contains('\0') {
        return Err(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "local_plugin_path_invalid",
            "pluginPath must be a non-empty absolute local directory path",
            false,
        ));
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_absolute() {
        return Err(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "local_plugin_path_invalid",
            "pluginPath must be an absolute path",
            false,
        ));
    }
    Ok(trimmed.to_owned())
}

async fn authorize_local_owner(
    state: &ServerState,
    headers: &HeaderMap,
) -> Result<AuthenticatedPrincipal, SessionHttpError> {
    let principal = authenticate_host(headers, state)?;
    if !matches!(principal, AuthenticatedPrincipal::Owner) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    Ok(principal)
}

pub(crate) async fn register(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<LocalPluginRequest>,
) -> Result<Response, SessionHttpError> {
    let principal = authorize_local_owner(&state, &headers).await?;
    let plugin_path = match validate_plugin_path(&request.plugin_path) {
        Ok(path) => path,
        Err(response) => return Ok(response),
    };
    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let response = match session
        .request(RpcInputRecord::Command(RpcCommand::RegisterLocalPlugin {
            id: None,
            plugin_path: plugin_path.clone(),
        }))
        .await
    {
        Ok(response) => response,
        Err(error) => {
            return Ok(session_http_error_response(
                StatusCode::BAD_REQUEST,
                "local_plugin_registration_failed",
                &format!("{error:#}"),
                false,
            ));
        }
    };
    match response {
        Some(RpcOutputRecord::Response(response)) if response.success => Ok((
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "sessionId": session.session_id().to_string(),
                "pluginPath": plugin_path,
                "registered": true,
            })),
        )
            .into_response()),
        Some(RpcOutputRecord::Response(response)) => Ok(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "local_plugin_registration_failed",
            response
                .error
                .as_deref()
                .unwrap_or("local plugin registration failed"),
            false,
        )),
        _ => Ok(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "local_plugin_registration_failed",
            "Core returned no response for local plugin registration",
            false,
        )),
    }
}

pub(crate) async fn unregister(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<LocalPluginRequest>,
) -> Result<Response, SessionHttpError> {
    let principal = authorize_local_owner(&state, &headers).await?;
    let plugin_path = match validate_plugin_path(&request.plugin_path) {
        Ok(path) => path,
        Err(response) => return Ok(response),
    };
    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let response = match session
        .request(RpcInputRecord::Command(RpcCommand::UnregisterLocalPlugin {
            id: None,
            plugin_path: plugin_path.clone(),
        }))
        .await
    {
        Ok(response) => response,
        Err(error) => {
            return Ok(session_http_error_response(
                StatusCode::BAD_REQUEST,
                "local_plugin_registration_failed",
                &format!("{error:#}"),
                false,
            ));
        }
    };
    match response {
        Some(RpcOutputRecord::Response(response)) if response.success => Ok((
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "sessionId": session.session_id().to_string(),
                "pluginPath": plugin_path,
                "registered": false,
            })),
        )
            .into_response()),
        Some(RpcOutputRecord::Response(response)) => Ok(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "local_plugin_registration_failed",
            response
                .error
                .as_deref()
                .unwrap_or("local plugin removal failed"),
            false,
        )),
        _ => Ok(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "local_plugin_registration_failed",
            "Core returned no response for local plugin removal",
            false,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_local_plugin_paths_before_session_attach() {
        assert_eq!(
            validate_plugin_path("  /tmp/desktop-plugin  ").unwrap(),
            "/tmp/desktop-plugin"
        );
        assert!(validate_plugin_path("").is_err());
        assert!(validate_plugin_path("relative/plugin").is_err());
        assert!(validate_plugin_path("/tmp/bad\0path").is_err());
    }
}
