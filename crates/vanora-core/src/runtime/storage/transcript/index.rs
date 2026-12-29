// SPDX-License-Identifier: MIT

//! Compact byte-offset index for persisted session JSONL files.
//!
//! Building an [`IndexedSession`] validates the record sequence identically to
//! [`super::SessionStore::load`] while skipping large message payloads via
//! streaming `serde` visitors instead of materializing `serde_json::Value`
//! trees. Callers can walk branches, compute session statistics, read state,
//! and page history by seeking only the specific JSONL lines they need.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::marker::PhantomData;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::runtime::model::{
    COMPACTION_CHECKPOINT_STOP_REASON, RPC_BASH_ENTRY_FIELD, SERVER_COMPACTION_STOP_REASON,
};
use crate::runtime::persistence::ANNOUNCED_PERMISSIONS_FIELD;
use crate::runtime::session_read::{MODEL_USAGE_ENTRY_KIND, SessionStatsSnapshot};
use crate::runtime::side_question::SIDE_QUESTION_USAGE_REASON;
use crate::runtime::{RPC_BASH_DATA_FIELD, RUNTIME_NOTIFICATION_TYPE};

use super::{
    BRANCH_SUMMARY_ENTRY_KIND, COMPACTION_ENTRY_KIND, DiskRecord, EntryId, FileStamp,
    LABEL_ENTRY_KIND, SESSION_IMPORT_ENTRY_KIND, SESSION_SCHEMA_VERSION, SessionEntry,
    SessionError, SessionId, SessionMetadata, line_tail, nesting, read_record_line,
};

/// Maximum cached session indexes kept in memory. Each index holds ~80 bytes
/// per entry rather than full `serde_json::Value` DOM trees.
pub(super) const INDEXED_SESSION_CACHE_ENTRIES: usize = 16;
/// Maximum total indexed entries across all cached sessions.
pub(super) const INDEXED_SESSION_CACHE_MAX_TOTAL_ENTRIES: usize = 250_000;

