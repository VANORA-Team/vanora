//! Server-authoritative participant identity and live room presence tracking.
//!
//! Each WebSocket connection is resolved to a [`MessageAuthor`] derived from
//! its authenticated principal. Grants that carry a bound `participant_name`
//! cannot be overridden by query parameters, preventing identity spoofing.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::runtime::MultiUserContext;
use axum::http::StatusCode;
use serde_json::json;
use vanora_protocol::{
    EVENT_SESSION_PARTICIPANTS_CHANGED, MessageAuthor, ParticipantRole, SessionParticipant,
    validate_participant_name,
};

use crate::server::{
    access::AuthenticatedPrincipal, grants::SessionGrantPermission, sessions::SessionEventHub,
};

/// Resolve a connection's server-authoritative [`MessageAuthor`] from its
/// authenticated principal and optional `?participantName=` query parameter.
pub(crate) fn resolve_connection_author(
    principal: &AuthenticatedPrincipal,
    requested_name: Option<&str>,
) -> Result<MessageAuthor, StatusCode> {
    let requested = match requested_name {
        Some(raw) => Some(validate_participant_name(raw).map_err(|_| StatusCode::BAD_REQUEST)?),
        None => None,
    };
    match principal {
        AuthenticatedPrincipal::Owner => Ok(MessageAuthor::new(
            "owner",
            requested.unwrap_or_else(|| "Owner".to_owned()),
            ParticipantRole::Owner,
        )),
        AuthenticatedPrincipal::Paired(device_id) => {
            let short: String = device_id.chars().take(6).collect();
            let fallback = if short.is_empty() {
                "Paired".to_owned()
            } else {
                format!("Paired-{short}")
            };
            Ok(MessageAuthor::new(
                format!("paired:{device_id}"),
                requested.unwrap_or(fallback),
                ParticipantRole::Paired,
            ))
        }
        AuthenticatedPrincipal::Grant { grant, .. } => {
            let role = match grant.permission {
                SessionGrantPermission::View => ParticipantRole::View,
                SessionGrantPermission::Message => ParticipantRole::Message,
                SessionGrantPermission::Full => ParticipantRole::Full,
            };
            let id = format!("grant:{}", grant.id);
            let name = if let Some(bound) = grant.participant_name.as_deref() {
                // Server-bound grant names are authoritative and cannot be
                // spoofed via connection query parameters.
                bound.to_owned()
            } else if let Some(requested) = requested {
                requested
            } else {
                let short: String = grant.id.to_string().chars().take(6).collect();
                format!("Guest-{short}")
            };
            Ok(MessageAuthor::new(id, name, role))
        }
    }
}

#[derive(Clone, Debug)]
struct ConnectionEntry {
    author: MessageAuthor,
    order: u64,
}

/// Live presence registry for one server-owned session worker.
pub(crate) struct SessionParticipants {
    next_connection_id: AtomicU64,
    connections: Mutex<HashMap<u64, ConnectionEntry>>,
    multi_user: Arc<MultiUserContext>,
    events: SessionEventHub,
}

impl SessionParticipants {
    pub(crate) fn new(multi_user: Arc<MultiUserContext>, events: SessionEventHub) -> Self {
        Self {
            next_connection_id: AtomicU64::new(1),
            connections: Mutex::new(HashMap::new()),
            multi_user,
            events,
        }
    }

    /// Register a live WebSocket connection and broadcast any roster change.
    pub(crate) fn attach(self: &Arc<Self>, author: MessageAuthor) -> ParticipantLease {
        let connection_id = self.next_connection_id.fetch_add(1, Ordering::Relaxed);
        let updated = {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = project_participants(&connections);
            connections.insert(
                connection_id,
                ConnectionEntry {
                    author,
                    order: connection_id,
                },
            );
            let after = project_participants(&connections);
            (before != after).then_some(after)
        };
        if let Some(participants) = updated {
            self.sync_and_broadcast(participants);
        }
        ParticipantLease {
            registry: Arc::clone(self),
            connection_id,
        }
    }

    /// Return the current deduplicated list of connected participants.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<SessionParticipant> {
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        project_participants(&connections)
    }

    fn detach(&self, connection_id: u64) {
        let updated = {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = project_participants(&connections);
            if connections.remove(&connection_id).is_none() {
                return;
            }
            let after = project_participants(&connections);
            (before != after).then_some(after)
        };
        if let Some(participants) = updated {
            self.sync_and_broadcast(participants);
        }
    }

    /// Re-sync the published participant roster after collaborator grant state
    /// changes (for example when the first `message` grant is issued or the
    /// last one is revoked).
    pub(crate) fn refresh(&self) {
        let participants = {
            let connections = self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            project_participants(&connections)
        };
        self.sync_and_broadcast(participants);
    }

    fn sync_and_broadcast(&self, participants: Vec<SessionParticipant>) {
        self.multi_user.set_participants(participants.clone());
        if self.multi_user.is_privacy_enforced() {
            self.events.set_participants(participants.clone());
            self.events.publish_ephemeral(json!({
                "type": EVENT_SESSION_PARTICIPANTS_CHANGED,
                "participants": participants,
            }));
        } else {
            self.events.set_participants(Vec::new());
        }
    }
}

