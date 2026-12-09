//! Guided setup for the chat IM bridge, which the TUI's `/im` wizard drives.
//!
//! The steps, in the order the wizard takes them:
//!
//! 1. [`PLATFORMS`] says what each supported adapter needs and how to get it.
//! 2. [`check_field`] and [`check_values`] catch mistyped credentials while
//!    they are entered.
//! 3. [`verify`] asks the platform whether the credentials work, because an
//!    adapter's handshake happens before it ever contacts the platform.
//! 4. A [`Probe`] runs the real adapter; the user messages the bot with a
//!    [`pairing_code`], which names the owner without digging through logs.
//! 5. [`save`] merges the result into `~/.vanora/im.json`.

mod catalog;
mod config_file;
mod probe;
mod verify;

pub use catalog::{
    Callback, Field, FieldKind, PLATFORMS, Platform, check_field, check_values, discord_bot_id,
    discord_invite_url, platform, telegram_start_url,
};
pub use config_file::{
    Existing, ExistingChannel, Saved, SecretStorage, SetupPlan, inspect, merge, save,
};
pub use probe::{Probe, ProbeEvent};
pub use verify::{Verified, verify};

use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::im::channel::{ChatKind, ChatRef, MessageEvent};

/// Unambiguous uppercase alphanumeric alphabet (32 symbols = 5 bits/char).
/// Excludes `0`, `O`, `1`, and `I` to avoid human transcription errors.
const PAIRING_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
/// Number of code characters in a generated pairing code (`XXXX-XXXX` = 40 bits).
const PAIRING_CODE_CHARS: usize = 8;
/// Default maximum failed pairing attempts before locking out a pairing session.
pub const MAX_PAIRING_ATTEMPTS: usize = 5;
/// Default minimum cooldown between failed pairing attempts.
pub const PAIRING_COOLDOWN: Duration = Duration::from_secs(2);

/// A fresh high-entropy pairing code (`XXXX-XXXX`, 40 bits of entropy) the
/// owner sends to the bot in a direct message to prove who they are.
pub fn pairing_code() -> String {
    // Hash OS-random UUID v4 bytes so UUID version/variant bits cannot bias
    // any symbol position.
    let digest = Sha256::digest(uuid::Uuid::new_v4().as_bytes());
    let mut bits = 0u64;
    for &byte in &digest[..5] {
        bits = (bits << 8) | u64::from(byte);
    }
    let mut code = String::with_capacity(PAIRING_CODE_CHARS + 1);
    for index in 0..PAIRING_CODE_CHARS {
        if index == 4 {
            code.push('-');
        }
        let shift = (PAIRING_CODE_CHARS - 1 - index) * 5;
        let slot = ((bits >> shift) & 0x1f) as usize;
        code.push(char::from(PAIRING_ALPHABET[slot]));
    }
    code
}

/// Whether `text` is an exact pairing code submission.
///
/// Allows only the trimmed code token itself (with optional `-` or single-space
/// grouping inside the code) or an optional Telegram `/start <code>` prefix,
/// never arbitrary surrounding text or substrings.
pub fn message_has_code(text: &str, code: &str) -> bool {
    let Some(expected) = normalize_code_token(code) else {
        return false;
    };
    let trimmed = text.trim();
    let candidate = if let Some(rest) = trimmed.strip_prefix("/start") {
        if !rest.starts_with(char::is_whitespace) {
            return false;
        }
        rest.trim_start()
    } else {
        trimmed
    };
    let Some(actual) = normalize_code_token(candidate) else {
        return false;
    };
    constant_time_eq(actual.as_bytes(), expected.as_bytes())
}

/// Whether `chat` is a private direct message where pairing is allowed.
pub fn is_private_chat(chat: &ChatRef) -> bool {
    chat.kind == ChatKind::Dm
}

/// Result of evaluating one incoming message against a [`PairingGate`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairingOutcome {
    /// The message matched the code in a private chat; pairing is complete.
    Matched,
    /// The message came from a bot and was ignored.
    IgnoredBot,
    /// Pairing is only accepted in private/direct chats.
    RejectedNonPrivate,
    /// Too soon after a previous failed attempt.
    Cooldown,
    /// The code did not match, with `remaining` attempts left before lockout.
    InvalidCode { remaining: usize },
    /// Too many failed attempts; pairing must be restarted with a new code.
    LockedOut,
    /// Pairing already succeeded for this session.
    AlreadyPaired,
}