/// Bitflags describing compact properties of a `"message"` entry.
pub(crate) mod msg_flags {
    pub(crate) const RPC_BASH: u16 = 1 << 0;
    pub(crate) const EXCLUDE_FROM_CONTEXT: u16 = 1 << 1;
    pub(crate) const HAS_MULTI_USER_AUTHOR: u16 = 1 << 2;
    pub(crate) const IS_LOCAL_CHECKPOINT: u16 = 1 << 3;
    pub(crate) const IS_SERVER_CHECKPOINT: u16 = 1 << 4;
    pub(crate) const STOP_REASON_ERROR: u16 = 1 << 5;
    pub(crate) const STOP_REASON_STEERED: u16 = 1 << 6;
    pub(crate) const STOP_IS_STOP: u16 = 1 << 7;
    pub(crate) const HAS_TEXT: u16 = 1 << 8;
    pub(crate) const TOUCHES_FILES: u16 = 1 << 9;
    pub(crate) const HAS_WORKFLOW_CALL: u16 = 1 << 10;
    pub(crate) const HAS_ANNOUNCED_PERMISSIONS: u16 = 1 << 11;
    pub(crate) const PERSONAL_DESKTOP_SCOPE: u16 = 1 << 12;
    pub(crate) const HAS_USER_FORK_CONTENT: u16 = 1 << 13;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexedMessageRole {
    User,
    Assistant,
    ToolResult,
    Developer,
    Notification,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IndexedMessageDigest {
    pub(crate) role: IndexedMessageRole,
    pub(crate) flags: u16,
    /// Index into [`IndexedSession::assistant_identities`], when an assistant
    /// replay record recorded `(provider, api, model)`.
    pub(crate) assistant_identity_idx: Option<u16>,
}

impl IndexedMessageDigest {
    pub(crate) fn has(self, flag: u16) -> bool {
        (self.flags & flag) != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexedEntryDigest {
    Message(IndexedMessageDigest),
    Compaction {
        first_kept_entry_id: Option<EntryId>,
    },
    BranchSummary {
        non_empty: bool,
    },
    CustomMessage {
        is_runtime_notification: bool,
        has_announced_permissions: bool,
    },
    ContextEdit,
    GoalState,
    TodoState,
    PlanState,
    PermissionState,
    CodeModeStore,
    ThinkingLevelChange,
    ModelChange,
    AgentSettingsChange,
    Label,
    WorkspaceAdditionalDirectories,
    SessionImport,
    ModelUsage {
        is_side_question: bool,
    },
    WorkspaceCheckpoint,
    HtmlPreview,
    Other,
}

impl IndexedEntryDigest {
    pub(crate) fn is_projected_message(self) -> bool {
        matches!(
            self,
            Self::Message(_)
                | Self::Compaction { .. }
                | Self::BranchSummary { non_empty: true }
                | Self::CustomMessage {
                    is_runtime_notification: true,
                    ..
                }
        )
    }

    pub(crate) fn has_announced_permissions(self) -> bool {
        match self {
            Self::Message(msg) => msg.has(msg_flags::HAS_ANNOUNCED_PERMISSIONS),
            Self::CustomMessage {
                has_announced_permissions,
                ..
            } => has_announced_permissions,
            _ => false,
        }
    }
}

/// Compact metadata and byte location for one entry in a persisted session file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IndexedEntry {
    pub(crate) id: EntryId,
    pub(crate) parent_id: Option<EntryId>,
    pub(crate) parent_idx: Option<u32>,
    pub(crate) created_at_ms: u64,
    pub(crate) file_offset: u64,
    pub(crate) line_len: u32,
    pub(crate) digest: IndexedEntryDigest,
}

/// Compact, append-extendable index of a persisted session file.
#[derive(Debug, Clone)]
pub(crate) struct IndexedSession {
    pub(crate) id: SessionId,
    pub(crate) created_at_ms: u64,
    pub(crate) metadata: SessionMetadata,
    pub(crate) entries: Vec<IndexedEntry>,
    pub(crate) by_id: HashMap<EntryId, u32>,
    pub(crate) active_leaf: Option<EntryId>,
    pub(crate) active_leaf_idx: Option<u32>,
    pub(crate) stats: SessionStatsSnapshot,
    /// Interned `provider/model` labels inherited along parent chains for stats.
    model_labels: Vec<Option<String>>,
    /// Per-entry index into `model_labels`, parallel to `entries`.
    entry_models: Vec<u32>,
    /// Interned `(provider, api, model)` identities seen on assistant replays.
    pub(crate) assistant_identities: Vec<(String, String, String)>,
    /// Sparse map from entry index to `workflow` tool call IDs on that entry.
    pub(crate) workflow_calls: HashMap<u32, Vec<String>>,
}

impl IndexedSession {
    fn new(id: SessionId, created_at_ms: u64, metadata: SessionMetadata) -> Self {
        let header_label = header_model_label(&metadata.0);
        Self {
            id,
            created_at_ms,
            metadata,
            entries: Vec::new(),
            by_id: HashMap::new(),
            active_leaf: None,
            active_leaf_idx: None,
            stats: SessionStatsSnapshot {
                session_id: Some(id.to_string()),
                ..SessionStatsSnapshot::default()
            },
            model_labels: vec![header_label],
            entry_models: Vec::new(),
            assistant_identities: Vec::new(),
            workflow_calls: HashMap::new(),
        }
    }

    pub(crate) fn display_name(&self) -> Option<&str> {
        self.metadata.0.as_object()?.get("name")?.as_str()
    }

    pub(crate) fn cwd(&self) -> Option<&Path> {
        self.metadata.cwd()
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.entries.shrink_to_fit();
        self.by_id.shrink_to_fit();
        self.model_labels.shrink_to_fit();
        self.entry_models.shrink_to_fit();
        self.assistant_identities.shrink_to_fit();
        self.workflow_calls.shrink_to_fit();
    }

    /// Return entry indices on the root-to-`end` path without allocating a
    /// full-session lookup map.
    pub(crate) fn branch_to_indices(&self, end: EntryId) -> Result<Vec<u32>, SessionError> {
        let Some(&end_idx) = self.by_id.get(&end) else {
            return Err(SessionError::EntryNotFound(end));
        };
        let mut path = Vec::new();
        let mut cursor = Some(end_idx);
        let limit = self.entries.len();
        while let Some(idx) = cursor {
            if path.len() > limit {
                return Err(SessionError::EntryCycle(self.entries[idx as usize].id));
            }
            path.push(idx);
            cursor = self.entries[idx as usize].parent_idx;
        }
        path.reverse();
        Ok(path)
    }

    /// Return entry indices on the currently selected root-to-leaf branch.
    pub(crate) fn active_branch_indices(&self) -> Result<Vec<u32>, SessionError> {
        match self.active_leaf {
            Some(id) => self.branch_to_indices(id),
            None => Ok(Vec::new()),
        }
    }

    /// Return whether any entry across the session tree contains personal
    /// desktop `computer_use` history.
    pub(crate) fn has_personal_desktop_history(&self) -> bool {
        self.entries.iter().any(|entry| {
            matches!(
                entry.digest,
                IndexedEntryDigest::Message(msg)
                    if msg.role == IndexedMessageRole::ToolResult
                        && msg.has(msg_flags::PERSONAL_DESKTOP_SCOPE)
            )
        })
    }

    pub(crate) fn last_assistant_entry_id(&self) -> Option<EntryId> {
        self.entries.iter().rev().find_map(|entry| {
            matches!(
                entry.digest,
                IndexedEntryDigest::Message(msg) if msg.role == IndexedMessageRole::Assistant
            )
            .then_some(entry.id)
        })
    }

    fn intern_assistant_identity(
        &mut self,
        provider: String,
        api: String,
        model: String,
    ) -> Option<u16> {
        if let Some(idx) = self
            .assistant_identities
            .iter()
            .position(|(p, a, m)| *p == provider && *a == api && *m == model)
        {
            return u16::try_from(idx).ok();
        }
        let idx = u16::try_from(self.assistant_identities.len()).ok()?;
        self.assistant_identities.push((provider, api, model));
        Some(idx)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_entry(
        &mut self,
        id: EntryId,
        parent_id: Option<EntryId>,
        parent_idx: Option<u32>,
        created_at_ms: u64,
        file_offset: u64,
        line_len: u32,
        parsed: ParsedEntryDigest,
    ) {
        let entry_idx = self.entries.len() as u32;
        let model_idx = if let Some(label) = parsed.model_change_label {
            let idx = self.model_labels.len() as u32;
            self.model_labels.push(Some(label));
            idx
        } else {
            parent_idx
                .and_then(|parent| self.entry_models.get(parent as usize).copied())
                .unwrap_or(0)
        };
        self.entry_models.push(model_idx);
        let model_label = self.model_labels[model_idx as usize].clone();

        if let Some(usage) = parsed.usage {
            let label = parsed.usage_label.as_deref().or(model_label.as_deref());
            add_usage_digest(&mut self.stats, &usage, label, parsed.usage_source);
            if let Some(timing) = parsed.token_speed {
                self.stats.token_speed.add(timing);
            }
        }
        self.stats.total_messages = self
            .stats
            .total_messages
            .saturating_add(parsed.total_messages_delta);
        self.stats.user_messages = self
            .stats
            .user_messages
            .saturating_add(parsed.user_messages_delta);
        self.stats.assistant_messages = self
            .stats
            .assistant_messages
            .saturating_add(parsed.assistant_messages_delta);
        self.stats.tool_calls = self
            .stats
            .tool_calls
            .saturating_add(parsed.tool_calls_delta);
        self.stats.tool_results = self
            .stats
            .tool_results
            .saturating_add(parsed.tool_results_delta);

        let mut digest = parsed.digest;
        if let IndexedEntryDigest::Message(ref mut msg) = digest
            && let Some((provider, api, model)) = parsed.assistant_identity
        {
            msg.assistant_identity_idx = self.intern_assistant_identity(provider, api, model);
        }
        if !parsed.workflow_call_ids.is_empty() {
            self.workflow_calls
                .insert(entry_idx, parsed.workflow_call_ids);
        }

        self.by_id.insert(id, entry_idx);
        self.entries.push(IndexedEntry {
            id,
            parent_id,
            parent_idx,
            created_at_ms,
            file_offset,
            line_len,
            digest,
        });
    }
}

/// Cached index with the exact file prefix verification state for incremental extension.
#[derive(Debug)]
pub(super) struct CachedIndexedSession {
    pub(super) stamp: FileStamp,
    pub(super) complete_len: u64,
    first_line: Vec<u8>,
    last_line_tail: Vec<u8>,
    line_number: usize,
    saw_head: bool,
    pub(super) index: Arc<IndexedSession>,
}

impl CachedIndexedSession {
    pub(super) fn is_current(&self, stamp: FileStamp) -> bool {
        self.stamp == stamp
    }
}

/// Least-recently-used indexed sessions, bounded by count and total indexed entries.
#[derive(Debug, Default)]
pub(super) struct IndexedSessionCache {
    entries: HashMap<SessionId, CachedIndexedSession>,
    order: std::collections::VecDeque<SessionId>,
    total_entries: usize,
}

impl IndexedSessionCache {
    pub(super) fn take(&mut self, id: SessionId) -> Option<CachedIndexedSession> {
        let cached = self.entries.remove(&id)?;
        self.order.retain(|item| *item != id);
        self.total_entries = self
            .total_entries
            .saturating_sub(cached.index.entries.len());
        Some(cached)
    }

    pub(super) fn insert(
        &mut self,
        id: SessionId,
        cached: CachedIndexedSession,
    ) -> Vec<CachedIndexedSession> {
        let mut evicted = self.take(id).into_iter().collect::<Vec<_>>();
        let count = cached.index.entries.len();
        if count > INDEXED_SESSION_CACHE_MAX_TOTAL_ENTRIES {
            evicted.push(cached);
            return evicted;
        }
        self.total_entries = self.total_entries.saturating_add(count);
        self.entries.insert(id, cached);
        self.order.push_back(id);
        while self.entries.len() > INDEXED_SESSION_CACHE_ENTRIES
            || self.total_entries > INDEXED_SESSION_CACHE_MAX_TOTAL_ENTRIES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_entries = self
                    .total_entries
                    .saturating_sub(removed.index.entries.len());
                evicted.push(removed);
            }
        }
        evicted
    }
}

/// Index a session file from its first byte without materializing message DOMs.
pub(super) fn index_whole(
    file: &mut std::fs::File,
    path: &Path,
    id: SessionId,
    stamp: FileStamp,
) -> Result<CachedIndexedSession, SessionError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
    let mut index = None;
    let mut line_number = 0usize;
    let mut saw_head = false;
    let mut first_line = None;
    let mut last_line_tail = Vec::new();
    let complete_len = read_index_lines(
        BufReader::new(Read::take(&mut *file, stamp.len)),
        path,
        Some(id),
        0,
        &mut line_number,
        &mut saw_head,
        &mut index,
        |line| {
            if first_line.is_none() {
                first_line = Some(line.as_bytes().to_vec());
            }
            last_line_tail = line_tail(line);
        },
    )?;
    let mut index = finish_index(index, saw_head, line_number, path)?;
    index.shrink_to_fit();
    Ok(CachedIndexedSession {
        stamp,
        complete_len,
        first_line: first_line
            .filter(|line| !line.trim_ascii().is_empty())
            .unwrap_or_default(),
        last_line_tail,
        line_number,
        saw_head,
        index: Arc::new(index),
    })
}

/// Extend an existing indexed session with lines appended since it was read.
pub(super) fn extend_indexed(
    cached: CachedIndexedSession,
    file: &mut std::fs::File,
    path: &Path,
    stamp: FileStamp,
) -> Option<CachedIndexedSession> {
    let tail_len = cached.last_line_tail.len() as u64;
    if !cached.stamp.same_file(stamp)
        || cached.first_line.is_empty()
        || stamp.len <= cached.complete_len
        || cached.complete_len < tail_len
    {
        return None;
    }
    let mut first_line = vec![0; cached.first_line.len()];
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_exact(&mut first_line).ok()?;
    let mut last_line_tail = vec![0; cached.last_line_tail.len()];
    file.seek(SeekFrom::Start(cached.complete_len - tail_len))
        .ok()?;
    file.read_exact(&mut last_line_tail).ok()?;
    if first_line != cached.first_line || last_line_tail != cached.last_line_tail {
        return None;
    }

    let CachedIndexedSession {
        complete_len,
        first_line,
        mut last_line_tail,
        mut line_number,
        mut saw_head,
        index,
        ..
    } = cached;
    let mut index = Some(Arc::try_unwrap(index).unwrap_or_else(|shared| (*shared).clone()));
    let appended = read_index_lines(
        BufReader::new(Read::take(&mut *file, stamp.len - complete_len)),
        path,
        None,
        complete_len,
        &mut line_number,
        &mut saw_head,
        &mut index,
        |line| last_line_tail = line_tail(line),
    )
    .ok()?;
    let index = finish_index(index, saw_head, line_number, path).ok()?;
    Some(CachedIndexedSession {
        stamp,
        complete_len: complete_len + appended,
        first_line,
        last_line_tail,
        line_number,
        saw_head,
        index: Arc::new(index),
    })
}

/// Read one `SessionEntry` record by byte offset from an open file.
fn read_entry_at_offset(
    file: &mut std::fs::File,
    path: &Path,
    index: &IndexedSession,
    entry_idx: u32,
    buf: &mut Vec<u8>,
) -> Result<SessionEntry, SessionError> {
    let meta = index
        .entries
        .get(entry_idx as usize)
        .ok_or_else(|| SessionError::EntryNotFound(EntryId::default()))?;
    let line_len = usize::try_from(meta.line_len).unwrap_or(0);
    buf.resize(line_len, 0);
    file.seek(SeekFrom::Start(meta.file_offset))
        .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
    file.read_exact(buf)
        .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
    let line = std::str::from_utf8(buf).map_err(|error| {
        SessionError::io(
            path.to_path_buf(),
            std::io::Error::new(std::io::ErrorKind::InvalidData, error),
        )
    })?;
    let record: DiskRecord =
        nesting::from_str(line).map_err(|source| SessionError::InvalidJsonLine {
            path: path.to_path_buf(),
            line: entry_idx as usize + 2,
            source,
        })?;
    match record {
        DiskRecord::Entry { entry, .. } if entry.id == meta.id => Ok(entry),
        _ => Err(SessionError::InvalidRecordSequence {
            path: path.to_path_buf(),
            line: entry_idx as usize + 2,
            message: format!("indexed entry {} moved or changed on disk", meta.id),
        }),
    }
}

/// Read one `SessionEntry` directly from `path` at a previously indexed byte
/// offset. Used to materialize `ArchivedMessage` on
/// demand without loading the rest of the session file.
pub(crate) fn read_entry_at_byte_offset(
    path: &Path,
    entry_id: EntryId,
    file_offset: u64,
    line_len: u32,
) -> Result<SessionEntry, SessionError> {
    let mut file = crate::file_replace::open(path, std::fs::File::options().read(true))
        .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
    let mut buf = vec![0u8; usize::try_from(line_len).unwrap_or(0)];
    file.seek(SeekFrom::Start(file_offset))
        .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
    file.read_exact(&mut buf)
        .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
    let line = std::str::from_utf8(&buf).map_err(|error| {
        SessionError::io(
            path.to_path_buf(),
            std::io::Error::new(std::io::ErrorKind::InvalidData, error),
        )
    })?;
    let record: DiskRecord =
        nesting::from_str(line).map_err(|source| SessionError::InvalidJsonLine {
            path: path.to_path_buf(),
            line: 0,
            source,
        })?;
    match record {
        DiskRecord::Entry { entry, .. } if entry.id == entry_id => Ok(entry),
        _ => Err(SessionError::InvalidRecordSequence {
            path: path.to_path_buf(),
            line: 0,
            message: format!("indexed entry {entry_id} moved or changed on disk"),
        }),
    }
}

/// Read specific `SessionEntry` records by byte offset from an open file.
pub(crate) fn read_entries_at_offsets(
    file: &mut std::fs::File,
    path: &Path,
    index: &IndexedSession,
    indices: &[u32],
) -> Result<Vec<SessionEntry>, SessionError> {
    let mut result = Vec::with_capacity(indices.len());
    let mut buf = Vec::new();
    for &entry_idx in indices {
        result.push(read_entry_at_offset(
            file, path, index, entry_idx, &mut buf,
        )?);
    }
    Ok(result)
}

struct EntrySize(usize);

impl std::io::Write for EntrySize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Read the newest page of `SessionEntry` values ending at `active_leaf` (when
/// `before` is `None`) or strictly before `before` (when `before` is `Some`),
/// matching [`crate::runtime::session_history_page`] byte-for-byte without
/// loading entries outside the page.
pub(crate) fn read_history_page_entries_before(
    file: &mut std::fs::File,
    path: &Path,
    index: &IndexedSession,
    before: Option<EntryId>,
    max_entries: std::num::NonZeroUsize,
    max_entry_bytes: usize,
) -> Result<(Vec<SessionEntry>, Option<EntryId>), SessionError> {
    let mut cursor = match before {
        Some(before_id) => {
            let Some(&before_idx) = index.by_id.get(&before_id) else {
                return Err(SessionError::EntryNotFound(before_id));
            };
            index.entries[before_idx as usize].parent_idx
        }
        None => index.active_leaf_idx,
    };

    let limit = max_entries.get();
    let max_steps = index.entries.len();
    let mut entries = Vec::with_capacity(limit.min(max_steps));
    let mut remaining = max_entry_bytes;
    let mut oldest_kept_idx = None;
    let mut visited = 0usize;
    let mut buf = Vec::new();

    while let Some(idx) = cursor {
        if entries.len() >= limit {
            break;
        }
        visited += 1;
        if visited > max_steps {
            return Err(SessionError::EntryCycle(index.entries[idx as usize].id));
        }
        let entry = read_entry_at_offset(file, path, index, idx, &mut buf)?;
        let mut size = EntrySize(0);
        serde_json::to_writer(&mut size, &entry).map_err(|source| {
            SessionError::InvalidJsonLine {
                path: path.to_path_buf(),
                line: idx as usize + 2,
                source,
            }
        })?;
        if size.0 > remaining && !entries.is_empty() {
            break;
        }
        entries.push(entry);
        oldest_kept_idx = Some(idx);
        remaining = remaining.saturating_sub(size.0);
        if remaining == 0 {
            break;
        }
        cursor = index.entries[idx as usize].parent_idx;
    }

    let older_before = oldest_kept_idx
        .filter(|&idx| index.entries[idx as usize].parent_idx.is_some())
        .map(|idx| index.entries[idx as usize].id);
    entries.reverse();
    Ok((entries, older_before))
}

/// Read a serialized [`crate::runtime::SessionHistoryPage`] without loading
/// entries outside the page.
pub(super) fn read_history_page_before(
    file: &mut std::fs::File,
    path: &Path,
    index: &IndexedSession,
    before: Option<EntryId>,
    max_entries: std::num::NonZeroUsize,
    max_entry_bytes: usize,
) -> Result<crate::runtime::SessionHistoryPage, SessionError> {
    let (raw_entries, older_before) =
        read_history_page_entries_before(file, path, index, before, max_entries, max_entry_bytes)?;
    let mut entries = Vec::with_capacity(raw_entries.len());
    for entry in raw_entries {
        let value =
            serde_json::to_value(&entry).map_err(|source| SessionError::InvalidJsonLine {
                path: path.to_path_buf(),
                line: 0,
                source,
            })?;
        entries.push(value);
    }
    Ok(crate::runtime::SessionHistoryPage {
        entries,
        older_before,
    })
}

#[allow(clippy::too_many_arguments)]
fn read_index_lines(
    mut reader: impl BufRead,
    path: &Path,
    expected_id: Option<SessionId>,
    base_offset: u64,
    line_number: &mut usize,
    saw_head: &mut bool,
    index: &mut Option<IndexedSession>,
    mut on_complete_line: impl FnMut(&str),
) -> Result<u64, SessionError> {
    let mut buffer = Vec::new();
    let mut complete = 0u64;
    while let Some(line) = read_record_line(&mut reader, &mut buffer, path)? {
        let line_offset = base_offset.saturating_add(complete);
        let line_bytes = line.len();
        *line_number += 1;
        let current_line = *line_number;
        if line.trim().is_empty() {
            if line.ends_with('\n') {
                complete = complete.saturating_add(line_bytes as u64);
                on_complete_line(line);
            }
            continue;
        }
        let record = match serde_json::from_str::<IndexRecord>(line) {
            Ok(record) => IndexParsedRecord::Streamed(Box::new(record)),
            Err(_) if !line.ends_with('\n') => break,
            Err(source) if source.to_string().starts_with("recursion limit exceeded") => {
                let disk: DiskRecord =
                    nesting::from_str(line).map_err(|source| SessionError::InvalidJsonLine {
                        path: path.to_path_buf(),
                        line: current_line,
                        source,
                    })?;
                IndexParsedRecord::Fallback(disk)
            }
            Err(source) => {
                return Err(SessionError::InvalidJsonLine {
                    path: path.to_path_buf(),
                    line: current_line,
                    source,
                });
            }
        };

        let sequence_error = |message: String| SessionError::InvalidRecordSequence {
            path: path.to_path_buf(),
            line: current_line,
            message,
        };

        match record {
            IndexParsedRecord::Streamed(record) => {
                if record.version != SESSION_SCHEMA_VERSION {
                    return Err(SessionError::UnsupportedVersion {
                        path: path.to_path_buf(),
                        line: current_line,
                        version: record.version,
                    });
                }
                match record.record_type {
                    IndexRecordType::Header => {
                        if index.is_some() {
                            return Err(sequence_error("header must be the first record".into()));
                        }
                        let (Some(header_id), Some(created_at_ms), Some(metadata)) =
                            (record.id, record.created_at_ms, record.metadata)
                        else {
                            return Err(sequence_error("header record is incomplete".into()));
                        };
                        if let Some(expected_id) = expected_id
                            && header_id != expected_id
                        {
                            return Err(SessionError::SessionIdMismatch {
                                path: path.to_path_buf(),
                                expected: expected_id,
                                actual: header_id,
                            });
                        }
                        *index = Some(IndexedSession::new(
                            header_id,
                            created_at_ms,
                            SessionMetadata(metadata),
                        ));
                    }
                    IndexRecordType::Entry => {
                        let current = index
                            .as_mut()
                            .ok_or_else(|| sequence_error("entry appears before header".into()))?;
                        let Some(entry) = record.entry else {
                            return Err(sequence_error("entry record has no entry".into()));
                        };
                        if current.by_id.contains_key(&entry.id) {
                            return Err(sequence_error(format!("duplicate entry ID {}", entry.id)));
                        }
                        let parent_idx = match entry.parent_id {
                            Some(parent_id) => {
                                Some(*current.by_id.get(&parent_id).ok_or_else(|| {
                                    sequence_error(format!(
                                        "parent entry {parent_id} is missing or appears later"
                                    ))
                                })?)
                            }
                            None => None,
                        };
                        let line_len = u32::try_from(line_bytes).unwrap_or(u32::MAX);
                        let parsed = ParsedEntryDigest::from_streamed(&entry.kind, entry.data.0);
                        current.apply_entry(
                            entry.id,
                            entry.parent_id,
                            parent_idx,
                            entry.created_at_ms,
                            line_offset,
                            line_len,
                            parsed,
                        );
                    }
                    IndexRecordType::ActiveLeaf => {
                        let current = index.as_mut().ok_or_else(|| {
                            sequence_error("active-leaf record appears before header".into())
                        })?;
                        let leaf_idx = match record.entry_id {
                            Some(entry_id) => {
                                Some(*current.by_id.get(&entry_id).ok_or_else(|| {
                                    sequence_error(format!("active leaf {entry_id} does not exist"))
                                })?)
                            }
                            None => None,
                        };
                        current.active_leaf = record.entry_id;
                        current.active_leaf_idx = leaf_idx;
                        *saw_head = true;
                    }
                }
            }
            IndexParsedRecord::Fallback(disk) => {
                let version = disk.version();
                if version != SESSION_SCHEMA_VERSION {
                    return Err(SessionError::UnsupportedVersion {
                        path: path.to_path_buf(),
                        line: current_line,
                        version,
                    });
                }
                match disk {
                    DiskRecord::Header {
                        id: header_id,
                        created_at_ms,
                        metadata,
                        ..
                    } => {
                        if index.is_some() {
                            return Err(sequence_error("header must be the first record".into()));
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
                        *index = Some(IndexedSession::new(header_id, created_at_ms, metadata));
                    }
                    DiskRecord::Entry { entry, .. } => {
                        let current = index
                            .as_mut()
                            .ok_or_else(|| sequence_error("entry appears before header".into()))?;
                        if current.by_id.contains_key(&entry.id) {
                            return Err(sequence_error(format!("duplicate entry ID {}", entry.id)));
                        }
                        let parent_idx = match entry.parent_id {
                            Some(parent_id) => {
                                Some(*current.by_id.get(&parent_id).ok_or_else(|| {
                                    sequence_error(format!(
                                        "parent entry {parent_id} is missing or appears later"
                                    ))
                                })?)
                            }
                            None => None,
                        };
                        let line_len = u32::try_from(line_bytes).unwrap_or(u32::MAX);
                        let parsed = ParsedEntryDigest::from_value(&entry);
                        current.apply_entry(
                            entry.id,
                            entry.parent_id,
                            parent_idx,
                            entry.created_at_ms,
                            line_offset,
                            line_len,
                            parsed,
                        );
                    }
                    DiskRecord::ActiveLeaf { entry_id, .. } => {
                        let current = index.as_mut().ok_or_else(|| {
                            sequence_error("active-leaf record appears before header".into())
                        })?;
                        let leaf_idx = match entry_id {
                            Some(entry_id) => {
                                Some(*current.by_id.get(&entry_id).ok_or_else(|| {
                                    sequence_error(format!("active leaf {entry_id} does not exist"))
                                })?)
                            }
                            None => None,
                        };
                        current.active_leaf = entry_id;
                        current.active_leaf_idx = leaf_idx;
                        *saw_head = true;
                    }
                }
            }
        }

        if line.ends_with('\n') {
            complete = complete.saturating_add(line_bytes as u64);
            on_complete_line(line);
        }
    }
    Ok(complete)
}

fn finish_index(
    index: Option<IndexedSession>,
    saw_head: bool,
    line_number: usize,
    path: &Path,
) -> Result<IndexedSession, SessionError> {
    let index = index.ok_or_else(|| SessionError::InvalidRecordSequence {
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
    Ok(index)
}

enum IndexParsedRecord {
    Streamed(Box<IndexRecord>),
    Fallback(DiskRecord),
}

#[derive(Deserialize)]
struct IndexRecord {
    #[serde(rename = "type")]
    record_type: IndexRecordType,
    version: u32,
    #[serde(default)]
    id: Option<SessionId>,
    #[serde(default)]
    created_at_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    metadata: Option<Value>,
    #[serde(default)]
    entry: Option<StreamedEntry>,
    #[serde(default)]
    entry_id: Option<EntryId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum IndexRecordType {
    Header,
    Entry,
    ActiveLeaf,
}

#[derive(Deserialize)]
struct StreamedEntry {
    id: EntryId,
    parent_id: Option<EntryId>,
    created_at_ms: u64,
    kind: String,
    data: Picked<EntryDataDigest>,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Default)]
struct UsageDigest {
    is_object: bool,
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    cache_read_unreported: bool,
    cache_write_unreported: bool,
    cost_total: Option<f64>,
}

impl UsageDigest {
    fn from_value(usage: &Value) -> Option<Self> {
        let obj = usage.as_object()?;
        let get_u64 = |snake: &str, camel: &str| {
            obj.get(snake)
                .or_else(|| obj.get(camel))
                .and_then(Value::as_u64)
        };
        Some(Self {
            is_object: true,
            input: get_u64("input_tokens", "input"),
            output: get_u64("output_tokens", "output"),
            cache_read: get_u64("cache_read_tokens", "cacheRead"),
            cache_write: get_u64("cache_write_tokens", "cacheWrite"),
            cache_read_unreported: obj.get("cache_read_unreported").and_then(Value::as_bool)
                == Some(true)
                || obj.get("cacheReadUnreported").and_then(Value::as_bool) == Some(true),
            cache_write_unreported: obj.get("cache_write_unreported").and_then(Value::as_bool)
                == Some(true)
                || obj.get("cacheWriteUnreported").and_then(Value::as_bool) == Some(true),
            cost_total: obj
                .get("cost")
                .and_then(|c| c.get("total"))
                .and_then(Value::as_f64),
        })
    }
}

fn add_usage_digest(
    stats: &mut SessionStatsSnapshot,
    usage: &UsageDigest,
    model_label: Option<&str>,
    source: &str,
) {
    if !usage.is_object {
        return;
    }
    let input = usage.input.unwrap_or_default();
    let output = usage.output.unwrap_or_default();
    let read = usage
        .cache_read
        .filter(|count| *count > 0 || !usage.cache_read_unreported);
    let write = usage
        .cache_write
        .filter(|count| *count > 0 || !usage.cache_write_unreported);
    let prompt = input
        .saturating_add(read.unwrap_or_default())
        .saturating_add(write.unwrap_or_default());
    let tokens = &mut stats.tokens;
    tokens.input = tokens.input.saturating_add(input);
    tokens.output = tokens.output.saturating_add(output);
    tokens.cache_read = tokens.cache_read.saturating_add(read.unwrap_or_default());
    tokens.cache_write = tokens.cache_write.saturating_add(write.unwrap_or_default());
    tokens.total = tokens.prompt().saturating_add(tokens.output);
    if source == "assistant"
        && prompt > 0
        && let Some(count) = read
    {
        stats.last_cache_hit_rate = Some(count as f64 / prompt as f64 * 100.0);
    }
    let label = model_label.unwrap_or("unknown");
    if prompt > 0 {
        stats
            .cache_by_model
            .entry(label.to_owned())
            .or_default()
            .add(prompt, read, write);
        stats
            .cache_by_source
            .entry(source.to_owned())
            .or_default()
            .add(prompt, read, write);
    }
    if let Some(cost) = usage.cost_total {
        stats.cost += cost;
        let bucket = stats.cost_by_model.entry(label.to_owned()).or_insert(0.0);
        *bucket += cost;
    }
}

fn header_model_label(metadata: &Value) -> Option<String> {
    let provider = metadata.get("provider").and_then(Value::as_str)?;
    let model = metadata.get("model").and_then(Value::as_str)?;
    Some(format!("{provider}/{model}"))
}

fn is_file_touching_tool(name: &str) -> bool {
    matches!(name, "read" | "write" | "edit" | "apply_patch")
}

struct ParsedEntryDigest {
    digest: IndexedEntryDigest,
    model_change_label: Option<String>,
    usage: Option<UsageDigest>,
    usage_label: Option<String>,
    usage_source: &'static str,
    token_speed: Option<crate::runtime::session_read::SavedResponseTiming>,
    total_messages_delta: usize,
    user_messages_delta: usize,
    assistant_messages_delta: usize,
    tool_calls_delta: usize,
    tool_results_delta: usize,
    assistant_identity: Option<(String, String, String)>,
    workflow_call_ids: Vec<String>,
}

impl Default for ParsedEntryDigest {
    fn default() -> Self {
        Self {
            digest: IndexedEntryDigest::Other,
            model_change_label: None,
            usage: None,
            usage_label: None,
            usage_source: "auxiliary",
            token_speed: None,
            total_messages_delta: 0,
            user_messages_delta: 0,
            assistant_messages_delta: 0,
            tool_calls_delta: 0,
            tool_results_delta: 0,
            assistant_identity: None,
            workflow_call_ids: Vec::new(),
        }
    }
}

impl ParsedEntryDigest {
    fn from_streamed(kind: &str, data: EntryDataDigest) -> Self {
        let mut out = Self::default();
        match kind {
            "model_change" => {
                out.digest = IndexedEntryDigest::ModelChange;
                if let (Some(provider), Some(model_id)) = (data.provider, data.model_id) {
                    out.model_change_label = Some(format!("{provider}/{model_id}"));
                }
            }
            MODEL_USAGE_ENTRY_KIND => {
                let is_side_question = data.reason.as_deref() == Some(SIDE_QUESTION_USAGE_REASON);
                out.digest = IndexedEntryDigest::ModelUsage { is_side_question };
                if let Some(usage) = data.usage.filter(|u| u.is_object) {
                    out.usage = Some(usage);
                    if let (Some(provider), Some(model_id)) = (data.provider, data.model_id) {
                        out.usage_label = Some(format!("{provider}/{model_id}"));
                    }
                    out.usage_source = leak_or_static_reason(data.reason.as_deref());
                }
            }
            BRANCH_SUMMARY_ENTRY_KIND => {
                let valid = data.has_from_id_string && data.has_summary_string;
                out.digest = IndexedEntryDigest::BranchSummary {
                    non_empty: valid && data.summary_non_empty,
                };
                if valid && let Some(usage) = data.usage.filter(|u| u.is_object) {
                    out.usage = Some(usage);
                    out.usage_source = "branch_summary";
                }
            }
            COMPACTION_ENTRY_KIND => {
                out.digest = IndexedEntryDigest::Compaction {
                    first_kept_entry_id: data.first_kept_entry_id,
                };
                if let Some(usage) = data.usage.filter(|u| u.is_object) {
                    out.usage = Some(usage);
                    out.usage_source = "compaction";
                }
            }
            "custom_message" => {
                out.digest = IndexedEntryDigest::CustomMessage {
                    is_runtime_notification: data.custom_type.as_deref()
                        == Some(RUNTIME_NOTIFICATION_TYPE),
                    has_announced_permissions: data.has_announced_permissions,
                };
            }
            "context_edit" => out.digest = IndexedEntryDigest::ContextEdit,
            "goal_state" => out.digest = IndexedEntryDigest::GoalState,
            "todo_state" => out.digest = IndexedEntryDigest::TodoState,
            "plan_state" => out.digest = IndexedEntryDigest::PlanState,
            "permission_state" => out.digest = IndexedEntryDigest::PermissionState,
            "codemode_store" => out.digest = IndexedEntryDigest::CodeModeStore,
            "thinking_level_change" => out.digest = IndexedEntryDigest::ThinkingLevelChange,
            "agent_settings_change" => out.digest = IndexedEntryDigest::AgentSettingsChange,
            LABEL_ENTRY_KIND => out.digest = IndexedEntryDigest::Label,
            "workspace_additional_directories" => {
                out.digest = IndexedEntryDigest::WorkspaceAdditionalDirectories
            }
            SESSION_IMPORT_ENTRY_KIND => out.digest = IndexedEntryDigest::SessionImport,
            "workspace_checkpoint" => out.digest = IndexedEntryDigest::WorkspaceCheckpoint,
            crate::runtime::html_preview::ENTRY_KIND => {
                out.digest = IndexedEntryDigest::HtmlPreview
            }
            "message" => {
                let mut flags = 0u16;
                if data.rpc_bash {
                    flags |= msg_flags::RPC_BASH;
                }
                if data.rpc_bash_exclude_from_context {
                    flags |= msg_flags::EXCLUDE_FROM_CONTEXT;
                }
                if data.has_announced_permissions {
                    flags |= msg_flags::HAS_ANNOUNCED_PERMISSIONS;
                }
                let payload = data.payload.unwrap_or(data.own);
                let role = match data.message_type.as_deref() {
                    Some("user" | "user_at" | "user_with_images") => {
                        if payload.has_author {
                            flags |= msg_flags::HAS_MULTI_USER_AUTHOR;
                        }
                        if !data.rpc_bash && (payload.user_text_non_empty || payload.has_images) {
                            flags |= msg_flags::HAS_USER_FORK_CONTENT;
                        }
                        out.total_messages_delta = 1;
                        if !data.rpc_bash {
                            out.user_messages_delta = 1;
                        }
                        IndexedMessageRole::User
                    }
                    Some("assistant") => {
                        let stop = payload.stop_reason.as_deref();
                        let is_local_cp = stop == Some(COMPACTION_CHECKPOINT_STOP_REASON);
                        let is_server_cp = stop == Some(SERVER_COMPACTION_STOP_REASON);
                        if is_local_cp {
                            flags |= msg_flags::IS_LOCAL_CHECKPOINT;
                        }
                        if is_server_cp {
                            flags |= msg_flags::IS_SERVER_CHECKPOINT;
                        }
                        if stop == Some("error") {
                            flags |= msg_flags::STOP_REASON_ERROR;
                        }
                        if stop == Some("steered") {
                            flags |= msg_flags::STOP_REASON_STEERED;
                        }
                        if stop == Some("stop") {
                            flags |= msg_flags::STOP_IS_STOP;
                        }
                        if payload.text_non_empty {
                            flags |= msg_flags::HAS_TEXT;
                        }
                        if payload.touches_files || payload.replay.touches_files {
                            flags |= msg_flags::TOUCHES_FILES;
                        }
                        if !payload.workflow_call_ids.is_empty() {
                            flags |= msg_flags::HAS_WORKFLOW_CALL;
                            out.workflow_call_ids = payload.workflow_call_ids;
                        }
                        if let (Some(p), Some(a), Some(m)) = (
                            payload.replay.provider.clone(),
                            payload.replay.api.clone(),
                            payload.replay.model.clone(),
                        ) {
                            out.assistant_identity = Some((p, a, m));
                        }
                        if is_local_cp || is_server_cp {
                            let cp_usage = payload
                                .usage
                                .filter(|u| u.is_object)
                                .or(payload.checkpoint_response_usage);
                            if let Some(usage) = cp_usage {
                                out.usage = Some(usage);
                                out.usage_source = "compaction";
                            }
                        } else {
                            out.total_messages_delta = 1;
                            out.assistant_messages_delta = 1;
                            out.tool_calls_delta = payload
                                .replay
                                .tool_call_count
                                .unwrap_or(payload.tool_calls_count);
                            let usage = payload
                                .usage
                                .filter(|u| u.is_object)
                                .or(payload.replay.usage.filter(|u| u.is_object));
                            if let Some(usage) = usage {
                                let replay_label = match (
                                    payload.replay.provider.as_deref(),
                                    payload.replay.model.as_deref(),
                                ) {
                                    (Some(p), Some(m)) if !p.is_empty() && !m.is_empty() => {
                                        Some(format!("{p}/{m}"))
                                    }
                                    _ => None,
                                };
                                let output_tokens = usage.output.unwrap_or_default();
                                let effective_stop = stop.or(payload.replay.stop_reason.as_deref());
                                if !matches!(effective_stop, Some("error" | "aborted" | "steered"))
                                    && (payload.replay.duration_ms.is_some()
                                        || payload.replay.writing_ms.is_some()
                                        || payload.replay.first_token_ms.is_some())
                                {
                                    out.token_speed =
                                        Some(crate::runtime::session_read::SavedResponseTiming {
                                            output_tokens,
                                            duration_ms: payload.replay.duration_ms,
                                            first_token_ms: payload.replay.first_token_ms,
                                            writing_ms: payload.replay.writing_ms,
                                            writing_tokens: payload.replay.writing_tokens,
                                        });
                                }
                                out.usage = Some(usage);
                                out.usage_label = replay_label;
                                out.usage_source = "assistant";
                            }
                        }
                        IndexedMessageRole::Assistant
                    }
                    Some("tool_result") => {
                        out.total_messages_delta = 1;
                        out.tool_results_delta = 1;
                        if payload
                            .replay
                            .tool_name
                            .as_deref()
                            .is_some_and(is_file_touching_tool)
                            || payload.replay.tool_name.is_none()
                        {
                            // Legacy tool results without `replay.toolName` may belong to a file tool.
                            flags |= msg_flags::TOUCHES_FILES;
                        }
                        if payload.replay.personal_desktop_scope {
                            flags |= msg_flags::PERSONAL_DESKTOP_SCOPE;
                        }
                        if let Some(usage) = payload.replay.usage.filter(|u| u.is_object) {
                            let source = if matches!(
                                payload.replay.tool_name.as_deref(),
                                Some("agent" | "workflow")
                            ) {
                                "subagent"
                            } else {
                                "tool"
                            };
                            out.usage = Some(usage);
                            out.usage_source = source;
                        }
                        IndexedMessageRole::ToolResult
                    }
                    Some("developer") => {
                        out.total_messages_delta = 1;
                        IndexedMessageRole::Developer
                    }
                    Some("notification") => {
                        out.total_messages_delta = 1;
                        IndexedMessageRole::Notification
                    }
                    _ => {
                        out.total_messages_delta = 1;
                        IndexedMessageRole::Other
                    }
                };
                out.digest = IndexedEntryDigest::Message(IndexedMessageDigest {
                    role,
                    flags,
                    assistant_identity_idx: None,
                });
            }
            _ => {}
        }
        out
    }

    fn from_value(entry: &SessionEntry) -> Self {
        let mut out = Self::default();
        match entry.kind.as_str() {
            "model_change" => {
                out.digest = IndexedEntryDigest::ModelChange;
                if let (Some(p), Some(m)) = (
                    entry.data.get("provider").and_then(Value::as_str),
                    entry.data.get("modelId").and_then(Value::as_str),
                ) {
                    out.model_change_label = Some(format!("{p}/{m}"));
                }
            }
            MODEL_USAGE_ENTRY_KIND => {
                let reason = entry.data.get("reason").and_then(Value::as_str);
                out.digest = IndexedEntryDigest::ModelUsage {
                    is_side_question: reason == Some(SIDE_QUESTION_USAGE_REASON),
                };
                if let Some(usage) = entry.data.get("usage").and_then(UsageDigest::from_value) {
                    out.usage = Some(usage);
                    if let (Some(p), Some(m)) = (
                        entry.data.get("provider").and_then(Value::as_str),
                        entry.data.get("modelId").and_then(Value::as_str),
                    ) {
                        out.usage_label = Some(format!("{p}/{m}"));
                    }
                    out.usage_source = leak_or_static_reason(reason);
                }
            }
            BRANCH_SUMMARY_ENTRY_KIND => {
                let valid = entry.data.get("fromId").and_then(Value::as_str).is_some()
                    && entry.data.get("summary").and_then(Value::as_str).is_some();
                let non_empty = valid
                    && entry
                        .data
                        .get("summary")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                out.digest = IndexedEntryDigest::BranchSummary { non_empty };
                if valid
                    && let Some(usage) = entry.data.get("usage").and_then(UsageDigest::from_value)
                {
                    out.usage = Some(usage);
                    out.usage_source = "branch_summary";
                }
            }
            COMPACTION_ENTRY_KIND => {
                let first_kept_entry_id = entry
                    .data
                    .get("firstKeptEntryId")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse().ok());
                out.digest = IndexedEntryDigest::Compaction {
                    first_kept_entry_id,
                };
                if let Some(usage) = entry.data.get("usage").and_then(UsageDigest::from_value) {
                    out.usage = Some(usage);
                    out.usage_source = "compaction";
                }
            }
            "custom_message" => {
                out.digest = IndexedEntryDigest::CustomMessage {
                    is_runtime_notification: entry.data["customType"] == RUNTIME_NOTIFICATION_TYPE,
                    has_announced_permissions: entry
                        .data
                        .get(ANNOUNCED_PERMISSIONS_FIELD)
                        .is_some(),
                };
            }
            "context_edit" => out.digest = IndexedEntryDigest::ContextEdit,
            "goal_state" => out.digest = IndexedEntryDigest::GoalState,
            "todo_state" => out.digest = IndexedEntryDigest::TodoState,
            "plan_state" => out.digest = IndexedEntryDigest::PlanState,
            "permission_state" => out.digest = IndexedEntryDigest::PermissionState,
            "codemode_store" => out.digest = IndexedEntryDigest::CodeModeStore,
            "thinking_level_change" => out.digest = IndexedEntryDigest::ThinkingLevelChange,
            "agent_settings_change" => out.digest = IndexedEntryDigest::AgentSettingsChange,
            LABEL_ENTRY_KIND => out.digest = IndexedEntryDigest::Label,
            "workspace_additional_directories" => {
                out.digest = IndexedEntryDigest::WorkspaceAdditionalDirectories
            }
            SESSION_IMPORT_ENTRY_KIND => out.digest = IndexedEntryDigest::SessionImport,
            "workspace_checkpoint" => out.digest = IndexedEntryDigest::WorkspaceCheckpoint,
            crate::runtime::html_preview::ENTRY_KIND => {
                out.digest = IndexedEntryDigest::HtmlPreview
            }
            "message" => {
                // Re-use streamed logic by extracting fields from Value (rare fallback path).
                let mut flags = 0u16;
                let rpc_bash = entry
                    .data
                    .get(RPC_BASH_ENTRY_FIELD)
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if rpc_bash {
                    flags |= msg_flags::RPC_BASH;
                }
                if entry
                    .data
                    .get(RPC_BASH_DATA_FIELD)
                    .and_then(|b| b.get("excludeFromContext"))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    flags |= msg_flags::EXCLUDE_FROM_CONTEXT;
                }
                if entry.data.get(ANNOUNCED_PERMISSIONS_FIELD).is_some() {
                    flags |= msg_flags::HAS_ANNOUNCED_PERMISSIONS;
                }
                let payload = entry.data.get("payload").unwrap_or(&entry.data);
                let role = match entry.data.get("type").and_then(Value::as_str) {
                    Some("user" | "user_at" | "user_with_images") => {
                        if payload.get("author").is_some_and(|v| !v.is_null()) {
                            flags |= msg_flags::HAS_MULTI_USER_AUTHOR;
                        }
                        let text = payload
                            .as_str()
                            .or_else(|| payload.get("text").and_then(Value::as_str))
                            .unwrap_or_default();
                        let has_images = payload
                            .get("images")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty());
                        if !rpc_bash && (!text.is_empty() || has_images) {
                            flags |= msg_flags::HAS_USER_FORK_CONTENT;
                        }
                        out.total_messages_delta = 1;
                        if !rpc_bash {
                            out.user_messages_delta = 1;
                        }
                        IndexedMessageRole::User
                    }
                    Some("assistant") => {
                        let stop = payload.get("stop_reason").and_then(Value::as_str);
                        let is_local_cp = stop == Some(COMPACTION_CHECKPOINT_STOP_REASON);
                        let is_server_cp = stop == Some(SERVER_COMPACTION_STOP_REASON);
                        if is_local_cp {
                            flags |= msg_flags::IS_LOCAL_CHECKPOINT;
                        }
                        if is_server_cp {
                            flags |= msg_flags::IS_SERVER_CHECKPOINT;
                        }
                        if stop == Some("error") {
                            flags |= msg_flags::STOP_REASON_ERROR;
                        }
                        if stop == Some("steered") {
                            flags |= msg_flags::STOP_REASON_STEERED;
                        }
                        if stop == Some("stop") {
                            flags |= msg_flags::STOP_IS_STOP;
                        }
                        if payload
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|t| !t.trim().is_empty())
                        {
                            flags |= msg_flags::HAS_TEXT;
                        }
                        if let Some(calls) = payload.get("tool_calls").and_then(Value::as_array) {
                            for call in calls {
                                if let Some(name) = call.get("name").and_then(Value::as_str) {
                                    if is_file_touching_tool(name) {
                                        flags |= msg_flags::TOUCHES_FILES;
                                    }
                                    if name == "workflow"
                                        && let Some(id) = call.get("id").and_then(Value::as_str)
                                    {
                                        flags |= msg_flags::HAS_WORKFLOW_CALL;
                                        out.workflow_call_ids.push(id.to_owned());
                                    }
                                }
                            }
                        }
                        let replay = payload.get("replay");
                        if let Some(replay) = replay
                            && let (Some(p), Some(a), Some(m)) = (
                                replay.get("provider").and_then(Value::as_str),
                                replay.get("api").and_then(Value::as_str),
                                replay.get("model").and_then(Value::as_str),
                            )
                        {
                            out.assistant_identity =
                                Some((p.to_owned(), a.to_owned(), m.to_owned()));
                        }
                        if is_local_cp || is_server_cp {
                            let cp_usage = payload
                                .get("usage")
                                .and_then(UsageDigest::from_value)
                                .or_else(|| {
                                    payload
                                        .get("response_id")
                                        .and_then(Value::as_str)
                                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                        .and_then(|v| {
                                            v.get("usage").and_then(UsageDigest::from_value)
                                        })
                                });
                            if let Some(usage) = cp_usage {
                                out.usage = Some(usage);
                                out.usage_source = "compaction";
                            }
                        } else {
                            out.total_messages_delta = 1;
                            out.assistant_messages_delta = 1;
                            out.tool_calls_delta = replay
                                .and_then(|r| r.get("content"))
                                .and_then(Value::as_array)
                                .map(|c| {
                                    c.iter()
                                        .filter(|b| {
                                            b.get("type").and_then(Value::as_str)
                                                == Some("toolCall")
                                        })
                                        .count()
                                })
                                .or_else(|| {
                                    payload
                                        .get("tool_calls")
                                        .and_then(Value::as_array)
                                        .map(Vec::len)
                                })
                                .unwrap_or_default();
                            let usage = payload
                                .get("usage")
                                .and_then(UsageDigest::from_value)
                                .or_else(|| {
                                    replay
                                        .and_then(|r| r.get("usage"))
                                        .and_then(UsageDigest::from_value)
                                });
                            if let Some(usage) = usage {
                                let replay_label = replay.and_then(|r| {
                                    let p = r.get("provider")?.as_str()?;
                                    let m = r.get("model")?.as_str()?;
                                    (!p.is_empty() && !m.is_empty()).then(|| format!("{p}/{m}"))
                                });
                                let output_tokens = usage.output.unwrap_or_default();
                                let effective_stop = stop.or_else(|| {
                                    replay
                                        .and_then(|r| r.get("stopReason"))
                                        .and_then(Value::as_str)
                                });
                                if !matches!(effective_stop, Some("error" | "aborted" | "steered"))
                                {
                                    let duration_ms = replay
                                        .and_then(|r| r.get("durationMs"))
                                        .and_then(Value::as_u64);
                                    let first_token_ms = replay
                                        .and_then(|r| r.get("firstTokenMs"))
                                        .and_then(Value::as_u64);
                                    let writing_ms = replay
                                        .and_then(|r| r.get("writingMs"))
                                        .and_then(Value::as_u64);
                                    let writing_tokens = replay
                                        .and_then(|r| r.get("writingTokens"))
                                        .and_then(Value::as_u64);
                                    if duration_ms.is_some()
                                        || writing_ms.is_some()
                                        || first_token_ms.is_some()
                                    {
                                        out.token_speed = Some(
                                            crate::runtime::session_read::SavedResponseTiming {
                                                output_tokens,
                                                duration_ms,
                                                first_token_ms,
                                                writing_ms,
                                                writing_tokens,
                                            },
                                        );
                                    }
                                }
                                out.usage = Some(usage);
                                out.usage_label = replay_label;
                                out.usage_source = "assistant";
                            }
                        }
                        IndexedMessageRole::Assistant
                    }
                    Some("tool_result") => {
                        out.total_messages_delta = 1;
                        out.tool_results_delta = 1;
                        let tool = payload.pointer("/replay/toolName").and_then(Value::as_str);
                        if tool.is_none_or(is_file_touching_tool) {
                            flags |= msg_flags::TOUCHES_FILES;
                        }
                        if tool == Some("computer_use")
                            && matches!(
                                payload
                                    .pointer("/replay/details/session/scope/kind")
                                    .and_then(Value::as_str),
                                Some("target" | "display")
                            )
                        {
                            flags |= msg_flags::PERSONAL_DESKTOP_SCOPE;
                        }
                        if let Some(usage) = payload
                            .pointer("/replay/usage")
                            .and_then(UsageDigest::from_value)
                        {
                            let source = if matches!(tool, Some("agent" | "workflow")) {
                                "subagent"
                            } else {
                                "tool"
                            };
                            out.usage = Some(usage);
                            out.usage_source = source;
                        }
                        IndexedMessageRole::ToolResult
                    }
                    Some("developer") => {
                        out.total_messages_delta = 1;
                        IndexedMessageRole::Developer
                    }
                    Some("notification") => {
                        out.total_messages_delta = 1;
                        IndexedMessageRole::Notification
                    }
                    _ => {
                        out.total_messages_delta = 1;
                        IndexedMessageRole::Other
                    }
                };
                out.digest = IndexedEntryDigest::Message(IndexedMessageDigest {
                    role,
                    flags,
                    assistant_identity_idx: None,
                });
            }
            _ => {}
        }
        out
    }
}

/// Map known `model_usage` reason labels to `'static` strs (keeping cache_by_source
/// keys exact for all built-in reasons, falling back to `"auxiliary"` for unknown).
fn leak_or_static_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("side_question") => "side_question",
        Some("subagent") => "subagent",
        Some("title") | Some("session_title") => "session_title",
        Some("session_name") => "session_name",
        Some("compaction") => "compaction",
        Some("branch_summary") => "branch_summary",
        Some("assistant") => "assistant",
        Some("tool") => "tool",
        Some("plugin") => "plugin",
        Some("classifier") => "classifier",
        Some("auto_review") => "auto_review",
        Some("auxiliary") | None => "auxiliary",
        // Custom/plugin reason strings are rare; keep them accurate by matching
        // `session_read::compute_session_stats` on custom labels when needed.
        Some(other) => {
            // Intern rare custom reason labels in a bounded static table.
            use std::sync::{Mutex, OnceLock};
            static CUSTOM: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
            let mut set = CUSTOM
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(&existing) = set.get(other) {
                existing
            } else if set.len() < 128 {
                let leaked: &'static str = Box::leak(other.to_owned().into_boxed_str());
                set.insert(leaked);
                leaked
            } else {
                "auxiliary"
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming serde `Pick` visitors (mirroring `summary.rs` with zero Value DOM)
// ---------------------------------------------------------------------------

trait Pick: Default {
    fn string(_value: &str) -> Self {
        Self::default()
    }

    fn unsigned(_value: u64) -> Self {
        Self::default()
    }

    fn float(_value: f64) -> Self {
        Self::default()
    }

    fn boolean(_value: bool) -> Self {
        Self::default()
    }

    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Self::default())
    }

    fn array<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Self::default())
    }
}

