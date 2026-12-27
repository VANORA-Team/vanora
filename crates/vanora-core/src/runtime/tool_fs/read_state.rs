//! Content-digest tracking for files read or written during a session.
//!
//! Preconditions guard built-in mutation tools (`write`, `edit`, `apply_patch`)
//! against blind overwrites and silent conflicts without relying on filesystem
//! timestamps (`mtime`), which are too coarse on many filesystems and break on
//! atomic renames or clock skew.

use std::{collections::HashMap, io::ErrorKind, sync::Mutex};

use anyhow::{Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::runtime::{
    apply_patch::{self, PatchOperation},
    model::{Message, ToolCall},
};

use super::{ToolPath, ToolWorkspace};

/// Status returned by [`ToolWorkspace::check_targeted_edit`] before matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditReadStatus {
    /// Read tracking is disabled for this workspace.
    Untracked,
    /// The file was previously read/written and its on-disk SHA-256 matches.
    Fresh,
    /// The file was previously read/written, but its on-disk SHA-256 changed.
    ///
    /// Targeted edits still proceed to match against the current bytes: if the
    /// hunks match uniquely, the edit applies silently and refreshes the digest.
    ExternalDiskChange,
}

#[derive(Debug, Clone)]
struct ReadFileEntry {
    /// Full-file SHA-256 digest of the last observed content (never `mtime`).
    sha256: [u8; 32],
    /// Whether the model has observed the complete file content at `sha256`.
    full_read: bool,
    /// Sorted, merged, non-overlapping, non-adjacent **half-open** 0-based line
    /// intervals `[start, end)` (`start < end`) observed at `sha256`.
    ///
    /// Intervals are cleared once `full_read` becomes `true`, or whenever a
    /// subsequent read sees a different `sha256`.
    line_ranges: Vec<(usize, usize)>,
}

struct ReadFileStateInner {
    entries: HashMap<String, ReadFileEntry>,
    needs_history_seed: bool,
}

/// Per-session read-state table shared across cloned `ToolWorkspace` handles.
pub(crate) struct ReadFileState {
    inner: Mutex<ReadFileStateInner>,
}

