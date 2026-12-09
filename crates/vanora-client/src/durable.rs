//! Lightweight HTTP types and methods for the server-owned Durable API.
//!
//! This client surface intentionally does not depend on the local durable runtime.
//! Durable task input, state, and transcript payloads remain JSON values so
//! clients can consume server-defined workflows without linking the runtime.
//! The wire records and response envelopes are defined once in
//! `vanora_protocol::durable` and shared with the server.

use std::collections::HashSet;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vanora_protocol::durable::{
    DurableEntriesResponse, DurableSignalRequest, DurableSignalResponse, DurableSubmissionResponse,
    DurableTaskAbortResponse, DurableTaskAdmissionResponse, DurableTaskKindsResponse,
    DurableTaskListResponse, DurableTaskResponse,
};
pub use vanora_protocol::durable::{
    RemoteDurableEntry, RemoteDurableSignalDelivery, RemoteDurableSubmission, RemoteDurableTask,
    RemoteDurableTaskKind, RemoteDurableTaskSubmission,
};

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
        let mut tasks = Vec::new();
        let mut after = None;
        loop {
            let page = self.list_durable_tasks_page(after, None).await?;
            tasks.extend(page.tasks);
            after = page.next_after;
            if after.is_none() {
                return Ok(tasks);
            }
        }
    }

    /// Read one page of persisted Durable tasks in creation order.
    ///
    /// `after` is an exclusive task ID cursor and `limit` is the maximum page
    /// size (the server accepts 1 through 200 and defaults to 50).
    /// Passing neither argument reads the first page. A page's `nextAfter` is
    /// present only when more tasks follow. Invalid cursors and limits remain
    /// HTTP 400 errors. The owner bearer token is required.
    pub async fn list_durable_tasks_page(
        &self,
        after: Option<i64>,
        limit: Option<usize>,
    ) -> Result<RemoteDurableTasksPage> {
        if after.is_some_and(|after| after <= 0) {
            bail!("Durable task cursor must be a positive task ID");
        }
        if limit == Some(0) {
            bail!("Durable task page limit must be positive");
        }
        let mut url = self.endpoint(&["v2", "durable", "tasks"])?;
        {
            let mut query = url.query_pairs_mut();
            if let Some(after) = after {
                query.append_pair("after", &after.to_string());
            }
            if let Some(limit) = limit {
                query.append_pair("limit", &limit.to_string());
            }
        }
        let response: DurableTaskListResponse = self
            .get_json(self.http.get(url))
            .await
            .context("list Vanora Durable task page")?;
        validated_task_page(response, after, limit)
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
            .get_json(self.http.post(url).json(&DurableSignalRequest {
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
        let mut url = self.endpoint(&[
            "v2",
            "durable",
            "conversations",
            &conversation_id_text,
            "entries",
        ])?;
        url.query_pairs_mut().append_pair("order", "commit");
        let response: DurableEntriesResponse = self
            .get_json(self.http.get(url))
            .await
            .context("read Vanora Durable conversation entries")?;
        check_protocol_version(response.protocol_version)?;
        if response.conversation_id != conversation_id {
            bail!("Vanora server returned entries for a different Durable conversation");
        }
        validate_entries(conversation_id, &response.entries)?;
        Ok(response.entries)
    }

    /// Read one page of the append-ordered Durable transcript for a
    /// conversation.
    ///
    /// `after` is an exclusive entry ID cursor and `limit` is the maximum page
    /// size (the server accepts 1 through 200 and defaults to 50 when either
    /// paging argument is supplied). Passing neither argument performs the
    /// same full read as [`Self::get_durable_conversation_entries`]. A page's
    /// `nextAfter` is present only when more entries follow. Invalid cursors
    /// and limits remain HTTP 400 errors; an unknown conversation remains HTTP
    /// 404. The owner bearer token is required.
    pub async fn get_durable_conversation_entries_page(
        &self,
        conversation_id: i64,
        after: Option<i64>,
        limit: Option<usize>,
    ) -> Result<RemoteDurableEntriesPage> {
        if after.is_some_and(|after| after <= 0) {
            bail!("Durable conversation entry cursor must be a positive entry ID");
        }
        if limit == Some(0) {
            bail!("Durable conversation entry page limit must be positive");
        }
        let conversation_id_text = conversation_id.to_string();
        let mut url = self.endpoint(&[
            "v2",
            "durable",
            "conversations",
            &conversation_id_text,
            "entries",
        ])?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("order", "commit");
            if let Some(after) = after {
                query.append_pair("after", &after.to_string());
            }
            if let Some(limit) = limit {
                query.append_pair("limit", &limit.to_string());
            }
        }
        let response: DurableEntriesResponse = self
            .get_json(self.http.get(url))
            .await
            .context("read Vanora Durable conversation entry page")?;
        validated_entry_page(conversation_id, response, after, limit)
    }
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

/// Result of requesting cooperative task abort.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableAbortResult {
    pub task_id: i64,
    pub affected: usize,
}

/// Result of delivering one versioned task signal.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableSignalResult {
    pub task_id: i64,
    pub delivery: RemoteDurableSignalDelivery,
}

