//! Read-only search over the visible text of saved session branches.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use regex::RegexBuilder;
use serde::Serialize;
use serde_json::Value;
use vanora_session::{COMPACTION_ENTRY_KIND, EntryId, SessionEntry, SessionId, SessionStore};

use crate::model::user_entry_content;

pub const DEFAULT_SESSION_SEARCH_LIMIT: usize = 30;
const MAX_SEARCH_RESULTS: usize = 100;
const MAX_QUERY_CHARS: usize = 200;
const SNIPPET_CHARS: usize = 240;
const SNIPPET_CONTEXT_CHARS: usize = 16;

/// The kind of visible content matched by a history query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionSearchRole {
    User,
    Assistant,
    Compaction,
}

/// A bounded excerpt with the IDs needed to open its source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchHit {
    pub session_id: SessionId,
    pub entry_id: EntryId,
    pub session_name: Option<String>,
    pub created_at_ms: u64,
    pub role: SessionSearchRole,
    pub snippet: String,
}

/// The visible text of a saved entry, with its original position in the history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSearchEntry {
    pub entry_id: EntryId,
    pub role: SessionSearchRole,
    pub text: String,
    pub created_at_ms: u64,
}

/// A read-only conversation view with the search match selected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSearchContext {
    pub session_id: SessionId,
    pub session_name: Option<String>,
    pub entries: Vec<SessionSearchEntry>,
    pub selected: usize,
}

/// Find a case-insensitive literal phrase in saved sessions whose recorded
/// working directory matches the requested directory. Results are newest
/// first and come from each session's current branch, including turns before
/// context compaction.
pub fn search_session_history(
    store: &SessionStore,
    working_directory: &Path,
    query: &str,
    limit: usize,
    exclude_session: Option<SessionId>,
) -> Result<Vec<SessionSearchHit>> {
    let query = query.trim();
    ensure!(!query.is_empty(), "session search query is empty");
    ensure!(
        query.chars().count() <= MAX_QUERY_CHARS,
        "session search query exceeds {MAX_QUERY_CHARS} characters"
    );
    ensure!(
        (1..=MAX_SEARCH_RESULTS).contains(&limit),
        "session search limit must be between 1 and {MAX_SEARCH_RESULTS}"
    );
    let matcher = RegexBuilder::new(&regex::escape(query))
        .case_insensitive(true)
        .build()?;
    let working_directory = resolve_working_directory(working_directory)?;
    let mut hits: Vec<SessionSearchHit> = Vec::with_capacity(limit);
    for session_id in store.list_session_ids()? {
        if Some(session_id) == exclude_session
            || store
                .scan_session_metadata(session_id)
                .is_some_and(|metadata| {
                    !matches_working_directory(metadata.cwd(), &working_directory)
                })
        {
            continue;
        }
        let Ok(snapshot) = store.load_shared(session_id) else {
            continue;
        };
        // The file can be replaced between scanning its header and taking the snapshot.
        if !matches_working_directory(snapshot.cwd(), &working_directory) {
            continue;
        }
        for entry in snapshot.active_branch()?.into_iter().rev() {
            let index = hits.partition_point(|hit| {
                hit.created_at_ms
                    .cmp(&entry.created_at_ms)
                    .reverse()
                    .then_with(|| hit.session_id.to_string().cmp(&session_id.to_string()))
                    .then_with(|| hit.entry_id.to_string().cmp(&entry.id.to_string()))
                    == Ordering::Less
            });
            if index == limit {
                continue;
            }
            let Some((role, text)) = visible_text(entry) else {
                continue;
            };
            let Some(found) = matcher.find(&text) else {
                continue;
            };
            if hits.len() == limit {
                hits.pop();
            }
            hits.insert(
                index,
                SessionSearchHit {
                    session_id,
                    entry_id: entry.id,
                    session_name: snapshot.display_name().map(str::to_owned),
                    created_at_ms: entry.created_at_ms,
                    role,
                    snippet: snippet(&text, found.start()),
                },
            );
        }
    }
    Ok(hits)
}

/// Read the saved conversation around a match without changing its branch.
/// If the active branch moved, use the saved ancestry of the original match.
pub fn read_session_history_for_search(
    store: &SessionStore,
    working_directory: &Path,
    session_id: SessionId,
    anchor: EntryId,
) -> Result<SessionSearchContext> {
    let working_directory = resolve_working_directory(working_directory)?;
    let snapshot = store.load_shared(session_id)?;
    ensure!(
        matches_working_directory(snapshot.cwd(), &working_directory),
        "session is outside the search working directory"
    );
    let mut branch = snapshot.active_branch()?;
    if !branch.iter().any(|entry| entry.id == anchor) {
        branch = snapshot.branch_to(anchor)?;
    }
    let mut entries = Vec::new();
    let mut selected = None;
    for entry in branch {
        let Some((role, text)) = visible_text(entry) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        if entry.id == anchor {
            selected = Some(entries.len());
        }
        entries.push(SessionSearchEntry {
            entry_id: entry.id,
            role,
            text: text.into_owned(),
            created_at_ms: entry.created_at_ms,
        });
    }
    Ok(SessionSearchContext {
        session_id,
        session_name: snapshot.display_name().map(str::to_owned),
        entries,
        selected: selected.context("the selected entry has no readable text")?,
    })
}

