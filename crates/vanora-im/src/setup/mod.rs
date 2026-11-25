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

/// A fresh six-digit code the owner sends to the bot to prove who they are.
pub fn pairing_code() -> String {
    let random = uuid::Uuid::new_v4().as_u128();
    format!("{:06}", random % 1_000_000)
}

/// Whether a chat message carries `code`. Spaces and dashes inside the code
/// are ignored, so `482 913` and `/start 482913` both match.
pub fn message_has_code(text: &str, code: &str) -> bool {
    let compact = text
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .collect::<String>();
    !code.is_empty() && compact.contains(code)
}

/// The `owners` entry for a sender on an adapter instance.
pub fn owner_entry(instance: &str, sender_id: &str) -> String {
    format!("{instance}:{}", sender_id.trim())
}

/// The command that starts Vanora with the bridge for a configuration at
/// `path`.
pub fn serve_command(path: &std::path::Path) -> String {
    let default = crate::ImConfig::default_path();
    if crate::config::expand_home(path) == default {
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

    #[test]
    fn pairing_codes_are_six_digits() {
        for _ in 0..32 {
            let code = pairing_code();
            assert_eq!(code.len(), 6, "{code}");
            assert!(code.chars().all(|ch| ch.is_ascii_digit()), "{code}");
        }
    }

    #[test]
    fn codes_match_inside_messages() {
        assert!(message_has_code("/start 482913", "482913"));
        assert!(message_has_code("my code is 482 913", "482913"));
        assert!(message_has_code("482-913", "482913"));
        assert!(!message_has_code("/start", "482913"));
        assert!(!message_has_code("48291", "482913"));
        assert!(!message_has_code("anything", ""));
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