/// One page of persisted Durable tasks in creation order.
///
/// `nextAfter` is present only when the server has more tasks after this
/// page. Pass it back as `after` to read the next page.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableTasksPage {
    pub tasks: Vec<RemoteDurableTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<i64>,
}

impl RemoteDurableTasksPage {
    /// Whether another page can be requested with [`Self::next_after`].
    pub fn has_more(&self) -> bool {
        self.next_after.is_some()
    }
}

/// One page of a Durable conversation transcript.
///
/// `nextAfter` is present only when the server has more entries after this
/// page. Pass it back as `after` to read the next page.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDurableEntriesPage {
    pub entries: Vec<RemoteDurableEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<i64>,
}

impl RemoteDurableEntriesPage {
    /// Whether another page can be requested with [`Self::next_after`].
    pub fn has_more(&self) -> bool {
        self.next_after.is_some()
    }
}

fn validate_task_kind(kind: &RemoteDurableTaskKind) -> Result<()> {
    if kind.kind.trim().is_empty() || kind.version == 0 {
        bail!("Vanora server returned a Durable task kind with invalid identity");
    }
    Ok(())
}

fn validate_tasks(tasks: &[RemoteDurableTask]) -> Result<()> {
    let mut previous = 0;
    for task in tasks {
        validate_task(task)?;
        if task.id <= previous {
            bail!("Vanora server returned Durable task IDs out of order");
        }
        previous = task.id;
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

fn validate_entries(conversation_id: i64, entries: &[RemoteDurableEntry]) -> Result<()> {
    let mut entry_ids = HashSet::with_capacity(entries.len());
    for entry in entries {
        validate_entry(entry, conversation_id)?;
        if !entry_ids.insert(entry.id) {
            bail!(
                "Vanora server returned duplicate Durable entry ID {}",
                entry.id
            );
        }
    }
    Ok(())
}

fn validated_entry_page(
    conversation_id: i64,
    response: DurableEntriesResponse,
    after: Option<i64>,
    limit: Option<usize>,
) -> Result<RemoteDurableEntriesPage> {
    check_protocol_version(response.protocol_version)?;
    if response.conversation_id != conversation_id {
        bail!("Vanora server returned entries for a different Durable conversation");
    }
    validate_entries(conversation_id, &response.entries)?;
    if let Some(limit) = limit
        && response.entries.len() > limit
    {
        bail!("Vanora server returned more Durable entries than the requested limit");
    }
    if let Some(after) = after
        && response.entries.iter().any(|entry| entry.id == after)
    {
        bail!("Vanora server returned the requested Durable entry cursor in its page");
    }
    if let Some(next_after) = response.next_after {
        if next_after <= 0 {
            bail!("Vanora server returned an invalid Durable next-page cursor");
        }
        if response.entries.last().map(|entry| entry.id) != Some(next_after) {
            bail!("Vanora server returned a Durable next-page cursor that is not the last entry");
        }
    }
    Ok(RemoteDurableEntriesPage {
        entries: response.entries,
        next_after: response.next_after,
    })
}

fn validated_task_page(
    response: DurableTaskListResponse,
    after: Option<i64>,
    limit: Option<usize>,
) -> Result<RemoteDurableTasksPage> {
    check_protocol_version(response.protocol_version)?;
    validate_tasks(&response.tasks)?;
    if let Some(limit) = limit
        && response.tasks.len() > limit
    {
        bail!("Vanora server returned more Durable tasks than the requested limit");
    }
    if let Some(after) = after
        && response.tasks.iter().any(|task| task.id <= after)
    {
        bail!("Vanora server returned Durable tasks at or before the requested cursor");
    }
    if let Some(next_after) = response.next_after {
        if next_after <= 0 {
            bail!("Vanora server returned an invalid Durable task next-page cursor");
        }
        if response.tasks.last().map(|task| task.id) != Some(next_after) {
            bail!(
                "Vanora server returned a Durable task next-page cursor that is not the last task"
            );
        }
    }
    Ok(RemoteDurableTasksPage {
        tasks: response.tasks,
        next_after: response.next_after,
    })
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

    fn entry_wire_value(id: i64, conversation_id: i64) -> Value {
        json!({
            "id": id,
            "conversationId": conversation_id,
            "kind": "message",
            "edits": [],
        })
    }

    fn entry_page_response(entries: Value, next_after: Option<i64>) -> Value {
        json!({
            "protocolVersion": vanora_protocol::PROTOCOL_VERSION,
            "conversationId": 1,
            "entries": entries,
            "nextAfter": next_after,
        })
    }

    #[test]
    fn entry_pages_parse_a_next_cursor_and_empty_last_pages() {
        let response: DurableEntriesResponse = serde_json::from_value(entry_page_response(
            json!([entry_wire_value(3, 1), entry_wire_value(4, 1)]),
            Some(4),
        ))
        .expect("parse page");
        let page = validated_entry_page(1, response, Some(2), Some(2)).expect("valid page");
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert_eq!(page.next_after, Some(4));
        assert!(page.has_more());

        // A phase can reserve ID 2 but commit it after a different writer commits ID 4.
        let late_commit =
            serde_json::from_value(entry_page_response(json!([entry_wire_value(2, 1)]), None))
                .expect("parse late commit");
        assert!(validated_entry_page(1, late_commit, Some(4), Some(2)).is_ok());

        let response: DurableEntriesResponse =
            serde_json::from_value(entry_page_response(json!([]), None)).expect("parse empty page");
        let page = validated_entry_page(1, response, Some(4), Some(2)).expect("empty last page");
        assert!(page.entries.is_empty());
        assert_eq!(page.next_after, None);
        assert!(!page.has_more());
    }

    #[test]
    fn entry_pages_reject_invalid_server_cursors_and_bounds() {
        let duplicate = serde_json::from_value(entry_page_response(
            json!([entry_wire_value(3, 1), entry_wire_value(3, 1)]),
            None,
        ))
        .expect("parse duplicate page");
        assert!(validated_entry_page(1, duplicate, None, Some(2)).is_err());

        let wrong_conversation =
            serde_json::from_value(entry_page_response(json!([entry_wire_value(3, 2)]), None))
                .expect("parse wrong conversation");
        assert!(validated_entry_page(1, wrong_conversation, None, Some(2)).is_err());

        let beyond_limit = serde_json::from_value(entry_page_response(
            json!([entry_wire_value(3, 1), entry_wire_value(4, 1)]),
            None,
        ))
        .expect("parse oversized page");
        assert!(validated_entry_page(1, beyond_limit, None, Some(1)).is_err());

        let before_cursor =
            serde_json::from_value(entry_page_response(json!([entry_wire_value(3, 1)]), None))
                .expect("parse backwards page");
        assert!(validated_entry_page(1, before_cursor, Some(3), Some(2)).is_err());

        let bad_next = serde_json::from_value(entry_page_response(
            json!([entry_wire_value(3, 1)]),
            Some(4),
        ))
        .expect("parse bad next cursor");
        assert!(validated_entry_page(1, bad_next, None, Some(2)).is_err());

        let zero_next = serde_json::from_value(entry_page_response(
            json!([entry_wire_value(3, 1)]),
            Some(0),
        ))
        .expect("parse zero next cursor");
        assert!(validated_entry_page(1, zero_next, None, Some(2)).is_err());
    }

    fn task_page_response(ids: &[i64], next_after: Option<i64>) -> DurableTaskListResponse {
        let tasks = ids
            .iter()
            .map(|id| {
                let mut task = task_wire_value();
                task["id"] = json!(id);
                task
            })
            .collect::<Vec<_>>();
        serde_json::from_value(json!({
            "protocolVersion": vanora_protocol::PROTOCOL_VERSION,
            "tasks": tasks,
            "nextAfter": next_after,
        }))
        .expect("parse task page")
    }

    #[test]
    fn task_pages_parse_a_next_cursor_and_reject_invalid_server_cursors() {
        let page = validated_task_page(task_page_response(&[3, 4], Some(4)), Some(2), Some(2))
            .expect("valid page");
        assert_eq!(
            page.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert!(page.has_more());

        let last = validated_task_page(task_page_response(&[], None), Some(4), Some(2))
            .expect("empty last page");
        assert!(last.tasks.is_empty());
        assert!(!last.has_more());

        assert!(validated_task_page(task_page_response(&[3, 3], None), None, Some(2)).is_err());
        assert!(validated_task_page(task_page_response(&[4, 3], Some(3)), None, Some(2)).is_err());
        assert!(validated_task_page(task_page_response(&[3, 4], None), None, Some(1)).is_err());
        assert!(validated_task_page(task_page_response(&[3], None), Some(3), Some(2)).is_err());
        assert!(validated_task_page(task_page_response(&[3], Some(4)), None, Some(2)).is_err());
        assert!(validated_task_page(task_page_response(&[3], Some(0)), None, Some(2)).is_err());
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
