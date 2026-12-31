// SPDX-License-Identifier: MIT

//! Versioned JSONL session storage for the Vanora implementation.
//!
//! Project sessions live below `<project>/.vanora/sessions/`; user sessions live
//! below `~/.vanora/sessions/`. The CLI and TUI use the user-wide store; the
//! project store remains available to callers that want per-project isolation.
//! This module intentionally does not inspect or import legacy Pi data.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::NamedTempFile;
use thiserror::Error;
use uuid::Uuid;

use super::nesting;
use crate::file_replace;

pub(crate) mod index;
mod summary;

/// Current on-disk schema version. Every JSONL record carries this version.
pub const SESSION_SCHEMA_VERSION: u32 = 1;

const MAX_SESSION_HEADER_SCAN_BYTES: u64 = 1024 * 1024;

/// Bytes kept from the end of the last parsed line. A file that grew is only
/// extended when these bytes still end its parsed prefix.
const PARSED_TAIL_CHECK_BYTES: usize = 256;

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
    pub(crate) fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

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

    /// Working directory recorded when the session was created.
    pub fn cwd(&self) -> Option<&Path> {
        self.0
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.trim().is_empty())
            .map(Path::new)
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

fn remap_entry_id_field(
    object: &mut serde_json::Map<String, Value>,
    field: &str,
    entry_ids: &HashMap<EntryId, EntryId>,
) {
    let Some(value) = object.get_mut(field) else {
        return;
    };
    let Some(source_id) = value
        .as_str()
        .and_then(|value| value.parse::<EntryId>().ok())
    else {
        return;
    };
    if let Some(branch_id) = entry_ids.get(&source_id) {
        *value = Value::String(branch_id.to_string());
    }
}

fn remap_branched_entry_data(
    kind: &str,
    data: &Value,
    entry_ids: &HashMap<EntryId, EntryId>,
) -> Value {
    match kind {
        "context_edit" => {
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
        COMPACTION_ENTRY_KIND => {
            let mut data = data.clone();
            if let Some(object) = data.as_object_mut() {
                remap_entry_id_field(object, "firstKeptEntryId", entry_ids);
            }
            data
        }
        BRANCH_SUMMARY_ENTRY_KIND => {
            let mut data = data.clone();
            if let Some(object) = data.as_object_mut() {
                remap_entry_id_field(object, "fromId", entry_ids);
            }
            data
        }
        _ => data.clone(),
    }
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

/// Entries that decide what a session may do once its branch is opened.
const PERMISSION_ENTRY_KINDS: [&str; 4] = [
    "permission_state",
    "plan_state",
    "workspace_additional_directories",
    "mcp_session_request",
];

/// Marks where a session from somewhere else was taken over, if its file
/// recorded permissions.
pub(crate) const SESSION_IMPORT_ENTRY_KIND: &str = "session_import";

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
        Self::deserialize(&entry.data).ok()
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
        Self::deserialize(&entry.data).ok()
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

/// A validated JSONL import whose ID is available before it is written.
pub struct SessionImport(SessionSnapshot);

impl SessionImport {
    pub fn read_jsonl(reader: impl Read) -> Result<Self, SessionError> {
        SessionStore::read_records(BufReader::new(reader), Path::new(IMPORT_SOURCE_LABEL), None)
            .map(Self)
    }

    pub fn session_id(&self) -> SessionId {
        self.0.id
    }

    /// Take the validated session without writing it to a local store.
    pub fn into_snapshot(self) -> SessionSnapshot {
        self.0
    }

    /// The working directory recorded by the imported session.
    pub fn cwd(&self) -> Option<&Path> {
        self.0.cwd()
    }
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
        self.metadata.cwd()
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
        resolve_session_labels(&self.entries)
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
        resolved_label_entries_slice(&self.entries)
    }
}

fn resolved_label_entries_slice(entries: &[SessionEntry]) -> HashMap<EntryId, &SessionEntry> {
    let mut resolved = HashMap::new();
    for entry in entries {
        if entry.kind != LABEL_ENTRY_KIND {
            continue;
        }
        let Some(target) = label_target_id(entry) else {
            continue;
        };
        if label_text(entry).is_some_and(|label| !label.is_empty()) {
            resolved.insert(target, entry);
        } else {
            resolved.remove(&target);
        }
    }
    resolved
}

pub(crate) fn resolve_session_labels(
    entries: &[SessionEntry],
) -> HashMap<EntryId, SessionEntryLabel> {
    resolved_label_entries_slice(entries)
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

impl SessionSnapshot {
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

    /// Serialize this snapshot into the same JSONL record sequence stored on
    /// disk so active unsaved sessions can be exported and re-imported.
    pub(crate) fn write_jsonl(&self, writer: &mut impl Write) -> Result<(), SessionError> {
        let mut metadata = self.metadata.clone();
        nesting::limit(&mut metadata.0);
        serde_json::to_writer(
            &mut *writer,
            &DiskRecord::Header {
                version: SESSION_SCHEMA_VERSION,
                id: self.id,
                created_at_ms: self.created_at_ms,
                metadata,
            },
        )
        .map_err(SessionError::Serialize)?;
        writer.write_all(b"\n").map_err(SessionError::Export)?;

        for entry in &self.entries {
            serde_json::to_writer(&mut *writer, &DiskRecord::entry(entry))
                .map_err(SessionError::Serialize)?;
            writer.write_all(b"\n").map_err(SessionError::Export)?;
        }

        serde_json::to_writer(
            &mut *writer,
            &DiskRecord::ActiveLeaf {
                version: SESSION_SCHEMA_VERSION,
                entry_id: self.active_leaf,
            },
        )
        .map_err(SessionError::Serialize)?;
        writer.write_all(b"\n").map_err(SessionError::Export)?;
        Ok(())
    }

    /// Disarm the permissions, plan mode and additional folders recorded in a
    /// file that may not be the user's own. Returns whether there were any.
    ///
    /// The entries keep their place in the tree under a kind that nothing
    /// reads, so no other branch and no fork can bring them into force.
    fn set_permissions_aside(&mut self) -> bool {
        let mut found = false;
        for entry in &mut self.entries {
            if PERMISSION_ENTRY_KINDS.contains(&entry.kind.as_str()) {
                entry.kind.insert_str(0, "imported_");
                found = true;
            }
        }
        if found {
            self.push_entry(
                SESSION_IMPORT_ENTRY_KIND.to_owned(),
                Value::Object(Default::default()),
            );
        }
        found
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
    /// Compact byte-offset session indexes shared by every clone of this store,
    /// avoiding full JSON DOM retention across repeated readers.
    indexed: Arc<Mutex<index::IndexedSessionCache>>,
    /// Counts writes that change which sessions a listing reports or what they
    /// are called, shared by every clone of this store. A Core tells connected
    /// devices to reload their session list when it moves. See
    /// [`SessionStore::watch_list`].
    list_revision: Arc<tokio::sync::watch::Sender<u64>>,
    /// Set for a directory that is not the user's own: the sessions in it that
    /// this process took over or wrote. See [`SessionStore::opened_by_path`].
    taken_over: Option<Arc<Mutex<HashSet<SessionId>>>>,
    /// See [`SessionStore::checkpoints_dir`].
    checkpoints_dir: Option<PathBuf>,
}

/// File identity used to detect appends or atomic inode replacements.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileStamp {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
        }
    }

    fn same_file(self, other: Self) -> bool {
        #[cfg(unix)]
        {
            self.dev == other.dev && self.ino == other.ino
        }
        #[cfg(not(unix))]
        {
            let _ = other;
            true
        }
    }
}

