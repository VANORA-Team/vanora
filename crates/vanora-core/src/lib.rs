//! Vanora sessions, tools, plugins, and network services.

// Production paths must surface recoverable failures instead of panicking on them; the test
// suites still use `unwrap` for fixtures and assertions.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod ansi;
pub mod api;
pub mod browser_use;
pub mod computer_use;
pub mod file_replace;
pub mod im;
#[cfg(windows)]
mod local_socket;
pub mod protocol;
pub mod remote;
pub mod runtime;
pub(crate) mod secret_vault;
pub mod server;
pub(crate) mod service;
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
///
/// A terminal escape sequence is dropped whole: its parameter bytes are not text, so a child's
/// colour codes never reach a grid as `[31m`. Everything else keeps the layout the callers need:
/// tabs become three columns, a CRLF pair is one line feed, and any other control character is
/// replaced so the caller can see that something was there.
pub fn sanitize_terminal_text(text: &str) -> String {
    ansi::strip(text).into_owned()
}
