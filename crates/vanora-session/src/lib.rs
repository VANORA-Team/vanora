//! Versioned JSONL session storage for the Vanora implementation.
//!
//! Project sessions live below `<project>/.vanora/sessions/`; user sessions live
//! below `~/.vanora/sessions/`. The CLI and TUI use the user-wide store; the
//! project store remains available to callers that want per-project isolation.
//! This crate intentionally does not inspect or
//! import any legacy Pi data.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::NamedTempFile;
use thiserror::Error;
use uuid::Uuid;

/// Current on-disk schema version. Every JSONL record carries this version.
pub const SESSION_SCHEMA_VERSION: u32 = 1;

const MAX_SESSION_HEADER_SCAN_BYTES: u64 = 1024 * 1024;

/// Source label for diagnostics about an imported session stream.
const IMPORT_SOURCE_LABEL: &str = "<session import>";

/// Identifier for a persisted session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(Uuid);

impl SessionId {
    /// Generate a new random session identifier.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::str::FromStr for SessionId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(value).map(Self)
    }
}

/// Identifier for a node in a session's parent-linked entry tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EntryId(Uuid);

impl EntryId {
    /// Generate a new random entry identifier.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for EntryId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for EntryId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::str::FromStr for EntryId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(value).map(Self)
    }
}

/// Application-defined session metadata stored in the header record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionMetadata(pub Value);

impl SessionMetadata {
    /// Create metadata from a JSON value.
    pub fn new(value: Value) -> Self {
        Self(value)
    }

    /// Return an empty JSON object.
    pub fn empty() -> Self {
        Self(Value::Object(Default::default()))
    }
}

impl Default for SessionMetadata {
    fn default() -> Self {
        Self::empty()
    }
}

fn branch_metadata(
    source: &SessionMetadata,
    source_id: SessionId,
    at: Option<EntryId>,
) -> SessionMetadata {
    let mut metadata = source.0.as_object().cloned().unwrap_or_else(|| {
        let mut object = serde_json::Map::new();
        object.insert("sourceMetadata".into(), source.0.clone());
        object
    });
    metadata.insert("parentSession".into(), Value::String(source_id.to_string()));
    if let Some(entry_id) = at {
        metadata.insert(
            "forkedFromEntry".into(),
            Value::String(entry_id.to_string()),
        );
    }
    SessionMetadata(Value::Object(metadata))
}

fn remap_context_edit_exclusions(
    kind: &str,
    data: &Value,
    entry_ids: &HashMap<EntryId, EntryId>,
) -> Value {
    if kind != "context_edit" {
        return data.clone();
    }

    let mut data = data.clone();
    if let Some(excluded_ids) = data
        .get_mut("excludeEntryIds")
        .and_then(Value::as_array_mut)
    {
        for value in excluded_ids {
            let Some(source_id) = value
                .as_str()
                .and_then(|value| value.parse::<EntryId>().ok())
            else {
                continue;
            };
            if let Some(branch_id) = entry_ids.get(&source_id) {
                *value = Value::String(branch_id.to_string());
            }
        }
    }
    data
}

/// One immutable node in the session tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: EntryId,
    pub parent_id: Option<EntryId>,
    pub created_at_ms: u64,
    /// A caller-defined type such as `message`, `tool_call`, or `tool_result`.
    pub kind: String,
    /// Caller-defined JSON payload. The storage layer does not interpret it.
    pub data: Value,
}

const LABEL_ENTRY_KIND: &str = "label";

/// Session entry kind for a summary of an abandoned conversation branch.
pub const BRANCH_SUMMARY_ENTRY_KIND: &str = "branch_summary";

/// Session entry kind for a Pi-shaped context compaction record.
pub const COMPACTION_ENTRY_KIND: &str = "compaction";

/// Pi-compatible payload for a [`BRANCH_SUMMARY_ENTRY_KIND`] entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryData {
    /// Leaf of the abandoned branch, or `"root"` before any entry existed.
    pub from_id: String,
    pub summary: String,
    /// Extension-specific data. Pi stores read/modified file lists here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// Usage from the model call that produced the summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    /// True when an extension produced the summary instead of the built-in
    /// branch summarizer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hook: Option<bool>,
}

impl BranchSummaryData {
    /// Decode a branch summary payload from a stored entry.
    pub fn from_entry(entry: &SessionEntry) -> Option<Self> {
        if entry.kind != BRANCH_SUMMARY_ENTRY_KIND {
            return None;
        }
        serde_json::from_value(entry.data.clone()).ok()
    }
}

/// Pi-compatible payload for a [`COMPACTION_ENTRY_KIND`] entry.
///
/// Vanora keeps the runtime checkpoint discriminator and its exact retained
/// boundary in `details`, so a decoded session projects the same context as
/// the live one. `summary`, `tokensBefore`, and `usage` mirror Pi's
/// `CompactionEntry` for clients and exports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionEntryData {
    pub summary: String,
    /// First retained session entry, when the checkpoint kept a message tail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_kept_entry_id: Option<String>,
    pub tokens_before: u64,
    /// Extension-specific data containing the Vanora checkpoint payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// True when an extension produced the summary instead of the built-in
    /// compactor.
    #[serde(default)]
    pub from_hook: bool,
    /// Usage from the model call(s) that produced the summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
}

impl CompactionEntryData {
    /// Decode a compaction payload from a stored entry.
    pub fn from_entry(entry: &SessionEntry) -> Option<Self> {
        if entry.kind != COMPACTION_ENTRY_KIND {
            return None;
        }
        serde_json::from_value(entry.data.clone()).ok()
    }
}

/// The current label applied to a session entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntryLabel {
    /// Latest non-empty label text for the target entry.
    pub label: String,
    /// Timestamp of the label entry that established this label, in Unix ms.
    pub timestamp_ms: u64,
}

fn label_target_id(entry: &SessionEntry) -> Option<EntryId> {
    entry
        .data
        .get("targetId")
        .and_then(Value::as_str)?
        .parse()
        .ok()
}

fn label_text(entry: &SessionEntry) -> Option<&str> {
    entry.data.get("label").and_then(Value::as_str)
}

