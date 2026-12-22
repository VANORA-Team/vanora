//! Session-scoped local plugin registrations and the timers that expire them.
//!
//! The owner's Desktop registers a plugin directory for one session. A
//! registration ends when its owner revokes it, when a newer Desktop instance
//! replaces it, when it expires, or with the session's worker.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord};
use crate::runtime::SessionId;
use crate::service::SessionManager;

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

const LOCAL_PLUGIN_REVOKE_INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const LOCAL_PLUGIN_REVOKE_MAX_BACKOFF: Duration = Duration::from_secs(5);

static NEXT_LOCAL_PLUGIN_TIMER_TOKEN: AtomicU64 = AtomicU64::new(1);

fn next_timer_token() -> u64 {
    NEXT_LOCAL_PLUGIN_TIMER_TOKEN.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// The key one session's registration of `plugin_path` is stored under.
pub(crate) fn registration_key(session_id: SessionId, plugin_path: &str) -> String {
    format!("{session_id}\0{plugin_path}")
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

pub(crate) fn registration_matches_instance(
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

fn spawn_local_plugin_revoke(sessions: SessionManager, session_id: SessionId, plugin_path: String) {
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
    sessions: SessionManager,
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

/// Record a registration the session accepted, revoke the ones the same
/// Desktop instance held elsewhere, and start its expiry timer.
pub(crate) fn record_registration(
    sessions: &SessionManager,
    registry: &LocalPluginRegistry,
    registration: LocalPluginRegistration,
) {
    let LocalPluginRegistration {
        session_id,
        instance_id,
        expires_at_ms,
        ..
    } = registration.clone();
    let key = registration_key(session_id, &registration.plugin_path);
    let timers = sessions.supervisor.local_plugin_timers();
    cancel_timer(&timers, &key);
    let mut stale = Vec::new();
    if let Ok(mut registry) = registry.lock() {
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
            sessions.clone(),
            registration.session_id,
            registration.plugin_path,
        );
    }
    if expires_at_ms.is_some() {
        let token = next_timer_token();
        let task = tokio::spawn(expire_local_plugin(
            sessions.clone(),
            Arc::clone(registry),
            Arc::clone(&timers),
            key.clone(),
            registration,
            token,
        ));
        track_timer(&timers, key, session_id, token, task.abort_handle());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
