//! Durable conversations, submissions, and task state machines.
//!
//! This crate is deliberately separate from `vanora-session`: a transcript
//! session is an interactive coding-agent history, while a Durable harness is
//! a transactional scheduler whose work can resume after a process restart.

mod execution;
mod harness;
mod store;
mod types;

pub use execution::{
    DurableToolCall, DurableToolContext, DurableToolExecutor, DurableToolFuture, DurableToolResult,
    GENERATION_TASK_KIND, GenerationEngine, GenerationFuture, GenerationRequest, GenerationStep,
    GenerationTask, TOOL_TASK_KIND, ToolReplayPolicy, ToolTask, submission_task_definitions,
};
pub use harness::{
    BlockedTask, Harness, RunSummary, TaskDefinition, TaskFuture, TaskRegistry, TaskRuntime,
};
pub use store::DurableStore;
pub use types::{
    ContextEdit, ContextEditAction, ConversationId, ConversationOwner, ConversationParent,
    ConversationRecord, DurableTaskId, EntryDraft, EntryHead, EntryId, EntryRecord, JoinPolicy,
    ROOT_CONVERSATION_ID, ReplayWake, SignalDelivery, SignalKey, SignalState, SubmissionCreate,
    SubmissionDispatch, SubmissionId, SubmissionKind, SubmissionRecord, SubmissionSettlement,
    SubmissionStatus, TaskAborting, TaskCreate, TaskOptions, TaskOutcome, TaskOutcomeError,
    TaskRecord, TaskRequestConflict, TaskState, TaskStatus,
};

/// Durable SQLite schema version for newly created stores. Opening a store
/// migrates a version 1 database in place.
pub const DURABLE_SCHEMA_VERSION: u32 = 2;