fn label_timestamp_ms(entry: &SessionEntry) -> u64 {
    entry
        .data
        .get("timestamp")
        .or_else(|| entry.data.get("timestamp_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(entry.created_at_ms)
}

fn label_entry_data(target: EntryId, label: Option<&str>, timestamp: Option<Value>) -> Value {
    let mut data = serde_json::Map::new();
    data.insert("targetId".to_owned(), Value::String(target.to_string()));
    if let Some(label) = label {
        data.insert("label".to_owned(), Value::String(label.to_owned()));
    }
    if let Some(timestamp) = timestamp {
        data.insert("timestamp".to_owned(), timestamp);
    }
    Value::Object(data)
}

fn user_message_text(entry: &SessionEntry) -> Option<&str> {
    if entry.kind != "message"
        || entry
            .data
            .get("vanoraRpcBash")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return None;
    }
    let message_type = entry.data.get("type")?.as_str()?;
    if !matches!(message_type, "user" | "user_at" | "user_with_images") {
        return None;
    }
    let payload = entry.data.get("payload").unwrap_or(&entry.data);
    payload
        .as_str()
        .or_else(|| payload.get("text").and_then(Value::as_str))
}

fn assistant_message_text(entry: &SessionEntry) -> Option<&str> {
    if entry.kind != "message" || entry.data.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let payload = entry.data.get("payload").unwrap_or(&entry.data);
    payload
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .or_else(|| {
            payload
                .get("replay")
                .and_then(|replay| replay.get("content"))
                .and_then(Value::as_array)
                .and_then(|content| {
                    content.iter().find_map(|block| {
                        (block.get("type").and_then(Value::as_str) == Some("text"))
                            .then(|| block.get("text").and_then(Value::as_str))
                            .flatten()
                            .filter(|text| !text.trim().is_empty())
                    })
                })
        })
}

fn message_timestamp(entry: &SessionEntry) -> Option<u64> {
    if entry.kind != "message" {
        return None;
    }
    let message_type = entry.data.get("type")?.as_str()?;
    if !matches!(
        message_type,
        "user" | "user_at" | "user_with_images" | "assistant"
    ) {
        return None;
    }
    let payload = entry.data.get("payload").unwrap_or(&entry.data);
    payload
        .get("timestamp")
        .and_then(Value::as_u64)
        .or_else(|| {
            payload
                .get("replay")
                .and_then(|replay| replay.get("timestamp"))
                .and_then(Value::as_u64)
        })
        .or(Some(entry.created_at_ms))
}

fn normalize_preview(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_preview(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut preview = text.chars().take(limit).collect::<String>();
    preview.push_str("...");
    preview
}

/// A loaded session snapshot, with entries in persisted order.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSnapshot {
    pub id: SessionId,
    pub created_at_ms: u64,
    pub metadata: SessionMetadata,
    pub entries: Vec<SessionEntry>,
    /// Current branch cursor. Appends use this entry as their parent.
    pub active_leaf: Option<EntryId>,
}

impl SessionSnapshot {
    /// Return the optional display name stored at `metadata.name`.
    ///
    /// Non-object metadata and non-string `name` values are left untouched and
    /// are treated as having no display name.
    pub fn display_name(&self) -> Option<&str> {
        self.metadata.0.as_object()?.get("name")?.as_str()
    }

    /// Return the ID of the session this one was forked from.
    pub fn parent_session(&self) -> Option<&str> {
        self.metadata
            .0
            .as_object()?
            .get("parentSession")?
            .as_str()
            .filter(|id| !id.trim().is_empty())
    }

    /// Return the working directory recorded in `metadata.cwd`.
    ///
    /// Sessions written before the field existed return `None`.
    pub fn cwd(&self) -> Option<&Path> {
        let cwd = self
            .metadata
            .0
            .as_object()?
            .get("cwd")?
            .as_str()
            .filter(|cwd| !cwd.trim().is_empty())?;
        Some(Path::new(cwd))
    }

    /// Return a short preview of the first user or assistant message on the
    /// selected branch, falling back to persisted entry order.
    pub fn first_message_preview(&self) -> Option<String> {
        let entries = self.summary_entries();
        entries
            .iter()
            .filter_map(|entry| user_message_text(entry))
            .next()
            .or_else(|| {
                entries
                    .iter()
                    .filter_map(|entry| assistant_message_text(entry))
                    .next()
            })
            .map(|text| truncate_preview(&normalize_preview(text), 120))
    }

    /// Return the newest timestamp from a user or assistant message on the
    /// selected branch, falling back to persisted entry order.
    pub fn last_message_at_ms(&self) -> Option<u64> {
        self.summary_entries()
            .iter()
            .filter_map(|entry| message_timestamp(entry))
            .max()
    }

    fn summary_entries(&self) -> Vec<&SessionEntry> {
        match self.active_branch() {
            Ok(branch) if !branch.is_empty() => branch,
            _ => self.entries.iter().collect(),
        }
    }

    /// Find an entry by ID.
    pub fn entry(&self, id: EntryId) -> Option<&SessionEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// Return IDs for all current tree leaves in persisted entry order.
    pub fn branch_leaves(&self) -> Vec<EntryId> {
        let parents: std::collections::HashSet<_> = self
            .entries
            .iter()
            .filter_map(|entry| entry.parent_id)
            .collect();
        self.entries
            .iter()
            .filter(|entry| !parents.contains(&entry.id))
            .map(|entry| entry.id)
            .collect()
    }

    /// Return the root-to-entry path. `end` may be an internal node, which is
    /// useful as a fork point as well as a branch leaf. The ID index keeps the
    /// traversal linear in the number of persisted entries rather than
    /// rescanning the full vector for each ancestor.
    pub fn branch_to(&self, end: EntryId) -> Result<Vec<&SessionEntry>, SessionError> {
        let entries_by_id = self.entries.iter().fold(
            HashMap::with_capacity(self.entries.len()),
            |mut entries_by_id, entry| {
                entries_by_id.entry(entry.id).or_insert(entry);
                entries_by_id
            },
        );
        let mut path = Vec::new();
        let mut visited = HashSet::with_capacity(self.entries.len());
        let mut cursor = Some(end);

        while let Some(id) = cursor {
            if !visited.insert(id) {
                return Err(SessionError::EntryCycle(id));
            }
            let entry = entries_by_id
                .get(&id)
                .copied()
                .ok_or(SessionError::EntryNotFound(id))?;
            path.push(entry);
            cursor = entry.parent_id;
        }

        path.reverse();
        Ok(path)
    }

    /// Return the currently selected root-to-leaf path, if one is active.
    pub fn active_branch(&self) -> Result<Vec<&SessionEntry>, SessionError> {
        match self.active_leaf {
            Some(id) => self.branch_to(id),
            None => Ok(Vec::new()),
        }
    }

    /// Resolve the current label for every targeted entry, matching Pi's
    /// `labelsById` map. Entries are scanned in append order; a later label
    /// replaces the previous label, while a missing or empty label clears it.
    pub fn labels(&self) -> HashMap<EntryId, SessionEntryLabel> {
        self.resolved_label_entries()
            .into_iter()
            .map(|(target, entry)| {
                (
                    target,
                    SessionEntryLabel {
                        label: label_text(entry)
                            .expect("resolved labels only contain label text")
                            .to_owned(),
                        timestamp_ms: label_timestamp_ms(entry),
                    },
                )
            })
            .collect()
    }

    /// Resolve labels whose target entries are on the active branch.
    pub fn active_labels(&self) -> Result<HashMap<EntryId, SessionEntryLabel>, SessionError> {
        let branch_ids = self
            .active_branch()?
            .into_iter()
            .map(|entry| entry.id)
            .collect::<HashSet<_>>();
        Ok(self
            .labels()
            .into_iter()
            .filter(|(target, _)| branch_ids.contains(target))
            .collect())
    }

    fn resolved_label_entries(&self) -> HashMap<EntryId, &SessionEntry> {
        let mut labels = HashMap::new();
        for entry in &self.entries {
            if entry.kind != LABEL_ENTRY_KIND {
                continue;
            }
            let Some(target) = label_target_id(entry) else {
                continue;
            };
            if label_text(entry).is_some_and(|label| !label.is_empty()) {
                labels.insert(target, entry);
            } else {
                labels.remove(&target);
            }
        }
        labels
    }

    /// Switch the active leaf and append entries as one persisted update.
    ///
    /// Entries are parented from the new leaf in order. Passing no entries only
    /// moves the cursor. The target may be any existing entry; callers that
    /// require a current branch leaf should validate that beforehand.
    pub fn apply_branch_navigation(
        &mut self,
        leaf: Option<EntryId>,
        entries: impl IntoIterator<Item = (String, Value)>,
    ) -> Result<Vec<SessionEntry>, SessionError> {
        if let Some(leaf_id) = leaf
            && self.entry(leaf_id).is_none()
        {
            return Err(SessionError::EntryNotFound(leaf_id));
        }
        self.active_leaf = leaf;
        Ok(entries
            .into_iter()
            .map(|(kind, data)| self.push_entry(kind, data).clone())
            .collect())
    }

    /// Append a Pi-compatible label change at the active leaf.
    ///
    /// Unlike [`SessionStore::set_display_name`], the target does not have to
    /// be on the active branch. Pi's `appendLabelChange` only requires that the
    /// target entry exists, which matters when navigation moves the leaf to a
    /// selected user message's parent while labeling the message itself.
    pub fn append_label_change(
        &mut self,
        target: EntryId,
        label: Option<&str>,
    ) -> Result<SessionEntry, SessionError> {
        if self.entry(target).is_none() {
            return Err(SessionError::EntryNotFound(target));
        }
        Ok(self
            .push_entry(
                LABEL_ENTRY_KIND.to_owned(),
                label_entry_data(target, label, None),
            )
            .clone())
    }

    fn push_entry(&mut self, kind: String, data: Value) -> &SessionEntry {
        let entry = SessionEntry {
            id: EntryId::new(),
            parent_id: self.active_leaf,
            created_at_ms: now_ms(),
            kind,
            data,
        };
        self.active_leaf = Some(entry.id);
        self.entries.push(entry);
        self.entries.last().expect("entry was just appended")
    }
}

/// Result of [`SessionStore::append_with_index`]: the appended entry and its
/// index in the persisted snapshot's entry list.
#[derive(Debug, Clone, PartialEq)]
pub struct AppendedSessionEntry {
    pub entry: SessionEntry,
    /// Index of `entry` within [`SessionSnapshot::entries`].
    pub index: usize,
}

/// Store for sessions in one `.vanora` data directory.
#[derive(Debug, Clone)]
pub struct SessionStore {
    sessions_dir: PathBuf,
    /// The file state this store last wrote, per session.
    ///
    /// An append only needs the active leaf and the entry count, so the store remembers them
    /// together with the exact file length and modification time it produced. A file that still
    /// matches is the one this store wrote and the append needs no parse at all; any other writer
    /// changes the length or the time and sends the call back through the loading path.
    appended: Arc<Mutex<HashMap<SessionId, AppendedFileState>>>,
}

/// The size and tail of a session file this store wrote, used to append without reading it.
#[derive(Debug, Clone, Copy)]
struct AppendedFileState {
    len: u64,
    modified: Option<SystemTime>,
    entry_count: usize,
    active_leaf: Option<EntryId>,
}

/// Session file state observed while holding the session's exclusive lock.
///
/// Only the header fields and entry count are kept. The lock guarantees the
/// file still starts with those entries, which is all an append needs; the
/// entry bodies themselves are never cloned or reparsed.
struct OnDiskSessionState {
    created_at_ms: u64,
    metadata: SessionMetadata,
    entry_count: usize,
}

impl OnDiskSessionState {
    fn capture(snapshot: &SessionSnapshot) -> Self {
        Self {
            created_at_ms: snapshot.created_at_ms,
            metadata: snapshot.metadata.clone(),
            entry_count: snapshot.entries.len(),
        }
    }
}

/// Summary of a persisted session for listings that do not need its entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionId,
    pub created_at_ms: u64,
    pub display_name: Option<String>,
    pub entry_count: usize,
    pub active_leaf: Option<EntryId>,
    /// Working directory recorded when the session was created.
    pub cwd: Option<String>,
    /// Newest user or assistant message timestamp on the selected branch.
    pub last_message_at_ms: Option<u64>,
    /// Short preview of the first user or assistant message.
    pub first_message_preview: Option<String>,
    /// ID of the session this one was forked from, when recorded.
    pub parent_session: Option<String>,
}

impl SessionStore {
    /// Use `<project_root>/.vanora/sessions/` for project-local sessions.
    pub fn project(project_root: impl AsRef<Path>) -> Self {
        Self::from_data_dir(project_root.as_ref().join(".vanora"))
    }

    /// Use `~/.vanora/sessions/` for user-wide sessions.
    pub fn user() -> Result<Self, SessionError> {
        let home = home_dir().ok_or(SessionError::HomeDirectoryUnavailable)?;
        Ok(Self::from_data_dir(home.join(".vanora")))
    }