fn resolve_working_directory(working_directory: &Path) -> Result<std::path::PathBuf> {
    dunce::canonicalize(working_directory)
        .with_context(|| format!("resolve search directory {}", working_directory.display()))
}

fn matches_working_directory(cwd: Option<&Path>, working_directory: &Path) -> bool {
    cwd.is_some_and(|path| {
        path.is_absolute()
            && (path == working_directory
                || dunce::canonicalize(path).is_ok_and(|path| path == working_directory))
    })
}

fn visible_text(entry: &SessionEntry) -> Option<(SessionSearchRole, Cow<'_, str>)> {
    let data = &entry.data;
    match entry.kind.as_str() {
        COMPACTION_ENTRY_KIND => {
            let text = data.get("summary")?.as_str()?;
            return Some((SessionSearchRole::Compaction, Cow::Borrowed(text)));
        }
        "message" => {}
        _ => return None,
    }
    if let Some(user) = user_entry_content(data) {
        let text = user.text.filter(|_| !user.rpc_bash)?;
        return Some((SessionSearchRole::User, Cow::Borrowed(text)));
    }
    if data.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let payload = data.get("payload").unwrap_or(data);
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(Cow::Borrowed)
        .or_else(|| {
            let blocks = payload.get("replay")?.get("content")?.as_array()?;
            let text = blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<String>();
            Some(Cow::Owned(text))
        })?;
    Some((SessionSearchRole::Assistant, text))
}

fn snippet(text: &str, match_start: usize) -> String {
    let start = text[..match_start]
        .char_indices()
        .rev()
        .nth(SNIPPET_CONTEXT_CHARS - 1)
        .map_or(0, |(index, _)| index);
    let tail = &text[start..];
    let end = tail
        .char_indices()
        .nth(SNIPPET_CHARS)
        .map_or(tail.len(), |(index, _)| index);
    let cleaned = tail[..end]
        .chars()
        .filter(|character| !character.is_control() || character.is_whitespace())
        .collect::<String>();
    let mut snippet = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        snippet.insert(0, '…');
    }
    if end < tail.len() {
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vanora_session::SessionMetadata;

    #[test]
    fn searches_before_compaction_and_ignores_other_branches_and_raw_payloads() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let snapshot = store
            .create(SessionMetadata::new(json!({"cwd": directory.path()})))
            .unwrap();
        let id = snapshot.id;

        let original = store
            .append(
                id,
                "message",
                json!({"type":"user","payload":"Trouble [β]"}),
            )
            .unwrap();
        store
            .append(
                id,
                "message",
                json!({"type":"user","payload":"Lost branch [β]"}),
            )
            .unwrap();
        store.fork(id, original.id).unwrap();
        let assistant = store
            .append(
                id,
                "message",
                json!({
                    "type":"assistant",
                    "payload":{
                        "replay":{"content":[
                            {"type":"thinking","thinking":"Hidden [β]"},
                            {"type":"text","text":format!("{}Visible [Β]", "前".repeat(100))}
                        ]}
                    }
                }),
            )
            .unwrap();
        store
            .append(
                id,
                "message",
                json!({"type":"user","payload":"Shell [β]","vanoraRpcBash":true}),
            )
            .unwrap();
        let compacted = store
            .append(id, COMPACTION_ENTRY_KIND, json!({"summary":"Summary [β]"}))
            .unwrap();

        let hits = search_session_history(&store, directory.path(), "[β]", 10, None).unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().any(|hit| hit.entry_id == original.id));
        assert!(hits.iter().any(|hit| hit.entry_id == compacted.id));
        let hit = hits
            .iter()
            .find(|hit| hit.entry_id == assistant.id)
            .unwrap();
        assert_eq!(hit.role, SessionSearchRole::Assistant);
        assert!(hit.snippet.starts_with('…') && hit.snippet.ends_with("Visible [Β]"));
        assert_eq!(
            search_session_history(&store, directory.path(), "[β]", 1, None).unwrap(),
            hits[..1]
        );
        assert!(
            search_session_history(&store, directory.path(), "[β]", 10, Some(id))
                .unwrap()
                .is_empty()
        );

        let context =
            read_session_history_for_search(&store, directory.path(), id, assistant.id).unwrap();
        assert_eq!(context.entries[context.selected].entry_id, assistant.id);
        assert!(
            context.entries[context.selected]
                .text
                .ends_with("Visible [Β]")
        );
        store.fork(id, original.id).unwrap();
        let context =
            read_session_history_for_search(&store, directory.path(), id, assistant.id).unwrap();
        assert_eq!(context.entries[context.selected].entry_id, assistant.id);
        assert_eq!(
            store.load_shared(id).unwrap().active_leaf,
            Some(original.id)
        );
    }
}
