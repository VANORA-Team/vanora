//! All server integration tests, built as one test binary.
//!
//! Each `tests/*.rs` file used to be its own binary that linked the runtime, the server and
//! remote transport separately; one binary links them once, which cuts test build and link time.
//! Keep test files under `tests/server/` and add a `mod` line below for each new one.

use vanora_core::runtime;

#[path = "common/mod.rs"]
mod shared;

/// What the tests share, kept apart from the user who runs them.
mod common {
    use std::{path::Path, sync::Once};

    use super::runtime::{RunConfig, ThinkingSelection, set_agent_dir_override};
    pub use super::shared::saved_session;

    /// A configuration for a Core that finds no settings and no sign-in of the user.
    ///
    /// Listing models renews an expired sign-in, and the provider then invalidates the stored one.
    /// A test that ended before the answer was saved would sign the user out.
    pub fn test_config(tool_dir: &Path, model: &str, thinking: ThinkingSelection) -> RunConfig {
        static WITHOUT_USER: Once = Once::new();
        WITHOUT_USER.call_once(|| {
            // Only the unused name is needed. The folder goes away again with this block.
            let unused = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
            set_agent_dir_override(Some(unused.path().to_owned()));
        });
        super::shared::test_config(tool_dir, model, thinking)
    }
}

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