    /// Use an explicitly supplied `.vanora` data directory.
    pub fn from_data_dir(data_dir: impl AsRef<Path>) -> Self {
        Self {
            sessions_dir: data_dir.as_ref().join("sessions"),
            appended: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Use an explicitly supplied directory that directly contains session files.
    /// This lets a frontend resume a session file outside its project store.
    pub fn from_sessions_dir(sessions_dir: impl AsRef<Path>) -> Self {
        Self {
            sessions_dir: sessions_dir.as_ref().to_path_buf(),
            appended: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Return the directory containing session JSONL files.
    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// Create and persist an empty session.
    pub fn create(&self, metadata: SessionMetadata) -> Result<SessionSnapshot, SessionError> {
        self.create_session(None, metadata, Vec::new(), None)
    }

    /// Create a session at a reserved ID and commit its optional first entry
    /// with the session header and active leaf.
    pub fn create_with_id(
        &self,
        id: SessionId,
        metadata: SessionMetadata,
        initial_entry: Option<(String, Value)>,
    ) -> Result<SessionSnapshot, SessionError> {
        self.create_session(Some(id), metadata, Vec::new(), initial_entry)
    }

    /// Create an independent session containing the path through `at` from an
    /// existing session. Passing `None` creates an empty child session.
    /// Source entries receive new IDs while preserving their order and
    /// timestamps. Context edit exclusion references to copied entries are
    /// remapped to the new IDs; the source session is left unchanged.
    pub fn create_branch(
        &self,
        source_id: SessionId,
        at: Option<EntryId>,
    ) -> Result<SessionSnapshot, SessionError> {
        self.copy_branch(source_id, at, None, None)
    }

    /// Copy a branch to a reserved ID and commit an optional entry after the
    /// last copied entry in the same write.
    pub fn create_branch_with_id(
        &self,
        source_id: SessionId,
        at: Option<EntryId>,
        id: SessionId,
        extra_entry: Option<(String, Value)>,
    ) -> Result<SessionSnapshot, SessionError> {
        self.copy_branch(source_id, at, Some(id), extra_entry)
    }

    fn copy_branch(
        &self,
        source_id: SessionId,
        at: Option<EntryId>,
        reserved_id: Option<SessionId>,
        extra_entry: Option<(String, Value)>,
    ) -> Result<SessionSnapshot, SessionError> {
        let source = self.load(source_id)?;
        let source_path = match at {
            Some(entry_id) => source.branch_to(entry_id)?,
            None => Vec::new(),
        };
        let source_labels = source.resolved_label_entries();
        let metadata = branch_metadata(&source.metadata, source_id, at);
        let entry_ids = source_path
            .iter()
            .filter(|source_entry| source_entry.kind != LABEL_ENTRY_KIND)
            .map(|source_entry| (source_entry.id, EntryId::new()))
            .collect::<HashMap<_, _>>();
        let mut entries = Vec::with_capacity(source_path.len());
        let mut parent_id = None;
        for source_entry in source_path {
            // Pi recreates labels for entries on the retained path instead of
            // copying label nodes, so later entries parent the last real entry
            // rather than a label entry that may no longer exist there.
            if source_entry.kind == LABEL_ENTRY_KIND {
                continue;
            }
            let entry = SessionEntry {
                id: entry_ids[&source_entry.id],
                parent_id,
                created_at_ms: source_entry.created_at_ms,
                kind: source_entry.kind.clone(),
                data: remap_context_edit_exclusions(
                    &source_entry.kind,
                    &source_entry.data,
                    &entry_ids,
                ),
            };
            parent_id = Some(entry.id);
            entries.push(entry);
        }

        // Preserve only labels whose target survives on the copied path. Pi's
        // createBranchedSession applies the same rule. Sort by timestamp so the
        // resulting append order is deterministic.
        let mut labels_to_copy = source_labels
            .into_iter()
            .filter_map(|(target, label_entry)| {
                entry_ids
                    .get(&target)
                    .copied()
                    .map(|target| (target, label_entry))
            })
            .collect::<Vec<_>>();
        labels_to_copy.sort_by(|(left_target, left_entry), (right_target, right_entry)| {
            label_timestamp_ms(left_entry)
                .cmp(&label_timestamp_ms(right_entry))
                .then_with(|| left_target.to_string().cmp(&right_target.to_string()))
        });
        for (target, label_entry) in labels_to_copy {
            let entry = SessionEntry {
                id: EntryId::new(),
                parent_id,
                created_at_ms: label_timestamp_ms(label_entry),
                kind: LABEL_ENTRY_KIND.to_owned(),
                data: label_entry_data(
                    target,
                    label_text(label_entry),
                    label_entry.data.get("timestamp").cloned(),
                ),
            };
            parent_id = Some(entry.id);
            entries.push(entry);
        }
        self.create_session(reserved_id, metadata, entries, extra_entry)
    }

    fn create_session(
        &self,
        reserved_id: Option<SessionId>,
        metadata: SessionMetadata,
        entries: Vec<SessionEntry>,
        initial_entry: Option<(String, Value)>,
    ) -> Result<SessionSnapshot, SessionError> {
        loop {
            let id = reserved_id.unwrap_or_default();
            let _lock = self.lock(id, LockKind::Exclusive)?;
            let path = self.session_path(id);
            match fs::symlink_metadata(&path) {
                Ok(_) if reserved_id.is_some() => {
                    return Err(SessionError::SessionAlreadyExists(id));
                }
                Ok(_) => continue,
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => return Err(SessionError::io(path, source)),
            }

            let mut snapshot = SessionSnapshot {
                id,
                created_at_ms: now_ms(),
                metadata,
                active_leaf: entries.last().map(|entry| entry.id),
                entries,
            };
            if let Some((kind, data)) = initial_entry {
                snapshot.push_entry(kind, data);
            }
            self.persist(&snapshot)?;
            return Ok(snapshot);
        }
    }

    /// Persist a snapshot that was assembled in memory, creating its file
    /// only when the id is not already on disk.
    ///
    /// This is the write used when a lazy session gets its first user or
    /// assistant message; setup entries stay out of the store until then.
    pub fn create_snapshot(&self, snapshot: &SessionSnapshot) -> Result<(), SessionError> {
        let id = snapshot.id;
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let path = self.session_path(id);
        match fs::symlink_metadata(&path) {
            Ok(_) => return Err(SessionError::SessionAlreadyExists(id)),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(SessionError::io(path, source)),
        }
        self.persist(snapshot)
    }

    /// Load a session and validate its complete JSONL record sequence.
    pub fn load(&self, id: SessionId) -> Result<SessionSnapshot, SessionError> {
        let _lock = self.lock(id, LockKind::Shared)?;
        self.load_unlocked(id)
    }

    /// Validate and load a session file at an arbitrary path.
    ///
    /// The file must be a complete Vanora session JSONL sequence. The header
    /// supplies the session ID, so a foreign JSONL document fails while parsing
    /// instead of being accepted as an empty Vanora session.
    pub fn load_path(path: impl AsRef<Path>) -> Result<SessionSnapshot, SessionError> {
        Self::load_file(path.as_ref(), None)
    }

    /// Find the session with the most recently modified file and a valid header.
    ///
    /// Discovery skips unreadable files and headers outside the scan limit.
    /// Call `load` to validate and read the selected session.
    pub fn most_recent_session_id(&self) -> Result<Option<SessionId>, SessionError> {
        let Some(read_dir) = self.read_dir()? else {
            return Ok(None);
        };
        let mut candidates = Vec::new();
        for entry in read_dir {
            let entry =
                entry.map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
            let path = entry.path();
            let Some(id) = session_id_from_path(&path) else {
                continue;
            };
            if path != self.session_path(id) {
                continue;
            }
            // DirEntry metadata describes the entry itself, including symlinks.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_file()
                && let Ok(modified) = metadata.modified()
            {
                candidates.push((modified, path, id));
            }
        }
        candidates.sort_unstable_by(|(left_time, left_path, _), (right_time, right_path, _)| {
            right_time
                .cmp(left_time)
                .then_with(|| left_path.cmp(right_path))
        });
        Ok(candidates
            .into_iter()
            .find(|(_, path, id)| has_session_header(path, *id))
            .map(|(_, _, id)| id))
    }

    /// List persisted session IDs without loading or validating their
    /// contents. Callers that need session metadata should load each ID.
    pub fn list_session_ids(&self) -> Result<Vec<SessionId>, SessionError> {
        let Some(read_dir) = self.read_dir()? else {
            return Ok(Vec::new());
        };

        let mut ids = Vec::new();
        for result in read_dir {
            let entry =
                result.map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
            let file_type = entry
                .file_type()
                .map_err(|source| SessionError::io(entry.path(), source))?;
            if file_type.is_file()
                && let Some(id) = session_id_from_path(&entry.path())
            {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// List persisted sessions by the newest user or assistant message time,
    /// newest first. Sessions without messages fall back to the file's
    /// modification time. Malformed or unreadable sessions are skipped so one
    /// bad file cannot hide the rest of the session list.
    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, SessionError> {
        let mut sessions = Vec::new();
        for id in self.list_session_ids()? {
            let modified = fs::metadata(self.session_path(id))
                .and_then(|metadata| metadata.modified())
                .unwrap_or(UNIX_EPOCH);
            let Ok(snapshot) = self.load(id) else {
                continue;
            };
            sessions.push((
                SessionSummary {
                    id,
                    created_at_ms: snapshot.created_at_ms,
                    display_name: snapshot.display_name().map(str::to_owned),
                    entry_count: snapshot.entries.len(),
                    active_leaf: snapshot.active_leaf,
                    cwd: snapshot.cwd().map(|cwd| cwd.to_string_lossy().into_owned()),
                    last_message_at_ms: snapshot.last_message_at_ms(),
                    first_message_preview: snapshot.first_message_preview(),
                    parent_session: snapshot.parent_session().map(str::to_owned),
                },
                modified,
            ));
        }
        sessions.sort_unstable_by(|(left, left_modified), (right, right_modified)| {
            let left_time = left
                .last_message_at_ms
                .unwrap_or_else(|| system_time_ms(*left_modified));
            let right_time = right
                .last_message_at_ms
                .unwrap_or_else(|| system_time_ms(*right_modified));
            right_time
                .cmp(&left_time)
                .then_with(|| left.id.to_string().cmp(&right.id.to_string()))
        });
        Ok(sessions.into_iter().map(|(summary, _)| summary).collect())
    }

    /// Copy a session's exact JSONL contents to a caller-provided writer.
    /// The session is held under a shared lock for the duration of the copy;
    /// this method does not create an output file or directory.
    pub fn export_jsonl(
        &self,
        id: SessionId,
        writer: &mut impl Write,
    ) -> Result<u64, SessionError> {
        let _lock = self.lock(id, LockKind::Shared)?;
        let path = self.session_path(id);
        let mut file = File::open(&path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                SessionError::SessionNotFound(id)
            } else {
                SessionError::io(path.clone(), source)
            }
        })?;
        std::io::copy(&mut file, writer).map_err(SessionError::Export)
    }

    /// Import a session written by [`SessionStore::export_jsonl`].
    ///
    /// The stream is validated exactly like a stored session file and then
    /// written into this store unchanged, so the returned snapshot can be
    /// loaded and resumed by its ID: the exported session ID, creation time,
    /// metadata (including the `cwd` header), entries, and active leaf are all
    /// preserved. An ID this store already contains fails with
    /// [`SessionError::SessionAlreadyExists`], matching
    /// [`SessionStore::create_with_id`].
    pub fn import_jsonl(&self, reader: impl Read) -> Result<SessionSnapshot, SessionError> {
        let snapshot =
            Self::read_records(BufReader::new(reader), Path::new(IMPORT_SOURCE_LABEL), None)?;
        let id = snapshot.id;
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let path = self.session_path(id);
        match fs::symlink_metadata(&path) {
            Ok(_) => return Err(SessionError::SessionAlreadyExists(id)),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(SessionError::io(path, source)),
        }
        self.persist(&snapshot)?;
        Ok(snapshot)
    }

    /// Delete a persisted session file.
    ///
    /// The session is held under an exclusive lock while `<id>.jsonl` is
    /// removed. Only that file is deleted; other sessions and the session
    /// directory are untouched. The matching lock file is removed after the
    /// lock is released.
    pub fn delete_session(&self, id: SessionId) -> Result<(), SessionError> {
        let result = {
            let _lock = self.lock(id, LockKind::Exclusive)?;
            let path = self.session_path(id);
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                    Err(SessionError::SessionNotFound(id))
                }
                Err(source) => Err(SessionError::io(path, source)),
            }
        };
        // The lock file is disposable: leaving a stale one is harmless, so a
        // cleanup failure must not turn a successful deletion into an error.
        let _ = fs::remove_file(self.sessions_dir.join(format!("{id}.lock")));
        result
    }

    /// Set the display name stored at `metadata.name`.
    ///
    /// This only updates object metadata. Scalar and array metadata return
    /// `MetadataNotObject` and remain unchanged.
    pub fn set_display_name(
        &self,
        id: SessionId,
        name: impl Into<String>,
    ) -> Result<(), SessionError> {
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let mut snapshot = self.load_unlocked(id)?;
        let on_disk = OnDiskSessionState::capture(&snapshot);
        let metadata = snapshot
            .metadata
            .0
            .as_object_mut()
            .ok_or(SessionError::MetadataNotObject(id))?;
        metadata.insert("name".into(), Value::String(name.into()));
        self.persist_with_on_disk(&snapshot, Some(&on_disk))
    }

    /// Remove `metadata.name`, returning whether the field was present.
    ///
    /// This only operates on object metadata. Scalar and array metadata return
    /// `MetadataNotObject` and remain unchanged.
    pub fn remove_display_name(&self, id: SessionId) -> Result<bool, SessionError> {
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let mut snapshot = self.load_unlocked(id)?;
        let on_disk = OnDiskSessionState::capture(&snapshot);
        let metadata = snapshot
            .metadata
            .0
            .as_object_mut()
            .ok_or(SessionError::MetadataNotObject(id))?;
        if metadata.remove("name").is_none() {
            return Ok(false);
        }
        self.persist_with_on_disk(&snapshot, Some(&on_disk))?;
        Ok(true)
    }

    /// Append an entry to the active branch and atomically persist the updated
    /// session. The returned entry's parent is the prior active leaf.
    pub fn append(
        &self,
        id: SessionId,
        kind: impl Into<String>,
        data: Value,
    ) -> Result<SessionEntry, SessionError> {
        Ok(self.append_with_index(id, kind, data)?.entry)
    }

    /// Append an entry and report where it landed in the persisted snapshot.
    ///
    /// Callers holding an in-memory copy can compare the index with their own
    /// entry count to decide whether the copy still matches the stored session.
    pub fn append_with_index(
        &self,
        id: SessionId,
        kind: impl Into<String>,
        data: Value,
    ) -> Result<AppendedSessionEntry, SessionError> {
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let kind = kind.into();
        if let Some(appended) = self.append_to_known_file(id, &kind, &data)? {
            return Ok(appended);
        }
        let mut snapshot = self.load_unlocked(id)?;
        let on_disk = OnDiskSessionState::capture(&snapshot);
        let index = snapshot.entries.len();
        let entry = snapshot.push_entry(kind, data).clone();
        self.persist_with_on_disk(&snapshot, Some(&on_disk))?;
        Ok(AppendedSessionEntry { entry, index })
    }

    /// Appends one entry to a file this store wrote, without reading it back.
    ///
    /// The exclusive lock is already held, so the only writer that could have changed the file is
    /// another process; its write changes the length or the modification time this store recorded,
    /// and the caller falls back to loading the log. `Ok(None)` means "load it instead".
    fn append_to_known_file(
        &self,
        id: SessionId,
        kind: &str,
        data: &Value,
    ) -> Result<Option<AppendedSessionEntry>, SessionError> {
        let known = self
            .appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .copied();
        let Some(known) = known else {
            return Ok(None);
        };
        let path = self.session_path(id);
        let Ok(metadata) = fs::metadata(&path) else {
            return Ok(None);
        };
        if metadata.len() != known.len || metadata.modified().ok() != known.modified {
            return Ok(None);
        }
        let entry = SessionEntry {
            id: EntryId::new(),
            parent_id: known.active_leaf,
            created_at_ms: now_ms(),
            kind: kind.to_owned(),
            data: data.clone(),
        };
        let mut buffer = Vec::new();
        for record in [
            DiskRecord::Entry {
                version: SESSION_SCHEMA_VERSION,
                entry: entry.clone(),
            },
            DiskRecord::ActiveLeaf {
                version: SESSION_SCHEMA_VERSION,
                entry_id: Some(entry.id),
            },
        ] {
            serde_json::to_writer(&mut buffer, &record).map_err(SessionError::Serialize)?;
            buffer.push(b'\n');
        }
        let mut file = match OpenOptions::new().read(true).append(true).open(&path) {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(SessionError::io(path.clone(), source)),
        };
        let opened = file
            .metadata()
            .map_err(|source| SessionError::io(path.clone(), source))?
            .len();
        if opened != known.len {
            return Ok(None);
        }
        file.write_all(&buffer)
            .map_err(|source| SessionError::io(path.clone(), source))?;
        file.sync_all()
            .map_err(|source| SessionError::io(path.clone(), source))?;
        sync_directory(&self.sessions_dir)
            .map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
        self.appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                AppendedFileState {
                    len: known.len.saturating_add(buffer.len() as u64),
                    modified: fs::metadata(&path)
                        .ok()
                        .and_then(|file| file.modified().ok()),
                    entry_count: known.entry_count.saturating_add(1),
                    active_leaf: Some(entry.id),
                },
            );
        Ok(Some(AppendedSessionEntry {
            entry,
            index: known.entry_count,
        }))
    }

    /// Records the file this store just wrote, so the next append can skip reading it.
    fn remember_written(&self, snapshot: &SessionSnapshot) {
        let path = self.session_path(snapshot.id);
        let Ok(metadata) = fs::metadata(&path) else {
            return;
        };
        self.appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                snapshot.id,
                AppendedFileState {
                    len: metadata.len(),
                    modified: metadata.modified().ok(),
                    entry_count: snapshot.entries.len(),
                    active_leaf: snapshot.active_leaf,
                },
            );
    }

    /// Fork at any existing entry by moving the active cursor there. The next
    /// append creates a sibling branch while preserving all existing entries.
    pub fn fork(&self, id: SessionId, at: EntryId) -> Result<(), SessionError> {
        self.set_active_leaf(id, Some(at), false)
    }

    /// Reset the active branch cursor to the session root.
    ///
    /// The next appended entry becomes a new root while existing branches
    /// remain intact. This mirrors Pi's `SessionManager.resetLeaf()` behavior.
    pub fn reset_leaf(&self, id: SessionId) -> Result<(), SessionError> {
        self.set_active_leaf(id, None, false)
    }

    /// Continue an existing branch from one of the session's current leaves.
    pub fn continue_branch(&self, id: SessionId, leaf: EntryId) -> Result<(), SessionError> {
        self.set_active_leaf(id, Some(leaf), true)
    }

    /// Continue the currently selected branch by loading its snapshot. This is
    /// a convenience for frontends that want an explicit continue operation.
    pub fn continue_active(&self, id: SessionId) -> Result<SessionSnapshot, SessionError> {
        self.load(id)
    }

    /// Move the active leaf and append entries in one atomic session update.
    ///
    /// This is the persistence primitive used by tree navigation. The target
    /// must exist, but it may be an internal node. A `branch_summary` entry can
    /// be included in `entries` so the leaf move and summary commit together.
    pub fn apply_branch_navigation(
        &self,
        id: SessionId,
        leaf: Option<EntryId>,
        entries: impl IntoIterator<Item = (String, Value)>,
    ) -> Result<Vec<SessionEntry>, SessionError> {
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let mut snapshot = self.load_unlocked(id)?;
        let on_disk = OnDiskSessionState::capture(&snapshot);
        let appended = snapshot.apply_branch_navigation(leaf, entries)?;
        self.persist_with_on_disk(&snapshot, Some(&on_disk))?;
        Ok(appended)
    }

    /// Append a label change at the active leaf, targeting any existing entry.
    ///
    /// The target does not have to be on the active branch; this mirrors Pi's
    /// `appendLabelChange` and supports labeling a user message after tree
    /// navigation moves the leaf to its parent.
    pub fn append_label_change(
        &self,
        id: SessionId,
        target: EntryId,
        label: Option<&str>,
    ) -> Result<SessionEntry, SessionError> {
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let mut snapshot = self.load_unlocked(id)?;
        let on_disk = OnDiskSessionState::capture(&snapshot);
        let entry = snapshot.append_label_change(target, label)?;
        self.persist_with_on_disk(&snapshot, Some(&on_disk))?;
        Ok(entry)
    }

    fn set_active_leaf(
        &self,
        id: SessionId,
        leaf: Option<EntryId>,
        require_leaf: bool,
    ) -> Result<(), SessionError> {
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let mut snapshot = self.load_unlocked(id)?;
        let on_disk = OnDiskSessionState::capture(&snapshot);
        if let Some(leaf_id) = leaf {
            if snapshot.entry(leaf_id).is_none() {
                return Err(SessionError::EntryNotFound(leaf_id));
            }
            if require_leaf && !snapshot.branch_leaves().contains(&leaf_id) {
                return Err(SessionError::NotBranchLeaf(leaf_id));
            }
        } else if require_leaf {
            return Err(SessionError::NotBranchLeaf(EntryId::default()));
        }
        snapshot.active_leaf = leaf;
        self.persist_with_on_disk(&snapshot, Some(&on_disk))
    }

    fn load_unlocked(&self, id: SessionId) -> Result<SessionSnapshot, SessionError> {
        Self::load_file(&self.session_path(id), Some(id))
    }

    fn load_file(
        path: &Path,
        expected_id: Option<SessionId>,
    ) -> Result<SessionSnapshot, SessionError> {
        let file = File::open(path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                expected_id.map_or_else(
                    || SessionError::io(path.to_path_buf(), source),
                    SessionError::SessionNotFound,
                )
            } else {
                SessionError::io(path.to_path_buf(), source)
            }
        })?;
        Self::read_records(BufReader::new(file), path, expected_id)
    }

    /// Validate one session JSONL record sequence.
    ///
    /// `path` only labels diagnostics: stored files and imported streams are
    /// read through the same validator.
    fn read_records(
        mut reader: impl BufRead,
        path: &Path,
        expected_id: Option<SessionId>,
    ) -> Result<SessionSnapshot, SessionError> {
        let mut line = String::new();
        let mut line_number = 0usize;
        let mut snapshot: Option<SessionSnapshot> = None;
        let mut seen_entry_ids = HashSet::new();
        let mut saw_head = false;

        loop {
            line.clear();
            let read = reader
                .read_line(&mut line)
                .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
            if read == 0 {
                break;
            }
            line_number += 1;
            if line.trim().is_empty() {
                continue;
            }
            let record: DiskRecord = match serde_json::from_str(&line) {
                Ok(record) => record,
                // A crash during an append can leave a partial final record.
                // Ignore that tail and use the last complete checkpoint.
                Err(_) if !line.ends_with('\n') => break,
                Err(source) => {
                    return Err(SessionError::InvalidJsonLine {
                        path: path.to_path_buf(),
                        line: line_number,
                        source,
                    });
                }
            };
            let version = record.version();
            if version != SESSION_SCHEMA_VERSION {
                return Err(SessionError::UnsupportedVersion {
                    path: path.to_path_buf(),
                    line: line_number,
                    version,
                });
            }

            match record {
                DiskRecord::Header {
                    id: header_id,
                    created_at_ms,
                    metadata,
                    ..
                } => {
                    if snapshot.is_some() {
                        return Err(SessionError::InvalidRecordSequence {
                            path: path.to_path_buf(),
                            line: line_number,
                            message: "header must be the first record".into(),
                        });
                    }
                    if let Some(expected_id) = expected_id
                        && header_id != expected_id
                    {
                        return Err(SessionError::SessionIdMismatch {
                            path: path.to_path_buf(),
                            expected: expected_id,
                            actual: header_id,
                        });
                    }
                    snapshot = Some(SessionSnapshot {
                        id: header_id,
                        created_at_ms,
                        metadata,
                        entries: Vec::new(),
                        active_leaf: None,
                    });
                }
                DiskRecord::Entry { entry, .. } => {
                    let current =
                        snapshot
                            .as_mut()
                            .ok_or_else(|| SessionError::InvalidRecordSequence {
                                path: path.to_path_buf(),
                                line: line_number,
                                message: "entry appears before header".into(),
                            })?;
                    if seen_entry_ids.contains(&entry.id) {
                        return Err(SessionError::InvalidRecordSequence {
                            path: path.to_path_buf(),
                            line: line_number,
                            message: format!("duplicate entry ID {}", entry.id),
                        });
                    }
                    if let Some(parent_id) = entry.parent_id
                        && !seen_entry_ids.contains(&parent_id)
                    {
                        return Err(SessionError::InvalidRecordSequence {
                            path: path.to_path_buf(),
                            line: line_number,
                            message: format!(
                                "parent entry {parent_id} is missing or appears later"
                            ),
                        });
                    }
                    seen_entry_ids.insert(entry.id);
                    current.entries.push(entry);
                }
                DiskRecord::ActiveLeaf { entry_id, .. } => {
                    let current =
                        snapshot
                            .as_mut()
                            .ok_or_else(|| SessionError::InvalidRecordSequence {
                                path: path.to_path_buf(),
                                line: line_number,
                                message: "active-leaf record appears before header".into(),
                            })?;
                    if let Some(entry_id) = entry_id
                        && !seen_entry_ids.contains(&entry_id)
                    {
                        return Err(SessionError::InvalidRecordSequence {
                            path: path.to_path_buf(),
                            line: line_number,
                            message: format!("active leaf {entry_id} does not exist"),
                        });
                    }
                    current.active_leaf = entry_id;
                    saw_head = true;
                }
            }
        }

        let snapshot = snapshot.ok_or_else(|| SessionError::InvalidRecordSequence {
            path: path.to_path_buf(),
            line: 1,
            message: "session file is empty".into(),
        })?;
        if !saw_head {
            return Err(SessionError::InvalidRecordSequence {
                path: path.to_path_buf(),
                line: line_number,
                message: "active-leaf record is missing".into(),
            });
        }
        Ok(snapshot)
    }

    fn persist(&self, snapshot: &SessionSnapshot) -> Result<(), SessionError> {
        self.persist_with_on_disk(snapshot, None)
    }

    /// Persist `snapshot`, extending the existing log when `on_disk` describes
    /// the file the caller loaded under the exclusive lock. Without known
    /// state the whole session is rewritten.
    fn persist_with_on_disk(
        &self,
        snapshot: &SessionSnapshot,
        on_disk: Option<&OnDiskSessionState>,
    ) -> Result<(), SessionError> {
        fs::create_dir_all(&self.sessions_dir)
            .map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
        let path = self.session_path(snapshot.id);
        if self.try_append(snapshot, &path, on_disk)? {
            self.remember_written(snapshot);
            return Ok(());
        }
        let mut temp = NamedTempFile::new_in(&self.sessions_dir)
            .map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;

        serde_json::to_writer(
            &mut temp,
            &DiskRecord::Header {
                version: SESSION_SCHEMA_VERSION,
                id: snapshot.id,
                created_at_ms: snapshot.created_at_ms,
                metadata: snapshot.metadata.clone(),
            },
        )
        .map_err(SessionError::Serialize)?;
        temp.write_all(b"\n")
            .map_err(|source| SessionError::io(path.clone(), source))?;

        for entry in &snapshot.entries {
            serde_json::to_writer(
                &mut temp,
                &DiskRecord::Entry {
                    version: SESSION_SCHEMA_VERSION,
                    entry: entry.clone(),
                },
            )
            .map_err(SessionError::Serialize)?;
            temp.write_all(b"\n")
                .map_err(|source| SessionError::io(path.clone(), source))?;
        }

        serde_json::to_writer(
            &mut temp,
            &DiskRecord::ActiveLeaf {
                version: SESSION_SCHEMA_VERSION,
                entry_id: snapshot.active_leaf,
            },
        )
        .map_err(SessionError::Serialize)?;
        temp.write_all(b"\n")
            .map_err(|source| SessionError::io(path.clone(), source))?;
        temp.as_file()
            .sync_all()
            .map_err(|source| SessionError::io(path.clone(), source))?;

        temp.persist(&path)
            .map_err(|error| SessionError::io(path.clone(), error.error))?;
        sync_directory(&self.sessions_dir)
            .map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
        self.remember_written(snapshot);
        Ok(())
    }

    /// Append new entries and the leaf cursor to an existing log instead of
    /// rewriting the whole session.
    ///
    /// `on_disk` describes the file as the caller read it under the exclusive
    /// lock, which proves the loaded entries are a prefix of `snapshot` and
    /// lets the guard skip reparsing the log. Without known state, or when the
    /// header changed, the file is empty, or it has a partial tail, the caller
    /// rewrites the whole session.
    fn try_append(
        &self,
        snapshot: &SessionSnapshot,
        path: &Path,
        on_disk: Option<&OnDiskSessionState>,
    ) -> Result<bool, SessionError> {
        let Some(on_disk) = on_disk else {
            return Ok(false);
        };
        if on_disk.created_at_ms != snapshot.created_at_ms
            || on_disk.metadata != snapshot.metadata
            || on_disk.entry_count > snapshot.entries.len()
        {
            return Ok(false);
        }

        let mut file = match OpenOptions::new().read(true).append(true).open(path) {
            Ok(file) => file,
            // The load that produced `on_disk` succeeded, so a missing file
            // can only be recreated by a rewrite.
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(source) => return Err(SessionError::io(path.to_path_buf(), source)),
        };
        let len = file
            .metadata()
            .map_err(|source| SessionError::io(path.to_path_buf(), source))?
            .len();
        if len == 0 {
            return Ok(false);
        }
        file.seek(SeekFrom::End(-1))
            .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)
            .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
        if last[0] != b'\n' {
            return Ok(false);
        }

        let mut buffer = Vec::new();
        for entry in &snapshot.entries[on_disk.entry_count..] {
            serde_json::to_writer(
                &mut buffer,
                &DiskRecord::Entry {
                    version: SESSION_SCHEMA_VERSION,
                    entry: entry.clone(),
                },
            )
            .map_err(SessionError::Serialize)?;
            buffer.push(b'\n');
        }
        serde_json::to_writer(
            &mut buffer,
            &DiskRecord::ActiveLeaf {
                version: SESSION_SCHEMA_VERSION,
                entry_id: snapshot.active_leaf,
            },
        )
        .map_err(SessionError::Serialize)?;
        buffer.push(b'\n');
        file.write_all(&buffer)
            .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
        file.sync_all()
            .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
        sync_directory(&self.sessions_dir)
            .map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
        Ok(true)
    }

    fn lock(&self, id: SessionId, kind: LockKind) -> Result<SessionLock, SessionError> {
        fs::create_dir_all(&self.sessions_dir)
            .map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
        let lock_path = self.sessions_dir.join(format!("{id}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|source| SessionError::io(lock_path.clone(), source))?;
        match kind {
            LockKind::Shared => file
                .lock_shared()
                .map_err(|source| SessionError::io(lock_path, source))?,
            LockKind::Exclusive => file
                .lock_exclusive()
                .map_err(|source| SessionError::io(lock_path, source))?,
        }
        Ok(SessionLock { file })
    }

    /// The file the session is stored in; the resume picker shows it on request.
    pub fn session_path(&self, id: SessionId) -> PathBuf {
        self.sessions_dir.join(format!("{id}.jsonl"))
    }

    fn read_dir(&self) -> Result<Option<fs::ReadDir>, SessionError> {
        match fs::read_dir(&self.sessions_dir) {
            Ok(entries) => Ok(Some(entries)),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(SessionError::io(self.sessions_dir.clone(), source)),
        }
    }
}

fn session_id_from_path(path: &Path) -> Option<SessionId> {
    path.file_name()?
        .to_str()?
        .strip_suffix(".jsonl")?
        .parse()
        .ok()
}

fn has_session_header(path: &Path, expected_id: SessionId) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    // The extra byte distinguishes a header at the limit from a truncated one.
    let mut reader = BufReader::new(file).take(MAX_SESSION_HEADER_SCAN_BYTES + 1);
    let mut line = String::new();
    while let Ok(1..) = reader.read_line(&mut line) {
        if reader.limit() == 0 {
            return false;
        }
        if line.trim().is_empty() {
            line.clear();
            continue;
        }
        return matches!(
            serde_json::from_str(&line),
            Ok(DiskRecord::Header { version: SESSION_SCHEMA_VERSION, id, .. }) if id == expected_id
        );
    }
    false
}

