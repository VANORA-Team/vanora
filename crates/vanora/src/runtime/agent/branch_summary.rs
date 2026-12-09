//! Branch summarization for session-tree navigation.
//!
//! When navigation abandons a conversation path, the caller may ask the active
//! model to summarize that path so its context is not lost. This mirrors Pi's
//! `compaction/branch-summarization.ts`: entries are collected from the old
//! leaf back to the common ancestor, bounded to the model context window, then
//! serialized into a standalone summary request.

use std::collections::HashSet;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::compaction;
use crate::runtime::storage::transcript::{
    BRANCH_SUMMARY_ENTRY_KIND, BranchSummaryData, EntryId, SessionEntry, SessionSnapshot,
};
use crate::runtime::{
    CancellationToken, ProviderRequestOptions, ProviderUsage, model::Message,
    provider::ProviderClient,
};

/// Tokens reserved for the summary prompt and response, matching Pi's
/// `branchSummary.reserveTokens` default.
const BRANCH_SUMMARY_RESERVE_TOKENS: u64 = 16_384;

/// Used when the active model has no catalog context window. Pi falls back to
/// `128000` in the same situation.
const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

const BRANCH_SUMMARY_PREAMBLE: &str =
    "The user explored a different conversation branch before returning here.
Summary of that exploration:

";

const BRANCH_SUMMARY_PROMPT: &str =
    "Create a structured summary of this conversation branch for context when returning later.

Use this EXACT format:

