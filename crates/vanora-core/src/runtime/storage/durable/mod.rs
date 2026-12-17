//! Durable conversations, submissions, and task state machines.
//!
//! This uses a SQLite journal rather than the interactive JSONL history in
//! [`super::transcript`]. The harness is a transactional scheduler whose work
//! can resume after a process restart.

mod execution;
mod harness;
mod store;
mod types;

pub use execution::{
    DurableToolCall, DurableToolContext, DurableToolExecutor, DurableToolFuture, DurableToolResult,
    GENERATION_TASK_KIND, GenerationEngine, GenerationFuture, GenerationRequest, GenerationStep,
    GenerationTask, TOOL_TASK_KIND, ToolReplayPolicy, ToolTask, submission_task_definitions,
};
pub(crate) use harness::now_ms;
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