#[derive(Debug)]
struct SessionLock {
    file: File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

#[derive(Debug, Clone, Copy)]
enum LockKind {
    Shared,
    Exclusive,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DiskRecord {
    Header {
        version: u32,
        id: SessionId,
        created_at_ms: u64,
        metadata: SessionMetadata,
    },
    Entry {
        version: u32,
        entry: SessionEntry,
    },
    ActiveLeaf {
        version: u32,
        entry_id: Option<EntryId>,
    },
}

impl DiskRecord {
    fn version(&self) -> u32 {
        match self {
            Self::Header { version, .. }
            | Self::Entry { version, .. }
            | Self::ActiveLeaf { version, .. } => *version,
        }
    }
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("session {0} does not exist")]
    SessionNotFound(SessionId),
    #[error("session {0} already exists")]
    SessionAlreadyExists(SessionId),
    #[error("session {0} metadata is not a JSON object")]
    MetadataNotObject(SessionId),
    #[error("entry {0} does not exist in this session")]
    EntryNotFound(EntryId),
    #[error("entry {0} is not a current branch leaf")]
    NotBranchLeaf(EntryId),
    #[error("session entry chain contains a cycle at entry {0}")]
    EntryCycle(EntryId),
    #[error("unsupported session schema version {version} in {path}, line {line}")]
    UnsupportedVersion {
        path: PathBuf,
        line: usize,
        version: u32,
    },
    #[error("invalid JSON in {path}, line {line}: {source}")]
    InvalidJsonLine {
        path: PathBuf,
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid session record sequence in {path}, line {line}: {message}")]
    InvalidRecordSequence {
        path: PathBuf,
        line: usize,
        message: String,
    },
    #[error("session ID in {path} does not match: expected {expected}, got {actual}")]
    SessionIdMismatch {
        path: PathBuf,
        expected: SessionId,
        actual: SessionId,
    },
    #[error("could not determine the user's home directory")]
    HomeDirectoryUnavailable,
    #[error("could not serialize session record: {0}")]
    Serialize(#[source] serde_json::Error),
    #[error("could not write exported session JSONL: {0}")]
    Export(#[source] std::io::Error),
}

impl SessionError {
    fn io(path: PathBuf, source: std::io::Error) -> Self {
        Self::Io { path, source }
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn now_ms() -> u64 {
    system_time_ms(SystemTime::now())
}

fn system_time_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set_modified(path: &Path, seconds: u64) {
        let time = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + seconds);
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(time))
            .unwrap();
    }

    #[test]
    fn recent_session_uses_modification_time() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut older = store.create(SessionMetadata::empty()).unwrap();
        let mut newer = store.create(SessionMetadata::empty()).unwrap();
        older.created_at_ms = 10;
        newer.created_at_ms = 20;
        store.persist(&older).unwrap();
        store.persist(&newer).unwrap();
        let older_path = store.session_path(older.id);
        let newer_path = store.session_path(newer.id);
        set_modified(&older_path, 10);
        set_modified(&newer_path, 20);

        assert_eq!(store.most_recent_session_id().unwrap(), Some(newer.id));
        assert_eq!(store.list_sessions().unwrap()[0].id, newer.id);
        store
            .append(
                older.id,
                "message",
                json!({
                    "type": "user_at",
                    "payload": {
                        "text": "resumed",
                        "timestamp": 1_700_000_900_000u64,
                    },
                }),
            )
            .unwrap();
        assert_eq!(store.most_recent_session_id().unwrap(), Some(older.id));
        assert_eq!(store.list_sessions().unwrap()[0].id, older.id);

        set_modified(&older_path, 30);
        set_modified(&newer_path, 30);
        let first_by_path = if older_path < newer_path {
            older.id
        } else {
            newer.id
        };
        assert_eq!(store.most_recent_session_id().unwrap(), Some(first_by_path));
        // Listing prefers the message timestamp recorded on the older session.
        assert_eq!(store.list_sessions().unwrap()[0].id, older.id);
    }

    #[test]
    fn summaries_include_cwd_preview_and_sort_by_last_message_time() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let cwd = directory.path().join("project-a");
        let active = store
            .create(SessionMetadata::new(json!({"cwd": cwd})))
            .unwrap();
        store
            .append(
                active.id,
                "message",
                json!({
                    "type": "user_at",
                    "payload": {"text": "  first\n  prompt  ", "timestamp": 1_700_000_500_000u64}
                }),
            )
            .unwrap();
        store
            .append(
                active.id,
                "message",
                json!({
                    "type": "assistant",
                    "payload": {"text": "done", "timestamp": 1_700_000_600_000u64}
                }),
            )
            .unwrap();
        let fallback_old = store.create(SessionMetadata::empty()).unwrap();
        let fallback_new = store.create(SessionMetadata::empty()).unwrap();
        set_modified(&store.session_path(active.id), 10);
        set_modified(&store.session_path(fallback_old.id), 20);
        set_modified(&store.session_path(fallback_new.id), 30);

        let summaries = store.list_sessions().unwrap();
        assert_eq!(
            summaries
                .iter()
                .map(|summary| summary.id)
                .collect::<Vec<_>>(),
            [active.id, fallback_new.id, fallback_old.id]
        );
        let summary = &summaries[0];
        assert_eq!(summary.cwd.as_deref(), Some(cwd.to_str().unwrap()));
        assert_eq!(
            summary.first_message_preview.as_deref(),
            Some("first prompt")
        );
        assert_eq!(summary.last_message_at_ms, Some(1_700_000_600_000));
        assert_eq!(summary.entry_count, 2);
        assert_eq!(summaries[1].last_message_at_ms, None);
        assert_eq!(summaries[1].first_message_preview, None);
    }