struct Picked<T>(T);

impl<'de, T: Pick> Deserialize<'de> for Picked<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_any(PickVisitor(PhantomData))
            .map(Picked)
    }
}

struct PickVisitor<T>(PhantomData<T>);

impl<'de, T: Pick> Visitor<'de> for PickVisitor<T> {
    type Value = T;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<T, E> {
        Ok(T::boolean(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<T, E> {
        Ok(T::float(value as f64))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<T, E> {
        Ok(T::unsigned(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<T, E> {
        Ok(T::float(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<T, E> {
        Ok(T::string(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<T, E> {
        Ok(T::default())
    }

    fn visit_none<E: de::Error>(self) -> Result<T, E> {
        Ok(T::default())
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<T, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<T, A::Error> {
        T::array(seq)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
        T::object(map)
    }
}

#[derive(Default)]
enum Key {
    Type,
    RpcBash,
    RpcBashData,
    ExcludeFromContext,
    AnnouncedPermissions,
    CustomType,
    Payload,
    Text,
    Images,
    Author,
    StopReason,
    StopReasonCamel,
    ResponseId,
    ToolCalls,
    Usage,
    Replay,
    Content,
    Provider,
    Api,
    Model,
    ModelId,
    Reason,
    FromId,
    Summary,
    FirstKeptEntryId,
    ToolName,
    Details,
    Session,
    Scope,
    Kind,
    DurationMs,
    FirstTokenMs,
    WritingMs,
    WritingTokens,
    InputTokens,
    Input,
    OutputTokens,
    Output,
    CacheReadTokens,
    CacheRead,
    CacheWriteTokens,
    CacheWrite,
    CacheReadUnreported,
    CacheReadUnreportedCamel,
    CacheWriteUnreported,
    CacheWriteUnreportedCamel,
    Cost,
    Total,
    Id,
    Name,
    #[default]
    Other,
}

impl Pick for Key {
    fn string(value: &str) -> Self {
        match value {
            "type" => Self::Type,
            RPC_BASH_ENTRY_FIELD => Self::RpcBash,
            RPC_BASH_DATA_FIELD => Self::RpcBashData,
            "excludeFromContext" => Self::ExcludeFromContext,
            ANNOUNCED_PERMISSIONS_FIELD => Self::AnnouncedPermissions,
            "customType" => Self::CustomType,
            "payload" => Self::Payload,
            "text" => Self::Text,
            "images" => Self::Images,
            "author" => Self::Author,
            "stop_reason" => Self::StopReason,
            "stopReason" => Self::StopReasonCamel,
            "response_id" => Self::ResponseId,
            "tool_calls" => Self::ToolCalls,
            "usage" => Self::Usage,
            "replay" => Self::Replay,
            "content" => Self::Content,
            "provider" => Self::Provider,
            "api" => Self::Api,
            "model" => Self::Model,
            "modelId" => Self::ModelId,
            "reason" => Self::Reason,
            "fromId" => Self::FromId,
            "summary" => Self::Summary,
            "firstKeptEntryId" => Self::FirstKeptEntryId,
            "toolName" => Self::ToolName,
            "details" => Self::Details,
            "session" => Self::Session,
            "scope" => Self::Scope,
            "kind" => Self::Kind,
            "durationMs" => Self::DurationMs,
            "firstTokenMs" => Self::FirstTokenMs,
            "writingMs" => Self::WritingMs,
            "writingTokens" => Self::WritingTokens,
            "input_tokens" => Self::InputTokens,
            "input" => Self::Input,
            "output_tokens" => Self::OutputTokens,
            "output" => Self::Output,
            "cache_read_tokens" => Self::CacheReadTokens,
            "cacheRead" => Self::CacheRead,
            "cache_write_tokens" => Self::CacheWriteTokens,
            "cacheWrite" => Self::CacheWrite,
            "cache_read_unreported" => Self::CacheReadUnreported,
            "cacheReadUnreported" => Self::CacheReadUnreportedCamel,
            "cache_write_unreported" => Self::CacheWriteUnreported,
            "cacheWriteUnreported" => Self::CacheWriteUnreportedCamel,
            "cost" => Self::Cost,
            "total" => Self::Total,
            "id" => Self::Id,
            "name" => Self::Name,
            _ => Self::Other,
        }
    }
}

#[derive(Default)]
struct JsonString(Option<String>);
impl Pick for JsonString {
    fn string(value: &str) -> Self {
        Self(Some(value.to_owned()))
    }
}

#[derive(Default)]
struct JsonNonEmptyStr {
    is_string: bool,
    non_empty: bool,
    trimmed_non_empty: bool,
}
impl Pick for JsonNonEmptyStr {
    fn string(value: &str) -> Self {
        Self {
            is_string: true,
            non_empty: !value.is_empty(),
            trimmed_non_empty: !value.trim().is_empty(),
        }
    }
}

#[derive(Default)]
struct JsonU64(Option<u64>);
impl Pick for JsonU64 {
    fn unsigned(value: u64) -> Self {
        Self(Some(value))
    }
}

#[derive(Default)]
struct JsonF64(Option<f64>);
impl Pick for JsonF64 {
    fn unsigned(value: u64) -> Self {
        Self(Some(value as f64))
    }
    fn float(value: f64) -> Self {
        Self(Some(value))
    }
}

#[derive(Default)]
struct JsonBool(bool);
impl Pick for JsonBool {
    fn boolean(value: bool) -> Self {
        Self(value)
    }
}

#[derive(Default)]
struct JsonNonNull(bool);
impl Pick for JsonNonNull {
    fn string(_: &str) -> Self {
        Self(true)
    }
    fn unsigned(_: u64) -> Self {
        Self(true)
    }
    fn float(_: f64) -> Self {
        Self(true)
    }
    fn boolean(_: bool) -> Self {
        Self(true)
    }
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Self(true))
    }
    fn array<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Self(true))
    }
}

#[derive(Default)]
struct NonEmptyArray(bool);
impl Pick for NonEmptyArray {
    fn array<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        let has_any = seq.next_element::<IgnoredAny>()?.is_some();
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Self(has_any))
    }
}

#[derive(Default)]
struct RpcBashDataDigest {
    exclude_from_context: bool,
}
impl Pick for RpcBashDataDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut digest = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            if matches!(key, Key::ExcludeFromContext) {
                let Picked(JsonBool(v)) = map.next_value::<Picked<JsonBool>>()?;
                digest.exclude_from_context = v;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(digest)
    }
}

#[derive(Default)]
struct CostDigest(Option<f64>);
impl Pick for CostDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut total = None;
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            if matches!(key, Key::Total) {
                let Picked(JsonF64(v)) = map.next_value::<Picked<JsonF64>>()?;
                total = v;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(Self(total))
    }
}

impl Pick for UsageDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut u = Self {
            is_object: true,
            ..Self::default()
        };
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            match key {
                Key::InputTokens => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    if v.is_some() {
                        u.input = v;
                    }
                }
                Key::Input => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    if u.input.is_none() {
                        u.input = v;
                    }
                }
                Key::OutputTokens => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    if v.is_some() {
                        u.output = v;
                    }
                }
                Key::Output => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    if u.output.is_none() {
                        u.output = v;
                    }
                }
                Key::CacheReadTokens => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    if v.is_some() {
                        u.cache_read = v;
                    }
                }
                Key::CacheRead => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    if u.cache_read.is_none() {
                        u.cache_read = v;
                    }
                }
                Key::CacheWriteTokens => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    if v.is_some() {
                        u.cache_write = v;
                    }
                }
                Key::CacheWrite => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    if u.cache_write.is_none() {
                        u.cache_write = v;
                    }
                }
                Key::CacheReadUnreported | Key::CacheReadUnreportedCamel => {
                    let Picked(JsonBool(v)) = map.next_value::<Picked<JsonBool>>()?;
                    u.cache_read_unreported |= v;
                }
                Key::CacheWriteUnreported | Key::CacheWriteUnreportedCamel => {
                    let Picked(JsonBool(v)) = map.next_value::<Picked<JsonBool>>()?;
                    u.cache_write_unreported |= v;
                }
                Key::Cost => {
                    let Picked(CostDigest(v)) = map.next_value::<Picked<CostDigest>>()?;
                    u.cost_total = v;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(u)
    }
}

