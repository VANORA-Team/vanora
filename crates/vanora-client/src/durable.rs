//! Lightweight HTTP types and methods for the server-owned Durable API.
//!
//! This client surface intentionally does not depend on `vanora-durable`.
//! Durable task input, state, and transcript payloads remain JSON values so
//! clients can consume server-defined workflows without linking the runtime.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{RemoteServerClient, check_protocol_version};

impl RemoteServerClient {
    /// List Durable task kinds compiled into this server. Owner credentials are
    /// required; the list describes this server's actual workflow registry.
    pub async fn list_durable_task_kinds(&self) -> Result<Vec<RemoteDurableTaskKind>> {
        let url = self.endpoint(&["v2", "durable", "task-kinds"])?;
        let response: DurableTaskKindsResponse = self
            .get_json(self.http.get(url))
            .await
            .context("list Vanora Durable task kinds")?;
        check_protocol_version(response.protocol_version)?;
        let mut kinds = HashSet::with_capacity(response.task_kinds.len());
        for kind in &response.task_kinds {
            validate_task_kind(kind)?;
            if !kinds.insert((kind.kind.clone(), kind.version)) {
                bail!(
                    "Vanora server returned duplicate Durable task kind/version {:?}/{}",
                    kind.kind,
                    kind.version
                );
            }
        }
        Ok(response.task_kinds)
    }

