//! Owner-only session-scoped local plugin registration for the Desktop workbench.
//!
//! The plugin directory is supplied by the owner's local Desktop instance and
//! is never exposed to remote peers. Registration requires an idle session and
//! is revoked explicitly by the owner (or when the Desktop tears down its
//! plugin directory).

#![allow(clippy::result_large_err)]

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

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

pub(crate) type LocalPluginRegistry = Arc<Mutex<HashMap<String, LocalPluginRegistration>>>;
pub(crate) type LocalPluginTimers = Arc<Mutex<HashMap<String, LocalPluginTimer>>>;

pub(crate) struct LocalPluginTimer {
    session_id: SessionId,
    token: u64,
    abort: tokio::task::AbortHandle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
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

const LOCAL_PLUGIN_REVOKE_INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const LOCAL_PLUGIN_REVOKE_MAX_BACKOFF: Duration = Duration::from_secs(5);

static NEXT_LOCAL_PLUGIN_TIMER_TOKEN: AtomicU64 = AtomicU64::new(1);

fn next_timer_token() -> u64 {
    NEXT_LOCAL_PLUGIN_TIMER_TOKEN.fetch_add(1, Ordering::Relaxed)
}

/// Remove a registration only when it is still the exact registration that
/// scheduled this work. A replacement registered with a different expiry,
/// instance, or lifecycle must survive the older timer.
fn remove_registration_if_current(
    registry: &mut HashMap<String, LocalPluginRegistration>,
    key: &str,
    expected: &LocalPluginRegistration,
) -> Option<LocalPluginRegistration> {
    if registry.get(key) == Some(expected) {
        registry.remove(key)
    } else {
        None
    }
}

fn registration_matches_instance(
    registration: &LocalPluginRegistration,
    instance_id: Option<&str>,
) -> bool {
    registration.instance_id.as_deref() == instance_id
}

pub(crate) fn cancel_timer(timers: &LocalPluginTimers, key: &str) {
    if let Ok(mut timers) = timers.lock()
        && let Some(timer) = timers.remove(key)
    {
        timer.abort.abort();
    }
}

fn track_timer(
    timers: &LocalPluginTimers,
    key: String,
    session_id: SessionId,
    token: u64,
    abort: tokio::task::AbortHandle,
) {
    if let Ok(mut timers) = timers.lock() {
        let previous = timers.insert(
            key,
            LocalPluginTimer {
                session_id,
                token,
                abort,
            },
        );
        if let Some(previous) = previous
            && previous.token != token
        {
            previous.abort.abort();
        }
    }
}

fn forget_timer(timers: &LocalPluginTimers, key: &str, token: u64) {
    if let Ok(mut timers) = timers.lock()
        && timers.get(key).is_some_and(|timer| timer.token == token)
    {
        timers.remove(key);
    }
}

fn timer_is_current(timers: &LocalPluginTimers, key: &str, token: u64) -> bool {
    timers
        .lock()
        .ok()
        .is_some_and(|timers| timers.get(key).is_some_and(|timer| timer.token == token))
}

pub(crate) fn clear_session_registrations(
    registry: &LocalPluginRegistry,
    timers: &LocalPluginTimers,
    session_id: SessionId,
) {
    if let Ok(mut registry) = registry.lock() {
        registry.retain(|_, registration| registration.session_id != session_id);
    }
    if let Ok(mut timers) = timers.lock() {
        let keys = timers
            .iter()
            .filter(|(_, timer)| timer.session_id == session_id)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in keys {
            if let Some(timer) = timers.remove(&key) {
                timer.abort.abort();
            }
        }
    }
}

pub(crate) fn clear_all_registrations(registry: &LocalPluginRegistry, timers: &LocalPluginTimers) {
    if let Ok(mut registry) = registry.lock() {
        registry.clear();
    }
    if let Ok(mut timers) = timers.lock() {
        for (_, timer) in timers.drain() {
            timer.abort.abort();
        }
    }
}

fn spawn_local_plugin_revoke(
    sessions: crate::server::SessionManager,
    session_id: SessionId,
    plugin_path: String,
) {
    tokio::spawn(async move {
        // Only revoke from a live worker. A retired session already shut its
        // plugins down, and reopening it cold would resurrect it just to
        // unregister a plugin it no longer holds.
        let Some(session) = sessions.supervisor.get(session_id) else {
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

async fn expire_local_plugin(
    sessions: crate::server::SessionManager,
    registry: LocalPluginRegistry,
    timers: LocalPluginTimers,
    key: String,
    expected: LocalPluginRegistration,
    token: u64,
) {
    if let Some(expires_at_ms) = expected.expires_at_ms {
        let now = now_ms();
        if expires_at_ms > now {
            tokio::time::sleep(Duration::from_millis(expires_at_ms - now)).await;
        }
    }
    let mut backoff = LOCAL_PLUGIN_REVOKE_INITIAL_BACKOFF;
    loop {
        if !timer_is_current(&timers, &key, token) {
            break;
        }
        let still_current = registry
            .lock()
            .ok()
            .is_some_and(|registry| registry.get(&key) == Some(&expected));
        if !still_current {
            break;
        }
        let Some(session) = sessions.supervisor.get(expected.session_id) else {
            // The worker is gone, so no plugin remains loaded there. Drop a
            // stale entry without reopening the session cold.
            if let Ok(mut registry) = registry.lock() {
                remove_registration_if_current(&mut registry, &key, &expected);
            }
            break;
        };
        let response = session
            .request(RpcInputRecord::Command(RpcCommand::UnregisterLocalPlugin {
                id: None,
                plugin_path: expected.plugin_path.clone(),
            }))
            .await;
        let succeeded = matches!(
            &response,
            Ok(Some(RpcOutputRecord::Response(response))) if response.success
        );
        if succeeded {
            if let Ok(mut registry) = registry.lock() {
                remove_registration_if_current(&mut registry, &key, &expected);
            }
            break;
        }
        // A busy session rejects workspace resource reloads. Keep the
        // registration in the registry so expiry is retried with bounded
        // exponential backoff while this exact registration stays current.
        let still_current = registry
            .lock()
            .ok()
            .is_some_and(|registry| registry.get(&key) == Some(&expected));
        if !still_current || !timer_is_current(&timers, &key, token) {
            break;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(LOCAL_PLUGIN_REVOKE_MAX_BACKOFF);
    }
    forget_timer(&timers, &key, token);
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
    let key = format!("{session_id}\0{plugin_path}");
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
    record_registration(&state, session_id, plugin_path, instance_id, expires_at_ms)
}

fn record_registration(
    state: &ServerState,
    session_id: SessionId,
    plugin_path: String,
    instance_id: Option<String>,
    expires_at_ms: Option<u64>,
) -> Result<Response, SessionHttpError> {
    let key = format!("{session_id}\0{plugin_path}");
    let registration = LocalPluginRegistration {
        session_id,
        plugin_path: plugin_path.clone(),
        instance_id: instance_id.clone(),
        expires_at_ms,
    };
    let timers = state.sessions.supervisor.local_plugin_timers();
    cancel_timer(&timers, &key);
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
                    .map(|(existing_key, registration)| {
                        (existing_key.clone(), registration.clone())
                    }),
            );
            registry.retain(|existing_key, registration| {
                existing_key.as_str() == key.as_str()
                    || registration.instance_id.as_deref() != Some(instance_id)
            });
        }
        registry.insert(key.clone(), registration.clone());
    }
    for (stale_key, registration) in stale {
        cancel_timer(&timers, &stale_key);
        spawn_local_plugin_revoke(
            state.sessions.clone(),
            registration.session_id,
            registration.plugin_path,
        );
    }
    if expires_at_ms.is_some() {
        let token = next_timer_token();
        let sessions = state.sessions.clone();
        let registry = Arc::clone(&state.local_plugins);
        let timers_for_task = Arc::clone(&timers);
        let key_for_timer = key.clone();
        let expected = registration;
        let task = tokio::spawn(async move {
            expire_local_plugin(
                sessions,
                registry,
                timers_for_task,
                key_for_timer,
                expected,
                token,
            )
            .await;
        });
        track_timer(&timers, key, session_id, token, task.abort_handle());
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
    let key = format!("{session_id}\0{plugin_path}");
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
        let mut registry = HashMap::new();
        let key = "s1\0/tmp/plugin".to_owned();
        let registration = LocalPluginRegistration {
            session_id: SessionId::new(),
            plugin_path: "/tmp/plugin".to_owned(),
            instance_id: Some("desktop-1".to_owned()),
            expires_at_ms: Some(200),
        };
        registry.insert(key.clone(), registration.clone());
        let older = LocalPluginRegistration {
            expires_at_ms: Some(100),
            ..registration.clone()
        };
        assert!(remove_registration_if_current(&mut registry, &key, &older).is_none());
        assert!(registry.contains_key(&key));

        let newer = LocalPluginRegistration {
            expires_at_ms: Some(300),
            ..registration.clone()
        };
        registry.insert(key.clone(), newer.clone());
        assert!(remove_registration_if_current(&mut registry, &key, &registration).is_none());
        assert!(registry.contains_key(&key));

        assert!(remove_registration_if_current(&mut registry, &key, &newer).is_some());
        assert!(!registry.contains_key(&key));
    }

    #[test]
    fn unregister_instance_matches_exact_registration() {
        let registration = LocalPluginRegistration {
            session_id: SessionId::new(),
            plugin_path: "/tmp/plugin".to_owned(),
            instance_id: Some("desktop-2".to_owned()),
            expires_at_ms: None,
        };
        assert!(registration_matches_instance(
            &registration,
            Some("desktop-2")
        ));
        assert!(!registration_matches_instance(
            &registration,
            Some("desktop-1")
        ));
        assert!(!registration_matches_instance(&registration, None));
        let legacy = LocalPluginRegistration {
            instance_id: None,
            ..registration
        };
        assert!(registration_matches_instance(&legacy, None));
        assert!(!registration_matches_instance(&legacy, Some("desktop-2")));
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
