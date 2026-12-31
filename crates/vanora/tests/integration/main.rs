//! CLI, protocol, IM bridge, plugin, and interactive TUI integration tests, built as one binary.
//!
//! Sharing a single binary links the CLI and runtime once instead of per test file. Keep new CLI
//! integration modules under `tests/integration/` and add a `mod` declaration below.

#[path = "../common/mod.rs"]
mod common;
#[path = "../fixtures/echo_adapter.rs"]
mod echo_adapter;

mod acp;
#[cfg(target_os = "linux")]
mod computer_use;
mod im_bridge;
mod im_setup;
mod im_supervisor;
mod mcp;
mod plugin_cli;
mod self_update;
#[cfg(feature = "tui")]
mod tui_draft;