    /// Submit a server-registered Durable task.
    ///
    /// A kind that maps directly to a persisted task returns that task. A
    /// workflow kind such as `vanora.agent` is admitted as a conversation
    /// submission and returns the task it scheduled together with the placed
    /// transcript entry. Reusing `request_id` with the same content replays the
    /// original admission; a mismatch remains an HTTP 409 error from the
    /// server. The owner bearer token is required.
    pub async fn submit_durable_task(
        &self,
        submission: &RemoteDurableTaskSubmission,
    ) -> Result<RemoteDurableTaskAdmission> {
        let url = self.endpoint(&["v2", "durable", "tasks"])?;
        let response: DurableTaskAdmissionResponse = self
            .get_json(self.http.post(url).json(submission))
            .await
            .context("submit Vanora Durable task")?;
        check_protocol_version(response.protocol_version)?;
        let admission = RemoteDurableTaskAdmission {
            task: response.task,
            submission: response.submission,
            entry: response.entry,
        };
        validate_task(&admission.task)?;
        if let Some(record) = admission.submission.as_ref() {
            validate_submission(record, admission.task.conversation_id)?;
        }
        if let Some(entry) = admission.entry.as_ref() {
            validate_entry(entry, admission.task.conversation_id)?;
        }
        if admission.task.kind == submission.kind {
            if admission.task.input != submission.input
                || admission.task.request_id != submission.request_id
                || admission.task.background != submission.background
                || admission.task.abandon_on_restart.unwrap_or(false)
                    != submission.abandon_on_restart
            {
                bail!("Vanora server returned a Durable task that does not match the submission");
            }
        } else {
            let record = admission.submission.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "Vanora server scheduled Durable task {:?} without a submission record",
                    admission.task.kind
                )
            })?;
            if record.request_id != submission.request_id
                || record.payload.as_ref() != Some(&submission.input)
                || record.task_id != Some(admission.task.id)
            {
                bail!(
                    "Vanora server returned a Durable admission that does not match the submission"
                );
            }
        }
        if let Some(record) = admission.submission.as_ref()
            && let Some(entry_id) = record.entry
        {
            match admission.entry.as_ref() {
                Some(placed) if placed.id == entry_id => {}
                _ => bail!("Vanora server returned a Durable admission without its placed entry"),
            }
        }
        Ok(admission)
    }

    /// List persisted Durable tasks. The owner bearer token is required.
    pub async fn list_durable_tasks(&self) -> Result<Vec<RemoteDurableTask>> {
        let url = self.endpoint(&["v2", "durable", "tasks"])?;
        let response: DurableTaskListResponse = self
            .get_json(self.http.get(url))
            .await
            .context("list Vanora Durable tasks")?;
        check_protocol_version(response.protocol_version)?;
        validate_tasks(&response.tasks)?;
        Ok(response.tasks)
    }

    /// Read one persisted Durable task. An unknown ID remains an HTTP 404
    /// error from the server. The owner bearer token is required.
    pub async fn get_durable_task(&self, task_id: i64) -> Result<RemoteDurableTask> {
        let task_id_text = task_id.to_string();
        let url = self.endpoint(&["v2", "durable", "tasks", &task_id_text])?;
        let response: DurableTaskResponse = self
            .get_json(self.http.get(url))
            .await
            .context("read Vanora Durable task")?;
        check_protocol_version(response.protocol_version)?;
        validate_task(&response.task)?;
        if response.task.id != task_id {
            bail!("Vanora server returned a different Durable task ID");
        }
        Ok(response.task)
    }

    /// Request cooperative abort of one task. An unknown ID remains an HTTP
    /// 404 error from the server; `affected == 0` means no abortable work was
    /// changed. The owner bearer token is required.
    pub async fn request_durable_task_abort(
        &self,
        task_id: i64,
    ) -> Result<RemoteDurableAbortResult> {
        let task_id_text = task_id.to_string();
        let url = self.endpoint(&["v2", "durable", "tasks", &task_id_text])?;
        let response: DurableTaskAbortResponse = self
            .get_json(self.http.delete(url))
            .await
            .context("request Vanora Durable task abort")?;
        check_protocol_version(response.protocol_version)?;
        if response.task_id != task_id {
            bail!("Vanora server returned a different Durable task ID for abort");
        }
        Ok(RemoteDurableAbortResult {
            task_id: response.task_id,
            affected: response.affected,
        })
    }

    /// Deliver a versioned signal to a Durable task. Invalid signal/key pairs
    /// remain HTTP 400 errors; unknown task IDs remain HTTP 404 errors. The
    /// owner bearer token is required.
    pub async fn deliver_durable_signal(
        &self,
        task_id: i64,
        signal: &str,
        key: &str,
        version: u32,
        value: Value,
    ) -> Result<RemoteDurableSignalResult> {
        let task_id_text = task_id.to_string();
        let url = self.endpoint(&["v2", "durable", "tasks", &task_id_text, "signals"])?;
        let response: DurableSignalResponse = self
            .get_json(self.http.post(url).json(&RemoteDurableSignalRequest {
                signal: signal.to_owned(),
                key: key.to_owned(),
                version,
                value,
            }))
            .await
            .context("deliver Vanora Durable signal")?;
        check_protocol_version(response.protocol_version)?;
        if response.task_id != task_id {
            bail!("Vanora server returned a different Durable task ID for signal delivery");
        }
        Ok(RemoteDurableSignalResult {
            task_id: response.task_id,
            delivery: response.delivery,
        })
    }

    /// Read one persisted Durable submission. An unknown ID remains an HTTP
    /// 404 error from the server. The owner bearer token is required.
    pub async fn get_durable_submission(
        &self,
        submission_id: i64,
    ) -> Result<RemoteDurableSubmission> {
        let submission_id_text = submission_id.to_string();
        let url = self.endpoint(&["v2", "durable", "submissions", &submission_id_text])?;
        let response: DurableSubmissionResponse = self
            .get_json(self.http.get(url))
            .await
            .context("read Vanora Durable submission")?;
        check_protocol_version(response.protocol_version)?;
        validate_submission_identity(&response.submission)?;
        if response.submission.id != submission_id {
            bail!("Vanora server returned a different Durable submission ID");
        }
        Ok(response.submission)
    }

    /// Read the append-ordered Durable transcript for a conversation. An
    /// unknown conversation remains an HTTP 404 error from the server. The
    /// owner bearer token is required.
    pub async fn get_durable_conversation_entries(
        &self,
        conversation_id: i64,
    ) -> Result<Vec<RemoteDurableEntry>> {
        let conversation_id_text = conversation_id.to_string();
        let url = self.endpoint(&[
            "v2",
            "durable",
            "conversations",
            &conversation_id_text,
            "entries",
        ])?;
        let response: DurableEntriesResponse = self
            .get_json(self.http.get(url))
            .await
            .context("read Vanora Durable conversation entries")?;
        check_protocol_version(response.protocol_version)?;
        if response.conversation_id != conversation_id {
            bail!("Vanora server returned entries for a different Durable conversation");
        }
        let mut entry_ids = HashSet::with_capacity(response.entries.len());
        for entry in &response.entries {
            validate_entry(entry, conversation_id)?;
            if !entry_ids.insert(entry.id) {
                bail!(
                    "Vanora server returned duplicate Durable entry ID {}",
                    entry.id
                );
            }
        }
        Ok(response.entries)
    }
}

