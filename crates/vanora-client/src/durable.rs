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

    /// Submit a server-registered Durable task. Reusing `request_id` with the
    /// same task parameters returns the original task; a mismatch remains an
    /// HTTP 409 error from the server. The owner bearer token is required.
    pub async fn submit_durable_task(
        &self,
        submission: &RemoteDurableTaskSubmission,
    ) -> Result<RemoteDurableTask> {
        let url = self.endpoint(&["v2", "durable", "tasks"])?;
        let response: DurableTaskResponse = self
            .get_json(self.http.post(url).json(submission))
            .await
            .context("submit Vanora Durable task")?;
        check_protocol_version(response.protocol_version)?;
        validate_task(&response.task)?;
        if response.task.kind != submission.kind
            || response.task.input != submission.input
            || response.task.request_id != submission.request_id
            || response.task.background != submission.background
            || response.task.abandon_on_restart.unwrap_or(false) != submission.abandon_on_restart
        {
            bail!("Vanora server returned a Durable task that does not match the submission");
        }
        Ok(response.task)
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