## Goal
[What was the user trying to accomplish in this branch?]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned]
- [Or \"(none)\" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Work that was started but not finished]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [What should happen next to continue this work]

Keep each section concise. Preserve exact file paths, function names, and error messages.";

const SUMMARIZATION_SYSTEM_PROMPT: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.

Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";

const BRANCH_SUMMARY_PREFIX: &str =
    "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n";
const BRANCH_SUMMARY_SUFFIX: &str = "</summary>";

/// Text Pi's `convertToLlm` supplies for a branch summary in model context.
pub(crate) fn branch_summary_context_text(summary: &str) -> String {
    format!("{BRANCH_SUMMARY_PREFIX}{summary}{BRANCH_SUMMARY_SUFFIX}")
}

/// Collect chronological entries from `old_leaf` back to the common ancestor
/// with `target`. The returned ancestor is `None` when the paths only meet at
/// the session root.
pub(crate) fn collect_entries_for_branch_summary(
    snapshot: &SessionSnapshot,
    old_leaf: Option<EntryId>,
    target: EntryId,
) -> Result<(Vec<&SessionEntry>, Option<EntryId>)> {
    let target_path = snapshot.branch_to(target)?;
    let Some(old_leaf_id) = old_leaf else {
        return Ok((Vec::new(), None));
    };
    let old_path = snapshot.branch_to(old_leaf_id)?;
    let old_ids = old_path
        .iter()
        .map(|entry| entry.id)
        .collect::<HashSet<_>>();
    let common_ancestor = target_path
        .iter()
        .rev()
        .find(|entry| old_ids.contains(&entry.id))
        .map(|entry| entry.id);

    let mut entries = Vec::new();
    let mut cursor = Some(old_leaf_id);
    while let Some(entry_id) = cursor {
        if Some(entry_id) == common_ancestor {
            break;
        }
        let entry = snapshot
            .entry(entry_id)
            .context("abandoned branch references a missing entry")?;
        entries.push(entry);
        cursor = entry.parent_id;
    }
    entries.reverse();
    Ok((entries, common_ancestor))
}

/// One model-facing contribution from the abandoned path.
struct PreparedMessage {
    message: Message,
    is_summary: bool,
}

/// Generated branch summary, including the data Pi stores in entry details.
pub(crate) struct GeneratedBranchSummary {
    pub summary: String,
    pub usage: Option<ProviderUsage>,
    pub details: Value,
}

#[derive(Default)]
struct FileOperations {
    read: HashSet<String>,
    written: HashSet<String>,
    edited: HashSet<String>,
}

impl FileOperations {
    fn record_tool_calls(&mut self, calls: &[crate::runtime::model::ToolCall]) {
        for call in calls {
            let Some(path) = call.input.get("path").and_then(Value::as_str) else {
                continue;
            };
            match call.name.as_str() {
                "read" => {
                    self.read.insert(path.to_owned());
                }
                "write" => {
                    self.written.insert(path.to_owned());
                }
                "edit" => {
                    self.edited.insert(path.to_owned());
                }
                _ => {}
            }
        }
    }

    fn details(&self) -> Value {
        let modified = self
            .written
            .iter()
            .chain(&self.edited)
            .cloned()
            .collect::<HashSet<_>>();
        let mut read_files = self
            .read
            .iter()
            .filter(|path| !modified.contains(*path))
            .cloned()
            .collect::<Vec<_>>();
        read_files.sort();
        let mut modified_files = modified.into_iter().collect::<Vec<_>>();
        modified_files.sort();
        json!({
            "readFiles": read_files,
            "modifiedFiles": modified_files,
        })
    }

    fn append_xml_details(&self, details: &Value, summary: &mut String) {
        let section = |tag: &str, files: &[Value]| {
            if files.is_empty() {
                return String::new();
            }
            let files = files
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            format!("\n\n<{tag}>\n{files}\n</{tag}>")
        };
        let read_files = details
            .get("readFiles")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let modified_files = details
            .get("modifiedFiles")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        summary.push_str(&section("read-files", read_files));
        summary.push_str(&section("modified-files", modified_files));
    }
}

/// Generate a Pi-equivalent summary for the abandoned branch entries.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn generate_branch_summary(
    provider: &ProviderClient,
    entries: &[&SessionEntry],
    custom_instructions: Option<&str>,
    replace_instructions: bool,
    cancellation: &CancellationToken,
    request_options: &ProviderRequestOptions,
    auto_retry_enabled: bool,
    retry_policy: super::RetryPolicy,
) -> Result<GeneratedBranchSummary> {
    let mut file_ops = FileOperations::default();
    // Pi accumulates file tracking from nested pi-generated branch summaries
    // before applying the token budget.
    for entry in entries {
        let Some(summary) = BranchSummaryData::from_entry(entry) else {
            continue;
        };
        if summary.from_hook == Some(true) {
            continue;
        }
        record_branch_summary_files(summary.details.as_ref(), &mut file_ops);
    }

    let excluded_entries = context_edit_exclusions(entries);
    let prepared = entries
        .iter()
        .filter(|entry| !excluded_entries.contains(&entry.id))
        .filter_map(|entry| prepared_message(entry).transpose())
        .collect::<Result<Vec<_>>>()?;

    if prepared.is_empty() {
        return Ok(GeneratedBranchSummary {
            summary: "No content to summarize".to_owned(),
            usage: None,
            details: file_ops.details(),
        });
    }

    let context_window = match provider.context_window() {
        0 => DEFAULT_CONTEXT_WINDOW,
        window => window,
    };
    let token_budget = context_window.saturating_sub(BRANCH_SUMMARY_RESERVE_TOKENS);

    let mut selected = Vec::new();
    let mut total_tokens = 0_u64;
    for prepared in prepared.into_iter().rev() {
        let tokens = compaction::estimate_message_tokens(&prepared.message);
        if token_budget > 0 && total_tokens.saturating_add(tokens) > token_budget {
            // Pi keeps summary entries even when they cross the budget as long
            // as the selected context is still below 90% of it.
            if prepared.is_summary && total_tokens < token_budget * 9 / 10 {
                selected.push(prepared);
            }
            break;
        }
        total_tokens = total_tokens.saturating_add(tokens);
        selected.push(prepared);
    }
    selected.reverse();
    for prepared in &selected {
        if let Message::Assistant { tool_calls, .. } = &prepared.message {
            file_ops.record_tool_calls(tool_calls);
        }
    }
    if selected.is_empty() {
        return Ok(GeneratedBranchSummary {
            summary: "No content to summarize".to_owned(),
            usage: None,
            details: file_ops.details(),
        });
    }

    let conversation = serialize_conversation(selected.iter().map(|entry| &entry.message));
    let prompt = branch_summary_prompt(&conversation, custom_instructions, replace_instructions);
    let result = compaction::generate_summary_with_system(
        provider,
        prompt,
        SUMMARIZATION_SYSTEM_PROMPT,
        "branch summarization",
        cancellation,
        request_options,
        auto_retry_enabled,
        retry_policy,
    )
    .await?;
    let (text, usage) = match result {
        compaction::SummaryResult::Complete { summary, usage } => (summary, usage),
        compaction::SummaryResult::Cancelled => anyhow::bail!("Branch summarization cancelled"),
    };

    let details = file_ops.details();
    let mut summary = format!("{BRANCH_SUMMARY_PREAMBLE}{text}");
    file_ops.append_xml_details(&details, &mut summary);
    Ok(GeneratedBranchSummary {
        summary,
        usage,
        details,
    })
}

