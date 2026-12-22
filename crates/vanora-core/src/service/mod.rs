//! The Session Service: everything a Core does with sessions, independent of
//! how a client reached it.
//!
//! A worker owns exactly one [`crate::runtime::AgentSession`]. Requests for
//! that session are serialized through its command queue, while runtime events
//! are broadcast to every attached client. The service also owns session
//! creation, restoration and closure, event replay and resync, permission
//! interactions, sharing grants, idempotent request claims, and the
//! persistence that coordinates them.
//!
//! Transports (`crate::server` and what it serves) authenticate a client,
//! translate its requests into calls here and encode what comes back. Nothing
//! in this module names a transport, an HTTP status or a socket, so a local
//! and a remote connection run the same code.

pub(crate) mod access;
mod active_bash;
mod active_run;
mod compaction_activity;
pub(crate) mod connection;
pub(crate) mod grants;
pub(crate) mod local_plugin;
pub(crate) mod participants;
pub(crate) mod rpc_ledger;
pub(crate) mod rpc_request_store;
pub(crate) mod session_worker;
pub(crate) mod sessions;
pub(crate) mod side_questions;
pub(crate) mod store_thread;
pub(crate) mod sync;
pub(crate) mod task_directory;
pub(crate) mod task_reports;

pub use sessions::{
    ForkSessionError, SessionFrontend, SessionHandle, SessionLaunch, SessionLauncher,
    SessionManager, SessionSubscription, SessionSupervisor,
};

use sessions::EVENT_JOURNAL_MAX_RECORD_BYTES;
