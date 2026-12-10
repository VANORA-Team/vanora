//! Durable records for Workflow runs belonging to a saved conversation.

use std::{
    collections::HashSet,
    fs::{self, File},
    io::BufReader,
    path::Path,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::runtime::{
    model::Message, subagent_runtime::BackgroundSubagentSnapshot, tools::ToolResult,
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
    pub fn save(&self, directory: &Path) -> Result<()> {
        fs::create_dir_all(directory)?;
        let path = directory.join(format!("{:020}-{}.json", self.started_at_ms, self.id));
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut temporary, self)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(&path)
            .with_context(|| format!("save workflow record {}", path.display()))?;
        #[cfg(unix)]
        File::open(directory)?.sync_all()?;
        Ok(())
    }
}

pub(super) fn load(
    directory: &Path,
    messages: &[Message],
    limit: usize,
) -> Result<Vec<WorkflowRecord>> {
    let calls = messages
        .iter()
        .flat_map(|message| match message {
            Message::Assistant { tool_calls, .. } => tool_calls.as_slice(),
            _ => &[],
        })
        .filter(|call| call.name == "workflow")
        .map(|call| call.id.as_str())
        .collect::<HashSet<_>>();
    if calls.is_empty() {
        return Ok(Vec::new());
    }
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect::<Vec<_>>();
    paths.sort_unstable();
    let mut records = Vec::new();
    for path in paths.into_iter().rev() {
        if records.len() == limit {
            break;
        }
        match read_record(&path) {
            Ok(record) if calls.contains(record.call_id.as_str()) => records.push(record),
            Ok(_) => {}
            Err(error) => log::warn!(
                "vanora: could not restore workflow {}: {error:#}",
                path.display()
            ),
        }
    }
    records.reverse();
    Ok(records)
}

fn read_record(path: &Path) -> Result<WorkflowRecord> {
    Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
}