impl ReadFileState {
    pub(crate) fn new(needs_history_seed: bool) -> Self {
        Self {
            inner: Mutex::new(ReadFileStateInner {
                entries: HashMap::new(),
                needs_history_seed,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ReadFileStateInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn reset(&self, needs_history_seed: bool) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.needs_history_seed = needs_history_seed;
    }

    pub(crate) fn take_needs_history_seed(&self) -> bool {
        let mut inner = self.lock();
        if inner.needs_history_seed {
            inner.needs_history_seed = false;
            true
        } else {
            false
        }
    }

    /// Record a text read covering the half-open 0-based line interval
    /// `[start_line, end_line)` of a file with `total_lines` lines.
    pub(crate) fn record_read_range(
        &self,
        path: &ToolPath,
        sha256: [u8; 32],
        start_line: usize,
        end_line: usize,
        total_lines: usize,
        complete_file: bool,
    ) {
        let mut inner = self.lock();
        let entry = inner
            .entries
            .entry(path.as_str().to_owned())
            .or_insert_with(|| ReadFileEntry {
                sha256,
                full_read: false,
                line_ranges: Vec::new(),
            });

        if entry.sha256 != sha256 {
            entry.sha256 = sha256;
            entry.full_read = false;
            entry.line_ranges.clear();
        } else if entry.full_read {
            return;
        }

        if complete_file || total_lines == 0 {
            entry.full_read = true;
            entry.line_ranges.clear();
            return;
        }

        let clamped_end = end_line.min(total_lines);
        merge_interval(&mut entry.line_ranges, start_line, clamped_end);

        if entry
            .line_ranges
            .first()
            .is_some_and(|&(start, end)| start == 0 && end >= total_lines)
        {
            entry.full_read = true;
            entry.line_ranges.clear();
        }
    }

    pub(crate) fn record_full_read(&self, path: &ToolPath, sha256: [u8; 32]) {
        let mut inner = self.lock();
        inner.entries.insert(
            path.as_str().to_owned(),
            ReadFileEntry {
                sha256,
                full_read: true,
                line_ranges: Vec::new(),
            },
        );
    }

    /// Record a partial observation at `sha256` without downgrading an existing
    /// `full_read` entry for the same digest.
    fn record_partial_read(&self, path: &ToolPath, sha256: [u8; 32]) {
        let mut inner = self.lock();
        match inner.entries.get(path.as_str()) {
            Some(entry) if entry.sha256 == sha256 => {}
            _ => {
                inner.entries.insert(
                    path.as_str().to_owned(),
                    ReadFileEntry {
                        sha256,
                        full_read: false,
                        line_ranges: Vec::new(),
                    },
                );
            }
        }
    }

    pub(crate) fn record_file_written(&self, path: &ToolPath, bytes: &[u8]) {
        let sha256: [u8; 32] = Sha256::digest(bytes).into();
        self.record_full_read(path, sha256);
    }

    pub(crate) fn record_file_written_if_tracked(&self, path: &ToolPath, bytes: &[u8]) {
        let sha256: [u8; 32] = Sha256::digest(bytes).into();
        let mut inner = self.lock();
        if let Some(entry) = inner.entries.get_mut(path.as_str()) {
            entry.sha256 = sha256;
            entry.full_read = true;
            entry.line_ranges.clear();
        }
    }

    pub(crate) fn record_file_deleted(&self, path: &ToolPath) {
        self.lock().entries.remove(path.as_str());
    }

    pub(crate) fn check_targeted_edit(
        &self,
        path: &ToolPath,
        current_disk_sha256: [u8; 32],
    ) -> Result<EditReadStatus> {
        let inner = self.lock();
        let Some(entry) = inner.entries.get(path.as_str()) else {
            bail!(
                "File {} has not been read yet. Read it with the `read` tool before editing.",
                path.as_str()
            );
        };
        if entry.sha256 == current_disk_sha256 {
            Ok(EditReadStatus::Fresh)
        } else {
            Ok(EditReadStatus::ExternalDiskChange)
        }
    }

    pub(crate) fn check_full_overwrite(
        &self,
        path: &ToolPath,
        current_disk_sha256: [u8; 32],
    ) -> Result<()> {
        let inner = self.lock();
        let Some(entry) = inner.entries.get(path.as_str()) else {
            bail!(
                "File {} already exists and has not been read yet. Read the full file with the `read` tool before overwriting it.",
                path.as_str()
            );
        };
        if entry.sha256 != current_disk_sha256 {
            bail!(
                "File {} has been modified on disk since it was last read. Re-read the full file with the `read` tool before overwriting it.",
                path.as_str()
            );
        }
        if !entry.full_read {
            bail!(
                "File {} has only been partially read. Read the full file with the `read` tool before overwriting it.",
                path.as_str()
            );
        }
        Ok(())
    }

    pub(crate) fn check_delete_read(
        &self,
        path: &ToolPath,
        current_disk_sha256: [u8; 32],
    ) -> Result<()> {
        let inner = self.lock();
        let Some(entry) = inner.entries.get(path.as_str()) else {
            bail!(
                "File {} has not been read yet. Read it with the `read` tool before deleting it.",
                path.as_str()
            );
        };
        if entry.sha256 != current_disk_sha256 {
            bail!(
                "File {} has been modified on disk since it was last read. Re-read it with the `read` tool before deleting it.",
                path.as_str()
            );
        }
        Ok(())
    }
}

/// Insert half-open interval `[start, end)` and merge overlapping or adjacent
/// intervals (`next.0 <= prev.1`). Empty intervals (`start >= end`) are ignored.
fn merge_interval(ranges: &mut Vec<(usize, usize)>, start: usize, end: usize) {
    if start >= end {
        return;
    }
    ranges.push((start, end));
    ranges.sort_unstable_by_key(|interval| (interval.0, interval.1));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges.drain(..) {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    *ranges = merged;
}

/// Compute a file's SHA-256 digest by streaming from `open_read` in 64 KiB chunks.
pub(crate) async fn stream_file_sha256(
    workspace: &ToolWorkspace,
    path: &ToolPath,
) -> Result<[u8; 32]> {
    let mut file = workspace.file_system.open_read(path).await?;
    let mut hasher = Sha256::new();
    let mut remaining = file.size_at_open;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let capacity = remaining.map_or(buffer.len(), |rem| rem.min(buffer.len() as u64) as usize);
        if capacity == 0 {
            break;
        }
        let read = file.reader.read(&mut buffer[..capacity]).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        if let Some(rem) = remaining.as_mut() {
            *rem = rem.saturating_sub(read as u64);
        }
    }
    Ok(hasher.finalize().into())
}

/// Compute an existing file's SHA-256 digest, returning `Ok(None)` when absent.
pub(crate) async fn stream_existing_file_sha256(
    workspace: &ToolWorkspace,
    path: &ToolPath,
) -> Result<Option<[u8; 32]>> {
    match stream_file_sha256(workspace, path).await {
        Ok(digest) => Ok(Some(digest)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Lazily seed `ReadFileState` once from chronological conversation history.
///
/// Only non-error `read`, `write`, `edit`, and `apply_patch` tool results are
/// considered. Paths that no longer exist, fall outside the workspace, or come
/// from malformed tool inputs are silently ignored.
pub(crate) async fn ensure_read_state_seeded(workspace: &ToolWorkspace, messages: &[Message]) {
    let Some(read_state) = workspace.read_state() else {
        return;
    };
    if !read_state.take_needs_history_seed() {
        return;
    }

    let mut pending_calls: HashMap<&str, &ToolCall> = HashMap::new();
    // Avoid re-hashing the same path when history touches it repeatedly.
    let mut digest_cache: HashMap<String, Option<[u8; 32]>> = HashMap::new();

    for message in messages {
        match message {
            Message::Assistant { tool_calls, .. } => {
                for call in tool_calls {
                    if matches!(
                        call.name.as_str(),
                        "read" | "write" | "edit" | "apply_patch"
                    ) {
                        pending_calls.insert(call.id.as_str(), call);
                    }
                }
            }
            Message::ToolResult {
                id,
                content,
                is_error,
                replay,
            } => {
                let Some(call) = pending_calls.remove(id.as_str()) else {
                    continue;
                };
                if *is_error || replay.as_ref().is_some_and(|result| result.is_error) {
                    continue;
                }
                let details = replay.as_ref().and_then(|result| result.details.as_ref());
                seed_from_tool_call(
                    workspace,
                    read_state,
                    call,
                    content,
                    details,
                    &mut digest_cache,
                )
                .await;
            }
            _ => {}
        }
    }
}

async fn cached_existing_sha256(
    workspace: &ToolWorkspace,
    path: &ToolPath,
    cache: &mut HashMap<String, Option<[u8; 32]>>,
) -> Option<[u8; 32]> {
    if let Some(cached) = cache.get(path.as_str()) {
        return *cached;
    }
    let digest = stream_existing_file_sha256(workspace, path)
        .await
        .ok()
        .flatten();
    cache.insert(path.as_str().to_owned(), digest);
    digest
}

async fn seed_from_tool_call(
    workspace: &ToolWorkspace,
    read_state: &ReadFileState,
    call: &ToolCall,
    content: &str,
    details: Option<&Value>,
    digest_cache: &mut HashMap<String, Option<[u8; 32]>>,
) {
    match call.name.as_str() {
        "read" => {
            if read_output_indicates_first_line_exceeds_limit(content) {
                return;
            }
            let Some(path_arg) = call.input.get("path").and_then(Value::as_str) else {
                return;
            };
            let Ok(resolved) = workspace.resolve_for_read(path_arg).await else {
                return;
            };
            let Some(sha256) = cached_existing_sha256(workspace, &resolved, digest_cache).await
            else {
                return;
            };
            let has_range = call.input.get("offset").is_some_and(|v| !v.is_null())
                || call.input.get("limit").is_some_and(|v| !v.is_null());
            if !has_range && !read_output_indicates_partial(content, details) {
                read_state.record_full_read(&resolved, sha256);
            } else {
                read_state.record_partial_read(&resolved, sha256);
            }
        }
        "write" => {
            let Some(path_arg) = call.input.get("path").and_then(Value::as_str) else {
                return;
            };
            let Ok(resolved) = workspace
                .file_system
                .resolve_existing(&workspace.root, path_arg)
                .await
            else {
                return;
            };
            let Some(sha256) = cached_existing_sha256(workspace, &resolved, digest_cache).await
            else {
                return;
            };
            read_state.record_full_read(&resolved, sha256);
        }
        "edit" => {
            let Some(path_arg) = call.input.get("path").and_then(Value::as_str) else {
                return;
            };
            let Ok(resolved) = workspace
                .file_system
                .resolve_existing(&workspace.root, path_arg)
                .await
            else {
                return;
            };
            let Some(sha256) = cached_existing_sha256(workspace, &resolved, digest_cache).await
            else {
                return;
            };
            read_state.record_partial_read(&resolved, sha256);
        }
        "apply_patch" => {
            let Some(patch_text) = call.input.get("input").and_then(Value::as_str) else {
                return;
            };
            let Ok(patch) = apply_patch::parse_patch(patch_text) else {
                return;
            };
            for operation in &patch.operations {
                match operation {
                    PatchOperation::Add(file) => {
                        if let Ok(resolved) = workspace
                            .file_system
                            .resolve_existing(&workspace.root, &file.path)
                            .await
                            && let Some(sha256) =
                                cached_existing_sha256(workspace, &resolved, digest_cache).await
                        {
                            read_state.record_partial_read(&resolved, sha256);
                        }
                    }
                    PatchOperation::Delete(file) => {
                        if let Ok(resolved) = workspace
                            .file_system
                            .resolve_for_write(&workspace.root, &file.path)
                            .await
                        {
                            read_state.record_file_deleted(&resolved);
                        }
                    }
                    PatchOperation::Update(file) => {
                        let destination = file.move_to.as_deref().unwrap_or(&file.path);
                        if let Some(move_to) = &file.move_to
                            && move_to != &file.path
                            && let Ok(old_resolved) = workspace
                                .file_system
                                .resolve_for_write(&workspace.root, &file.path)
                                .await
                        {
                            read_state.record_file_deleted(&old_resolved);
                        }
                        if let Ok(resolved) = workspace
                            .file_system
                            .resolve_existing(&workspace.root, destination)
                            .await
                            && let Some(sha256) =
                                cached_existing_sha256(workspace, &resolved, digest_cache).await
                        {
                            read_state.record_partial_read(&resolved, sha256);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn read_output_indicates_first_line_exceeds_limit(content: &str) -> bool {
    content.starts_with("[Line ")
        && content.contains("This line cannot be returned by a line-range read.")
}

fn read_output_indicates_partial(content: &str, details: Option<&Value>) -> bool {
    details.is_some_and(|d| d.get("truncation").is_some())
        || (content.contains("[Showing lines ") && content.contains("Next offset="))
        || content.contains(" more lines in file. Next offset=")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::model::PiToolResultMessage;
    use serde_json::json;

    fn digest(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn assistant_call(id: &str, name: &str, input: Value) -> Message {
        Message::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                input,
                arguments_error: None,
            }],
            usage: None,
            stop_reason: None,
            response_id: None,
            replay: None,
        }
    }

    fn tool_result(id: &str, name: &str, content: &str, is_error: bool) -> Message {
        Message::ToolResult {
            id: id.to_owned(),
            content: content.to_owned(),
            is_error,
            replay: Some(Box::new(PiToolResultMessage {
                tool_call_id: id.to_owned(),
                tool_name: name.to_owned(),
                content: Vec::new(),
                details: None,
                usage: None,
                nested_calls: None,
                is_error,
                timestamp: 0,
                duration_ms: None,
            })),
        }
    }

    #[test]
    fn disabled_workspace_leaves_preconditions_untracked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let workspace = ToolWorkspace::local(dir.path())?;
        assert!(!workspace.has_read_tracking());
        let path = ToolPath::new(dir.path().join("a.txt").to_string_lossy().into_owned());
        assert_eq!(
            workspace.check_targeted_edit(&path, digest(b"hello"))?,
            EditReadStatus::Untracked
        );
        workspace.check_full_overwrite(&path, digest(b"hello"))?;
        workspace.check_delete_read(&path, digest(b"hello"))?;
        Ok(())
    }

    #[test]
    fn session_workspace_enables_tracking_and_blocks_unread() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let workspace = ToolWorkspace::local_for_session(dir.path(), true, None)?;
        assert!(workspace.has_read_tracking());
        let path = ToolPath::new(dir.path().join("a.txt").to_string_lossy().into_owned());
        let err = workspace
            .check_targeted_edit(&path, digest(b"x"))
            .unwrap_err();
        assert!(err.to_string().contains("has not been read"), "{err:#}");
        let err = workspace
            .check_full_overwrite(&path, digest(b"x"))
            .unwrap_err();
        assert!(err.to_string().contains("has not been read"), "{err:#}");
        let err = workspace
            .check_delete_read(&path, digest(b"x"))
            .unwrap_err();
        assert!(err.to_string().contains("has not been read"), "{err:#}");
        Ok(())
    }

    #[test]
    fn chunked_intervals_merge_to_promote_full_read_and_reset_on_digest_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(
            !ToolWorkspace::local(dir.path())?
                .with_fresh_read_state(false)
                .has_read_tracking()
        );
        let workspace = ToolWorkspace::local(dir.path())?.with_read_tracking();
        let path = ToolPath::new(dir.path().join("doc.txt").to_string_lossy().into_owned());
        let d1 = digest(b"v1");
        let d2 = digest(b"v2");

        // Partial read covers [0, 5) of 10: blocks full overwrite, allows targeted edit check.
        workspace.record_read_range(&path, d1, 0, 5, 10, false);
        assert_eq!(
            workspace.check_targeted_edit(&path, d1)?,
            EditReadStatus::Fresh
        );
        let err = workspace.check_full_overwrite(&path, d1).unwrap_err();
        assert!(err.to_string().contains("partially read"), "{err:#}");

        // Non-adjacent chunk [6, 10) leaves line 5 uncovered.
        workspace.record_read_range(&path, d1, 6, 10, 10, false);
        assert!(workspace.check_full_overwrite(&path, d1).is_err());

        // Missing chunk [5, 6) closes the gap and promotes full_read.
        workspace.record_read_range(&path, d1, 5, 6, 10, false);
        workspace.check_full_overwrite(&path, d1)?;

        // Reading a different digest resets prior intervals and full_read.
        workspace.record_read_range(&path, d2, 0, 3, 10, false);
        assert!(workspace.check_full_overwrite(&path, d2).is_err());
        assert_eq!(
            workspace.check_targeted_edit(&path, d1)?,
            EditReadStatus::ExternalDiskChange
        );
        assert_eq!(
            workspace.check_targeted_edit(&path, d2)?,
            EditReadStatus::Fresh
        );
        Ok(())
    }

    #[test]
    fn external_disk_change_status_and_write_delete_guards() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(
            !ToolWorkspace::local(dir.path())?
                .with_fresh_read_state(false)
                .has_read_tracking()
        );
        let workspace = ToolWorkspace::local(dir.path())?.with_read_tracking();
        let path = ToolPath::new(dir.path().join("doc.txt").to_string_lossy().into_owned());
        let untracked = ToolPath::new(dir.path().join("other.txt").to_string_lossy().into_owned());

        workspace.record_full_read(&path, digest(b"v1"));
        assert_eq!(
            workspace.check_targeted_edit(&path, digest(b"v2"))?,
            EditReadStatus::ExternalDiskChange
        );
        let err = workspace
            .check_full_overwrite(&path, digest(b"v2"))
            .unwrap_err();
        assert!(err.to_string().contains("modified on disk"), "{err:#}");
        let err = workspace
            .check_delete_read(&path, digest(b"v2"))
            .unwrap_err();
        assert!(err.to_string().contains("modified on disk"), "{err:#}");

        // record_file_written_if_tracked updates tracked entries only.
        workspace.record_file_written_if_tracked(&path, b"v2");
        assert_eq!(
            workspace.check_targeted_edit(&path, digest(b"v2"))?,
            EditReadStatus::Fresh
        );
        workspace.record_file_written_if_tracked(&untracked, b"new");
        assert!(
            workspace
                .check_targeted_edit(&untracked, digest(b"new"))
                .is_err()
        );

        // Deleting removes the entry.
        workspace.record_file_deleted(&path);
        assert!(workspace.check_targeted_edit(&path, digest(b"v2")).is_err());
        Ok(())
    }

    #[test]
    fn reset_and_fresh_read_state_isolate_tracking() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(
            !ToolWorkspace::local(dir.path())?
                .with_fresh_read_state(false)
                .has_read_tracking()
        );
        let workspace = ToolWorkspace::local(dir.path())?.with_read_tracking();
        let path = ToolPath::new(dir.path().join("doc.txt").to_string_lossy().into_owned());

        workspace.record_full_read(&path, digest(b"v1"));
        let fresh = workspace.with_fresh_read_state(false);
        assert!(fresh.check_targeted_edit(&path, digest(b"v1")).is_err());
        // Original handle retains its entry.
        assert_eq!(
            workspace.check_targeted_edit(&path, digest(b"v1"))?,
            EditReadStatus::Fresh
        );

        workspace.reset_read_state(false);
        assert!(workspace.check_targeted_edit(&path, digest(b"v1")).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn ensure_read_state_seeded_respects_errors_ranges_and_runs_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let full_path = dir.path().join("full.txt");
        let partial_path = dir.path().join("partial.txt");
        let failed_path = dir.path().join("failed.txt");
        let written_path = dir.path().join("written.txt");
        let edited_path = dir.path().join("edited.txt");
        let patched_path = dir.path().join("patched.txt");
        let huge_line_path = dir.path().join("huge.txt");

        std::fs::write(&full_path, "full")?;
        std::fs::write(&partial_path, "partial")?;
        std::fs::write(&failed_path, "failed")?;
        std::fs::write(&written_path, "written")?;
        std::fs::write(&edited_path, "edited")?;
        std::fs::write(&patched_path, "patched")?;
        std::fs::write(&huge_line_path, "huge")?;

        let workspace = ToolWorkspace::local(dir.path())?
            .with_read_tracking()
            .with_fresh_read_state(true);
        let messages = vec![
            assistant_call("c1", "read", json!({"path": "full.txt"})),
            tool_result("c1", "read", "full", false),
            assistant_call(
                "c2",
                "read",
                json!({"path": "partial.txt", "offset": 1, "limit": 1}),
            ),
            tool_result(
                "c2",
                "read",
                "partial\n\n[1 more lines in file. Next offset=2.]",
                false,
            ),
            assistant_call("c3", "read", json!({"path": "failed.txt"})),
            tool_result("c3", "read", "permission denied", true),
            assistant_call(
                "c4",
                "write",
                json!({"path": "written.txt", "content": "written"}),
            ),
            tool_result("c4", "write", "Successfully wrote to written.txt", false),
            assistant_call(
                "c5",
                "edit",
                json!({"path": "edited.txt", "oldText": "a", "newText": "b"}),
            ),
            tool_result(
                "c5",
                "edit",
                "Successfully replaced 1 block(s) in edited.txt.",
                false,
            ),
            assistant_call(
                "c6",
                "apply_patch",
                json!({"input": "*** Begin Patch\n*** Update File: patched.txt\n@@\n-old\n+patched\n*** End Patch"}),
            ),
            tool_result(
                "c6",
                "apply_patch",
                "Success. Updated the following files:\nM patched.txt",
                false,
            ),
            assistant_call("c7", "read", json!({"path": "huge.txt"})),
            tool_result(
                "c7",
                "read",
                "[Line 1 is 60.0KB, exceeds 50.0KB limit. This line cannot be returned by a line-range read.]",
                false,
            ),
            // Malformed and missing entries must never panic or abort seeding.
            assistant_call("c8", "read", json!({"path": "missing.txt"})),
            tool_result("c8", "read", "ok", false),
            assistant_call("c9", "apply_patch", json!({"input": "not a valid patch"})),
            tool_result("c9", "apply_patch", "ok", false),
        ];

        workspace.ensure_read_state_seeded(&messages).await;

        let resolve = |name: &str| {
            ToolPath::new(
                dir.path()
                    .join(name)
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            )
        };

        // Full read and write allow full overwrite.
        workspace.check_full_overwrite(&resolve("full.txt"), digest(b"full"))?;
        workspace.check_full_overwrite(&resolve("written.txt"), digest(b"written"))?;

        // Ranged read, edit, and apply_patch allow targeted edits but block full overwrite.
        for (name, bytes) in [
            ("partial.txt", &b"partial"[..]),
            ("edited.txt", &b"edited"[..]),
            ("patched.txt", &b"patched"[..]),
        ] {
            let p = resolve(name);
            assert_eq!(
                workspace.check_targeted_edit(&p, digest(bytes))?,
                EditReadStatus::Fresh,
                "{name}"
            );
            assert!(
                workspace.check_full_overwrite(&p, digest(bytes)).is_err(),
                "{name}"
            );
        }

        // Failed read and first-line-exceeds-limit read are NOT seeded.
        assert!(
            workspace
                .check_targeted_edit(&resolve("failed.txt"), digest(b"failed"))
                .is_err()
        );
        assert!(
            workspace
                .check_targeted_edit(&resolve("huge.txt"), digest(b"huge"))
                .is_err()
        );

        // Second call is a no-op because needs_history_seed flipped to false.
        let later = vec![
            assistant_call("c10", "read", json!({"path": "failed.txt"})),
            tool_result("c10", "read", "failed", false),
        ];
        workspace.ensure_read_state_seeded(&later).await;
        assert!(
            workspace
                .check_targeted_edit(&resolve("failed.txt"), digest(b"failed"))
                .is_err()
        );

        // Resetting with needs_history_seed=true allows re-seeding.
        workspace.reset_read_state(true);
        workspace.ensure_read_state_seeded(&later).await;
        assert_eq!(
            workspace.check_targeted_edit(&resolve("failed.txt"), digest(b"failed"))?,
            EditReadStatus::Fresh
        );
        Ok(())
    }
}
