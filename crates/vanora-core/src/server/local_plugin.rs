//! Owner-only session-scoped local plugin registration for the Desktop workbench.
//!
//! The plugin directory is supplied by the owner's local Desktop instance and
//! is never exposed to remote peers. Registration requires an idle session and
//! is revoked explicitly by the owner (or when the Desktop tears down its
//! plugin directory).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;

use crate::protocol::{PROTOCOL_VERSION, RpcCommand, RpcInputRecord, RpcOutputRecord};
use crate::runtime::SessionId;
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};
use crate::server::http::{attach_http_session, session_http_error_response};
use crate::server::{ServerState, SessionHttpError};

#[derive(Clone, Debug)]
pub(crate) struct LocalPluginRegistration {
    pub(crate) session_id: SessionId,
    pub(crate) plugin_path: String,
    pub(crate) instance_id: Option<String>,
    pub(crate) expires_at_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalPluginRequest {
    pub(crate) plugin_path: String,
    #[serde(default)]
    pub(crate) instance_id: Option<String>,
    #[serde(default)]
    pub(crate) expires_in_ms: Option<u64>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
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

/// Remove a registration only when it is still the exact expiry-tagged
/// registration that scheduled this timer. A replacement registered with a
/// different expiry (or a newer instance) must survive the older timer.
fn remove_registration_if_current(
    registry: &mut std::collections::HashMap<String, LocalPluginRegistration>,
    key: &str,
    expires_at_ms: Option<u64>,
) -> Option<LocalPluginRegistration> {
    let current = registry.get(key)?;
    if current.expires_at_ms == Some(expires_at_ms?) {
        registry.remove(key)
    } else {
        None
    }
}

fn spawn_local_plugin_revoke(
    sessions: crate::server::SessionManager,
    session_id: SessionId,
    plugin_path: String,
) {
    tokio::spawn(async move {
        let Ok(session) = sessions.attach_session(session_id).await else {
            return;
        };
        let _ = session
            .request(RpcInputRecord::Command(RpcCommand::UnregisterLocalPlugin {
                id: None,
                plugin_path,
            }))
            .await;
    });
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
        Some(RpcOutputRecord::Response(response)) if response.success => {
            let key = format!("{session_id}\0{plugin_path}");
            let mut stale = Vec::new();
            if let Ok(mut registry) = state.local_plugins.lock() {
                if let Some(instance_id) = instance_id.as_deref() {
                    stale.extend(
                        registry
                            .iter()
                            .filter(|(existing_key, registration)| {
                                existing_key.as_str() != key.as_str()
                                    && registration.instance_id.as_deref() == Some(instance_id)
                            })
                            .map(|(_, registration)| registration.clone()),
                    );
                    registry.retain(|existing_key, registration| {
                        existing_key.as_str() == key.as_str()
                            || registration.instance_id.as_deref() != Some(instance_id)
                    });
                }
                registry.insert(
                    key,
                    LocalPluginRegistration {
                        session_id,
                        plugin_path: plugin_path.clone(),
                        instance_id: instance_id.clone(),
                        expires_at_ms,
                    },
                );
            }
            for registration in stale {
                spawn_local_plugin_revoke(
                    state.sessions.clone(),
                    registration.session_id,
                    registration.plugin_path,
                );
            }
            if let Some(expires_at_ms) = expires_at_ms {
                let sessions = state.sessions.clone();
                let state_for_expiry = state.clone();
                let path_for_expiry = plugin_path.clone();
                let key = format!("{session_id}\0{path_for_expiry}");
                tokio::spawn(async move {
                    let now = now_ms();
                    if expires_at_ms > now {
                        tokio::time::sleep(Duration::from_millis(expires_at_ms - now)).await;
                    }
                    let still_current = state_for_expiry
                        .local_plugins
                        .lock()
                        .ok()
                        .and_then(|mut registry| {
                            remove_registration_if_current(&mut registry, &key, Some(expires_at_ms))
                        })
                        .is_some();
                    if still_current {
                        spawn_local_plugin_revoke(sessions, session_id, path_for_expiry);
                    }
                });
            }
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
        Some(RpcOutputRecord::Response(response)) if response.success => {
            if let Ok(mut registry) = state.local_plugins.lock() {
                registry.retain(|_, registration| {
                    !(registration.session_id == session.session_id()
                        && registration.plugin_path == plugin_path)
                });
            }
            Ok((
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "sessionId": session.session_id().to_string(),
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
        assert_eq!(
            validate_plugin_path("  /tmp/desktop-plugin  ").unwrap(),
            "/tmp/desktop-plugin"
        );
        assert!(validate_plugin_path("").is_err());
        assert!(validate_plugin_path("relative/plugin").is_err());
        assert!(validate_plugin_path("/tmp/bad\0path").is_err());
    }

    #[test]
    fn expiry_timer_only_removes_matching_registration() {
        let mut registry = std::collections::HashMap::new();
        let key = "s1\0/tmp/plugin".to_owned();
        let registration = LocalPluginRegistration {
            session_id: SessionId::new(),
            plugin_path: "/tmp/plugin".to_owned(),
            instance_id: Some("desktop-1".to_owned()),
            expires_at_ms: Some(200),
        };
        registry.insert(key.clone(), registration.clone());
        assert!(remove_registration_if_current(&mut registry, &key, Some(100)).is_none());
        assert!(registry.contains_key(&key));

        registry.insert(
            key.clone(),
            LocalPluginRegistration {
                expires_at_ms: Some(300),
                ..registration
            },
        );
        assert!(remove_registration_if_current(&mut registry, &key, Some(200)).is_none());
        assert!(registry.contains_key(&key));

        assert!(remove_registration_if_current(&mut registry, &key, Some(300)).is_some());
        assert!(!registry.contains_key(&key));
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
