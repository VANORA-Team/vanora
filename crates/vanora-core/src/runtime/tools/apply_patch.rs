//! `apply_patch` tool: Codex-compatible multi-file patches.
//!
//! The tool is deliberately not a stateless parallel tool and not a CodeMode
//! tool. One call can rewrite several files at once, so it runs on the direct
//! dispatch path where it holds every affected path's lock while it reads,
//! matches, and writes, and it stays out of the JavaScript and plugin surfaces
//! that a new tool would otherwise widen.
//!
//! A patch is applied the way Codex applies it: in order, one file operation at a
//! time, against the document state the earlier operations left behind. Nothing
//! reaches the filesystem until the whole patch has parsed, every path has
//! passed the permission boundary, and every hunk has matched.

use super::{
    ensure_target_not_protected, ensure_write_target_not_protected, string_arg,
    write::write_resolved,
};
use crate::runtime::{
    AgentEvent, CancellationToken,
    apply_patch::{self, ChangeLine, PatchOperation, UpdateChunk},
    permissions::Boundary,
    tool_fs::{
        EditReadStatus, ToolPath, ToolWorkspace, editable_text, stream_existing_file_sha256,
    },
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::HashMap,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// Lines of patch text shown per file before the diff is elided.
const MAX_FILE_DIFF_LINES: usize = 400;

/// Total patch text kept in one result's details.
const MAX_DETAILS_DIFF_BYTES: usize = 128 * 1024;

/// Largest file whose removed lines are quoted in a delete's diff.
const MAX_DELETE_DIFF_BYTES: u64 = 64 * 1024;

/// Largest before/after pair reported to an editor frontend, matching
/// [`super::write::editor_diff`] so one file cannot bloat the transcript.
const MAX_EDITOR_DIFF_BYTES: usize = 64 * 1024;

pub(super) struct ApplyPatchOutput {
    pub(super) content: String,
    pub(super) details: Value,
}

/// The workspace facts a resolved write target is judged against.
///
/// These come from the authorization the call already passed, so the tool can
/// re-check a resolved path against the same boundary without deciding policy a
/// second time.
pub(super) struct WriteTargetPolicy<'a> {
    pub(super) root: &'a Path,
    pub(super) boundary: Boundary,
    pub(super) additional_roots: &'a [PathBuf],
    pub(super) host_task_checkout: Option<&'a Path>,
}

impl WriteTargetPolicy<'_> {
    pub(super) fn check(&self, path: &ToolPath) -> Result<()> {
        ensure_target_not_protected(path)?;
        ensure_write_target_not_protected(
            path,
            self.root,
            self.additional_roots,
            self.host_task_checkout,
            self.boundary,
        )
    }
}

/// One file's final state after the whole patch has been replayed in order.
struct FileState {
    /// Where the file ends up.
    target: ToolPath,
    /// Where a `*** Move to:` takes it from, when the patch moves it.
    move_from: Option<ToolPath>,
    /// The destination exactly as the patch spelled it.
    move_to_argument: Option<String>,
    /// The patch argument that last named this file.
    argument: String,
    /// Bytes read from disk, when there was a file there when the patch began.
    /// Deleting or replacing a file does not need its text, so these can be in
    /// any encoding.
    disk: Option<Vec<u8>>,
    /// Content the patch leaves behind; `None` once the patch deletes the file.
    content: Option<String>,
    /// The hunk text and line counts this patch applied to the file.
    diff: String,
    added: usize,
    removed: usize,
    /// The patch wrote over a file that already existed.
    replaced: bool,
    /// Read-state status when this file was first loaded from disk.
    edit_status: EditReadStatus,
}

impl FileState {
    /// The single-line summary Codex prints for this file.
    fn summary_line(&self) -> String {
        let mut line = match (self.content.is_some(), &self.move_from) {
            (false, _) => format!("D {}", self.argument),
            (true, Some(_)) => match &self.move_to_argument {
                Some(destination) => format!("M {} (moved to {destination})", self.argument),
                None => format!("M {}", self.argument),
            },
            (true, None) => format!("M {}", self.argument),
        };
        if self.replaced {
            line.push_str(" (replaced an existing file)");
        }
        line
    }
}