/// The size and tail of a session file this store wrote, used to append without reading it.
#[derive(Debug, Clone, Copy)]
struct AppendedFileState {
    stamp: FileStamp,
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

    /// Use `~/.vanora/sessions/` (or the active `--agent-dir` / env override) for user-wide sessions.
    pub fn user() -> Result<Self, SessionError> {
        Ok(Self::from_data_dir(resolve_agent_dir()?))
    }

    /// Use an explicitly supplied `.vanora` data directory.
    pub fn from_data_dir(data_dir: impl AsRef<Path>) -> Self {
        Self::from_sessions_dir(data_dir.as_ref().join("sessions"))
    }

    /// Use an explicitly supplied directory that directly contains session files.
    /// This lets a frontend resume a session file outside its project store.
    pub fn from_sessions_dir(sessions_dir: impl AsRef<Path>) -> Self {
        Self {
            sessions_dir: sessions_dir.as_ref().to_path_buf(),
            appended: Arc::new(Mutex::new(HashMap::new())),
            indexed: Arc::new(Mutex::new(index::IndexedSessionCache::default())),
            // A random start keeps a revision reported by an earlier process
            // from matching this one, so a device that reconnects to a
            // restarted Core always lists again.
            list_revision: Arc::new(tokio::sync::watch::Sender::new(
                Uuid::new_v4().as_u64_pair().0,
            )),
            taken_over: None,
            checkpoints_dir: Some(sessions_dir.as_ref().join(".checkpoints")),
        }
    }

    /// Mark a store whose directory the user named with a file path. Unless it
    /// is the directory of one of their `own` stores, its files can come from
    /// anyone, so the store sets the permissions recorded in a session aside
    /// before it resumes or copies that session, and keeps its checkpoints in
    /// the first of the `own` stores.
    pub fn opened_by_path(mut self, own: &[SessionStore]) -> Self {
        let directory = self.sessions_dir.canonicalize().ok();
        let is_own = directory.is_some()
            && own
                .iter()
                .any(|own| own.sessions_dir.canonicalize().ok() == directory);
        if !is_own {
            self.taken_over = Some(Arc::default());
            let directory = directory.as_ref().unwrap_or(&self.sessions_dir);
            let name =
                crate::runtime::host_task_files::digest(directory.as_os_str().as_encoded_bytes());
            self.checkpoints_dir = own
                .first()
                .and_then(SessionStore::checkpoints_dir)
                .map(|checkpoints| checkpoints.join(&name[..16]));
        }
        self
    }

    fn take_over(&self, id: SessionId) -> Result<(), SessionError> {
        let Some(taken_over) = &self.taken_over else {
            return Ok(());
        };
        let mut taken_over = taken_over
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !taken_over.contains(&id) {
            let _lock = self.lock(id, LockKind::Exclusive)?;
            let mut snapshot = self.load_unlocked(id)?;
            if snapshot.set_permissions_aside() {
                self.persist(&snapshot)?;
            }
            taken_over.insert(id);
        }
        Ok(())
    }