/// Stateful verifier for one pairing session: private chats only, exact
/// constant-time code match, failed-attempt limit, cooldown, and single use.
#[derive(Clone, Debug)]
pub struct PairingGate {
    code: String,
    max_attempts: usize,
    failed_attempts: usize,
    cooldown: Duration,
    last_failure: Option<Instant>,
    paired: bool,
}

impl PairingGate {
    /// Start a gate with default attempt limit and cooldown.
    pub fn new(code: impl Into<String>) -> Self {
        Self::with_limits(code, MAX_PAIRING_ATTEMPTS, PAIRING_COOLDOWN)
    }

    /// Start a gate with custom failed-attempt cap and cooldown duration.
    pub fn with_limits(code: impl Into<String>, max_attempts: usize, cooldown: Duration) -> Self {
        Self {
            code: code.into(),
            max_attempts: max_attempts.max(1),
            failed_attempts: 0,
            cooldown,
            last_failure: None,
            paired: false,
        }
    }

    /// Whether pairing already succeeded.
    pub fn is_paired(&self) -> bool {
        self.paired
    }

    /// Whether the gate locked out after too many failed attempts.
    pub fn is_locked_out(&self) -> bool {
        self.failed_attempts >= self.max_attempts
    }

    /// Evaluate `message` at the current time.
    pub fn check(&mut self, message: &MessageEvent) -> PairingOutcome {
        self.check_at(message, Instant::now())
    }

    /// Evaluate `message` at `now`.
    pub fn check_at(&mut self, message: &MessageEvent, now: Instant) -> PairingOutcome {
        if self.paired {
            return PairingOutcome::AlreadyPaired;
        }
        if message.sender.is_bot {
            return PairingOutcome::IgnoredBot;
        }
        if !is_private_chat(&message.chat) {
            return PairingOutcome::RejectedNonPrivate;
        }
        if self.is_locked_out() {
            return PairingOutcome::LockedOut;
        }
        if self
            .last_failure
            .is_some_and(|at| now.saturating_duration_since(at) < self.cooldown)
        {
            return PairingOutcome::Cooldown;
        }
        if message_has_code(&message.text, &self.code) {
            self.paired = true;
            return PairingOutcome::Matched;
        }
        self.failed_attempts += 1;
        self.last_failure = Some(now);
        if self.is_locked_out() {
            PairingOutcome::LockedOut
        } else {
            PairingOutcome::InvalidCode {
                remaining: self.max_attempts - self.failed_attempts,
            }
        }
    }
}

/// Normalize a bare pairing code token: ASCII alphanumerics only, with at most
/// two single internal `-` or `' '` separators and no leading/trailing markers.
fn normalize_code_token(token: &str) -> Option<String> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let mut normalized = String::with_capacity(token.len());
    let mut separators = 0usize;
    let mut prev_separator = true;
    for ch in token.chars() {
        if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_uppercase());
            prev_separator = false;
        } else if matches!(ch, '-' | ' ') {
            if prev_separator {
                return None;
            }
            separators += 1;
            if separators > 2 {
                return None;
            }
            prev_separator = true;
        } else {
            return None;
        }
    }
    if prev_separator || normalized.is_empty() {
        return None;
    }
    Some(normalized)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// The `owners` entry for a sender on an adapter instance.
pub fn owner_entry(instance: &str, sender_id: &str) -> String {
    format!("{instance}:{}", sender_id.trim())
}