/// The patch's operations replayed against the workspace.
///
/// `states` keeps one entry per path the patch can still reach, so a second
/// operation on the same file continues from the first instead of reading the
/// stale disk content again. `order` preserves first-appearance order for the
/// summary and the commit.
#[derive(Default)]
struct Replay {
    states: HashMap<String, FileState>,
    order: Vec<String>,
}

impl Replay {
    fn state_mut(&mut self, path: &ToolPath) -> Option<&mut FileState> {
        self.states.get_mut(path.as_str())
    }

    /// The state of `target`. The caller sets the content its operation leaves.
    fn entry(
        &mut self,
        target: &ToolPath,
        argument: &str,
        disk: Option<Vec<u8>>,
    ) -> &mut FileState {
        let key = target.as_str().to_owned();
        if !self.states.contains_key(&key) {
            self.order.push(key.clone());
            self.states.insert(
                key.clone(),
                FileState {
                    target: target.clone(),
                    move_from: None,
                    argument: argument.to_owned(),
                    move_to_argument: None,
                    disk,
                    content: None,
                    diff: String::new(),
                    added: 0,
                    removed: 0,
                    replaced: false,
                    edit_status: EditReadStatus::Untracked,
                },
            );
        }
        self.states
            .get_mut(&key)
            .expect("the state was just inserted")
    }

    /// Give a state a new place after `*** Move to:`.
    fn relocate(&mut self, from: &ToolPath, target: &ToolPath, argument: &str) {
        let key = from.as_str().to_owned();
        let Some(mut state) = self.states.remove(&key) else {
            return;
        };
        if self.states.remove(target.as_str()).is_some() {
            // A rename over an existing file replaces it, exactly as `fs::rename`
            // does, so the destination's own pending changes are gone.
            self.order.retain(|entry| entry != target.as_str());
            state.replaced = true;
        }
        // The commit order follows first appearance, so the moved state keeps the
        // position its source had.
        if let Some(position) = self.order.iter().position(|entry| entry == &key) {
            self.order[position] = target.as_str().to_owned();
        }
        state.target = target.clone();
        state.move_from.get_or_insert_with(|| from.clone());
        state.move_to_argument = Some(argument.to_owned());
        self.states.insert(target.as_str().to_owned(), state);
    }

    fn into_states(mut self) -> Vec<FileState> {
        self.order
            .into_iter()
            .filter_map(|key| self.states.remove(&key))
            .collect()
    }
}