/// A task kind registered by the connected server.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableTaskKind {
    pub kind: String,
    pub version: u32,
}

/// Parameters for submitting one server-registered Durable task.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableTaskSubmission {
    pub kind: String,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub background: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub abandon_on_restart: bool,
}

impl RemoteDurableTaskSubmission {
    /// Create a foreground task submission with default restart behavior.
    pub fn new(kind: impl Into<String>, input: Value) -> Self {
        Self {
            kind: kind.into(),
            input,
            request_id: None,
            background: false,
            abandon_on_restart: false,
        }
    }
}

/// One Durable submission admitted by the server's task entry point.
///
/// `payload` and `detail` remain JSON values because the client does not link
/// the Durable runtime or assume a workflow's input schema.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableSubmission {
    pub id: i64,
    pub conversation_id: i64,
    pub kind: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
}

/// Admission returned by the Durable task entry point.
///
/// A direct task kind fills only `task`. A workflow kind such as `vanora.agent`
/// also returns the submission that admitted it and the user transcript entry
/// it placed, which is how a caller observes the durable record behind the
/// scheduled task.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableTaskAdmission {
    pub task: RemoteDurableTask,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<RemoteDurableSubmission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<RemoteDurableEntry>,
}

/// Persisted task summary and runtime state returned by the server.
///
/// `input` and `state` remain JSON values because the client does not link the
/// Durable runtime or assume that the server registers a particular workflow.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableTask {
    pub id: i64,
    pub conversation_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub kind: String,
    pub version: u32,
    pub input: Value,
    pub state: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<i64>,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub abort_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abort_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandon_on_restart: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    #[serde(default)]
    pub restarts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub memos: BTreeMap<String, Value>,
}

/// Result of requesting cooperative task abort.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableAbortResult {
    pub task_id: i64,
    pub affected: usize,
}

/// Signal delivery outcome reported by a successful server response.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteDurableSignalDelivery {
    Delivered,
    Duplicate,
    Closed,
    NotFound,
    Invalid,
}

/// Result of delivering one versioned task signal.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableSignalResult {
    pub task_id: i64,
    pub delivery: RemoteDurableSignalDelivery,
}