/// The command that starts Vanora with the bridge for a configuration at
/// `path`.
pub fn serve_command(path: &std::path::Path) -> String {
    let default = crate::im::ImConfig::default_path();
    if crate::im::config::expand_home(path) == default {
        "vanora serve --im".to_owned()
    } else {
        let path = path.display().to_string();
        if path.contains(char::is_whitespace) {
            format!("vanora serve --im \"{path}\"")
        } else {
            format!("vanora serve --im {path}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::im::channel::Sender;

    fn dm_message(text: &str) -> MessageEvent {
        message_in(ChatKind::Dm, text)
    }

    fn message_in(kind: ChatKind, text: &str) -> MessageEvent {
        MessageEvent {
            event_id: "e1".into(),
            chat: ChatRef {
                id: "chat-1".into(),
                thread_id: None,
                kind,
                title: None,
            },
            sender: Sender {
                id: "user-1".into(),
                name: Some("Alice".into()),
                is_bot: false,
                dm_chat: None,
            },
            message_id: None,
            text: text.into(),
            attachments: Vec::new(),
            reply_to: None,
            mention: false,
            timestamp_ms: 0,
            chat_capabilities: None,
        }
    }

    #[test]
    fn pairing_codes_have_high_entropy_alphanumeric_format() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let code = pairing_code();
            assert_eq!(code.len(), 9, "{code}");
            assert_eq!(code.as_bytes()[4], b'-', "{code}");
            let symbols: String = code.chars().filter(|ch| *ch != '-').collect();
            assert_eq!(symbols.len(), 8, "{code}");
            assert!(
                symbols.bytes().all(|byte| PAIRING_ALPHABET.contains(&byte)),
                "{code}"
            );
            assert!(seen.insert(code), "duplicate pairing code generated");
        }
    }

    #[test]
    fn codes_require_exact_match_and_reject_substring_or_debruijn_stuffing() {
        let code = "K7M9-P2Q4";
        assert!(message_has_code("K7M9-P2Q4", code));
        assert!(message_has_code("  k7m9-p2q4  ", code));
        assert!(message_has_code("K7M9 P2Q4", code));
        assert!(message_has_code("K7M9P2Q4", code));
        assert!(message_has_code("/start K7M9-P2Q4", code));
        assert!(message_has_code("/start   K7M9P2Q4", code));
        assert!(message_has_code("/start 482913", "482913"));
        assert!(message_has_code("482-913", "482913"));
        assert!(message_has_code("482 913", "482913"));

        // Substring stuffing, surrounding text, and De Bruijn sequences must never match.
        assert!(!message_has_code("my code is K7M9-P2Q4", code));
        assert!(!message_has_code("my code is 482 913", "482913"));
        assert!(!message_has_code("K7M9-P2Q4 extra", code));
        assert!(!message_has_code("XXK7M9P2Q4YY", code));
        assert!(!message_has_code("000000482913999999", "482913"));
        assert!(!message_has_code("/startK7M9-P2Q4", code));
        assert!(!message_has_code("/start", code));
        assert!(!message_has_code("K7M9-P2Q", code));
        assert!(!message_has_code("anything", ""));
    }

    #[test]
    fn pairing_gate_rejects_groups_enforces_cooldown_lockout_and_single_use() {
        let code = "K7M9-P2Q4";
        let start = Instant::now();
        let mut gate = PairingGate::with_limits(code, 2, Duration::from_secs(2));

        // Group, channel, and thread messages are always rejected even with the right code.
        for kind in [
            ChatKind::Group,
            ChatKind::Channel,
            ChatKind::Thread,
            ChatKind::Unknown,
        ] {
            assert_eq!(
                gate.check_at(&message_in(kind, code), start),
                PairingOutcome::RejectedNonPrivate
            );
        }

        // First wrong guess consumes one attempt and triggers cooldown.
        assert_eq!(
            gate.check_at(&dm_message("WRONG-0000"), start),
            PairingOutcome::InvalidCode { remaining: 1 }
        );
        assert_eq!(
            gate.check_at(&dm_message(code), start + Duration::from_secs(1)),
            PairingOutcome::Cooldown
        );

        // Second wrong guess after cooldown locks out the gate permanently.
        assert_eq!(
            gate.check_at(&dm_message("STILL-BAD1"), start + Duration::from_secs(3)),
            PairingOutcome::LockedOut
        );
        assert_eq!(
            gate.check_at(&dm_message(code), start + Duration::from_secs(10)),
            PairingOutcome::LockedOut
        );

        // Fresh gate succeeds once in a DM and stops accepting further attempts.
        let mut gate = PairingGate::with_limits(code, 2, Duration::from_secs(2));
        assert_eq!(
            gate.check_at(&dm_message(&format!("/start {code}")), start),
            PairingOutcome::Matched
        );
        assert!(gate.is_paired());
        assert_eq!(
            gate.check_at(&dm_message(code), start + Duration::from_secs(5)),
            PairingOutcome::AlreadyPaired
        );
    }

    #[test]
    fn owner_entries_join_instance_and_sender() {
        assert_eq!(owner_entry("telegram", " 42 "), "telegram:42");
    }

    #[test]
    fn the_default_configuration_needs_no_path_argument() {
        assert_eq!(
            serve_command(std::path::Path::new("~/.vanora/im.json")),
            "vanora serve --im"
        );
        assert_eq!(
            serve_command(std::path::Path::new("bridge.json")),
            "vanora serve --im bridge.json"
        );
    }
}
