//! The Vanora application library: runtime, transport, and front ends.
//!
//! `tui` holds the interactive ratatui application; `cli` parses the `vanora`
//! command line, runs the headless modes, and hands interactive invocations to
//! the TUI. `main.rs` only starts the process.

pub mod browser_use;
pub mod cli;
pub mod computer_use;
pub mod im;
pub mod protocol;
pub mod remote;
pub mod runtime;
pub mod server;
pub mod tui;
pub mod wasm_host;

/// Managed-browser backend under its historical module name.
pub use browser_use as browser;

/// Native Computer Use backend under its historical module name.
#[doc(hidden)]
pub use computer_use as desktop;

/// Remote session transport under its historical module name.
#[doc(hidden)]
pub use remote as client;