#[derive(Default)]
struct ToolCallItemDigest {
    id: Option<String>,
    name: Option<String>,
}
impl Pick for ToolCallItemDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut item = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            match key {
                Key::Id => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    item.id = v;
                }
                Key::Name => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    item.name = v;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(item)
    }
}

#[derive(Default)]
struct ToolCallsArrayDigest {
    count: usize,
    touches_files: bool,
    workflow_call_ids: Vec<String>,
}
impl Pick for ToolCallsArrayDigest {
    fn array<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        let mut digest = Self::default();
        while let Some(Picked(item)) = seq.next_element::<Picked<ToolCallItemDigest>>()? {
            digest.count += 1;
            if let Some(name) = item.name.as_deref() {
                if is_file_touching_tool(name) {
                    digest.touches_files = true;
                }
                if name == "workflow"
                    && let Some(id) = item.id
                {
                    digest.workflow_call_ids.push(id);
                }
            }
        }
        Ok(digest)
    }
}

#[derive(Default)]
struct ReplayContentBlockDigest {
    is_tool_call: bool,
    name: Option<String>,
}
impl Pick for ReplayContentBlockDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut block = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            match key {
                Key::Type => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    block.is_tool_call = v.as_deref() == Some("toolCall");
                }
                Key::Name => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    block.name = v;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(block)
    }
}

