//! Command-line entry points and the optional interactive frontend.

pub mod cli;

pub use vanora_core::*;
#[cfg(feature = "tui")]
pub use vanora_tui as tui;
