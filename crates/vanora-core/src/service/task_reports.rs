//! What a session tells whoever carries news to the user's other devices.
//!
//! Workers describe a settled run or a request that waits for the user, and
//! the Core installs the carrier when it starts one. Without a carrier there
//! is nobody to tell and the report is dropped.

use std::sync::{Arc, RwLock};

use crate::runtime::{TaskCompletionOutcome, TaskCompletionSummary};
use crate::service::sync::{read_lock, write_lock};

/// One settled run, described for the account's other devices.
#[derive(Clone, Debug)]
pub struct TaskCompletionReport {
    pub session_id: String,
    pub run_id: String,
    pub outcome: TaskCompletionOutcome,
    pub summary: TaskCompletionSummary,
    pub session_name: Option<String>,
}

/// What a waiting session needs from the user.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputRequestKind {
    /// The model asked a question with `ask`.
    Question,
    /// A tool call waits for permission.
    Approval,
    /// The agent asks for access that only the owner may grant, such as
    /// extra sandbox resources.
    Authorization,
    /// A plan waits for approval.
    Plan,
}

impl InputRequestKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::Approval => "approval",
            Self::Authorization => "authorization",
            Self::Plan => "plan",
        }
    }
}

/// A session that waits for the user, described for the account's other devices.
#[derive(Clone, Debug)]
pub struct InputRequestReport {
    pub session_id: String,
    /// The interaction ID that `interaction_request` carries.
    pub interaction_id: u64,
    pub kind: InputRequestKind,
    /// The question, the tool and its command, or the start of the plan.
    pub request: Option<String>,
    pub session_name: Option<String>,
}

/// An event reported to the account's other devices.
#[derive(Clone, Debug)]
pub enum TaskReport {
    Completed(TaskCompletionReport),
    InputRequired(InputRequestReport),
}

impl From<TaskCompletionReport> for TaskReport {
    fn from(report: TaskCompletionReport) -> Self {
        Self::Completed(report)
    }
}

impl From<InputRequestReport> for TaskReport {
    fn from(report: InputRequestReport) -> Self {
        Self::InputRequired(report)
    }
}

/// Carries task reports to the user's other devices.
pub trait TaskReportSink: Send + Sync {
    /// Take one report without blocking the session that sends it.
    fn submit(&self, report: TaskReport);
}

/// The reports of one Core's sessions, on their way to the installed carrier.
#[derive(Default)]
pub(crate) struct TaskReporter {
    sink: RwLock<Option<Arc<dyn TaskReportSink>>>,
}

impl TaskReporter {
    pub(crate) fn install(&self, sink: Arc<dyn TaskReportSink>) {
        *write_lock(&self.sink) = Some(sink);
    }

    pub(crate) fn submit(&self, report: impl Into<TaskReport>) {
        if let Some(sink) = &*read_lock(&self.sink) {
            sink.submit(report.into());
        }
    }
}