pub(super) async fn apply_patch_tool(
    input: &Value,
    call_id: &str,
    workspace: &ToolWorkspace,
    policy: WriteTargetPolicy<'_>,
    cancellation: &CancellationToken,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ApplyPatchOutput> {
    let patch_text = string_arg(input, "input")?;
    let object = input
        .as_object()
        .context("apply_patch input must be an object")?;
    for name in object.keys() {
        if name != "input" {
            bail!(
                "apply_patch input contains unknown field {name:?}; send the patch text in `input`."
            );
        }
    }
    let patch = apply_patch::parse_patch(patch_text)?;
    if let Some(path) = apply_patch::duplicate_add_path(&patch) {
        bail!("The patch adds {path:?} twice; an Add File entry may appear only once.");
    }

    // Every named path is resolved and checked before anything is read, so a
    // rejected path stops the whole patch with nothing changed.
    let mut resolved: HashMap<&str, ToolPath> = HashMap::new();
    for argument in patch.affected_paths() {
        let path = workspace
            .file_system
            .resolve_for_write(&workspace.root, argument)
            .await
            .with_context(|| format!("resolve {argument:?} in the patch"))?;
        policy.check(&path)?;
        workspace.check_target(argument, &path)?;
        resolved.insert(argument, path);
    }
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    // Every affected path is locked, in a stable order, before the first read so
    // two patches cannot interleave and the content each one matches is the
    // content it later replaces. The guards stay alive until the writes settle.
    let mut paths = resolved.values().cloned().collect::<Vec<_>>();
    paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    paths.dedup_by(|left, right| left.as_str() == right.as_str());
    let _locks = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        locks = workspace.lock_paths(&paths) => locks,
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    let mut replay = Replay::default();
    for operation in &patch.operations {
        apply_operation(operation, &resolved, workspace, &mut replay).await?;
    }
    let states = replay.into_states();
    let details = patch_details(&states, workspace.has_editor_buffers());
    emit_event(AgentEvent::ToolCallPreview {
        id: call_id.to_owned(),
        details: details.clone(),
    })?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    let mut completed: Vec<String> = Vec::with_capacity(states.len());
    for (index, state) in states.iter().enumerate() {
        if let Err(error) = commit(state, workspace, cancellation).await {
            // Files are committed in patch order, so report exactly how far the
            // patch got instead of claiming it changed nothing.
            let mut message = format!(
                "Applied {} of {} file(s), then failed on {}: {error:#}",
                completed.len(),
                states.len(),
                state.summary_line()
            );
            if !completed.is_empty() {
                message.push_str("\nAlready applied:");
                for line in &completed {
                    message.push('\n');
                    message.push_str(line);
                }
            }
            message.push_str("\nNot applied:");
            for state in &states[index..] {
                message.push('\n');
                message.push_str(&state.summary_line());
            }
            return Err(anyhow::anyhow!(message));
        }
        completed.push(state.summary_line());
    }

    let mut summary = String::from("Success. Updated the following files:");
    for line in &completed {
        summary.push('\n');
        summary.push_str(line);
    }
    Ok(ApplyPatchOutput {
        content: summary,
        details,
    })
}

/// Replay one operation against the document state the earlier ones left.
async fn apply_operation(
    operation: &PatchOperation,
    resolved: &HashMap<&str, ToolPath>,
    workspace: &ToolWorkspace,
    replay: &mut Replay,
) -> Result<()> {
    let path = |argument: &str| {
        resolved
            .get(argument)
            .cloned()
            .with_context(|| format!("{argument:?} was not resolved"))
    };
    match operation {
        PatchOperation::Add(file) => {
            let target = path(&file.path)?;
            let is_new_entry = replay.state_mut(&target).is_none();
            let disk = if is_new_entry {
                let disk = read_disk(workspace, &target).await?;
                if let Some(bytes) = &disk
                    && workspace.has_read_tracking()
                {
                    let disk_sha256: [u8; 32] = Sha256::digest(bytes).into();
                    workspace.check_full_overwrite(&target, disk_sha256)?;
                }
                disk
            } else {
                None
            };
            let state = replay.entry(&target, &file.path, disk);
            if state.disk.is_some() {
                state.replaced = true;
            }
            let content = apply_patch::add_file_content(&file.lines);
            state.diff = content
                .lines()
                .map(|line| format!("+{line}"))
                .collect::<Vec<_>>()
                .join("\n");
            state.added = file.lines.len();
            state.removed = 0;
            state.content = Some(content);
            Ok(())
        }
        PatchOperation::Delete(file) => {
            let target = path(&file.path)?;
            let (removed, diff) = match replay.state_mut(&target) {
                // The patch deleted a file it had already changed or created.
                Some(state) => state
                    .content
                    .as_deref()
                    .map_or((0, String::new()), removed_diff),
                None => {
                    let Some(disk) = read_disk(workspace, &target).await? else {
                        bail!(
                            "Delete File for {:?} cannot run: the file does not exist.",
                            file.path
                        );
                    };
                    if workspace.has_read_tracking() {
                        let disk_sha256: [u8; 32] = Sha256::digest(&disk).into();
                        workspace.check_delete_read(&target, disk_sha256)?;
                    }
                    let (removed, diff) = removed_diff(&String::from_utf8_lossy(&disk));
                    let state = replay.entry(&target, &file.path, Some(disk));
                    state.content = None;
                    state.diff = diff;
                    state.removed = removed;
                    return Ok(());
                }
            };
            let state = replay
                .state_mut(&target)
                .expect("the delete matched or created the state");
            state.content = None;
            state.diff = diff;
            state.removed = removed;
            Ok(())
        }
        PatchOperation::Update(file) => {
            let target = path(&file.path)?;
            let (original, disk, edit_status) = match replay.state_mut(&target) {
                Some(state) => (
                    state.content.clone().with_context(|| {
                        format!(
                            "Update File for {:?} cannot run: the patch deleted it earlier.",
                            file.path
                        )
                    })?,
                    state.disk.clone(),
                    state.edit_status,
                ),
                None => {
                    let disk = read_disk(workspace, &target).await?;
                    let Some(contents) = disk.clone() else {
                        bail!(
                            "Update File for {:?} cannot run: the file does not exist. Add it with '*** Add File: '.",
                            file.path
                        );
                    };
                    let edit_status = if workspace.has_read_tracking() {
                        let disk_sha256: [u8; 32] = Sha256::digest(&contents).into();
                        workspace.check_targeted_edit(&target, disk_sha256)?
                    } else {
                        EditReadStatus::Untracked
                    };
                    let content = editable_text(contents)
                        .with_context(|| format!("Update File for {:?} cannot run", file.path))?;
                    (content, disk, edit_status)
                }
            };
            let content = match apply_patch::apply_update_chunks(
                &file.path,
                &original,
                &file.chunks,
            ) {
                Ok(content) => content,
                Err(error) if edit_status == EditReadStatus::ExternalDiskChange => {
                    return Err(anyhow::anyhow!(
                        "{error:#} The file changed on disk since your last read; re-read it with `read` before retrying."
                    ));
                }
                Err(error) => return Err(error),
            };
            let (diff, added, removed) = update_diff(&file.chunks);
            let state = replay.entry(&target, &file.path, disk);
            state.edit_status = edit_status;
            state.content = Some(content);
            state.diff = diff;
            state.added = added;
            state.removed = removed;

            if let Some(argument) = &file.move_to {
                let destination = path(argument)?;
                if destination != target
                    && workspace.has_read_tracking()
                    && replay.state_mut(&destination).is_none()
                    && let Some(dest_sha256) =
                        stream_existing_file_sha256(workspace, &destination).await?
                {
                    workspace.check_full_overwrite(&destination, dest_sha256)?;
                }
                replay.relocate(&target, &destination, argument);
            }
            Ok(())
        }
    }
}

/// Recheck the file, then bring it to the state the patch left.
async fn commit(
    state: &FileState,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<()> {
    let source = state
        .move_from
        .clone()
        .unwrap_or_else(|| state.target.clone());
    // A file rewritten by something other than a Vanora tool after the match was
    // computed would be overwritten with a stale result.
    if let Some(disk) = &state.disk {
        let current = workspace
            .file_system
            .read_for_change(&source)
            .await
            .with_context(|| format!("re-read {}", source.as_str()))?;
        if &current != disk {
            bail!(
                "{} changed on disk after the patch was matched. Re-read it and send the hunks again.",
                source.as_str()
            );
        }
    }

    let Some(content) = &state.content else {
        // Added then deleted: there is nothing on disk to remove.
        if state.disk.is_none() {
            return Ok(());
        }
        workspace
            .file_system
            .remove(&workspace.root, &source, cancellation)
            .await
            .with_context(|| format!("delete {}", source.as_str()))?;
        workspace.record_file_deleted(&source);
        return Ok(());
    };

    if state.move_from.is_some() {
        // A move keeps the file's identity: the rename preserves its mode,
        // owner, and inode, and an in-place write then updates the content.
        workspace
            .file_system
            .prepare_write(&workspace.root, &state.target)
            .await?;
        workspace
            .file_system
            .rename(&workspace.root, &source, &state.target, cancellation)
            .await
            .with_context(|| format!("move {} to {}", source.as_str(), state.target.as_str()))?;
        workspace.record_file_deleted(&source);
        if state.disk.as_deref() == Some(content.as_bytes()) {
            workspace.record_file_written(&state.target, content.as_bytes());
            return Ok(());
        }
        write_resolved(
            workspace,
            &state.target,
            content.clone().into_bytes(),
            false,
            cancellation,
        )
        .await
        .with_context(|| {
            format!(
                "the file was moved to {} but its updated content could not be written",
                state.target.as_str()
            )
        })?;
        workspace.record_file_written(&state.target, content.as_bytes());
        return Ok(());
    }

    if state.disk.as_deref() == Some(content.as_bytes()) {
        workspace.record_file_written(&state.target, content.as_bytes());
        return Ok(());
    }
    write_resolved(
        workspace,
        &state.target,
        content.clone().into_bytes(),
        state.disk.is_none(),
        cancellation,
    )
    .await?;
    workspace.record_file_written(&state.target, content.as_bytes());
    Ok(())
}

/// Read a resolved path's bytes, reporting absence as `None`.
async fn read_disk(workspace: &ToolWorkspace, path: &ToolPath) -> Result<Option<Vec<u8>>> {
    match workspace.file_system.open_read(path).await {
        Ok(_) => Ok(Some(
            workspace
                .file_system
                .read_for_change(path)
                .await
                .with_context(|| format!("read {}", path.as_str()))?,
        )),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.as_str())),
    }
}

