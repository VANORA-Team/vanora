//! Owner-only session-scoped local plugin registration for the Desktop workbench.
//!
//! The plugin directory is supplied by the owner's local Desktop instance and
//! is never exposed to remote peers. Registration requires an idle session and
//! is revoked explicitly by the owner (or when the Desktop tears down its
//! plugin directory).

#![allow(clippy::result_large_err)]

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
use crate::service::local_plugin::{
    LocalPluginRegistration, cancel_timer, now_ms, record_registration, registration_key,
    registration_matches_instance,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalPluginRequest {
    pub(crate) plugin_path: String,
    #[serde(default)]
    pub(crate) instance_id: Option<String>,
    #[serde(default)]
    pub(crate) expires_in_ms: Option<u64>,
}

fn validate_instance_id(raw: Option<&str>) -> Result<Option<String>, Response> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "local_plugin_instance_invalid",
            "instanceId must be 1..=128 printable characters",
            false,
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_expiry(raw: Option<u64>) -> Result<Option<u64>, Response> {
    let Some(ms) = raw else {
        return Ok(None);
    };
    if !(1..=86_400_000).contains(&ms) {
        return Err(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "local_plugin_expiry_invalid",
            "expiresInMs must be between 1 and 86400000",
            false,
        ));
    }
    Ok(Some(now_ms().saturating_add(ms)))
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
    let instance_id = match validate_instance_id(request.instance_id.as_deref()) {
        Ok(value) => value,
        Err(response) => return Ok(response),
    };
    let expires_at_ms = match validate_expiry(request.expires_in_ms) {
        Ok(value) => value,
        Err(response) => return Ok(response),
    };
    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let session_id = session.session_id();
    let key = registration_key(session_id, &plugin_path);
    let renewal = state.local_plugins.lock().ok().is_some_and(|registry| {
        registry.get(&key).is_some_and(|registration| {
            registration_matches_instance(registration, instance_id.as_deref())
        })
    });
    if !renewal {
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
            Some(RpcOutputRecord::Response(response)) if response.success => {}
            Some(RpcOutputRecord::Response(response)) => {
                return Ok(session_http_error_response(
                    StatusCode::BAD_REQUEST,
                    "local_plugin_registration_failed",
                    response
                        .error
                        .as_deref()
                        .unwrap_or("local plugin registration failed"),
                    false,
                ));
            }
            _ => {
                return Ok(session_http_error_response(
                    StatusCode::BAD_REQUEST,
                    "local_plugin_registration_failed",
                    "Core returned no response for local plugin registration",
                    false,
                ));
            }
        }
    }
    record_registration(
        &state.sessions,
        &state.local_plugins,
        LocalPluginRegistration {
            session_id,
            plugin_path: plugin_path.clone(),
            instance_id: instance_id.clone(),
            expires_at_ms,
        },
    );
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "sessionId": session_id.to_string(),
            "pluginPath": plugin_path,
            "registered": true,
            "instanceId": instance_id,
            "expiresAtMs": expires_at_ms,
        })),
    )
        .into_response())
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
    let instance_id = match validate_instance_id(request.instance_id.as_deref()) {
        Ok(value) => value,
        Err(response) => return Ok(response),
    };
    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let session_id = session.session_id();
    let key = registration_key(session_id, &plugin_path);
    let stale_instance = state.local_plugins.lock().ok().is_some_and(|registry| {
        registry.get(&key).is_some_and(|registration| {
            !registration_matches_instance(registration, instance_id.as_deref())
        })
    });
    if stale_instance {
        // A stale Desktop instance must not revoke the registration a newer
        // instance installed for the same session and plugin path.
        return Ok((
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "sessionId": session_id.to_string(),
                "pluginPath": plugin_path,
                "registered": false,
            })),
        )
            .into_response());
    }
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
        Some(RpcOutputRecord::Response(response)) if response.success => {
            let timers = state.sessions.supervisor.local_plugin_timers();
            let mut removed = false;
            if let Ok(mut registry) = state.local_plugins.lock()
                && registry.get(&key).is_some_and(|registration| {
                    registration_matches_instance(registration, instance_id.as_deref())
                })
            {
                registry.remove(&key);
                removed = true;
            }
            if removed {
                cancel_timer(&timers, &key);
            }
            Ok((
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "sessionId": session_id.to_string(),
                    "pluginPath": plugin_path,
                    "registered": false,
                })),
            )
                .into_response())
        }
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
        // Windows does not count a path without a drive as absolute.
        let absolute = if cfg!(windows) {
            r"C:\tmp\desktop-plugin"
        } else {
            "/tmp/desktop-plugin"
        };
        assert_eq!(
            validate_plugin_path(&format!("  {absolute}  ")).unwrap(),
            absolute
        );
        assert!(validate_plugin_path("").is_err());
        assert!(validate_plugin_path("relative/plugin").is_err());
        assert!(validate_plugin_path(&format!("{absolute}\0path")).is_err());
    }

    #[test]
    fn validates_local_plugin_instance_and_expiry() {
        assert_eq!(
            validate_instance_id(Some(" desktop-1 "))
                .unwrap()
                .as_deref(),
            Some("desktop-1")
        );
        assert!(validate_instance_id(Some("")).is_err());
        assert!(validate_instance_id(Some("bad\ninstance")).is_err());
        let expires = validate_expiry(Some(1_000)).unwrap().unwrap();
        assert!(expires >= now_ms());
        assert!(validate_expiry(Some(0)).is_err());
        assert!(validate_expiry(Some(86_400_001)).is_err());
    }
}
