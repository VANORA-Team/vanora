use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};
use serde_json::Value;

macro_rules! define_id {
    ($name:ident) => {
        #[derive(
            Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
        )]
        #[serde(transparent)]
        pub struct $name(i64);

        impl $name {
            pub const fn get(self) -> i64 {
                self.0
            }

            pub(crate) const fn from_raw(value: i64) -> Self {
                Self(value)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                std::fmt::Display::fmt(&self.0, formatter)
            }
        }
    };
}

define_id!(ConversationId);
define_id!(EntryId);
define_id!(DurableTaskId);
define_id!(SubmissionId);

/// The root conversation always uses the first durable record ID.
pub const ROOT_CONVERSATION_ID: ConversationId = ConversationId::from_raw(1);

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationParent {
    pub conversation_id: ConversationId,
    pub at: EntryId,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationOwner {
    pub conversation_id: ConversationId,
    pub task_id: DurableTaskId,
}

/// Immutable ancestry and ownership of one transcript scope.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationRecord {
    pub id: ConversationId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ConversationParent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<ConversationOwner>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextEditAction {
    Omit,
    Replace,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEdit {
    pub target: EntryId,
    pub action: ContextEditAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<Value>>,
}

/// Head selection accepted by a Durable entry draft. `SelfEntry` starts the
/// active context at the entry being appended, matching Pi Durable's `"self"`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "entryId", rename_all = "snake_case")]
pub enum EntryHead {
    Entry(EntryId),
    SelfEntry,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryDraft {
    pub kind: String,
    pub model: Option<Vec<Value>>,
    pub data: Option<Value>,
    pub head: Option<EntryHead>,
    pub edits: Vec<ContextEdit>,
}

/// Immutable transcript event with separate model-facing and application data.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryRecord {
    pub id: EntryId,
    pub conversation_id: ConversationId,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<EntryId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<ContextEdit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_task_id: Option<DurableTaskId>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionKind {
    Input,
    Write,
    Continue,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionStatus {
    Queued,
    Placed,
    Done,
    Unanswered,
}

/// User input, passive entry write, or a request to continue a conversation.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmissionRecord {
    pub id: SubmissionId,
    pub conversation_id: ConversationId,
    pub kind: SubmissionKind,
    pub status: SubmissionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<EntryId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<EntryId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
    /// Generation or continuation task responsible for completing this input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<DurableTaskId>,
}

/// Request fields used to admit a Durable conversation submission.
///
/// A `request_id` is scoped to `conversation_id`; reusing it requires the same
/// kind and payload. Submission execution also checks the placed entry draft
/// when the earlier request has already placed one.
#[derive(Clone, Debug)]
pub struct SubmissionCreate {
    pub conversation_id: ConversationId,
    pub kind: SubmissionKind,
    pub request_id: Option<String>,
    pub payload: Option<Value>,
}

/// Result of admitting a submission and atomically placing/scheduling its work.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmissionDispatch {
    pub submission: SubmissionRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<EntryRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskRecord>,
    /// True when the request ID resolved to an earlier admission.
    pub replayed: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SubmissionSettlement {
    Done {
        answer: EntryId,
    },
    Unanswered {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<Value>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JoinPolicy {
    FailFast,
    AllSettled,
    Any,
}

/// One external signal key a sleeping task is waiting to receive.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignalKey {
    pub signal: String,
    pub key: String,
}

/// A signal value delivered to a task, or the result of its deadline winning.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SignalState {
    Value { version: u32, value: Value },
    Expired,
}

/// Result of delivering an external signal to a Durable task.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalDelivery {
    Delivered,
    Duplicate,
    Closed,
    NotFound,
    Invalid,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ReplayWake {
    Time,
    Expired,
    Signal { signal: String, key: String },
    Tasks { ended: Vec<DurableTaskId> },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskState {
    Pending {
        checkpoint: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake: Option<ReplayWake>,
    },
    Running {
        checkpoint: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake: Option<ReplayWake>,
    },
    Waiting {
        checkpoint: Value,
        on: Vec<DurableTaskId>,
        policy: JoinPolicy,
    },
    Sleeping {
        checkpoint: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        signals: Vec<SignalKey>,
    },
    Completing {
        outcome: TaskOutcome,
    },
    Terminal {
        outcome: TaskOutcome,
    },
}

impl TaskState {
    pub const fn status(&self) -> TaskStatus {
        match self {
            Self::Pending { .. } => TaskStatus::Pending,
            Self::Running { .. } => TaskStatus::Running,
            Self::Waiting { .. } => TaskStatus::Waiting,
            Self::Sleeping { .. } => TaskStatus::Sleeping,
            Self::Completing { .. } => TaskStatus::Completing,
            Self::Terminal { .. } => TaskStatus::Terminal,
        }
    }

    pub fn checkpoint(&self) -> Option<&Value> {
        match self {
            Self::Pending { checkpoint, .. }
            | Self::Running { checkpoint, .. }
            | Self::Waiting { checkpoint, .. }
            | Self::Sleeping { checkpoint, .. } => Some(checkpoint),
            Self::Completing { .. } | Self::Terminal { .. } => None,
        }
    }

    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminal { .. })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Waiting,
    Sleeping,
    Completing,
    Terminal,
}

impl TaskStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Sleeping => "sleeping",
            Self::Completing => "completing",
            Self::Terminal => "terminal",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskOutcomeError {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskOutcome {
    Completed {
        result: Value,
    },
    Failed {
        error: TaskOutcomeError,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
    },
    Aborted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
    },
    Orphaned {
        reason: String,
    },
    Faulted {
        error: TaskOutcomeError,
    },
}

impl TaskOutcome {
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Completed { .. })
    }
}

/// Persisted execution state for one registered task kind.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    pub id: DurableTaskId,
    pub conversation_id: ConversationId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub kind: String,
    pub version: u32,
    pub input: Value,
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<DurableTaskId>,
    pub background: bool,
    pub abort_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abort_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandon_on_restart: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    pub restarts: u32,
    /// Why the scheduler last could not prepare this task, if it is still pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// First-writer-wins values retained while this task can still run.
    ///
    /// The store keeps memos in their own table rather than in the stored
    /// record, and fills this map in when it returns a task.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub memos: BTreeMap<String, Value>,
}

#[derive(Clone, Debug)]
pub struct TaskCreate {
    pub conversation_id: ConversationId,
    pub request_id: Option<String>,
    pub kind: String,
    pub version: u32,
    pub input: Value,
    pub initial_checkpoint: Value,
    pub owner: Option<DurableTaskId>,
    pub background: bool,
    pub abandon_on_restart: bool,
}

/// A task request ID was reused with different task creation parameters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskRequestConflict {
    pub request_id: String,
}

impl fmt::Display for TaskRequestConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Durable task request ID {:?} was already used with different parameters",
            self.request_id
        )
    }
}

impl std::error::Error for TaskRequestConflict {}

/// A running task attempted to write a memo after an abort was requested.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskAborting {
    pub task_id: DurableTaskId,
}

impl fmt::Display for TaskAborting {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Durable task {} is aborting and cannot change memos",
            self.task_id
        )
    }
}

impl std::error::Error for TaskAborting {}

/// Scheduling options for a task created by a running Durable task.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TaskOptions {
    /// Background tasks survive ordinary parent aborts and do not keep the
    /// parent in `completing` while they remain live.
    pub background: bool,
    /// Abort this task with reason `restart` if it remains live after a restart.
    pub abandon_on_restart: bool,
}

pub(crate) fn signal_memo_name(signal: &str, key: &str) -> String {
    format!("pi.signal.{signal}/{key}")
}
