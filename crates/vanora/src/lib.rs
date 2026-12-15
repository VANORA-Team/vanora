//! Command-line entry points and the optional interactive frontend.

// Production paths must surface recoverable failures instead of panicking on them; the test
// suites still use `unwrap` for fixtures and assertions.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod cli;

pub use vanora_core::*;
#[cfg(feature = "tui")]
pub use vanora_tui as tui;