/// The whole-file before and after text of one file.
///
/// An end the file does not have is empty, so a client renders a created file as
/// an addition and a deleted one as a removal.
fn editor_text(state: &FileState) -> Option<(Cow<'_, str>, &str)> {
    let old = state.disk.as_deref().map(String::from_utf8_lossy);
    match (old, state.content.as_deref()) {
        (Some(old), new) => Some((old, new.unwrap_or_default())),
        (None, Some(new)) => Some((Cow::Borrowed(""), new)),
        (None, None) => None,
    }
}

/// The removed lines of a deleted file, quoted only when the file is small.
fn removed_diff(content: &str) -> (usize, String) {
    if content.len() as u64 > MAX_DELETE_DIFF_BYTES {
        return (0, String::new());
    }
    let lines = content.lines().collect::<Vec<_>>();
    (
        lines.len(),
        lines
            .iter()
            .map(|line| format!("-{line}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The patch text of one update, with its added and removed counts.
fn update_diff(chunks: &[UpdateChunk]) -> (String, usize, usize) {
    let mut text = String::new();
    let mut added = 0;
    let mut removed = 0;
    for chunk in chunks {
        let changes = chunk
            .lines
            .iter()
            .any(|line| matches!(line, ChangeLine::Add(_) | ChangeLine::Remove(_)));
        if !changes {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("@@");
        for line in &chunk.lines {
            text.push('\n');
            match line {
                ChangeLine::Context(content) => {
                    text.push(' ');
                    text.push_str(content);
                }
                ChangeLine::Remove(content) => {
                    text.push('-');
                    text.push_str(content);
                    removed += 1;
                }
                ChangeLine::Add(content) => {
                    text.push('+');
                    text.push_str(content);
                    added += 1;
                }
            }
        }
    }
    (text, added, removed)
}

/// The result details: one entry per file for the transcript and the TUI.
///
/// With an editor frontend attached, each file also carries the before and after
/// text its client needs to render a diff, exactly as `edit` reports one.
fn patch_details(states: &[FileState], with_editor_text: bool) -> Value {
    let mut files = Vec::with_capacity(states.len());
    let mut budget = MAX_DETAILS_DIFF_BYTES;
    let (mut added, mut modified, mut deleted, mut moved) = (0, 0, 0, 0);
    for state in states {
        match (state.content.is_some(), &state.move_from) {
            (false, _) => deleted += 1,
            (true, Some(_)) => {
                modified += 1;
                moved += 1;
            }
            (true, None) => {
                if state.disk.is_some() {
                    modified += 1;
                } else {
                    added += 1;
                }
            }
        }
        let action = match (state.content.is_some(), &state.move_from) {
            (false, _) => "deleted",
            (true, Some(_)) => "modified",
            (true, None) if state.disk.is_some() => "modified",
            (true, None) => "added",
        };
        let mut entry = json!({
            "path": state.argument,
            "action": action,
            "addedLines": state.added,
            "removedLines": state.removed,
        });
        if state.replaced {
            entry["replaced"] = json!(true);
        }
        if let (true, Some(_)) = (state.content.is_some(), &state.move_from)
            && let Some(destination) = state.move_to_argument.as_deref()
        {
            entry["movedTo"] = json!(destination);
        }
        let diff = truncate_diff(state.diff.clone(), &mut budget);
        if !diff.is_empty() {
            entry["diff"] = json!(diff);
        }
        if with_editor_text
            && let Some((old, new)) = editor_text(state)
            && old.len() + new.len() <= MAX_EDITOR_DIFF_BYTES
        {
            entry["oldText"] = json!(old);
            entry["newText"] = json!(new);
        }
        files.push(entry);
    }
    json!({
        "files": files,
        "applyPatch": {
            "added": added,
            "modified": modified,
            "deleted": deleted,
            "moved": moved,
            "files": states.len(),
        },
    })
}

/// Keep each file's diff inside the line and byte budget of one result.
fn truncate_diff(diff: String, budget: &mut usize) -> String {
    if diff.is_empty() {
        return diff;
    }
    let mut kept = Vec::new();
    for line in diff.lines() {
        let cost = line.len() + 1;
        if kept.len() >= MAX_FILE_DIFF_LINES || cost > *budget {
            kept.push("... (diff truncated)");
            break;
        }
        *budget -= cost;
        kept.push(line);
    }
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_policy(root: &Path) -> WriteTargetPolicy<'_> {
        WriteTargetPolicy {
            root,
            boundary: Boundary::InsideSandbox,
            additional_roots: &[],
            host_task_checkout: None,
        }
    }

    #[tokio::test]
    async fn apply_patch_enforces_read_state_and_updates_silently_on_non_overlapping_change()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let workspace = ToolWorkspace::local(&root)?.with_read_tracking();
        let cancellation = CancellationToken::new();

        // Add new file succeeds without prior read.
        let output = apply_patch_tool(
            &json!({
                "input": "*** Begin Patch\n*** Add File: a.txt\n+alpha\n+beta\n+gamma\n*** End Patch"
            }),
            "p1",
            &workspace,
            test_policy(&root),
            &cancellation,
            &mut |_| Ok(()),
        )
        .await?;
        assert_eq!(
            output.content,
            "Success. Updated the following files:\nM a.txt"
        );
        let a_path = workspace.resolve_for_read("a.txt").await?;
        let a_bytes = b"alpha\nbeta\ngamma\n";
        assert_eq!(std::fs::read(root.join("a.txt"))?, a_bytes);

        // Non-overlapping external change updates silently and refreshes digest.
        std::fs::write(root.join("a.txt"), "ALPHA\nbeta\ngamma\n")?;
        let output = apply_patch_tool(
            &json!({
                "input": "*** Begin Patch\n*** Update File: a.txt\n@@\n-beta\n+BETA\n*** End Patch"
            }),
            "p2",
            &workspace,
            test_policy(&root),
            &cancellation,
            &mut |_| Ok(()),
        )
        .await?;
        assert_eq!(
            output.content,
            "Success. Updated the following files:\nM a.txt"
        );
        let after = b"ALPHA\nBETA\ngamma\n";
        assert_eq!(std::fs::read(root.join("a.txt"))?, after);
        assert_eq!(
            workspace.check_targeted_edit(&a_path, Sha256::digest(after).into())?,
            EditReadStatus::Fresh
        );

        // Overlapping external change produces enriched disk-change error.
        std::fs::write(root.join("a.txt"), "ALPHA\nCONFLICT\ngamma\n")?;
        let err = match apply_patch_tool(
            &json!({
                "input": "*** Begin Patch\n*** Update File: a.txt\n@@\n-BETA\n+BETA2\n*** End Patch"
            }),
            "p3",
            &workspace,
            test_policy(&root),
            &cancellation,
            &mut |_| Ok(()),
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("overlapping hunk should fail"),
        };
        assert!(err.to_string().contains("changed on disk"), "{err:#}");
        assert!(err.to_string().contains("re-read"), "{err:#}");

        // Delete is blocked when file changed on disk since last read.
        let err = match apply_patch_tool(
            &json!({
                "input": "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch"
            }),
            "p4",
            &workspace,
            test_policy(&root),
            &cancellation,
            &mut |_| Ok(()),
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("delete on stale read should fail"),
        };
        assert!(err.to_string().contains("modified on disk"), "{err:#}");

        // Add over existing unread file is blocked.
        std::fs::write(root.join("existing.txt"), "keep")?;
        let err = match apply_patch_tool(
            &json!({
                "input": "*** Begin Patch\n*** Add File: existing.txt\n+overwrite\n*** End Patch"
            }),
            "p5",
            &workspace,
            test_policy(&root),
            &cancellation,
            &mut |_| Ok(()),
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("add overwrite of unread file should fail"),
        };
        assert!(err.to_string().contains("has not been read"), "{err:#}");

        // Move to existing unread destination is blocked.
        let a_latest = std::fs::read(root.join("a.txt"))?;
        workspace.record_full_read(&a_path, Sha256::digest(&a_latest).into());
        let err = match apply_patch_tool(
            &json!({
                "input": "*** Begin Patch\n*** Update File: a.txt\n*** Move to: existing.txt\n@@\n-CONFLICT\n+OK\n*** End Patch"
            }),
            "p6",
            &workspace,
            test_policy(&root),
            &cancellation,
            &mut |_| Ok(()),
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("move onto unread destination should fail"),
        };
        assert!(err.to_string().contains("has not been read"), "{err:#}");
        Ok(())
    }
}