    #[test]
    fn recent_session_validates_only_the_header() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        assert_eq!(store.most_recent_session_id().unwrap(), None);
        assert!(!store.sessions_dir().exists());

        let session = store.create(SessionMetadata::empty()).unwrap();
        let path = store.session_path(session.id);
        set_modified(&path, 10);
        let unsupported_id = SessionId::new();
        let header = |version, id| {
            serde_json::to_vec(&DiskRecord::Header {
                version,
                id,
                created_at_ms: 0,
                metadata: SessionMetadata::empty(),
            })
            .unwrap()
        };
        for (bad_path, bytes) in [
            (store.session_path(SessionId::new()), b"bad header".to_vec()),
            (
                store.session_path(SessionId::new()),
                header(SESSION_SCHEMA_VERSION, session.id),
            ),
            (
                store.session_path(unsupported_id),
                header(SESSION_SCHEMA_VERSION + 1, unsupported_id),
            ),
            (
                store.session_path(SessionId::new()),
                vec![b' '; MAX_SESSION_HEADER_SCAN_BYTES as usize + 1],
            ),
        ] {
            fs::write(&bad_path, bytes).unwrap();
            set_modified(&bad_path, 20);
        }
        assert_eq!(store.most_recent_session_id().unwrap(), Some(session.id));
        assert_eq!(store.list_sessions().unwrap().len(), 1);

        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"bad transcript").unwrap();
        drop(file);
        assert_eq!(store.most_recent_session_id().unwrap(), Some(session.id));
        let loaded = store.load(session.id).unwrap();
        assert!(loaded.entries.is_empty());
        assert_eq!(store.list_sessions().unwrap().len(), 1);
    }

    #[test]
    fn load_reports_invalid_entry_references_in_record_order() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let path = store.session_path(session.id);
        let existing = EntryId::new();
        let unseen = EntryId::new();
        let header = DiskRecord::Header {
            version: SESSION_SCHEMA_VERSION,
            id: session.id,
            created_at_ms: session.created_at_ms,
            metadata: session.metadata,
        };
        let entry = |id, parent_id| DiskRecord::Entry {
            version: SESSION_SCHEMA_VERSION,
            entry: SessionEntry {
                id,
                parent_id,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: Value::Null,
            },
        };
        let first = entry(existing, None);
        for (record, expected) in [
            (
                entry(existing, Some(unseen)),
                format!("duplicate entry ID {existing}"),
            ),
            (
                entry(unseen, Some(unseen)),
                format!("parent entry {unseen} is missing or appears later"),
            ),
            (
                DiskRecord::ActiveLeaf {
                    version: SESSION_SCHEMA_VERSION,
                    entry_id: Some(unseen),
                },
                format!("active leaf {unseen} does not exist"),
            ),
        ] {
            let mut bytes = Vec::new();
            for record in [&header, &first, &record] {
                serde_json::to_writer(&mut bytes, record).unwrap();
                bytes.push(b'\n');
            }
            fs::write(&path, bytes).unwrap();

            let error = store.load(session.id).unwrap_err();
            let SessionError::InvalidRecordSequence {
                path: error_path,
                line,
                message,
            } = error
            else {
                panic!("unexpected session error: {error:?}");
            };
            assert_eq!(error_path, path);
            assert_eq!(line, 3);
            assert_eq!(message, expected);
        }
    }

    #[test]
    fn reserved_session_keeps_the_first_creation() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let id = SessionId::new();
        let created = store
            .create_with_id(
                id,
                SessionMetadata::new(json!({"name": "first"})),
                Some((
                    "thinking_level_change".into(),
                    json!({"thinkingLevel": "off"}),
                )),
            )
            .unwrap();

        assert_eq!(created.id, id);
        let [entry] = created.entries.as_slice() else {
            panic!("expected one initial entry");
        };
        assert_eq!(entry.parent_id, None);
        assert_eq!(created.active_leaf, Some(entry.id));
        assert!(matches!(
            store.create_with_id(id, SessionMetadata::empty(), None),
            Err(SessionError::SessionAlreadyExists(existing)) if existing == id
        ));
        assert_eq!(store.load(id).unwrap(), created);
    }

    #[test]
    fn reserved_fork_commits_remapped_history_and_its_new_leaf() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let source = store.create(SessionMetadata::empty()).unwrap();
        let first = store.append(source.id, "message", json!("first")).unwrap();
        let fork_at = store
            .append(
                source.id,
                "context_edit",
                json!({"excludeEntryIds": [first.id]}),
            )
            .unwrap();
        store.append(source.id, "message", json!("later")).unwrap();
        let original = store.load(source.id).unwrap();
        let target = SessionId::new();
        let forked = store
            .create_branch_with_id(
                source.id,
                Some(fork_at.id),
                target,
                Some((
                    "thinking_level_change".into(),
                    json!({"thinkingLevel": "off"}),
                )),
            )
            .unwrap();

        let [copied, edit, leaf] = forked.entries.as_slice() else {
            panic!("expected two copied entries and the new leaf");
        };
        assert_eq!(forked.id, target);
        assert_eq!(forked.metadata.0["parentSession"], json!(source.id));
        assert_eq!(forked.metadata.0["forkedFromEntry"], json!(fork_at.id));
        assert_ne!(copied.id, first.id);
        assert_eq!(copied.created_at_ms, first.created_at_ms);
        assert_eq!(edit.parent_id, Some(copied.id));
        assert_eq!(edit.data["excludeEntryIds"], json!([copied.id]));
        assert_eq!(leaf.parent_id, Some(edit.id));
        assert_eq!(forked.active_leaf, Some(leaf.id));
        assert!(matches!(
            store.create_branch_with_id(source.id, Some(fork_at.id), target, None),
            Err(SessionError::SessionAlreadyExists(existing)) if existing == target
        ));
        assert_eq!(store.load(target).unwrap(), forked);
        assert_eq!(store.load(source.id).unwrap(), original);
    }

    #[test]
    fn labels_resolve_in_append_order_and_persist() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let message = store.append(session.id, "message", json!("hello")).unwrap();
        let label = store
            .append(
                session.id,
                "label",
                json!({"targetId": message.id.to_string(), "label": "checkpoint"}),
            )
            .unwrap();

        let loaded = store.load(session.id).unwrap();
        assert_eq!(
            loaded.labels()[&message.id],
            SessionEntryLabel {
                label: "checkpoint".to_owned(),
                timestamp_ms: label.created_at_ms,
            }
        );

        let timestamped = store
            .append(
                session.id,
                "label",
                json!({
                    "targetId": message.id.to_string(),
                    "label": "stamped",
                    "timestamp": 42
                }),
            )
            .unwrap();
        assert_eq!(
            store.load(session.id).unwrap().labels()[&message.id].timestamp_ms,
            42
        );
        assert_ne!(timestamped.id, label.id);

        store
            .append(
                session.id,
                "label",
                json!({"targetId": message.id.to_string()}),
            )
            .unwrap();
        assert!(store.load(session.id).unwrap().labels().is_empty());
    }

    #[test]
    fn branch_copy_recreates_only_labels_for_retained_targets() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let source = store.create(SessionMetadata::empty()).unwrap();
        let first = store.append(source.id, "message", json!("first")).unwrap();
        let first_label = store
            .append(
                source.id,
                "label",
                json!({"targetId": first.id.to_string(), "label": "first label"}),
            )
            .unwrap();
        let second = store.append(source.id, "message", json!("second")).unwrap();
        // This label is a descendant of the fork point. Pi still restores it
        // because its target is on the retained path.
        let second_label = store
            .append(
                source.id,
                "label",
                json!({"targetId": second.id.to_string(), "label": "second label"}),
            )
            .unwrap();
        let third = store.append(source.id, "message", json!("third")).unwrap();
        store
            .append(
                source.id,
                "label",
                json!({"targetId": third.id.to_string(), "label": "off branch"}),
            )
            .unwrap();

        let forked = store.create_branch(source.id, Some(second.id)).unwrap();
        let labels = forked.labels();
        assert_eq!(labels.len(), 2);
        assert!(!labels.values().any(|label| label.label == "off branch"));

        let copied_first = forked
            .entries
            .iter()
            .find(|entry| entry.data == json!("first"))
            .unwrap();
        let copied_second = forked
            .entries
            .iter()
            .find(|entry| entry.data == json!("second"))
            .unwrap();
        assert_ne!(copied_first.id, first.id);
        assert_eq!(labels[&copied_first.id].label, "first label");
        assert_eq!(labels[&copied_second.id].label, "second label");

        let label_entries = forked
            .entries
            .iter()
            .filter(|entry| entry.kind == "label")
            .collect::<Vec<_>>();
        assert_eq!(label_entries.len(), 2);
        assert_eq!(label_entries[0].parent_id, Some(copied_second.id));
        assert_eq!(label_entries[1].parent_id, Some(label_entries[0].id));
        let copied_first_label = label_entries
            .iter()
            .find(|entry| entry.data["targetId"] == json!(copied_first.id.to_string()))
            .unwrap();
        assert_eq!(copied_first_label.created_at_ms, first_label.created_at_ms);
        let copied_second_label = label_entries
            .iter()
            .find(|entry| entry.data["targetId"] == json!(copied_second.id.to_string()))
            .unwrap();
        assert_eq!(
            copied_second_label.created_at_ms,
            second_label.created_at_ms
        );
    }

    #[test]
    fn branch_summary_navigation_commits_the_new_leaf_and_summary() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let first = store.append(session.id, "message", json!("first")).unwrap();
        let second = store
            .append(session.id, "message", json!("abandoned"))
            .unwrap();

        let summary = BranchSummaryData {
            from_id: second.id.to_string(),
            summary: "branch context".to_owned(),
            details: Some(json!({"readFiles": ["src/lib.rs"], "modifiedFiles": []})),
            usage: Some(json!({"input_tokens": 10, "output_tokens": 2, "total_tokens": 12})),
            from_hook: None,
        };
        let appended = store
            .apply_branch_navigation(
                session.id,
                Some(first.id),
                [(
                    BRANCH_SUMMARY_ENTRY_KIND.to_owned(),
                    serde_json::to_value(&summary).unwrap(),
                )],
            )
            .unwrap();
        let [entry] = appended.as_slice() else {
            panic!("expected one branch summary entry");
        };
        assert_eq!(entry.parent_id, Some(first.id));
        assert_eq!(entry.kind, BRANCH_SUMMARY_ENTRY_KIND);
        assert_eq!(BranchSummaryData::from_entry(entry), Some(summary));

        store
            .append_label_change(session.id, entry.id, Some("summary label"))
            .unwrap();
        let loaded = store.load(session.id).unwrap();
        assert_eq!(
            loaded.active_leaf,
            loaded.entries.last().map(|entry| entry.id)
        );
        assert_eq!(loaded.labels()[&entry.id].label, "summary label");
        assert_eq!(
            loaded
                .branch_to(loaded.active_leaf.unwrap())
                .unwrap()
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [first.id, entry.id, loaded.entries.last().unwrap().id]
        );
    }

    #[test]
    fn load_path_reads_a_session_outside_its_managed_store() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store
            .create(SessionMetadata::new(json!({"name": "portable"})))
            .unwrap();
        store.append(session.id, "message", json!("saved")).unwrap();
        let path = store.session_path(session.id);

        let loaded = SessionStore::load_path(&path).unwrap();
        assert_eq!(loaded.id, session.id);
        assert_eq!(loaded.display_name(), Some("portable"));
        assert_eq!(loaded.entries.len(), 1);

        let reopened = SessionStore::from_sessions_dir(store.sessions_dir())
            .load(session.id)
            .unwrap();
        assert_eq!(reopened, loaded);

        let foreign = directory.path().join("foreign.jsonl");
        fs::write(
            &foreign,
            b"{\"type\":\"session\",\"version\":1,\"id\":\"foreign\"}\n",
        )
        .unwrap();
        let error = SessionStore::load_path(&foreign).unwrap_err();
        assert!(
            matches!(error, SessionError::InvalidJsonLine { .. }),
            "unexpected foreign-format error: {error}"
        );
    }

    #[test]
    fn appends_preserve_the_existing_log_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let first = store.append(session.id, "message", json!("first")).unwrap();
        let path = store.session_path(session.id);
        let prefix = fs::read(&path).unwrap();

        store
            .append(session.id, "message", json!("second"))
            .unwrap();
        let log = fs::read(&path).unwrap();
        assert!(log.starts_with(&prefix));
        assert!(log.len() > prefix.len());

        let snapshot = store.load(session.id).unwrap();
        assert_eq!(snapshot.entries.len(), 2);
        assert_eq!(snapshot.entries[0].id, first.id);
        assert_eq!(snapshot.active_leaf, Some(snapshot.entries[1].id));
    }

    #[test]
    fn appends_to_a_known_file_keep_the_chain_and_the_records() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();

        // The create records the file, so these appends are the ones that never read the log back.
        for text in ["first", "second", "third"] {
            store.append(session.id, "message", json!(text)).unwrap();
        }

        let loaded = store.load(session.id).unwrap();
        let texts = loaded
            .entries
            .iter()
            .map(|entry| entry.data.as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(texts, ["first", "second", "third"]);
        assert_eq!(loaded.entries[0].parent_id, None);
        assert_eq!(loaded.entries[1].parent_id, Some(loaded.entries[0].id));
        assert_eq!(loaded.entries[2].parent_id, Some(loaded.entries[1].id));
        assert_eq!(loaded.active_leaf, Some(loaded.entries[2].id));
    }

    #[test]
    fn an_external_append_sends_the_next_append_through_the_log() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let other = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        store.append(session.id, "message", json!("own")).unwrap();
        other
            .append(session.id, "message", json!("elsewhere"))
            .unwrap();

        let entry = store.append(session.id, "message", json!("after")).unwrap();
        let loaded = store.load(session.id).unwrap();
        assert_eq!(loaded.entries.len(), 3);
        assert_eq!(
            entry.parent_id,
            Some(loaded.entries[1].id),
            "the append lands on the entry the other writer added"
        );
        assert_eq!(loaded.active_leaf, Some(entry.id));
    }

    #[test]
    fn branch_navigation_between_appends_keeps_the_branch() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let first = store.append(session.id, "message", json!("one")).unwrap();
        store.append(session.id, "message", json!("two")).unwrap();
        store.fork(session.id, first.id).unwrap();

        let entry = store
            .append(session.id, "message", json!("from the fork"))
            .unwrap();
        let loaded = store.load(session.id).unwrap();
        assert_eq!(entry.parent_id, Some(first.id));
        assert_eq!(loaded.entries.len(), 3);
        assert_eq!(loaded.active_leaf, Some(entry.id));
    }

    #[test]
    fn known_state_append_writes_the_canonical_records_and_matches_a_rewrite() {
        let append_directory = tempfile::tempdir().unwrap();
        let rewrite_directory = tempfile::tempdir().unwrap();
        let append_store = SessionStore::from_data_dir(append_directory.path());
        let rewrite_store = SessionStore::from_data_dir(rewrite_directory.path());
        let session = append_store
            .create(SessionMetadata::new(json!({"name": "byte-identical"})))
            .unwrap();
        rewrite_store.create_snapshot(&session).unwrap();
        let append_path = append_store.session_path(session.id);
        let rewrite_path = rewrite_store.session_path(session.id);
        let initial = fs::read(&append_path).unwrap();
        assert_eq!(initial, fs::read(&rewrite_path).unwrap());

        // A hard link still resolves to the original inode, so it proves the
        // known-state path extended the file instead of renaming a rewrite over
        // it.
        let original_link = append_directory.path().join("original.jsonl");
        fs::hard_link(&append_path, &original_link).unwrap();

        let mut snapshot = append_store.load(session.id).unwrap();
        let on_disk = OnDiskSessionState::capture(&snapshot);
        let appended_entry = snapshot
            .push_entry("message".to_owned(), json!("second"))
            .clone();
        assert!(
            append_store
                .try_append(&snapshot, &append_path, Some(&on_disk))
                .unwrap()
        );
        let appended = fs::read(&append_path).unwrap();
        assert_eq!(fs::read(&original_link).unwrap(), appended);
        assert_eq!(&appended[..initial.len()], initial);

        // The appended suffix is exactly the canonical entry and active-leaf
        // records. A rewrite folds the historical active-leaf records into one
        // final record, so the two files match as sessions but cannot match
        // byte for byte.
        let mut expected_suffix = Vec::new();
        for record in [
            DiskRecord::Entry {
                version: SESSION_SCHEMA_VERSION,
                entry: appended_entry.clone(),
            },
            DiskRecord::ActiveLeaf {
                version: SESSION_SCHEMA_VERSION,
                entry_id: Some(appended_entry.id),
            },
        ] {
            serde_json::to_writer(&mut expected_suffix, &record).unwrap();
            expected_suffix.push(b'\n');
        }
        assert_eq!(&appended[initial.len()..], expected_suffix.as_slice());

        rewrite_store.persist(&snapshot).unwrap();
        assert_eq!(
            append_store.load(session.id).unwrap(),
            rewrite_store.load(session.id).unwrap()
        );
        let loaded = append_store.load(session.id).unwrap();
        assert_eq!(loaded, snapshot);
        assert_eq!(loaded.entries.last(), Some(&appended_entry));
    }

    #[test]
    fn multiple_active_leaf_records_are_accepted() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        for value in ["a", "b", "c"] {
            store.append(session.id, "message", json!(value)).unwrap();
        }

        let log = fs::read_to_string(store.session_path(session.id)).unwrap();
        assert_eq!(log.matches("\"type\":\"active_leaf\"").count(), 4);
        let snapshot = store.load(session.id).unwrap();
        assert_eq!(snapshot.entries.len(), 3);
        assert_eq!(snapshot.active_leaf, Some(snapshot.entries[2].id));
    }

    #[test]
    fn torn_tail_is_ignored_and_repaired_on_the_next_append() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        store.append(session.id, "message", json!("first")).unwrap();

        let path = store.session_path(session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"type\":\"entry\",\"version\":1")
            .unwrap();
        drop(file);

        let loaded = store.load(session.id).unwrap();
        assert_eq!(loaded.entries.len(), 1);

        store
            .append(session.id, "message", json!("second"))
            .unwrap();
        let log = fs::read_to_string(&path).unwrap();
        assert_eq!(log.matches("\"type\":\"header\"").count(), 1);
        assert_eq!(log.matches("\"type\":\"active_leaf\"").count(), 1);
        let snapshot = store.load(session.id).unwrap();
        assert_eq!(snapshot.entries.len(), 2);
    }

    #[test]
    fn imported_export_preserves_id_cwd_entries_and_active_leaf() {
        let source_directory = tempfile::tempdir().unwrap();
        let source = SessionStore::project(source_directory.path());
        let metadata = SessionMetadata::new(json!({
            "provider": "openai",
            "api": "openai-responses",
            "model": "gpt-4o-mini",
            "cwd": source_directory.path(),
        }));
        let created = source.create(metadata.clone()).unwrap();
        let first = source
            .append(
                created.id,
                "message",
                json!({"role": "user", "content": "hi"}),
            )
            .unwrap();
        let second = source
            .append(
                created.id,
                "thinking_level_change",
                json!({"thinkingLevel": "high"}),
            )
            .unwrap();
        let mut export = Vec::new();
        source.export_jsonl(created.id, &mut export).unwrap();

        let target_directory = tempfile::tempdir().unwrap();
        let target = SessionStore::from_data_dir(target_directory.path());
        let imported = target.import_jsonl(export.as_slice()).unwrap();

        assert_eq!(imported.id, created.id);
        assert_eq!(imported.metadata, metadata);
        assert_eq!(imported.cwd(), Some(source_directory.path()));
        assert_eq!(imported.active_leaf, Some(second.id));
        assert_eq!(imported.entries.len(), 2);
        assert_eq!(imported.entries[0].id, first.id);
        // The imported file is usable by the resume path: loading by ID reads
        // the same snapshot the source store held.
        assert_eq!(
            target.load(imported.id).unwrap(),
            source.load(created.id).unwrap()
        );
    }

    #[test]
    fn importing_an_existing_session_id_is_rejected() {
        let source_directory = tempfile::tempdir().unwrap();
        let source = SessionStore::project(source_directory.path());
        let created = source.create(SessionMetadata::empty()).unwrap();
        let mut export = Vec::new();
        source.export_jsonl(created.id, &mut export).unwrap();

        let imported = source.import_jsonl(export.as_slice());
        assert!(
            matches!(imported, Err(SessionError::SessionAlreadyExists(id)) if id == created.id),
            "unexpected result: {imported:?}"
        );
    }

    #[test]
    fn import_rejects_a_file_that_is_not_a_session_export() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());

        let error = store
            .import_jsonl(b"{\"type\":\"session\",\"version\":1}\n".as_slice())
            .unwrap_err();
        assert!(
            matches!(error, SessionError::InvalidJsonLine { .. }),
            "unexpected foreign-format error: {error}"
        );

        // A well-formed header record with an unsupported schema version is
        // rejected before anything is written.
        let unsupported = concat!(
            "{\"type\":\"header\",\"version\":999,",
            "\"id\":\"00000000-0000-0000-0000-000000000000\",",
            "\"created_at_ms\":1,\"metadata\":{}}\n"
        );
        let error = store.import_jsonl(unsupported.as_bytes()).unwrap_err();
        assert!(
            matches!(error, SessionError::UnsupportedVersion { version: 999, .. }),
            "unexpected version error: {error}"
        );
        assert!(
            store.list_session_ids().unwrap().is_empty(),
            "a rejected import must not create a session file"
        );
    }

    #[test]
    fn metadata_change_rewrites_the_header() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store
            .create(SessionMetadata::new(json!({"name": "first"})))
            .unwrap();
        store.append(session.id, "message", json!("entry")).unwrap();

        store.set_display_name(session.id, "second").unwrap();
        let log = fs::read_to_string(store.session_path(session.id)).unwrap();
        assert_eq!(log.matches("\"type\":\"header\"").count(), 1);
        assert!(log.contains("\"second\""));
        assert!(!log.contains("\"first\""));
        assert_eq!(
            store.load(session.id).unwrap().display_name(),
            Some("second")
        );
    }

    #[test]
    fn delete_session_removes_only_the_requested_file() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let keep = store.create(SessionMetadata::empty()).unwrap();
        let remove = store.create(SessionMetadata::empty()).unwrap();

        store.delete_session(remove.id).unwrap();
        assert!(
            !store
                .sessions_dir()
                .join(format!("{}.lock", remove.id))
                .exists(),
            "the lock file is cleaned up"
        );

        assert!(matches!(
            store.load(remove.id),
            Err(SessionError::SessionNotFound(id)) if id == remove.id
        ));
        assert_eq!(
            store
                .list_sessions()
                .unwrap()
                .iter()
                .map(|summary| summary.id)
                .collect::<Vec<_>>(),
            [keep.id]
        );
        assert!(store.load(keep.id).is_ok(), "other sessions still load");
        assert!(
            !store.session_path(remove.id).exists(),
            "the deleted session file is gone"
        );

        let error = store.delete_session(remove.id).unwrap_err();
        assert!(
            matches!(error, SessionError::SessionNotFound(id) if id == remove.id),
            "deleting twice reports the missing session: {error}"
        );
    }
}