    /// Record a session that this store wrote itself.
    fn note_created(&self, id: SessionId) {
        if let Some(taken_over) = &self.taken_over {
            taken_over
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id);
        }
        self.note_list_change();
    }

    /// Watch the session list revision. It moves after this store, or any
    /// clone of it, creates, imports, renames or deletes a session, and when
    /// [`SessionStore::note_list_change`] reports a change kept elsewhere.
    /// Appends do not move it: a listing's message times change with every
    /// turn, and a device reloads the whole list for each change.
    pub fn watch_list(&self) -> tokio::sync::watch::Receiver<u64> {
        self.list_revision.subscribe()
    }

    /// The current session list revision; see [`SessionStore::watch_list`].
    pub fn list_revision(&self) -> u64 {
        *self.list_revision.borrow()
    }

    /// Record a change to what a session listing reports that this store did
    /// not write itself, such as a Core archiving or restoring a session.
    pub fn note_list_change(&self) {
        self.list_revision
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    /// Return the directory containing session JSONL files.
    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// The directory of the workspace checkpoints of these sessions, if they
    /// can have any. A restore writes back what it finds there, and Git runs
    /// with the configuration in it, so it is always one of the user's own.
    pub(crate) fn checkpoints_dir(&self) -> Option<&Path> {
        self.checkpoints_dir.as_deref()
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
        let (metadata, entries) = self.branch_data(source_id, at)?;
        self.create_session(reserved_id, metadata, entries, extra_entry)
    }

    /// Copy a branch into memory. The consumer decides when to save it.
    pub fn prepare_branch(
        &self,
        source_id: SessionId,
        at: Option<EntryId>,
        id: SessionId,
        extra_entry: Option<(String, Value)>,
    ) -> Result<SessionSnapshot, SessionError> {
        let (metadata, entries) = self.branch_data(source_id, at)?;
        let mut snapshot = SessionSnapshot {
            id,
            created_at_ms: now_ms(),
            metadata,
            active_leaf: entries.last().map(|entry| entry.id),
            entries,
        };
        if let Some((kind, data)) = extra_entry {
            snapshot.push_entry(kind, data);
        }
        Ok(snapshot)
    }

    fn branch_data(
        &self,
        source_id: SessionId,
        at: Option<EntryId>,
    ) -> Result<(SessionMetadata, Vec<SessionEntry>), SessionError> {
        self.take_over(source_id)?;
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
                data: remap_branched_entry_data(&source_entry.kind, &source_entry.data, &entry_ids),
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
        Ok((metadata, entries))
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
            self.note_created(id);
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
        self.persist(snapshot)?;
        self.note_created(id);
        Ok(())
    }

    /// Load a session and validate its complete JSONL record sequence.
    ///
    /// This parses the file on demand without pinning the materialized JSON DOM
    /// in memory; callers that only need metadata, stats, branch structure, or
    /// specific entries should use [`SessionStore::load_index`] instead.
    pub fn load(&self, id: SessionId) -> Result<SessionSnapshot, SessionError> {
        let _lock = self.lock(id, LockKind::Shared)?;
        let path = self.session_path(id);
        let mut file = file_replace::open(&path, File::options().read(true)).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                SessionError::SessionNotFound(id)
            } else {
                SessionError::io(path.clone(), source)
            }
        })?;
        let metadata = file
            .metadata()
            .map_err(|source| SessionError::io(path.clone(), source))?;
        let stamp = FileStamp::from_metadata(&metadata);
        let mut validator = RecordValidator::default();
        let mut snapshot = None;
        let complete_len = Self::read_record_lines(
            BufReader::new(Read::take(&mut file, stamp.len)),
            &path,
            Some(id),
            &mut validator,
            &mut snapshot,
            |_| {},
        )?;
        let snapshot = validator.finish(snapshot, &path)?;
        self.remember_loaded_state(
            id,
            stamp,
            complete_len,
            snapshot.entries.len(),
            snapshot.active_leaf,
        );
        Ok(snapshot)
    }

    /// Read a consistent saved session for copying to another store.
    pub fn load_for_import(&self, id: SessionId) -> Result<SessionImport, SessionError> {
        self.load(id).map(SessionImport)
    }

    /// Load a full session snapshot wrapped in an [`Arc`] without caching the
    /// materialized DOM in memory.
    pub fn load_shared(&self, id: SessionId) -> Result<Arc<SessionSnapshot>, SessionError> {
        self.load(id).map(Arc::new)
    }

    /// Load a session for a one-off scan without caching the materialized DOM.
    pub fn load_for_scan(&self, id: SessionId) -> Result<Arc<SessionSnapshot>, SessionError> {
        self.load(id).map(Arc::new)
    }

    /// Read only the session's first header record without parsing its entries.
    pub fn read_session_header(
        &self,
        id: SessionId,
    ) -> Result<(SessionId, u64, SessionMetadata), SessionError> {
        let _lock = self.lock(id, LockKind::Shared)?;
        let path = self.session_path(id);
        let file = file_replace::open(&path, File::options().read(true)).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                SessionError::SessionNotFound(id)
            } else {
                SessionError::io(path.clone(), source)
            }
        })?;
        let mut reader = BufReader::new(file).take(MAX_SESSION_HEADER_SCAN_BYTES + 1);
        let mut buffer = Vec::new();
        let mut line_number = 0usize;
        while let Some(line) = read_record_line(&mut reader, &mut buffer, &path)? {
            line_number += 1;
            if reader.limit() == 0 {
                return Err(SessionError::InvalidRecordSequence {
                    path,
                    line: line_number,
                    message: "header record exceeds scan limit".into(),
                });
            }
            if line.trim().is_empty() {
                continue;
            }
            let record: DiskRecord =
                nesting::from_str(line).map_err(|source| SessionError::InvalidJsonLine {
                    path: path.clone(),
                    line: line_number,
                    source,
                })?;
            let version = record.version();
            if version != SESSION_SCHEMA_VERSION {
                return Err(SessionError::UnsupportedVersion {
                    path,
                    line: line_number,
                    version,
                });
            }
            return match record {
                DiskRecord::Header {
                    id: header_id,
                    created_at_ms,
                    metadata,
                    ..
                } => {
                    if header_id != id {
                        return Err(SessionError::SessionIdMismatch {
                            path,
                            expected: id,
                            actual: header_id,
                        });
                    }
                    Ok((header_id, created_at_ms, metadata))
                }
                _ => Err(SessionError::InvalidRecordSequence {
                    path,
                    line: line_number,
                    message: "first record must be a header".into(),
                }),
            };
        }
        Err(SessionError::InvalidRecordSequence {
            path,
            line: 1,
            message: "session file is empty".into(),
        })
    }

    /// Load or incrementally extend the compact byte-offset index for `id`.
    pub(crate) fn load_index(
        &self,
        id: SessionId,
    ) -> Result<Arc<index::IndexedSession>, SessionError> {
        let _lock = self.lock(id, LockKind::Shared)?;
        let path = self.session_path(id);
        let mut file = self.open_session_file(id, &path)?;
        self.load_index_locked(id, &path, &mut file)
    }

    /// Seek and deserialize specific indexed entries from `id`.
    pub(crate) fn read_indexed_entries(
        &self,
        id: SessionId,
        index: &index::IndexedSession,
        indices: &[u32],
    ) -> Result<Vec<SessionEntry>, SessionError> {
        if indices.is_empty() {
            return Ok(Vec::new());
        }
        let _lock = self.lock(id, LockKind::Shared)?;
        let path = self.session_path(id);
        let mut file = self.open_session_file(id, &path)?;
        index::read_entries_at_offsets(&mut file, &path, index, indices)
    }

    /// Load `id`'s byte-offset index and execute `read` with both the index and
    /// the open, shared-locked file so callers can seek only needed entries in
    /// one lock acquisition.
    pub(crate) fn with_indexed_session<T>(
        &self,
        id: SessionId,
        read: impl FnOnce(&index::IndexedSession, &mut File, &Path) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        let _lock = self.lock(id, LockKind::Shared)?;
        let path = self.session_path(id);
        let mut file = self.open_session_file(id, &path)?;
        let index = self.load_index_locked(id, &path, &mut file)?;
        read(&index, &mut file, &path)
    }

    /// Read a history page ending at the active leaf (`before == None`) or
    /// strictly before `before` without materializing entries outside the page.
    pub(crate) fn read_history_page_before(
        &self,
        id: SessionId,
        before: Option<EntryId>,
        limit: NonZeroUsize,
        target_bytes: usize,
    ) -> Result<
        (
            Arc<index::IndexedSession>,
            crate::runtime::SessionHistoryPage,
        ),
        SessionError,
    > {
        let _lock = self.lock(id, LockKind::Shared)?;
        let path = self.session_path(id);
        let mut file = self.open_session_file(id, &path)?;
        let index = self.load_index_locked(id, &path, &mut file)?;
        let page =
            index::read_history_page_before(&mut file, &path, &index, before, limit, target_bytes)?;
        Ok((index, page))
    }

    fn open_session_file(&self, id: SessionId, path: &Path) -> Result<File, SessionError> {
        file_replace::open(path, File::options().read(true)).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                SessionError::SessionNotFound(id)
            } else {
                SessionError::io(path.to_path_buf(), source)
            }
        })
    }

    fn load_index_locked(
        &self,
        id: SessionId,
        path: &Path,
        file: &mut File,
    ) -> Result<Arc<index::IndexedSession>, SessionError> {
        let metadata = file
            .metadata()
            .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
        let stamp = FileStamp::from_metadata(&metadata);
        let cached = self
            .indexed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(id);
        let indexed = match cached {
            Some(cached) if cached.is_current(stamp) => cached,
            Some(cached) => match index::extend_indexed(cached, file, path, stamp) {
                Some(extended) => extended,
                None => index::index_whole(file, path, id, stamp)?,
            },
            None => index::index_whole(file, path, id, stamp)?,
        };
        self.remember_loaded_state(
            id,
            indexed.stamp,
            indexed.complete_len,
            indexed.index.entries.len(),
            indexed.index.active_leaf,
        );
        let result = Arc::clone(&indexed.index);
        let evicted = self
            .indexed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, indexed);
        drop(evicted);
        Ok(result)
    }

    /// Record a cleanly loaded file as known, so the next append to it does not
    /// read the log again. A torn final record must be repaired by a rewrite
    /// first, so such a file is not recorded.
    fn remember_loaded_state(
        &self,
        id: SessionId,
        stamp: FileStamp,
        complete_len: u64,
        entry_count: usize,
        active_leaf: Option<EntryId>,
    ) {
        if complete_len != stamp.len {
            return;
        }
        self.appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                AppendedFileState {
                    stamp,
                    entry_count,
                    active_leaf,
                },
            );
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
            .find(|(_, path, id)| scan_session_metadata(path, *id).is_some())
            .map(|(_, _, id)| id))
    }

    /// Read only the header for discovery. If it could not be scanned,
    /// callers can still use `load` to validate the full file.
    pub fn scan_session_metadata(&self, id: SessionId) -> Option<SessionMetadata> {
        scan_session_metadata(&self.session_path(id), id)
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
                && entry.path() == self.session_path(id)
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
            let Ok(summary) = self.session_summary(id) else {
                continue;
            };
            sessions.push((summary, modified));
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

    /// Summarize one persisted session without building its entries.
    ///
    /// The record sequence is validated exactly as [`SessionStore::load`]
    /// validates it, but entry payloads are skipped except for the few message
    /// fields the summary reports, so listing long sessions stays cheap.
    pub fn session_summary(&self, id: SessionId) -> Result<SessionSummary, SessionError> {
        let _lock = self.lock(id, LockKind::Shared)?;
        let path = self.session_path(id);
        let file = File::open(&path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                SessionError::SessionNotFound(id)
            } else {
                SessionError::io(path.clone(), source)
            }
        })?;
        summary::read_summary(BufReader::new(file), &path, id)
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
    /// written into this store, so the returned snapshot can be loaded and
    /// resumed by its ID: the exported session ID, creation time, metadata
    /// (including the `cwd` header), entries, and active leaf are all
    /// preserved. Only recorded permissions, plan mode and additional folders
    /// stay out of force, because the file can come from anyone. An ID this
    /// store already contains fails with
    /// [`SessionError::SessionAlreadyExists`], matching
    /// [`SessionStore::create_with_id`].
    pub fn import_jsonl(&self, reader: impl Read) -> Result<SessionSnapshot, SessionError> {
        self.import_session(SessionImport::read_jsonl(reader)?)
    }

    /// Write an import that was already validated with [`SessionImport::read_jsonl`].
    pub fn import_session(&self, import: SessionImport) -> Result<SessionSnapshot, SessionError> {
        let mut snapshot = import.0;
        snapshot.set_permissions_aside();
        let id = snapshot.id;
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let path = self.session_path(id);
        match fs::symlink_metadata(&path) {
            Ok(_) => return Err(SessionError::SessionAlreadyExists(id)),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(SessionError::io(path, source)),
        }
        self.persist(&snapshot)?;
        self.note_created(id);
        Ok(snapshot)
    }

    /// Delete a persisted session file.
    ///
    /// The session is held under an exclusive lock while `<id>.jsonl`, its
    /// checkpoint records and its workflow records are removed. The lock file
    /// remains so concurrent callers that opened it before the deletion still
    /// synchronize with new callers.
    pub fn delete_session(&self, id: SessionId) -> Result<(), SessionError> {
        let _writer = self.try_session_writer(id)?;
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let path = self.session_path(id);
        let result = match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                Err(SessionError::SessionNotFound(id))
            }
            Err(source) => Err(SessionError::io(path, source)),
        };
        self.appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        let removed = self
            .indexed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(id);
        drop(removed);
        if result.is_ok() || matches!(&result, Err(SessionError::SessionNotFound(_))) {
            // The records name files of the project.
            crate::runtime::session_checkpoint::remove_records(self, id).map_err(|error| {
                SessionError::io(
                    self.checkpoints_dir.clone().unwrap_or_default(),
                    std::io::Error::other(error),
                )
            })?;
            let storage = self.workflow_storage(id);
            let remove = || -> anyhow::Result<()> {
                if let Some(connection) = super::state::open_existing(&storage.database)? {
                    connection.execute(
                        "DELETE FROM workflow_runs WHERE session_id = ?1",
                        [id.to_string()],
                    )?;
                }
                Ok(())
            };
            remove().map_err(|error| {
                SessionError::io(storage.database, std::io::Error::other(error))
            })?;
        }
        if result.is_ok() {
            self.note_list_change();
        }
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
        self.update_display_name(id, name.into(), false).map(|_| ())
    }

    /// Name an unnamed session, returning its existing name if another writer already set one.
    pub fn set_display_name_if_unnamed(
        &self,
        id: SessionId,
        name: impl Into<String>,
    ) -> Result<Option<String>, SessionError> {
        self.update_display_name(id, name.into(), true)
    }

    fn update_display_name(
        &self,
        id: SessionId,
        name: String,
        only_if_unnamed: bool,
    ) -> Result<Option<String>, SessionError> {
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let mut snapshot = self.load_unlocked(id)?;
        if only_if_unnamed && let Some(existing) = snapshot.display_name() {
            return Ok(Some(existing.to_owned()));
        }
        let on_disk = OnDiskSessionState::capture(&snapshot);
        let metadata = snapshot
            .metadata
            .0
            .as_object_mut()
            .ok_or(SessionError::MetadataNotObject(id))?;
        metadata.insert("name".into(), Value::String(name));
        self.persist_with_on_disk(&snapshot, Some(&on_disk))?;
        self.note_list_change();
        Ok(None)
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
        self.note_list_change();
        Ok(true)
    }

    /// Remove a retried failure under the caller's session writer. Keep the node
    /// ID stable for labels, pagination and other entries referencing this node.
    pub(crate) fn clear_retry_error(
        &self,
        id: SessionId,
        target: EntryId,
    ) -> anyhow::Result<SessionSnapshot> {
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let mut snapshot = self.load_unlocked(id)?;
        let branch = snapshot.active_branch()?;
        let index = branch.iter().rposition(|entry| entry.kind == "message");
        let Some(index) = index.filter(|&i| branch[i].id == target) else {
            anyhow::bail!("the failed turn is no longer current");
        };
        let tail: HashSet<_> = branch[index..].iter().map(|entry| entry.id).collect();
        anyhow::ensure!(
            !snapshot.entries.iter().any(|entry| {
                entry.parent_id.is_some_and(|id| tail.contains(&id)) && !tail.contains(&entry.id)
            }),
            "the failed turn is shared with another branch"
        );
        for entry in &branch[index + 1..] {
            if entry.kind == "context_edit"
                && entry.data["excludeEntryIds"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&serde_json::json!(target)))
            {
                anyhow::bail!("the failed turn is already being retried");
            }
        }
        let entry = snapshot
            .entries
            .iter_mut()
            .find(|entry| entry.id == target)
            .expect("checked active entry");
        anyhow::ensure!(
            entry.data["type"] == "assistant" && entry.data["payload"]["stop_reason"] == "error",
            "only a failed assistant entry can be retried"
        );
        let payload = &mut entry.data["payload"];
        if payload["text"].is_string() && payload["text"] == payload["replay"]["errorMessage"] {
            payload["text"] = Value::from("");
        }
        let has_output = payload["text"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
            || payload["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty())
            || payload["replay"]["content"]
                .as_array()
                .is_some_and(|items| !items.is_empty());
        if has_output {
            payload["stop_reason"] = Value::from("stop");
            if let Some(replay) = payload["replay"].as_object_mut() {
                replay.remove("errorMessage");
                replay.insert("stopReason".into(), Value::from("stop"));
            }
            if let Some(data) = entry.data.as_object_mut() {
                data.remove("vanoraRetry");
            }
        } else {
            entry.kind = "retry_marker".into();
            entry.data = serde_json::json!({});
        }
        self.persist(&snapshot)?;
        Ok(snapshot)
    }

    /// Commit a model change only if the branch the user reviewed is still active.
    pub(crate) fn change_saved_model(
        &self,
        id: SessionId,
        expected_leaf: Option<EntryId>,
        data: Value,
    ) -> Result<bool, SessionError> {
        let _writer = self.try_session_writer(id)?;
        let _lock = self.lock(id, LockKind::Exclusive)?;
        let mut snapshot = self.load_unlocked(id)?;
        if snapshot.active_leaf != expected_leaf {
            return Ok(false);
        }
        let on_disk = OnDiskSessionState::capture(&snapshot);
        snapshot.push_entry("model_change".into(), data);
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
        if FileStamp::from_metadata(&metadata) != known.stamp {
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
            DiskRecord::entry(&entry),
            DiskRecord::ActiveLeaf {
                version: SESSION_SCHEMA_VERSION,
                entry_id: Some(entry.id),
            },
        ] {
            serde_json::to_writer(&mut buffer, &record).map_err(SessionError::Serialize)?;
            buffer.push(b'\n');
        }
        let mut file = match file_replace::open(&path, File::options().read(true).append(true)) {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(SessionError::io(path.clone(), source)),
        };
        let opened = file
            .metadata()
            .map_err(|source| SessionError::io(path.clone(), source))?;
        if FileStamp::from_metadata(&opened) != known.stamp {
            return Ok(None);
        }
        file.write_all(&buffer)
            .map_err(|source| SessionError::io(path.clone(), source))?;
        // The file already existed and its directory entry was synced when it
        // was created or replaced, so only the appended bytes and the new
        // length need to reach the disk; `sync_data` covers both.
        file.sync_data()
            .map_err(|source| SessionError::io(path.clone(), source))?;
        let new_stamp = file
            .metadata()
            .or_else(|_| fs::metadata(&path))
            .map(|metadata| FileStamp::from_metadata(&metadata))
            .unwrap_or(FileStamp {
                len: known.stamp.len.saturating_add(buffer.len() as u64),
                ..known.stamp
            });
        self.appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                AppendedFileState {
                    stamp: new_stamp,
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
                    stamp: FileStamp::from_metadata(&metadata),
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

    /// Continue the currently selected branch by loading its snapshot. Every
    /// session that runs again is opened through this call, so a file from
    /// outside the user's stores is taken over here.
    pub fn continue_active(&self, id: SessionId) -> Result<SessionSnapshot, SessionError> {
        self.take_over(id)?;
        self.load(id)
    }

    /// Continue the currently selected branch using the compact byte-offset
    /// index without materializing the full JSON DOM.
    pub(crate) fn continue_active_indexed(
        &self,
        id: SessionId,
    ) -> Result<Arc<index::IndexedSession>, SessionError> {
        self.take_over(id)?;
        self.load_index(id)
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

    /// Commit the return point and branch change together, provided the session
    /// still matches the preview used to prepare the workspace transaction.
    pub(crate) fn commit_checkpoint(
        &self,
        expected: &SessionSnapshot,
        leaf: Option<EntryId>,
        data: Value,
    ) -> Result<bool, SessionError> {
        let _lock = self.lock(expected.id, LockKind::Exclusive)?;
        let mut snapshot = self.load_unlocked(expected.id)?;
        if snapshot.active_leaf != expected.active_leaf
            || snapshot.entries.len() != expected.entries.len()
        {
            return Ok(false);
        }
        let on_disk = OnDiskSessionState::capture(&snapshot);
        snapshot.apply_branch_navigation(leaf, [("workspace_checkpoint".into(), data)])?;
        self.persist_with_on_disk(&snapshot, Some(&on_disk))?;
        Ok(true)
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
        let file = file_replace::open(path, File::options().read(true)).map_err(|source| {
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
        reader: impl BufRead,
        path: &Path,
        expected_id: Option<SessionId>,
    ) -> Result<SessionSnapshot, SessionError> {
        let mut validator = RecordValidator::default();
        let mut snapshot = None;
        Self::read_record_lines(
            reader,
            path,
            expected_id,
            &mut validator,
            &mut snapshot,
            |_| {},
        )?;
        validator.finish(snapshot, path)
    }

    /// Apply each line of `reader` to `snapshot` until the end of the input or
    /// a torn final record, and return the bytes of the complete lines read.
    /// `on_complete_line` sees every line that ends with a line feed.
    fn read_record_lines(
        mut reader: impl BufRead,
        path: &Path,
        expected_id: Option<SessionId>,
        validator: &mut RecordValidator,
        snapshot: &mut Option<SessionSnapshot>,
        mut on_complete_line: impl FnMut(&str),
    ) -> Result<u64, SessionError> {
        let mut buffer = Vec::new();
        let mut complete = 0u64;
        while let Some(line) = read_record_line(&mut reader, &mut buffer, path)? {
            if let RecordLine::TornTail = validator.apply(snapshot, line, path, expected_id)? {
                break;
            }
            if line.ends_with('\n') {
                complete = complete.saturating_add(line.len() as u64);
                on_complete_line(line);
            }
        }
        Ok(complete)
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

        snapshot
            .write_jsonl(&mut temp)
            .map_err(|error| match error {
                SessionError::Export(source) => SessionError::io(path.clone(), source),
                other => other,
            })?;
        temp.as_file()
            .sync_all()
            .map_err(|source| SessionError::io(path.clone(), source))?;

        file_replace::persist(temp, &path)
            .map_err(|error| SessionError::io(path.clone(), error.error))?;
        sync_directory(&self.sessions_dir)
            .map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
        let evicted = self
            .indexed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(snapshot.id);
        drop(evicted);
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

        let mut file = match file_replace::open(path, File::options().read(true).append(true)) {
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
            serde_json::to_writer(&mut buffer, &DiskRecord::entry(entry))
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
        // Appending leaves the directory entry unchanged; it was synced when
        // the file was created or replaced.
        file.sync_data()
            .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
        Ok(true)
    }

    /// Acquire ownership of a session's conversation writes without waiting.
    /// Readers may continue to use the separate JSONL I/O lock.
    pub fn try_session_writer(&self, id: SessionId) -> Result<SessionWriter, SessionError> {
        fs::create_dir_all(&self.sessions_dir)
            .map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
        let path = self.sessions_dir.join(format!("{id}.writer.lock"));
        let file = open_lock(&path)?;
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(SessionWriter {
                _lock: SessionLock { file },
            }),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                Err(SessionError::WriterBusy(id))
            }
            Err(source) => Err(SessionError::io(path, source)),
        }
    }

    fn lock(&self, id: SessionId, kind: LockKind) -> Result<SessionLock, SessionError> {
        fs::create_dir_all(&self.sessions_dir)
            .map_err(|source| SessionError::io(self.sessions_dir.clone(), source))?;
        let lock_path = self.sessions_dir.join(format!("{id}.lock"));
        let file = open_lock(&lock_path)?;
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

    /// Storage for the workflow records owned by this session directory.
    pub(crate) fn workflow_storage(&self, session: SessionId) -> super::state::WorkflowStorage {
        super::state::WorkflowStorage {
            database: self.workflow_database(),
            session,
        }
    }

    pub(crate) fn workflow_database(&self) -> PathBuf {
        let directory = if self
            .sessions_dir
            .file_name()
            .is_some_and(|name| name == "sessions")
        {
            self.sessions_dir
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(&self.sessions_dir)
        } else {
            &self.sessions_dir
        };
        super::state::path(directory)
    }

    fn read_dir(&self) -> Result<Option<fs::ReadDir>, SessionError> {
        match fs::read_dir(&self.sessions_dir) {
            Ok(entries) => Ok(Some(entries)),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(SessionError::io(self.sessions_dir.clone(), source)),
        }
    }
}

fn open_lock(path: &Path) -> Result<File, SessionError> {
    file_replace::open(
        path,
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true),
    )
    .map_err(|source| SessionError::io(path.to_path_buf(), source))
}

fn session_id_from_path(path: &Path) -> Option<SessionId> {
    path.file_name()?
        .to_str()?
        .strip_suffix(".jsonl")?
        .parse()
        .ok()
}

/// A crash can split a multibyte character in the last JSONL record.
fn read_record_line<'a>(
    reader: &mut impl BufRead,
    buffer: &'a mut Vec<u8>,
    path: &Path,
) -> Result<Option<&'a str>, SessionError> {
    buffer.clear();
    if reader
        .read_until(b'\n', buffer)
        .map_err(|source| SessionError::io(path.to_path_buf(), source))?
        == 0
    {
        return Ok(None);
    }
    match std::str::from_utf8(buffer) {
        Ok(line) => Ok(Some(line)),
        Err(_) if !buffer.ends_with(b"\n") => Ok(None),
        Err(error) => Err(SessionError::io(
            path.to_path_buf(),
            std::io::Error::new(std::io::ErrorKind::InvalidData, error),
        )),
    }
}

fn scan_session_metadata(path: &Path, expected_id: SessionId) -> Option<SessionMetadata> {
    let file = File::open(path).ok()?;
    // The extra byte distinguishes a header at the limit from a truncated one.
    let mut reader = BufReader::new(file).take(MAX_SESSION_HEADER_SCAN_BYTES + 1);
    let mut line = String::new();
    while let Ok(1..) = reader.read_line(&mut line) {
        if reader.limit() == 0 {
            return None;
        }
        if line.trim().is_empty() {
            line.clear();
            continue;
        }
        return match serde_json::from_str(&line).ok()? {
            DiskRecord::Header {
                version: SESSION_SCHEMA_VERSION,
                id,
                metadata,
                ..
            } if id == expected_id => Some(metadata),
            _ => None,
        };
    }
    None
}

/// An exclusive conversation writer, released when dropped.
#[derive(Debug)]
pub struct SessionWriter {
    _lock: SessionLock,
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
    fn entry(entry: &SessionEntry) -> Self {
        let mut entry = entry.clone();
        nesting::limit(&mut entry.data);
        Self::Entry {
            version: SESSION_SCHEMA_VERSION,
            entry,
        }
    }

    fn version(&self) -> u32 {
        match self {
            Self::Header { version, .. }
            | Self::Entry { version, .. }
            | Self::ActiveLeaf { version, .. } => *version,
        }
    }
}

/// What one line contributed to a record sequence.
enum RecordLine {
    Applied,
    Blank,
    /// A partial final record left by an interrupted append. Reading stops
    /// here and the last complete checkpoint stands.
    TornTail,
}

/// Validation state of one session JSONL record sequence.
///
/// Lines are applied one at a time, so a reader that already holds a parsed
/// prefix of a file can continue it with only the appended lines.
#[derive(Debug, Clone, Default)]
struct RecordValidator {
    seen_entry_ids: HashSet<EntryId>,
    saw_head: bool,
    line_number: usize,
}

impl RecordValidator {
    fn apply(
        &mut self,
        snapshot: &mut Option<SessionSnapshot>,
        line: &str,
        path: &Path,
        expected_id: Option<SessionId>,
    ) -> Result<RecordLine, SessionError> {
        self.line_number += 1;
        let line_number = self.line_number;
        if line.trim().is_empty() {
            return Ok(RecordLine::Blank);
        }
        let record: DiskRecord = match nesting::from_str(line) {
            Ok(record) => record,
            // A crash during an append can leave a partial final record.
            // Ignore that tail and use the last complete checkpoint.
            Err(_) if !line.ends_with('\n') => return Ok(RecordLine::TornTail),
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
                *snapshot = Some(SessionSnapshot {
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
                if self.seen_entry_ids.contains(&entry.id) {
                    return Err(SessionError::InvalidRecordSequence {
                        path: path.to_path_buf(),
                        line: line_number,
                        message: format!("duplicate entry ID {}", entry.id),
                    });
                }
                if let Some(parent_id) = entry.parent_id
                    && !self.seen_entry_ids.contains(&parent_id)
                {
                    return Err(SessionError::InvalidRecordSequence {
                        path: path.to_path_buf(),
                        line: line_number,
                        message: format!("parent entry {parent_id} is missing or appears later"),
                    });
                }
                self.seen_entry_ids.insert(entry.id);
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
                    && !self.seen_entry_ids.contains(&entry_id)
                {
                    return Err(SessionError::InvalidRecordSequence {
                        path: path.to_path_buf(),
                        line: line_number,
                        message: format!("active leaf {entry_id} does not exist"),
                    });
                }
                current.active_leaf = entry_id;
                self.saw_head = true;
            }
        }
        Ok(RecordLine::Applied)
    }

    /// Check that the sequence read so far is a complete session.
    fn finish(
        &self,
        snapshot: Option<SessionSnapshot>,
        path: &Path,
    ) -> Result<SessionSnapshot, SessionError> {
        let snapshot = snapshot.ok_or_else(|| SessionError::InvalidRecordSequence {
            path: path.to_path_buf(),
            line: 1,
            message: "session file is empty".into(),
        })?;
        if !self.saw_head {
            return Err(SessionError::InvalidRecordSequence {
                path: path.to_path_buf(),
                line: self.line_number,
                message: "active-leaf record is missing".into(),
            });
        }
        Ok(snapshot)
    }
}

/// The last bytes of one line, kept to recognize where a parsed prefix ends.
fn line_tail(line: &str) -> Vec<u8> {
    let bytes = line.as_bytes();
    bytes[bytes.len().saturating_sub(PARSED_TAIL_CHECK_BYTES)..].to_vec()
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
    #[error("session {0} is open for writing in another runtime")]
    WriterBusy(SessionId),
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

static AGENT_DIR_OVERRIDE: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();

fn agent_dir_override_lock() -> &'static RwLock<Option<PathBuf>> {
    AGENT_DIR_OVERRIDE.get_or_init(|| RwLock::new(None))
}

fn expand_tilde_path(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if text == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
        return path;
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\"))
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    path
}

/// Set or clear the process-wide `--agent-dir` override.
pub fn set_agent_dir_override(dir: Option<PathBuf>) {
    let normalized = dir
        .filter(|path| !path.as_os_str().is_empty())
        .map(expand_tilde_path);
    *agent_dir_override_lock()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = normalized;
}

/// Return the active agent directory when set via `--agent-dir` or `VANORA_AGENT_DIR`.
pub fn explicit_agent_dir() -> Option<PathBuf> {
    if let Some(override_dir) = agent_dir_override_lock()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        return Some(override_dir);
    }
    std::env::var_os("VANORA_AGENT_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .map(expand_tilde_path)
}

/// Resolve the user's Vanora agent data directory (`--agent-dir`, `VANORA_AGENT_DIR`, or `~/.vanora`).
pub fn resolve_agent_dir() -> Result<PathBuf, SessionError> {
    if let Some(dir) = explicit_agent_dir() {
        return Ok(dir);
    }
    let home = home_dir().ok_or(SessionError::HomeDirectoryUnavailable)?;
    Ok(home.join(".vanora"))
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
    fn manual_retry_removes_only_the_target_failure_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::project(dir.path());
        let id = store.create(SessionMetadata::empty()).unwrap().id;
        let prompt = store
            .append(id, "message", json!({"type":"user","payload":"go"}))
            .unwrap();
        let failure = |text: &str| {
            json!({"type":"assistant","payload":{
                "stop_reason":"error","text":text,"tool_calls":[],"replay":{"stopReason":"error","errorMessage":"disconnected","content":[]}
            }})
        };
        let first = store.append(id, "message", failure("")).unwrap();
        let note = store
            .append(
                id,
                "context_edit",
                json!({"reason":"auto_retry","excludeEntryIds":[first.id]}),
            )
            .unwrap();
        let last = store.append(id, "message", failure("")).unwrap();
        assert!(store.clear_retry_error(id, first.id).is_err());
        store.clear_retry_error(id, last.id).unwrap();
        let reloaded = SessionStore::project(dir.path()).load(id).unwrap();
        assert_eq!(reloaded.entries[..3], [prompt, first, note]);
        assert!(
            !reloaded
                .entries
                .iter()
                .any(|e| e.id == last.id && e.kind == "message")
        );
        assert!(store.clear_retry_error(id, last.id).is_err());
        let partial = store
            .append(id, "message", failure("partial answer"))
            .unwrap();
        store.clear_retry_error(id, partial.id).unwrap();
        let saved = store.load(id).unwrap();
        let payload = &saved.entries.last().unwrap().data["payload"];
        assert_eq!(payload["text"], "partial answer");
        assert!(payload["replay"].get("errorMessage").is_none());
        assert_ne!(payload["stop_reason"], "error");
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
        for record in [
            entry(existing, Some(unseen)),
            entry(unseen, Some(unseen)),
            DiskRecord::ActiveLeaf {
                version: SESSION_SCHEMA_VERSION,
                entry_id: Some(unseen),
            },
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
                ..
            } = error
            else {
                panic!("unexpected session error: {error:?}");
            };
            assert_eq!(error_path, path);
            assert_eq!(line, 3);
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
        assert!(matches!(
            store.create_with_id(id, SessionMetadata::empty(), None),
            Err(SessionError::SessionAlreadyExists(existing)) if existing == id
        ));
        assert_eq!(store.load(id).unwrap(), created);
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
    fn appends_preserve_the_log_prefix_and_chain() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let first = store.append(session.id, "message", json!("first")).unwrap();
        let path = store.session_path(session.id);
        let prefix = fs::read(&path).unwrap();
        let link = directory.path().join("original.jsonl");
        fs::hard_link(&path, &link).unwrap();

        let second = store
            .append(session.id, "message", json!("second"))
            .unwrap();
        let third = store.append(session.id, "message", json!("third")).unwrap();
        let log = fs::read(&path).unwrap();
        assert!(log.starts_with(&prefix));
        assert_eq!(
            fs::read(&link).unwrap(),
            log,
            "appends must extend the inode instead of rewriting it"
        );

        let loaded = store.load(session.id).unwrap();
        let texts = loaded
            .entries
            .iter()
            .map(|entry| entry.data.as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(texts, ["first", "second", "third"]);
        assert_eq!(loaded.entries[0].parent_id, None);
        assert_eq!(loaded.entries[1].parent_id, Some(first.id));
        assert_eq!(loaded.entries[2].parent_id, Some(second.id));
        assert_eq!(loaded.active_leaf, Some(third.id));

        let mut expected_suffix = Vec::new();
        for entry in [&second, &third] {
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
                serde_json::to_writer(&mut expected_suffix, &record).unwrap();
                expected_suffix.push(b'\n');
            }
        }
        assert_eq!(&log[prefix.len()..], expected_suffix.as_slice());

        let rewrite_directory = tempfile::tempdir().unwrap();
        let rewrite_store = SessionStore::from_data_dir(rewrite_directory.path());
        rewrite_store.create_snapshot(&session).unwrap();
        rewrite_store.persist(&loaded).unwrap();
        assert_eq!(rewrite_store.load(session.id).unwrap(), loaded);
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
    fn listings_ignore_files_with_an_alias_spelling_of_a_session_id() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let path = store.session_path(session.id);
        fs::copy(
            &path,
            path.with_file_name(format!("{}.jsonl", session.id.0.simple())),
        )
        .unwrap();
        assert_eq!(store.list_session_ids().unwrap(), [session.id]);
        assert_eq!(store.list_sessions().unwrap().len(), 1);
    }

    #[test]
    fn torn_multibyte_tail_can_be_listed_resumed_and_repaired() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let path = store.session_path(session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"type\":\"entry\",\"text\":\"\xe4\xb8")
            .unwrap();
        drop(file);
        assert_eq!(store.load_shared(session.id).unwrap().as_ref(), &session);
        assert_eq!(store.list_sessions().unwrap().len(), 1);
        let entry = store.append(session.id, "message", json!("saved")).unwrap();
        assert_eq!(store.load(session.id).unwrap().active_leaf, Some(entry.id));

        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"\xe4\xb8\n").unwrap();
        assert!(store.load(session.id).is_err());
        assert!(store.session_summary(session.id).is_err());
    }

    /// serde_json hands over values that it cannot read again inside of a record.
    #[test]
    fn deeply_nested_data_does_not_make_a_session_unreadable() {
        /// Undo that a deep part is stored as JSON text.
        fn restored(value: &Value) -> Value {
            match value {
                Value::Array(items) => json!([restored(&items[0])]),
                Value::String(text) if text != "end" => serde_json::from_str(text).unwrap(),
                value => value.clone(),
            }
        }

        let nested = |levels| (0..levels).fold(json!("end"), |value, _| json!([value]));
        let call = |input: &Value| json!({"payload": {"tool_calls": [{"input": input}]}});
        let (deep, shallow) = (nested(127), nested(60));
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();

        // Earlier versions stored such a value as it was.
        let old = SessionEntry {
            id: EntryId::new(),
            parent_id: None,
            created_at_ms: 1,
            kind: "message".to_owned(),
            data: call(&deep),
        };
        let mut file = OpenOptions::new()
            .append(true)
            .open(store.session_path(session.id))
            .unwrap();
        for record in [
            DiskRecord::Entry {
                version: SESSION_SCHEMA_VERSION,
                entry: old.clone(),
            },
            DiskRecord::ActiveLeaf {
                version: SESSION_SCHEMA_VERSION,
                entry_id: Some(old.id),
            },
        ] {
            serde_json::to_writer(&mut file, &record).unwrap();
            file.write_all(b"\n").unwrap();
        }
        drop(file);

        // The first append reads the log, the next two do not, and a new name rewrites the file.
        for input in [&deep, &shallow, &deep] {
            store.append(session.id, "message", call(input)).unwrap();
            store.load(session.id).unwrap();
            store.session_summary(session.id).unwrap();
        }
        store.set_display_name(session.id, "renamed").unwrap();

        let loaded = store.load(session.id).unwrap();
        let inputs = loaded
            .entries
            .iter()
            .map(|entry| &entry.data["payload"]["tool_calls"][0]["input"])
            .collect::<Vec<_>>();
        assert_eq!(inputs[2], &shallow);
        assert_eq!(
            inputs.into_iter().map(restored).collect::<Vec<_>>(),
            [deep.clone(), deep.clone(), shallow, deep]
        );
    }

    /// Virus scanners and backup tools read a file that changed, and many do not let others write
    /// to it in the meantime.
    #[cfg(windows)]
    #[test]
    fn a_session_is_saved_while_another_program_reads_the_folder() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let message = store.append(session.id, "message", json!(0)).unwrap();
        let saved = AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !saved.load(Ordering::Relaxed) {
                    for entry in fs::read_dir(store.sessions_dir())
                        .into_iter()
                        .flatten()
                        .flatten()
                    {
                        // Opening a file fails while the store writes to it.
                        if let Ok(mut file) = File::options()
                            .read(true)
                            .share_mode(FILE_SHARE_READ)
                            .open(entry.path())
                        {
                            let _ = file.read_to_end(&mut Vec::new());
                        }
                    }
                }
            });
            // The two calls append in different ways. A single one can fall between two reads.
            let result = (1..=25).try_for_each(|count| {
                store.append(session.id, "message", json!(count))?;
                store.append_label_change(session.id, message.id, Some("first"))?;
                Ok::<_, SessionError>(())
            });
            saved.store(true, Ordering::Relaxed);
            result
        });
        result.unwrap();
        assert_eq!(store.load(session.id).unwrap().entries.len(), 51);
    }

    #[test]
    fn import_rejects_a_file_that_is_not_a_session_export() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());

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
    }

    #[test]
    fn shared_loads_observe_same_length_atomic_rewrite_immediately() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let other = SessionStore::from_data_dir(directory.path());
        let session = store
            .create(SessionMetadata::new(json!({"name": "alpha"})))
            .unwrap();
        store.append(session.id, "message", json!("entry")).unwrap();
        assert_eq!(
            store.load_shared(session.id).unwrap().display_name(),
            Some("alpha")
        );
        assert_eq!(
            other.load_shared(session.id).unwrap().display_name(),
            Some("alpha")
        );

        // Same-length atomic rewrite keeps the exact byte size and may share the same mtime tick.
        store.set_display_name(session.id, "bravo").unwrap();
        assert_eq!(
            store.load_shared(session.id).unwrap().display_name(),
            Some("bravo")
        );
        assert_eq!(
            store.load(session.id).unwrap().display_name(),
            Some("bravo")
        );
        #[cfg(unix)]
        assert_eq!(
            other.load_shared(session.id).unwrap().display_name(),
            Some("bravo")
        );

        // Longer atomic rewrite replacing a middle entry while keeping the header and tail
        // identical at the prior offset must still force a full reparse across inodes.
        let mut rewritten = store.load(session.id).unwrap();
        rewritten.entries[0].data = json!("updated-middle-entry-with-more-bytes");
        store.persist(&rewritten).unwrap();
        #[cfg(unix)]
        assert_eq!(
            other.load_shared(session.id).unwrap().entries[0].data,
            json!("updated-middle-entry-with-more-bytes")
        );
    }

    #[test]
    fn summaries_match_the_loaded_session() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store
            .create(SessionMetadata::new(json!({
                "name": "summarized",
                "cwd": "/work/project",
                "parentSession": "parent-id",
            })))
            .unwrap();
        let root = store
            .append(
                session.id,
                "message",
                json!({
                    "type": "user_at",
                    "payload": {"text": "branch\n  root", "timestamp": 1},
                    "vanoraRpcBash": false,
                }),
            )
            .unwrap();
        // This entry is left off the active branch by the fork below, so its
        // current creation time must not count as the last message time.
        store
            .append(
                session.id,
                "message",
                json!({"type": "user", "payload": "rpc bash", "vanoraRpcBash": true}),
            )
            .unwrap();
        store.fork(session.id, root.id).unwrap();
        store
            .append(
                session.id,
                "message",
                json!({
                    "type": "assistant",
                    "payload": {
                        "text": "   ",
                        "replay": {
                            "timestamp": 1_700_000_100_000u64,
                            "content": [
                                {"type": "toolCall", "arguments": {"text": "ignored"}},
                                {"type": "text", "text": " "},
                                {"type": "text", "text": "replayed   answer"},
                            ],
                        },
                    },
                }),
            )
            .unwrap();
        store
            .append(session.id, "goal_state", json!({"text": "not a message"}))
            .unwrap();
        store
            .append(
                session.id,
                "message",
                json!({"type": "user_with_images", "text": "own text", "timestamp": 5}),
            )
            .unwrap();

        let summary = store.session_summary(session.id).unwrap();
        assert_eq!(summary.id, session.id);
        assert_eq!(summary.cwd.as_deref(), Some("/work/project"));
        assert_eq!(
            summary.first_message_preview.as_deref(),
            Some("branch root")
        );
        assert_eq!(summary.last_message_at_ms, Some(1_700_000_100_000));

        // Without user text on the branch, the preview falls back to the first
        // assistant text, including text found only in the replay record.
        let assistant_only = store.create(SessionMetadata::empty()).unwrap();
        store
            .append(
                assistant_only.id,
                "message",
                json!({"type": "assistant", "payload": {"replay": {"content": [{"type": "text", "text": "from replay"}]}}}),
            )
            .unwrap();
        let summary = store.session_summary(assistant_only.id).unwrap();
        assert_eq!(
            summary.first_message_preview.as_deref(),
            Some("from replay")
        );
    }

    #[test]
    fn branch_remaps_compaction_first_kept_and_branch_summary_from_id() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let first = store
            .append(
                session.id,
                "message",
                json!({"type": "user", "payload": "one"}),
            )
            .unwrap();
        let second = store
            .append(
                session.id,
                "message",
                json!({"type": "user", "payload": "two"}),
            )
            .unwrap();
        store
            .append(
                session.id,
                COMPACTION_ENTRY_KIND,
                json!({
                    "summary": "checkpoint",
                    "firstKeptEntryId": second.id.to_string(),
                    "tokensBefore": 100,
                }),
            )
            .unwrap();
        store
            .append(
                session.id,
                BRANCH_SUMMARY_ENTRY_KIND,
                json!({
                    "fromId": first.id.to_string(),
                    "summary": "branch summary from retained entry",
                }),
            )
            .unwrap();
        let unmapped = EntryId::new();
        let leaf = store
            .append(
                session.id,
                BRANCH_SUMMARY_ENTRY_KIND,
                json!({
                    "fromId": unmapped.to_string(),
                    "summary": "branch summary from abandoned branch",
                }),
            )
            .unwrap();

        let branched = store.create_branch(session.id, Some(leaf.id)).unwrap();
        assert_eq!(branched.entries.len(), 5);
        let new_first = branched.entries[0].id;
        let new_second = branched.entries[1].id;
        assert_ne!(new_first, first.id);
        assert_ne!(new_second, second.id);

        let compaction = CompactionEntryData::from_entry(&branched.entries[2]).unwrap();
        assert_eq!(
            compaction.first_kept_entry_id.as_deref(),
            Some(new_second.to_string().as_str())
        );

        let retained_summary = BranchSummaryData::from_entry(&branched.entries[3]).unwrap();
        assert_eq!(retained_summary.from_id, new_first.to_string());

        let abandoned_summary = BranchSummaryData::from_entry(&branched.entries[4]).unwrap();
        assert_eq!(abandoned_summary.from_id, unmapped.to_string());
    }
}