/// One entry in a Durable conversation transcript.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableEntry {
    pub id: i64,
    pub conversation_id: i64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<i64>,
    #[serde(default)]
    pub edits: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_task_id: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteDurableSignalRequest {
    signal: String,
    key: String,
    version: u32,
    value: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableTaskKindsResponse {
    protocol_version: u32,
    task_kinds: Vec<RemoteDurableTaskKind>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableTaskListResponse {
    protocol_version: u32,
    tasks: Vec<RemoteDurableTask>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableTaskResponse {
    protocol_version: u32,
    task: RemoteDurableTask,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableTaskAdmissionResponse {
    protocol_version: u32,
    task: RemoteDurableTask,
    #[serde(default)]
    submission: Option<RemoteDurableSubmission>,
    #[serde(default)]
    entry: Option<RemoteDurableEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableSubmissionResponse {
    protocol_version: u32,
    submission: RemoteDurableSubmission,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableTaskAbortResponse {
    protocol_version: u32,
    task_id: i64,
    affected: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableSignalResponse {
    protocol_version: u32,
    task_id: i64,
    delivery: RemoteDurableSignalDelivery,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableEntriesResponse {
    protocol_version: u32,
    conversation_id: i64,
    entries: Vec<RemoteDurableEntry>,
}

fn validate_task_kind(kind: &RemoteDurableTaskKind) -> Result<()> {
    if kind.kind.trim().is_empty() || kind.version == 0 {
        bail!("Vanora server returned a Durable task kind with invalid identity");
    }
    Ok(())
}

fn validate_tasks(tasks: &[RemoteDurableTask]) -> Result<()> {
    let mut ids = HashSet::with_capacity(tasks.len());
    for task in tasks {
        validate_task(task)?;
        if !ids.insert(task.id) {
            bail!(
                "Vanora server returned duplicate Durable task ID {}",
                task.id
            );
        }
    }
    Ok(())
}

fn validate_task(task: &RemoteDurableTask) -> Result<()> {
    if task.id <= 0 || task.conversation_id <= 0 || task.kind.trim().is_empty() || task.version == 0
    {
        bail!("Vanora server returned a Durable task with invalid identity");
    }
    if !task.state.is_object()
        || task
            .state
            .get("status")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        bail!("Vanora server returned a Durable task with invalid state shape");
    }
    Ok(())
}

fn validate_submission(submission: &RemoteDurableSubmission, conversation_id: i64) -> Result<()> {
    validate_submission_identity(submission)?;
    if submission.conversation_id != conversation_id {
        bail!("Vanora server returned a Durable submission for another conversation");
    }
    Ok(())
}

fn validate_submission_identity(submission: &RemoteDurableSubmission) -> Result<()> {
    if submission.id <= 0
        || submission.conversation_id <= 0
        || submission.kind.trim().is_empty()
        || submission.status.trim().is_empty()
        || submission.entry.is_some_and(|entry| entry <= 0)
        || submission.answer.is_some_and(|entry| entry <= 0)
        || submission.task_id.is_some_and(|task| task <= 0)
    {
        bail!("Vanora server returned a Durable submission with invalid identity");
    }
    Ok(())
}

fn validate_entry(entry: &RemoteDurableEntry, conversation_id: i64) -> Result<()> {
    if entry.id <= 0
        || entry.conversation_id != conversation_id
        || entry.kind.trim().is_empty()
        || entry.head.is_some_and(|head| head <= 0)
        || entry.by_task_id.is_some_and(|task_id| task_id <= 0)
    {
        bail!("Vanora server returned a Durable entry with invalid identity");
    }
    Ok(())
}

fn is_false(value: &bool) -> bool {
    !value
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn task_wire_value() -> Value {
        json!({
            "id": 7,
            "conversationId": 1,
            "requestId": "req-1",
            "kind": "server.wait_for_signal",
            "version": 1,
            "input": { "signal": "go" },
            "state": { "status": "pending" },
            "background": false,
            "abortRequested": false,
            "restarts": 2,
            "blockedReason": "waiting for tool permission",
            "memos": {},
        })
    }

    #[test]
    fn task_reads_blocked_reason_and_tolerates_older_payloads() {
        let task: RemoteDurableTask =
            serde_json::from_value(task_wire_value()).expect("task with blockedReason");
        assert_eq!(
            task.blocked_reason.as_deref(),
            Some("waiting for tool permission")
        );
        assert_eq!(task.restarts, 2);
        let wire = serde_json::to_value(&task).expect("serialize task");
        assert_eq!(wire["blockedReason"], json!("waiting for tool permission"));

        let mut older = task_wire_value();
        older
            .as_object_mut()
            .expect("object")
            .remove("blockedReason");
        let task: RemoteDurableTask =
            serde_json::from_value(older).expect("task without blockedReason");
        assert_eq!(task.blocked_reason, None);
    }
}
