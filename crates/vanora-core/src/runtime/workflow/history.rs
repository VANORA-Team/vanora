//! Durable records for Workflow runs belonging to a saved conversation.

use std::collections::HashSet;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::runtime::{
    model::Message,
    storage::state::{self, WorkflowStorage},
    subagent_runtime::BackgroundSubagentSnapshot,
    tools::ToolResult,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkflowAgentStepRecord {
    pub key: String,
    pub ordinal: usize,
    pub task_id: String,
    #[serde(default)]
    pub background: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_value: Option<serde_json::Value>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct WorkflowRecord {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub call_id: String,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub args: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_steps: Vec<WorkflowAgentStepRecord>,
    pub outcome: Option<WorkflowOutcome>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct WorkflowOutcome {
    pub result: ToolResult,
    pub subagents: Vec<BackgroundSubagentSnapshot>,
    pub cancelled: bool,
    pub elapsed_ms: u64,
}

impl WorkflowRecord {
    pub fn save(&self, storage: &WorkflowStorage) -> Result<()> {
        state::open(&storage.database)?
            .execute(
                "INSERT INTO workflow_runs (session_id, run_id, call_id, started_at_ms, record)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_id, run_id) DO UPDATE SET call_id = excluded.call_id,
             started_at_ms = excluded.started_at_ms, record = excluded.record",
                rusqlite::params![
                    storage.session.to_string(),
                    self.id,
                    self.call_id,
                    self.started_at_ms,
                    serde_json::to_string(self)?
                ],
            )
            .with_context(|| format!("save workflow {}", self.id))?;
        Ok(())
    }
}

pub(crate) fn import_record(
    connection: &rusqlite::Connection,
    session: crate::runtime::SessionId,
    raw: &[u8],
) -> Result<()> {
    let record: WorkflowRecord = serde_json::from_slice(raw)?;
    let session = session.to_string();
    let payload = serde_json::to_string(&record)?;
    connection.execute(
        "INSERT INTO workflow_runs (session_id, run_id, call_id, started_at_ms, record)
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(session_id, run_id) DO NOTHING",
        rusqlite::params![
            session,
            record.id,
            record.call_id,
            record.started_at_ms,
            payload
        ],
    )?;
    let saved: String = connection.query_row(
        "SELECT record FROM workflow_runs WHERE session_id = ?1 AND run_id = ?2",
        rusqlite::params![session, record.id],
        |row| row.get(0),
    )?;
    anyhow::ensure!(saved == payload, "conflicting saved workflow {}", record.id);
    Ok(())
}

pub(super) fn load(
    storage: &WorkflowStorage,
    messages: &[Message],
    limit: usize,
) -> Result<Vec<WorkflowRecord>> {
    use crate::runtime::storage::transcript::index::msg_flags;
    let mut calls = HashSet::<String>::new();
    for message in messages {
        match message {
            Message::Assistant { tool_calls, .. } => {
                for call in tool_calls {
                    if call.name == "workflow" {
                        calls.insert(call.id.clone());
                    }
                }
            }
            Message::Archived(archived) if archived.has_flag(msg_flags::HAS_WORKFLOW_CALL) => {
                if let Ok(Message::Assistant { tool_calls, .. }) = archived.load_message() {
                    for call in tool_calls {
                        if call.name == "workflow" {
                            calls.insert(call.id);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if calls.is_empty() {
        return Ok(Vec::new());
    }
    let Some(connection) = state::open_existing(&storage.database)? else {
        return Ok(Vec::new());
    };
    let mut query = connection.prepare(
        "SELECT call_id, record FROM workflow_runs WHERE session_id = ?1
         ORDER BY started_at_ms DESC, run_id DESC",
    )?;
    let mut rows = query.query([storage.session.to_string()])?;
    let mut records = Vec::new();
    while records.len() < limit {
        let Some(row) = rows.next()? else { break };
        let call_id = row.get::<_, String>(0)?;
        if calls.contains(call_id.as_str()) {
            match serde_json::from_str(&row.get::<_, String>(1)?) {
                Ok(record) => records.push(record),
                Err(error) => {
                    log::warn!("vanora: could not restore workflow for {call_id}: {error:#}")
                }
            }
        }
    }
    records.reverse();
    Ok(records)
}
