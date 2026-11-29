//! Durable records for Workflow scripts belonging to a saved conversation.

use std::{
    collections::HashSet,
    fs::{self, File},
    io::BufReader,
    path::Path,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{model::Message, subagent_runtime::BackgroundSubagentSnapshot, tools::ToolResult};

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct WorkflowRecord {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub call_id: String,
    pub started_at_ms: u64,
    pub outcome: Option<WorkflowOutcome>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct WorkflowOutcome {
    pub result: ToolResult,
    pub subagents: Vec<BackgroundSubagentSnapshot>,
    pub cancelled: bool,
    pub elapsed_ms: u64,
    pub pending_store_writes: bool,
}

impl WorkflowRecord {
    pub fn save(&self, directory: &Path) -> Result<()> {
        if self.outcome.is_none() {
            fs::create_dir_all(directory)?;
        }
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
            Err(error) => eprintln!(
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
