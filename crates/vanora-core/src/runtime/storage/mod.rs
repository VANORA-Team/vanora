//! Persisted storage formats owned by the core runtime.
//!
//! [`transcript`] holds the versioned JSONL history of an interactive
//! coding-agent session: a header record and a parent-linked entry tree.
//! [`durable`] holds the SQLite journal of the Durable harness: conversations,
//! submissions, task state machines, and their transcript entries.
//!
//! The two formats are deliberately separate. A transcript session is an
//! interactive coding-agent history, while a Durable harness is a transactional
//! scheduler whose work can resume after a process restart.

pub(crate) mod cache;
pub mod durable;
pub(crate) mod lock;
pub mod migration;
mod nesting;
pub(crate) mod schema;
pub(crate) mod state;
pub mod transcript;

pub use cache::{load_terminal_palette, save_terminal_palette};
pub use state::path as state_path;
