//! Terminal and headless front ends for the shared Vanora runtime.
//!
//! `tui` holds the interactive ratatui application; `cli` parses the `vanora`
//! command line, runs the headless modes, and hands interactive invocations to
//! the TUI. `main.rs` only starts the process.

pub mod cli;
pub mod tui;