fn prepared_message(entry: &SessionEntry) -> Result<Option<PreparedMessage>> {
    if entry.kind == BRANCH_SUMMARY_ENTRY_KIND {
        let summary = BranchSummaryData::from_entry(entry)
            .with_context(|| format!("decode branch summary entry {}", entry.id))?;
        if summary.summary.trim().is_empty() {
            return Ok(None);
        }
        return Ok(Some(PreparedMessage {
            message: Message::UserAt {
                text: branch_summary_context_text(&summary.summary),
                timestamp: entry.created_at_ms,
                author: None,
                room_class: None,
            },
            is_summary: true,
        }));
    }
    if entry.kind != "message" {
        return Ok(None);
    }
    let message: Message = serde_json::from_value(entry.data.clone())
        .with_context(|| format!("decode persisted conversation entry {}", entry.id))?;
    // Pi omits tool results from branch summaries; the assistant tool call is
    // enough to preserve what was attempted.
    if matches!(message, Message::ToolResult { .. }) {
        return Ok(None);
    }
    Ok(Some(PreparedMessage {
        message,
        is_summary: false,
    }))
}

fn context_edit_exclusions(entries: &[&SessionEntry]) -> HashSet<EntryId> {
    let mut exclusions = HashSet::new();
    for entry in entries.iter().filter(|entry| entry.kind == "context_edit") {
        let Some(ids) = entry.data.get("excludeEntryIds").and_then(Value::as_array) else {
            continue;
        };
        for id in ids {
            if let Some(id) = id.as_str().and_then(|id| id.parse::<EntryId>().ok()) {
                exclusions.insert(id);
            }
        }
    }
    exclusions
}

fn record_branch_summary_files(details: Option<&Value>, file_ops: &mut FileOperations) {
    let Some(details) = details.and_then(Value::as_object) else {
        return;
    };
    if let Some(files) = details.get("readFiles").and_then(Value::as_array) {
        for file in files.iter().filter_map(Value::as_str) {
            file_ops.read.insert(file.to_owned());
        }
    }
    if let Some(files) = details.get("modifiedFiles").and_then(Value::as_array) {
        for file in files.iter().filter_map(Value::as_str) {
            file_ops.edited.insert(file.to_owned());
        }
    }
}

fn branch_summary_prompt(
    conversation: &str,
    custom_instructions: Option<&str>,
    replace_instructions: bool,
) -> String {
    let custom_instructions =
        custom_instructions.filter(|instructions| !instructions.trim().is_empty());
    let instructions = if replace_instructions && custom_instructions.is_some() {
        custom_instructions.unwrap_or_default().to_owned()
    } else if let Some(custom_instructions) = custom_instructions {
        format!("{BRANCH_SUMMARY_PROMPT}\n\nAdditional focus: {custom_instructions}")
    } else {
        BRANCH_SUMMARY_PROMPT.to_owned()
    };
    format!("<conversation>\n{conversation}\n</conversation>\n\n{instructions}")
}