#[derive(Default)]
struct ReplayContentArrayDigest {
    is_array: bool,
    tool_call_count: usize,
    touches_files: bool,
}
impl Pick for ReplayContentArrayDigest {
    fn array<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        let mut digest = Self {
            is_array: true,
            ..Self::default()
        };
        while let Some(Picked(block)) = seq.next_element::<Picked<ReplayContentBlockDigest>>()? {
            if block.is_tool_call {
                digest.tool_call_count += 1;
                if block.name.as_deref().is_some_and(is_file_touching_tool) {
                    digest.touches_files = true;
                }
            }
        }
        Ok(digest)
    }
}

#[derive(Default)]
struct DetailsScopeDigest {
    personal_desktop_scope: bool,
}
impl Pick for DetailsScopeDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut digest = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            if matches!(key, Key::Session) {
                let Picked(session) = map.next_value::<Picked<DetailsSessionDigest>>()?;
                digest.personal_desktop_scope |= session.personal_desktop_scope;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(digest)
    }
}

#[derive(Default)]
struct DetailsSessionDigest {
    personal_desktop_scope: bool,
}
impl Pick for DetailsSessionDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut digest = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            if matches!(key, Key::Scope) {
                let Picked(scope) = map.next_value::<Picked<DetailsScopeKindDigest>>()?;
                digest.personal_desktop_scope |= scope.personal_desktop_scope;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(digest)
    }
}

