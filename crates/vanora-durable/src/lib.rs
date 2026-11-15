//! Durable conversations, submissions, and task state machines.
//!
//! This crate is deliberately separate from `vanora-session`: a transcript
//! session is an interactive coding-agent history, while a Durable harness is
//! a transactional scheduler whose work can resume after a process restart.

mod harness;
mod store;
mod types;

pub use harness::{
    BlockedTask, Harness, RunSummary, TaskDefinition, TaskFuture, TaskRegistry, TaskRuntime,
};
pub use store::DurableStore;
pub use types::{
    ContextEdit, ContextEditAction, ConversationId, ConversationOwner, ConversationParent,
    ConversationRecord, DurableTaskId, EntryDraft, EntryHead, EntryId, EntryRecord, JoinPolicy,
    ROOT_CONVERSATION_ID, ReplayWake, SignalDelivery, SignalKey, SignalState, SubmissionCreate,
    SubmissionId, SubmissionKind, SubmissionRecord, SubmissionSettlement, SubmissionStatus,
    TaskCreate, TaskOptions, TaskOutcome, TaskOutcomeError, TaskRecord, TaskState, TaskStatus,
};

/// Durable SQLite schema version for newly created stores.
pub const DURABLE_SCHEMA_VERSION: u32 = 1;
