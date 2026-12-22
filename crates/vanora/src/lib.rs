//! Command-line entry points and the optional interactive frontend.

// Production paths must surface recoverable failures instead of panicking on them; the test
// suites still use `unwrap` for fixtures and assertions.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod cli;

/// Stable Core API for embedders and connection adapters.
pub use vanora_core::api;

// The CLI still uses these implementation modules internally. Keep them
// crate-visible instead of exporting the entire Core module tree to clients.
pub(crate) use vanora_core::remote as client;
pub(crate) use vanora_core::{computer_use, im, protocol, remote, runtime, server, wasm_host};
#[cfg(feature = "tui")]
pub use vanora_tui as tui;