#[derive(Default)]
struct DetailsScopeKindDigest {
    personal_desktop_scope: bool,
}
impl Pick for DetailsScopeKindDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut digest = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            if matches!(key, Key::Kind) {
                let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                if matches!(v.as_deref(), Some("target" | "display")) {
                    digest.personal_desktop_scope = true;
                }
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(digest)
    }
}

#[derive(Default)]
struct ReplayDigest {
    provider: Option<String>,
    api: Option<String>,
    model: Option<String>,
    tool_name: Option<String>,
    tool_call_count: Option<usize>,
    touches_files: bool,
    personal_desktop_scope: bool,
    usage: Option<UsageDigest>,
    stop_reason: Option<String>,
    duration_ms: Option<u64>,
    first_token_ms: Option<u64>,
    writing_ms: Option<u64>,
    writing_tokens: Option<u64>,
}
impl Pick for ReplayDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut r = Self::default();
        let mut details_personal = false;
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            match key {
                Key::Provider => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    r.provider = v;
                }
                Key::Api => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    r.api = v;
                }
                Key::Model => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    r.model = v;
                }
                Key::ToolName => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    r.tool_name = v;
                }
                Key::Content => {
                    let Picked(c) = map.next_value::<Picked<ReplayContentArrayDigest>>()?;
                    if c.is_array {
                        r.tool_call_count = Some(c.tool_call_count);
                        r.touches_files |= c.touches_files;
                    }
                }
                Key::Details => {
                    let Picked(d) = map.next_value::<Picked<DetailsScopeDigest>>()?;
                    details_personal |= d.personal_desktop_scope;
                }
                Key::Usage => {
                    let Picked(u) = map.next_value::<Picked<UsageDigest>>()?;
                    if u.is_object {
                        r.usage = Some(u);
                    }
                }
                Key::StopReasonCamel => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    r.stop_reason = v;
                }
                Key::DurationMs => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    r.duration_ms = v;
                }
                Key::FirstTokenMs => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    r.first_token_ms = v;
                }
                Key::WritingMs => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    r.writing_ms = v;
                }
                Key::WritingTokens => {
                    let Picked(JsonU64(v)) = map.next_value::<Picked<JsonU64>>()?;
                    r.writing_tokens = v;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        if r.tool_name.as_deref() == Some("computer_use") && details_personal {
            r.personal_desktop_scope = true;
        }
        Ok(r)
    }
}

