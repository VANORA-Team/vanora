//! Vanora sessions, tools, plugins, and network services.

pub mod browser_use;
pub mod computer_use;
pub mod im;
pub mod protocol;
pub mod remote;
pub mod runtime;
pub mod server;
pub mod wasm_host;

/// Managed-browser backend under its historical module name.
pub use browser_use as browser;

/// Native Computer Use backend under its historical module name.
#[doc(hidden)]
pub use computer_use as desktop;

/// Remote session transport under its historical module name.
#[doc(hidden)]
pub use remote as client;

/// Replace terminal control characters in untrusted multiline text.
pub fn sanitize_terminal_text(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            // Expand tabs before wrapping so the displayed columns match Teahouse's layout.
            '\t' => clean.push_str("   "),
            '\r' if chars.as_str().starts_with('\n') => continue,
            '\n' => clean.push('\n'),
            ch if ch.is_control() => clean.push(char::REPLACEMENT_CHARACTER),
            ch => clean.push(ch),
        }
    }
    clean
}