/// RAII lease keeping one connection registered until the socket disconnects
/// or switches sessions.
pub(crate) struct ParticipantLease {
    registry: Arc<SessionParticipants>,
    connection_id: u64,
}

impl Drop for ParticipantLease {
    fn drop(&mut self) {
        self.registry.detach(self.connection_id);
    }
}

fn project_participants(connections: &HashMap<u64, ConnectionEntry>) -> Vec<SessionParticipant> {
    let mut by_id: BTreeMap<String, (u64, SessionParticipant)> = BTreeMap::new();
    for entry in connections.values() {
        by_id
            .entry(entry.author.id.clone())
            .and_modify(|(first_order, existing)| {
                if entry.order < *first_order {
                    *first_order = entry.order;
                }
                existing.name.clone_from(&entry.author.name);
                existing.connection_count = existing.connection_count.saturating_add(1);
            })
            .or_insert_with(|| {
                (
                    entry.order,
                    SessionParticipant {
                        id: entry.author.id.clone(),
                        name: entry.author.name.clone(),
                        role: entry.author.role,
                        connection_count: 1,
                    },
                )
            });
    }
    let mut ordered: Vec<(u64, SessionParticipant)> = by_id.into_values().collect();
    ordered.sort_by(|(left_order, left), (right_order, right)| {
        left_order
            .cmp(right_order)
            .then_with(|| left.id.cmp(&right.id))
    });
    ordered
        .into_iter()
        .map(|(_, participant)| participant)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::SessionId;
    use crate::server::grants::{SessionGrant, SessionGrantId};

    fn test_grant(
        permission: SessionGrantPermission,
        participant_name: Option<&str>,
    ) -> AuthenticatedPrincipal {
        AuthenticatedPrincipal::Grant {
            grant: SessionGrant {
                id: "11111111-1111-1111-1111-111111111111"
                    .parse::<SessionGrantId>()
                    .unwrap(),
                session_id: SessionId::new(),
                permission,
                created_at_ms: 1,
                revoked_at_ms: None,
                expires_at_ms: None,
                participant_name: participant_name.map(str::to_owned),
            },
            bearer_token: "vgr_test".to_owned(),
        }
    }

    #[test]
    fn bound_grant_name_cannot_be_spoofed_by_query_param() {
        let principal = test_grant(SessionGrantPermission::Message, Some("Alice"));
        let author = resolve_connection_author(&principal, Some("Owner")).unwrap();
        assert_eq!(author.name, "Alice");
        assert_eq!(author.role, ParticipantRole::Message);
        assert!(author.id.starts_with("grant:"));
    }

    #[test]
    fn unnamed_grant_uses_validated_query_or_fallback_and_rejects_control_chars() {
        let principal = test_grant(SessionGrantPermission::Message, None);
        let named = resolve_connection_author(&principal, Some("  Bob  ")).unwrap();
        assert_eq!(named.name, "Bob");

        let fallback = resolve_connection_author(&principal, None).unwrap();
        assert_eq!(fallback.name, "Guest-111111");

        let invalid = resolve_connection_author(&principal, Some("Bob\nSpoof"));
        assert_eq!(invalid.unwrap_err(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn presence_registry_deduplicates_tabs_and_cleans_up_on_drop() {
        let multi_user = Arc::new(MultiUserContext::new());
        let events =
            SessionEventHub::new(None, crate::runtime::ModelSpeed::Standard, None, None).unwrap();
        let registry = Arc::new(SessionParticipants::new(
            Arc::clone(&multi_user),
            events.clone(),
        ));

        let alice = MessageAuthor::new("grant:a", "Alice", ParticipantRole::Message);
        let lease_1 = registry.attach(alice.clone());
        let lease_2 = registry.attach(alice);
        assert_eq!(registry.snapshot().len(), 1);
        assert_eq!(multi_user.participants().len(), 1);

        drop(lease_1);
        assert_eq!(registry.snapshot().len(), 1);

        drop(lease_2);
        assert!(registry.snapshot().is_empty());
        assert!(multi_user.participants().is_empty());
    }
}
