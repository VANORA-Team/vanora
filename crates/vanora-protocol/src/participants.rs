//! Multi-user participant identities, presence snapshots, message intents, and
//! targeted interaction metadata shared across protocol transports.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Maximum Unicode scalar count allowed for a participant display name.
pub const MAX_PARTICIPANT_NAME_CHARS: usize = 48;

/// Target identifier meaning any message-capable participant may answer.
pub const ANY_PARTICIPANT_ID: &str = "*";

/// Access role of one participant in a shared session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticipantRole {
    Owner,
    Paired,
    Full,
    Message,
    View,
}

impl ParticipantRole {
    /// Stable lowercase wire label for this role.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Paired => "paired",
            Self::Full => "full",
            Self::Message => "message",
            Self::View => "view",
        }
    }

    /// Whether this role may submit messages to the session.
    pub const fn can_send_messages(self) -> bool {
        !matches!(self, Self::View)
    }

    /// Whether this role may control session lifecycle, settings, or direct bash.
    pub const fn can_control_session(self) -> bool {
        matches!(self, Self::Owner | Self::Paired | Self::Full)
    }

    /// Whether this role represents the host owner.
    pub const fn is_owner(self) -> bool {
        matches!(self, Self::Owner)
    }
}

impl fmt::Display for ParticipantRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Server-authoritative author attribution attached to a user message.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageAuthor {
    /// Stable session-scoped participant identifier (for example `owner`,
    /// `paired:<device_id>`, `grant:<grant_id>`, or `grant:<grant_id>:<conn>`).
    pub id: String,
    /// Validated display name shown in frontends and LLM context.
    pub name: String,
    pub role: ParticipantRole,
}

impl MessageAuthor {
    pub fn new(id: impl Into<String>, name: impl Into<String>, role: ParticipantRole) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            role,
        }
    }
}

/// One currently connected participant in a session.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionParticipant {
    pub id: String,
    pub name: String,
    pub role: ParticipantRole,
    #[serde(default = "default_connection_count")]
    pub connection_count: usize,
}

fn default_connection_count() -> usize {
    1
}

/// Intended recipient for a targeted `ask` interaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InteractionTarget {
    pub participant_id: String,
    pub participant_name: String,
}

impl InteractionTarget {
    /// Target that any message-capable participant may answer.
    pub fn any() -> Self {
        Self {
            participant_id: ANY_PARTICIPANT_ID.to_owned(),
            participant_name: "everyone".to_owned(),
        }
    }

    /// Whether this target allows any message-capable participant to answer.
    pub fn is_any(&self) -> bool {
        self.participant_id == ANY_PARTICIPANT_ID
    }

    /// Whether a participant with `participant_id` directly matches this target.
    pub fn matches_participant(&self, participant_id: &str) -> bool {
        self.is_any() || self.participant_id == participant_id
    }
}

/// Explicit or automatic routing hint supplied with a user message.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageIntent {
    /// Let the multi-user router classify the message (or run normally in single-user mode).
    #[default]
    Auto,
    /// Record and broadcast as human-to-human chat without invoking the agent.
    ChatOnly,
    /// Request brief read-only advice from the room coordinator without modifying files.
    Advise,
    /// Explicitly address an executable instruction to the agent.
    Command,
}

/// Classification assigned to a multi-user room message.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomMessageClass {
    /// Human-to-human chitchat; retained for human viewers and excluded from work contexts.
    Chitchat,
    /// Human discussion or disagreement where neutral read-only advice is helpful.
    Advise,
    /// Actionable request delegated through the Super Agent to an isolated worker.
    Command,
}

/// Validate and normalize a participant display name.
///
/// Brackets, angle brackets, colons, and control characters are rejected so a
/// display name cannot spoof `[Name (role)]:` attributions or XML prompt tags.
pub fn validate_participant_name(raw: &str) -> Result<String, &'static str> {
    if raw.chars().any(char::is_control) {
        return Err("participant name must not contain control characters");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("participant name must not be empty");
    }
    if trimmed.chars().count() > MAX_PARTICIPANT_NAME_CHARS {
        return Err("participant name must be at most 48 characters");
    }
    if trimmed
        .chars()
        .any(|ch| matches!(ch, '[' | ']' | '<' | '>' | ':'))
    {
        return Err("participant name must not contain brackets, angle brackets, or colons");
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_normalizes_participant_names() {
        assert_eq!(validate_participant_name("  Alice  ").unwrap(), "Alice");
        assert_eq!(validate_participant_name("张三").unwrap(), "张三");
        assert!(validate_participant_name("   ").is_err());
        assert!(validate_participant_name(&"a".repeat(MAX_PARTICIPANT_NAME_CHARS)).is_ok());
        assert!(validate_participant_name(&"a".repeat(MAX_PARTICIPANT_NAME_CHARS + 1)).is_err());
        for bad in [
            "Alice\nBob",
            "Alice\t",
            "[Owner]",
            "Alice: owner",
            "<system>",
        ] {
            assert!(
                validate_participant_name(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn interaction_target_matching_handles_specific_and_any() {
        let specific = InteractionTarget {
            participant_id: "grant:1".to_owned(),
            participant_name: "Alice".to_owned(),
        };
        assert!(!specific.is_any());
        assert!(specific.matches_participant("grant:1"));
        assert!(!specific.matches_participant("grant:2"));

        let any = InteractionTarget::any();
        assert!(any.is_any());
        assert!(any.matches_participant("grant:1"));
        assert!(any.matches_participant("owner"));
    }

    #[test]
    fn participant_types_round_trip_json() {
        let author = MessageAuthor::new("grant:abc", "Alice", ParticipantRole::Message);
        let encoded = serde_json::to_value(&author).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "id": "grant:abc",
                "name": "Alice",
                "role": "message"
            })
        );
        assert_eq!(
            serde_json::from_value::<MessageAuthor>(encoded).unwrap(),
            author
        );
    }
}
