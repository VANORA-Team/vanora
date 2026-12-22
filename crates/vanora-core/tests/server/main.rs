//! All server integration tests, built as one test binary.
//!
//! Each `tests/*.rs` file used to be its own binary that linked the runtime, the server and
//! remote transport separately; one binary links them once, which cuts test build and link time.
//! Keep test files under `tests/server/` and add a `mod` line below for each new one.

use vanora_core::runtime;

mod common;

mod bash_snapshot;
mod context_compaction;
mod durable_admission;
mod durable_agent;
mod durable_entries;
mod host_tasks;
mod interaction;
mod live_model_switch;
mod live_snapshot;
mod multi_user;
mod multiplexed_connection;
mod plugins_http;
mod prompt_templates;
mod run_settlement;
mod session_archive;
mod session_defaults;
mod session_export;
mod session_history;
mod session_list;
mod session_requests;
mod session_restart;
mod shared_connection;
mod skills;
mod websocket_rpc;
mod workspaces;