fn serialize_conversation<'a>(messages: impl IntoIterator<Item = &'a Message>) -> String {
    let mut parts = Vec::new();
    for message in messages {
        match message {
            Message::User(text) | Message::UserAt { text, .. } => {
                if !text.is_empty() {
                    parts.push(format!("[User]: {text}"));
                }
            }
            Message::UserWithImages { text, .. } => {
                if !text.is_empty() {
                    parts.push(format!("[User]: {text}"));
                }
            }
            Message::Developer { text, .. } => {
                if !text.is_empty() {
                    parts.push(format!("[Developer]: {text}"));
                }
            }
            Message::Notification { text, .. } => {
                parts.push(format!("[Runtime notification]: {text}"));
            }
            Message::Assistant {
                text, tool_calls, ..
            } => {
                if !text.is_empty() {
                    parts.push(format!("[Assistant]: {text}"));
                }
                if !tool_calls.is_empty() {
                    let calls = tool_calls
                        .iter()
                        .map(|call| {
                            let arguments = call
                                .input
                                .as_object()
                                .map(|arguments| {
                                    arguments
                                        .iter()
                                        .map(|(key, value)| {
                                            format!(
                                                "{key}={}",
                                                serde_json::to_string(value)
                                                    .unwrap_or_else(|_| "null".to_owned())
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                })
                                .unwrap_or_default();
                            format!("{}({arguments})", call.name)
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    parts.push(format!("[Assistant tool calls]: {calls}"));
                }
            }
            Message::ToolResult { .. } => {}
        }
    }
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_entry(created_at_ms: u64, kind: &str, data: Value) -> SessionEntry {
        SessionEntry {
            id: EntryId::new(),
            parent_id: None,
            created_at_ms,
            kind: kind.to_owned(),
            data,
        }
    }

    #[test]
    fn context_text_matches_pis_branch_summary_message_conversion() {
        assert_eq!(
            branch_summary_context_text("summary"),
            "The following is a summary of a branch that this conversation came back from:\n\n<summary>\nsummary</summary>"
        );
    }

    #[test]
    fn prompt_appends_or_replaces_custom_instructions() {
        let default = branch_summary_prompt("[User]: hi", None, false);
        assert!(default.starts_with("<conversation>\n[User]: hi\n</conversation>\n\n"));
        assert!(default.contains(BRANCH_SUMMARY_PROMPT));
        assert!(!default.contains("Additional focus"));

        let appended = branch_summary_prompt("[User]: hi", Some("Focus on tests"), false);
        assert!(appended.contains(&format!(
            "{BRANCH_SUMMARY_PROMPT}\n\nAdditional focus: Focus on tests"
        )));

        let replaced = branch_summary_prompt("[User]: hi", Some("Only tests"), true);
        assert!(replaced.ends_with("</conversation>\n\nOnly tests"));
        assert!(!replaced.contains("## Goal"));
    }

    #[test]
    fn preparation_skips_tool_results_and_honors_context_edits() {
        let user = message_entry(
            1,
            "message",
            serde_json::to_value(Message::UserAt {
                text: "hello".to_owned(),
                timestamp: 1,
                author: None,
                room_class: None,
            })
            .unwrap(),
        );
        let tool_result = message_entry(
            2,
            "message",
            serde_json::to_value(Message::ToolResult {
                id: "call".to_owned(),
                content: "tool output".to_owned(),
                is_error: false,
                replay: None,
            })
            .unwrap(),
        );
        let assistant = message_entry(
            3,
            "message",
            serde_json::to_value(Message::Assistant {
                text: "answer".to_owned(),
                tool_calls: Vec::new(),
                usage: None,
                stop_reason: Some("stop".to_owned()),
                response_id: None,
                replay: None,
            })
            .unwrap(),
        );
        let edit = message_entry(
            4,
            "context_edit",
            json!({"excludeEntryIds": [assistant.id.to_string()]}),
        );

        let prepared = [&user, &tool_result, &assistant, &edit]
            .into_iter()
            .filter(|entry| {
                !context_edit_exclusions(&[&user, &tool_result, &assistant, &edit])
                    .contains(&entry.id)
            })
            .filter_map(|entry| prepared_message(entry).transpose())
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(prepared.len(), 1);
        assert!(matches!(
            &prepared[0].message,
            Message::UserAt { text, .. } if text == "hello"
        ));
        assert!(!prepared[0].is_summary);
    }

    #[test]
    fn file_details_follow_pis_modified_file_rule() {
        let mut operations = FileOperations::default();
        operations.read.insert("read-only.rs".to_owned());
        operations.read.insert("edited.rs".to_owned());
        operations.edited.insert("edited.rs".to_owned());
        operations.written.insert("new.rs".to_owned());
        assert_eq!(
            operations.details(),
            json!({
                "readFiles": ["read-only.rs"],
                "modifiedFiles": ["edited.rs", "new.rs"],
            })
        );
        let mut summary = "body".to_owned();
        operations.append_xml_details(&operations.details(), &mut summary);
        assert!(summary.contains("<read-files>\nread-only.rs\n</read-files>"));
        assert!(summary.contains("<modified-files>\nedited.rs\nnew.rs\n</modified-files>"));
    }

    #[test]
    fn nested_summary_details_accumulate_file_operations() {
        let nested = message_entry(
            7,
            BRANCH_SUMMARY_ENTRY_KIND,
            json!({
                "fromId": "old",
                "summary": "nested",
                "details": {
                    "readFiles": ["nested-read.rs"],
                    "modifiedFiles": ["nested-edit.rs"],
                }
            }),
        );
        let mut operations = FileOperations::default();
        record_branch_summary_files(
            BranchSummaryData::from_entry(&nested)
                .unwrap()
                .details
                .as_ref(),
            &mut operations,
        );
        assert_eq!(
            operations.details(),
            json!({
                "readFiles": ["nested-read.rs"],
                "modifiedFiles": ["nested-edit.rs"],
            })
        );
    }
}