#[derive(Default)]
struct ResponseIdCheckpointUsage(Option<UsageDigest>);
impl Pick for ResponseIdCheckpointUsage {
    fn string(value: &str) -> Self {
        // Only legacy compaction checkpoints pack a JSON object with `usage`
        // into `response_id`; normal provider response IDs never start with `{`.
        if !value.starts_with('{') {
            return Self(None);
        }
        let usage = serde_json::from_str::<Picked<CheckpointUsageEnvelope>>(value)
            .ok()
            .and_then(|Picked(env)| env.usage)
            .filter(|u| u.is_object);
        Self(usage)
    }
}

#[derive(Default)]
struct CheckpointUsageEnvelope {
    usage: Option<UsageDigest>,
}
impl Pick for CheckpointUsageEnvelope {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut usage = None;
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            if matches!(key, Key::Usage) {
                let Picked(u) = map.next_value::<Picked<UsageDigest>>()?;
                if u.is_object {
                    usage = Some(u);
                }
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(Self { usage })
    }
}

#[derive(Default)]
struct PayloadDigest {
    user_text_non_empty: bool,
    text_non_empty: bool,
    has_images: bool,
    has_author: bool,
    stop_reason: Option<String>,
    checkpoint_response_usage: Option<UsageDigest>,
    tool_calls_count: usize,
    touches_files: bool,
    workflow_call_ids: Vec<String>,
    usage: Option<UsageDigest>,
    replay: ReplayDigest,
}

