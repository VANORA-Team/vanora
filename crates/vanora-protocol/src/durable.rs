//! Wire types for the server's Durable HTTP endpoints, shared by the server and its client.
//!
//! Response envelopes are generic over their record types. The server fills
//! them with the Durable runtime's own records, whose serialization is the wire
//! format, while a client decodes them into the `RemoteDurable*` mirrors here.
//! The mirrors keep task input, task state, and transcript payloads as JSON
//! values so a client never links the Durable runtime or assumes a workflow's
//! schema. Each envelope's type parameters default to those mirrors.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A task kind registered by the connected server.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableTaskKind {
    pub kind: String,
    pub version: u32,
}

/// Parameters for submitting one server-registered Durable task. This is the
/// body of `POST /v2/durable/tasks`.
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

/// Persisted task summary and runtime state returned by the server.
///
/// `input` and `state` remain JSON values because the client does not link the
/// Durable runtime or assume that the server registers a particular workflow.
/// Serialization skips the same empty fields the server omits, so a decoded
/// task re-encodes to the JSON the server sent.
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub memos: BTreeMap<String, Value>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_task_id: Option<i64>,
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

/// Body of `POST /v2/durable/tasks/{task_id}/signals`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableSignalRequest {
    pub signal: String,
    pub key: String,
    pub version: u32,
    pub value: Value,
}

/// Response of `GET /v2/durable/task-kinds`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableTaskKindsResponse {
    pub protocol_version: u32,
    pub task_kinds: Vec<RemoteDurableTaskKind>,
}

/// Response of `POST /v2/durable/tasks`.
///
/// A direct task kind sends `null` for `submission` and `entry`; a workflow
/// kind such as `vanora.agent` sends the submission that admitted it and the
/// transcript entry it placed.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableTaskAdmissionResponse<
    Task = RemoteDurableTask,
    Submission = RemoteDurableSubmission,
    Entry = RemoteDurableEntry,
> {
    pub protocol_version: u32,
    pub task: Task,
    // Missing `Option` fields decode as `None`; `#[serde(default)]` would add
    // a `Default` bound on the record type parameters.
    pub submission: Option<Submission>,
    pub entry: Option<Entry>,
}

/// Response of `GET /v2/durable/tasks`.
///
/// `nextAfter` appears only on a paged read that has more tasks after this
/// page; an unpaged read never sends it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableTaskListResponse<Task = RemoteDurableTask> {
    pub protocol_version: u32,
    pub tasks: Vec<Task>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<i64>,
}

/// Response of `GET /v2/durable/tasks/{task_id}`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableTaskResponse<Task = RemoteDurableTask> {
    pub protocol_version: u32,
    pub task: Task,
}

/// Response of `GET /v2/durable/submissions/{submission_id}`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableSubmissionResponse<Submission = RemoteDurableSubmission> {
    pub protocol_version: u32,
    pub submission: Submission,
}

/// Response of `DELETE /v2/durable/tasks/{task_id}`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableTaskAbortResponse {
    pub protocol_version: u32,
    pub task_id: i64,
    pub affected: usize,
}

/// Response of `POST /v2/durable/tasks/{task_id}/signals`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableSignalResponse {
    pub protocol_version: u32,
    pub task_id: i64,
    pub delivery: RemoteDurableSignalDelivery,
}

/// Response of `GET /v2/durable/conversations/{conversation_id}/entries`.
///
/// `nextAfter` appears only on a paged read that has more entries after this
/// page; an unpaged read never sends it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableEntriesResponse<Entry = RemoteDurableEntry> {
    pub protocol_version: u32,
    pub conversation_id: i64,
    pub entries: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<i64>,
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
            "kind": "server.wait_for_signal",
            "version": 1,
            "input": { "signal": "go", "key": "k" },
            "state": { "status": "pending", "checkpoint": null },
            "background": false,
            "abortRequested": false,
            "restarts": 0,
        })
    }

    #[test]
    fn admission_sends_null_records_for_direct_tasks() {
        let task: RemoteDurableTask = serde_json::from_value(task_wire_value()).expect("task");
        let response: DurableTaskAdmissionResponse = DurableTaskAdmissionResponse {
            protocol_version: 4,
            task,
            submission: None,
            entry: None,
        };
        let wire = serde_json::to_value(&response).expect("serialize admission");
        assert_eq!(
            wire,
            json!({
                "protocolVersion": 4,
                "task": task_wire_value(),
                "submission": null,
                "entry": null,
            })
        );

        let decoded: DurableTaskAdmissionResponse = serde_json::from_value(json!({
            "protocolVersion": 4,
            "task": task_wire_value(),
        }))
        .expect("missing records decode as None");
        assert_eq!(decoded.submission, None);
        assert_eq!(decoded.entry, None);
    }

    #[test]
    fn mirrors_reencode_the_server_json() {
        let task: RemoteDurableTask = serde_json::from_value(task_wire_value()).expect("task");
        assert_eq!(
            serde_json::to_value(&task).expect("task"),
            task_wire_value()
        );

        let entry = json!({ "id": 3, "conversationId": 1, "kind": "message" });
        let decoded: RemoteDurableEntry = serde_json::from_value(entry.clone()).expect("entry");
        assert_eq!(serde_json::to_value(&decoded).expect("entry"), entry);
    }

    #[test]
    fn unpaged_lists_omit_the_next_cursor() {
        let response: DurableTaskListResponse = DurableTaskListResponse {
            protocol_version: 4,
            tasks: Vec::new(),
            next_after: None,
        };
        assert_eq!(
            serde_json::to_value(&response).expect("list"),
            json!({ "protocolVersion": 4, "tasks": [] })
        );
        let entries: DurableEntriesResponse = DurableEntriesResponse {
            protocol_version: 4,
            conversation_id: 1,
            entries: Vec::new(),
            next_after: Some(9),
        };
        assert_eq!(
            serde_json::to_value(&entries).expect("entries"),
            json!({ "protocolVersion": 4, "conversationId": 1, "entries": [], "nextAfter": 9 })
        );
    }

    #[test]
    fn submissions_omit_default_options() {
        let mut submission =
            RemoteDurableTaskSubmission::new("vanora.agent", json!({ "prompt": "hi" }));
        assert_eq!(
            serde_json::to_value(&submission).expect("submission"),
            json!({ "kind": "vanora.agent", "input": { "prompt": "hi" } })
        );
        submission.request_id = Some("req-1".to_owned());
        submission.abandon_on_restart = true;
        let wire = serde_json::to_value(&submission).expect("submission");
        assert_eq!(wire["requestId"], json!("req-1"));
        assert_eq!(wire["abandonOnRestart"], json!(true));
        assert!(wire.get("background").is_none());
    }
}