impl PayloadDigest {
    fn read_field<'de, A: MapAccess<'de>>(
        &mut self,
        key: &Key,
        map: &mut A,
    ) -> Result<bool, A::Error> {
        match key {
            Key::Text => {
                let Picked(s) = map.next_value::<Picked<JsonNonEmptyStr>>()?;
                self.user_text_non_empty |= s.non_empty;
                self.text_non_empty |= s.trimmed_non_empty;
            }
            Key::Images => {
                let Picked(NonEmptyArray(v)) = map.next_value::<Picked<NonEmptyArray>>()?;
                self.has_images |= v;
            }
            Key::Author => {
                let Picked(JsonNonNull(v)) = map.next_value::<Picked<JsonNonNull>>()?;
                self.has_author |= v;
            }
            Key::StopReason => {
                let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                self.stop_reason = v;
            }
            Key::ResponseId => {
                let Picked(ResponseIdCheckpointUsage(u)) =
                    map.next_value::<Picked<ResponseIdCheckpointUsage>>()?;
                self.checkpoint_response_usage = u;
            }
            Key::ToolCalls => {
                let Picked(tc) = map.next_value::<Picked<ToolCallsArrayDigest>>()?;
                self.tool_calls_count = tc.count;
                self.touches_files |= tc.touches_files;
                self.workflow_call_ids = tc.workflow_call_ids;
            }
            Key::Usage => {
                let Picked(u) = map.next_value::<Picked<UsageDigest>>()?;
                if u.is_object {
                    self.usage = Some(u);
                }
            }
            Key::Replay => {
                let Picked(r) = map.next_value::<Picked<ReplayDigest>>()?;
                self.replay = r;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

impl Pick for PayloadDigest {
    fn string(value: &str) -> Self {
        Self {
            user_text_non_empty: !value.is_empty(),
            text_non_empty: !value.trim().is_empty(),
            ..Self::default()
        }
    }

    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut digest = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            if !digest.read_field(&key, &mut map)? {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(digest)
    }
}

#[derive(Default)]
struct EntryDataDigest {
    message_type: Option<String>,
    rpc_bash: bool,
    rpc_bash_exclude_from_context: bool,
    has_announced_permissions: bool,
    custom_type: Option<String>,
    provider: Option<String>,
    model_id: Option<String>,
    reason: Option<String>,
    has_from_id_string: bool,
    has_summary_string: bool,
    summary_non_empty: bool,
    first_kept_entry_id: Option<EntryId>,
    usage: Option<UsageDigest>,
    payload: Option<PayloadDigest>,
    own: PayloadDigest,
}

impl Pick for EntryDataDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut d = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            match key {
                Key::Type => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    d.message_type = v;
                }
                Key::RpcBash => {
                    let Picked(JsonBool(v)) = map.next_value::<Picked<JsonBool>>()?;
                    d.rpc_bash = v;
                }
                Key::RpcBashData => {
                    let Picked(b) = map.next_value::<Picked<RpcBashDataDigest>>()?;
                    d.rpc_bash_exclude_from_context = b.exclude_from_context;
                }
                Key::AnnouncedPermissions => {
                    map.next_value::<IgnoredAny>()?;
                    d.has_announced_permissions = true;
                }
                Key::CustomType => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    d.custom_type = v;
                }
                Key::Provider => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    d.provider = v;
                }
                Key::ModelId => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    d.model_id = v;
                }
                Key::Reason => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    d.reason = v;
                }
                Key::FromId => {
                    let Picked(s) = map.next_value::<Picked<JsonNonEmptyStr>>()?;
                    d.has_from_id_string = s.is_string;
                }
                Key::Summary => {
                    let Picked(s) = map.next_value::<Picked<JsonNonEmptyStr>>()?;
                    d.has_summary_string = s.is_string;
                    d.summary_non_empty = s.trimmed_non_empty;
                }
                Key::FirstKeptEntryId => {
                    let Picked(JsonString(v)) = map.next_value::<Picked<JsonString>>()?;
                    d.first_kept_entry_id = v.and_then(|s| s.parse().ok());
                }
                Key::Usage => {
                    let Picked(u) = map.next_value::<Picked<UsageDigest>>()?;
                    if u.is_object {
                        d.usage = Some(u);
                    }
                }
                Key::Payload => {
                    let Picked(p) = map.next_value::<Picked<PayloadDigest>>()?;
                    d.payload = Some(p);
                }
                key => {
                    if !d.own.read_field(&key, &mut map)? {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
        }
        Ok(d)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use serde_json::json;

    use super::*;
    use crate::runtime::model::{Message, ToolCall};
    use crate::runtime::storage::transcript::{SessionMetadata, SessionStore};

    #[test]
    fn indexed_session_matches_full_snapshot_and_incremental_extend() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(dir.path());
        let created = store
            .create(SessionMetadata(json!({
                "cwd": "/workspace/demo",
                "name": "indexed parity",
            })))
            .unwrap();
        let id = created.id;

        let u1 = store
            .append(
                id,
                "message",
                serde_json::to_value(Message::User("first".into())).unwrap(),
            )
            .unwrap();
        let a1 = store
            .append(
                id,
                "message",
                serde_json::to_value(Message::Assistant {
                    text: "running tool".into(),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        input: json!({"path": "Cargo.toml"}),
                        arguments_error: None,
                    }],
                    stop_reason: Some("toolUse".into()),
                    usage: None,
                    response_id: None,
                    replay: None,
                })
                .unwrap(),
            )
            .unwrap();
        let t1 = store
            .append(
                id,
                "message",
                serde_json::to_value(Message::ToolResult {
                    id: "c1".into(),
                    content: "ok".into(),
                    is_error: false,
                    replay: None,
                })
                .unwrap(),
            )
            .unwrap();
        let _label = store
            .append_label_change(id, u1.id, Some("checkpoint"))
            .unwrap();
        let _compaction = store
            .append(
                id,
                "compaction",
                json!({
                    "summary": "## Summary\nDone",
                    "firstKeptEntryId": a1.id.to_string(),
                    "tokensBefore": 1200,
                    "fromHook": false,
                }),
            )
            .unwrap();

        let (header_id, _created_at, header_metadata) = store.read_session_header(id).unwrap();
        assert_eq!(header_id, id);
        assert_eq!(header_metadata.0["name"], json!("indexed parity"));

        let initial_index = store.load_index(id).unwrap();
        let initial_full = store.load(id).unwrap();
        let initial_branch_ids: Vec<EntryId> = initial_index
            .active_branch_indices()
            .unwrap()
            .into_iter()
            .map(|idx| initial_index.entries[idx as usize].id)
            .collect();
        let full_branch_ids: Vec<EntryId> = initial_full
            .active_branch()
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(initial_branch_ids, full_branch_ids);
        let label_indices: Vec<u32> = initial_index
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry.digest, IndexedEntryDigest::Label))
            .map(|(i, _)| i as u32)
            .collect();
        let label_entries = store
            .read_indexed_entries(id, &initial_index, &label_indices)
            .unwrap();
        let labels = crate::runtime::storage::transcript::resolve_session_labels(&label_entries);
        assert_eq!(
            labels.get(&u1.id).map(|l| l.label.as_str()),
            Some("checkpoint")
        );

        // Append more entries so the next load exercises incremental `extend_indexed`.
        let u2 = store
            .append(
                id,
                "message",
                serde_json::to_value(Message::User("second".into())).unwrap(),
            )
            .unwrap();
        let a2 = store
            .append(
                id,
                "message",
                serde_json::to_value(Message::Assistant {
                    text: "done".into(),
                    tool_calls: Vec::new(),
                    stop_reason: Some("stop".into()),
                    usage: None,
                    response_id: None,
                    replay: None,
                })
                .unwrap(),
            )
            .unwrap();

        let extended = store.load_index(id).unwrap();
        let fresh_store = SessionStore::from_data_dir(dir.path());
        let rebuilt = fresh_store.load_index(id).unwrap();
        assert_eq!(extended.entries.len(), rebuilt.entries.len());
        assert_eq!(extended.active_leaf, rebuilt.active_leaf);
        assert_eq!(extended.active_leaf, Some(a2.id));
        assert_eq!(
            extended.active_branch_indices().unwrap(),
            rebuilt.active_branch_indices().unwrap()
        );

        // Paginate backward across active branch and verify exact match with full branch.
        let mut cursor = None;
        let mut paged_ids = Vec::new();
        loop {
            let (_, page) = store
                .read_history_page_before(id, cursor, NonZeroUsize::new(2).unwrap(), usize::MAX)
                .unwrap();
            let mut ids: Vec<EntryId> = page
                .entries
                .iter()
                .map(|val| val["id"].as_str().unwrap().parse().unwrap())
                .collect();
            ids.reverse();
            paged_ids.extend(ids);
            cursor = page.older_before;
            if cursor.is_none() {
                break;
            }
        }
        paged_ids.reverse();
        let full_after = store.load(id).unwrap();
        let expected_ids: Vec<EntryId> = full_after
            .active_branch()
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(paged_ids, expected_ids);
        assert!(paged_ids.contains(&t1.id) && paged_ids.contains(&u2.id));
    }
}
