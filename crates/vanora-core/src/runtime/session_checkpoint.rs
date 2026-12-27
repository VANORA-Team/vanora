//! Prompt checkpoints and reversible workspace restores.
//!
//! The transcript's tree describes conversation history. The order in which
//! entries were written describes file history, even after a conversation-only
//! branch change. Each restore appends a return point to that same timeline.
//! File versions live outside the transcript so importing a conversation cannot
//! supply file contents or paths for a restore.
//!
//! A restore only touches files that it can account for. A file that a batch
//! neither created nor deleted, but that came into or out of view because an
//! ignore rule changed, stays as it is, and the preview names it.

use super::{
    AgentSession, CancellationToken, EntryId, SessionEntry, SessionError, SessionId,
    SessionSnapshot, SessionStore,
    checkpoint_snapshot::{
        Capture, FileVersion, GitPosition, PackedCapture, WorkspaceLock, WorkspaceSnapshots,
        create_private_dir, is_io, sync_directory,
    },
    model,
    permissions::{PermissionRules, SandboxMode, ToolCapability, classify_tool},
    persistence::Persistence,
};
use crate::protocol::{
    CheckpointFilePreview, CheckpointOptions, CheckpointPoint, CheckpointPrompt, CheckpointReply,
    CheckpointScope,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
    time::SystemTime,
};
use tempfile::NamedTempFile;

const MAX_PREVIEW_PATCHES: usize = 32;
const MAX_PREVIEW_PATHS: usize = 256;
const MAX_NAMED_PATHS: usize = 10;
type ReadSnapshot = Arc<Mutex<SessionSnapshot>>;
type Changes = BTreeMap<String, Change>;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Change {
    before: Option<FileVersion>,
    after: Option<FileVersion>,
}

#[derive(Serialize, Deserialize)]
enum Record {
    Batch {
        before: Box<PackedCapture>,
        after: Box<PackedCapture>,
        /// Files that only one of the captures shows although the batch
        /// neither created nor deleted them, see [`WorkspaceSnapshots::reduce`].
        /// Older records do not have this list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept: Option<BTreeSet<String>>,
    },
    Unchanged,
    Restore {
        position: GitPosition,
        files: Changes,
    },
}

#[derive(Serialize, Deserialize)]
struct ReturnPoint {
    session: SessionId,
    operation: EntryId,
    from: Option<EntryId>,
    label: String,
    files: bool,
}

#[derive(Serialize, Deserialize)]
struct Journal {
    session: SessionId,
    workspace: String,
    operation: EntryId,
    files: Changes,
}

pub(super) fn may_write(name: &str, input: &Value) -> bool {
    !matches!(
        classify_tool(name, input),
        ToolCapability::ReadOnly | ToolCapability::State
    )
}

#[derive(Clone)]
struct Location {
    root: PathBuf,
    store: SessionStore,
    rules: PermissionRules,
}

impl Location {
    fn open(&self) -> Result<Option<WorkspaceSnapshots>> {
        let Some(storage) = self.store.checkpoints_dir() else {
            return Ok(None);
        };
        Ok(WorkspaceSnapshots::discover(self.root.clone(), storage)?
            .map(|w| w.with_rules(self.rules.clone())))
    }
}

fn record_path(workspace: &WorkspaceSnapshots, session: SessionId, id: EntryId) -> PathBuf {
    workspace
        .journal()
        .with_file_name(&workspace.key)
        .join(session.to_string())
        .join(format!("{id}.json"))
}

pub(super) struct Recorder {
    location: Location,
    snapshot: ReadSnapshot,
    pending: Option<Pending>,
}

struct Pending {
    workspace: WorkspaceSnapshots,
    _active: WorkspaceLock,
    before: Option<(Capture, PathBuf)>,
}

/// Capture the workspace, and drop the records of the snapshots that had to make
/// room for this one.
fn capture(
    workspace: &WorkspaceSnapshots,
    store: &SessionStore,
    cancellation: &CancellationToken,
) -> Result<Capture> {
    let capture = workspace.capture(cancellation)?;
    if let Some(evicted) = capture.evicted
        && let Err(error) = drop_stale_records(workspace, store, evicted)
    {
        log::warn!("vanora: could not remove expired checkpoint records: {error:#}");
    }
    Ok(capture)
}

impl Recorder {
    /// Capture the workspace before a tool batch that may write.
    ///
    /// Returns what the user has to know if this call found and ended an
    /// interrupted restore.
    pub(super) async fn begin(
        &mut self,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>> {
        let location = self.location.clone();
        let cancellation = cancellation.clone();
        let (session, entry) = {
            let (session_id, in_memory_entry) = {
                let snapshot = self
                    .snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let found = snapshot
                    .entries
                    .iter()
                    .rev()
                    .find(|e| e.kind == "message" && e.data["type"] == "assistant")
                    .map(|e| e.id);
                (snapshot.id, found)
            };
            let entry = match in_memory_entry {
                Some(id) => Some(id),
                None => self
                    .location
                    .store
                    .load_index(session_id)
                    .ok()
                    .and_then(|index| index.last_assistant_entry_id()),
            };
            let Some(entry) = entry else {
                return Ok(None);
            };
            (session_id, entry)
        };
        let (pending, outcome) = tokio::task::spawn_blocking(move || -> Result<_> {
            let Some(workspace) = location.open()? else {
                return Ok((None, Ok(None)));
            };
            let record = record_path(&workspace, session, entry);
            let Some(_store_lock) = workspace.lock_store_unless(&cancellation)? else {
                write_record(&record, &Record::Unchanged)?;
                return Ok((None, Ok(None)));
            };
            let idle = workspace.try_idle()?;
            let overlap = workspace.overlap_marker();
            let mut notice = None;
            let before = if idle.is_some() {
                (|| -> Result<_> {
                    match fs::remove_file(&overlap) {
                        Ok(()) => {}
                        Err(error) if error.kind() == ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                    notice = recover(&workspace, &location.store)?.notice;
                    let before = capture(&workspace, &location.store, &cancellation)?;
                    Ok(Some((before, record.clone())))
                })()
            } else {
                // Both batches may change the same checkout. Invalidate the
                // earlier capture even if this batch finishes first.
                File::create(&overlap)
                    .context("mark overlapping workspace tool batches")
                    .map(|_| None)
            };
            drop(idle);
            if cancellation.is_cancelled() {
                // The agent starts no tool after a cancellation, so this batch
                // changes nothing. Without a record, the restore points before
                // it would lose their files.
                write_record(&record, &Record::Unchanged)?;
                return Ok((None, Ok(notice)));
            }
            // Even a batch without a capture can write files. Track its
            // lifetime so a third batch cannot mistake the checkout for idle.
            let active = workspace.mark_active()?;
            let (before, outcome) = match (before, notice) {
                (Ok(before), notice) => (before, Ok(notice)),
                (Err(error), Some(notice)) => (None, Err(error.context(notice))),
                (Err(error), None) => (None, Err(error)),
            };
            Ok((
                Some(Pending {
                    workspace,
                    _active: active,
                    before,
                }),
                outcome,
            ))
        })
        .await??;
        self.pending = pending;
        outcome
    }

    pub(super) async fn finish(&mut self) -> Result<()> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        let store = self.location.store.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let Pending {
                workspace,
                _active,
                before,
            } = pending;
            let Some((mut before, path)) = before else {
                return Ok(());
            };
            let _store_lock = workspace.lock_store()?;
            if workspace.overlap_marker().try_exists()? {
                return Ok(());
            }
            // A cancelled tool can leave changes behind that the user wants to
            // undo, so a cancellation does not stop this capture.
            let mut after = capture(&workspace, &store, &CancellationToken::new())?;
            let record = if before.unchanged(&after) {
                Record::Unchanged
            } else {
                let kept = workspace.reduce(&mut before, &mut after);
                Record::Batch {
                    before: Box::new(before.pack()),
                    after: Box::new(after.pack()),
                    kept: Some(kept),
                }
            };
            write_record(&path, &record)
        })
        .await
        .context("finish checkpoint")?
    }
}

impl AgentSession {
    fn checkpoint_location(&self) -> Option<Location> {
        if !self.workspace_trusted
            || self.multi_user.is_privacy_enforced()
            || self.is_host_task()
            || self.permission.plan.is_active()
            || self.permission.effective_sandbox_mode() == SandboxMode::ReadOnly
        {
            return None;
        }
        Some(Location {
            root: self.tool_workspace.action_review_root()?,
            store: self.persistence.as_ref()?.store.clone(),
            rules: self.permission.rules.clone(),
        })
    }

    pub(super) fn checkpoint_recorder(&self) -> Option<Recorder> {
        Some(Recorder {
            location: self.checkpoint_location()?,
            snapshot: self.read_snapshot.clone(),
            pending: None,
        })
    }

    /// End a restore that was interrupted, before the user sees its files.
    ///
    /// The conversation opens even if that fails. The next tool batch or
    /// restore in the worktree tries again.
    pub(super) fn recover_checkpoint(&mut self) {
        let recovered = (|| -> Result<Option<String>> {
            if let Some(location) = self.checkpoint_location()
                && location.store.checkpoints_dir().is_some_and(Path::is_dir)
                && let Some(workspace) = location.open()?
                && workspace.journal().exists()
            {
                let _store_lock = workspace.lock_store()?;
                if let Some(_idle) = workspace.try_idle()? {
                    return Ok(recover(&workspace, &location.store)?.notice);
                }
            }
            Ok(None)
        })();
        match recovered {
            Ok(notice) => self.pending_notices.extend(notice),
            Err(error) => {
                log::warn!("vanora: workspace restore recovery is pending: {error:#}");
            }
        }
    }

    /// List prompt checkpoints or preview and confirm a restore while idle.
    pub async fn checkpoint(&mut self, options: CheckpointOptions) -> Result<CheckpointReply> {
        ensure!(
            !self.is_host_task(),
            "Host tasks cannot restore checkpoints"
        );
        ensure!(
            !self.queue.snapshot().running && !self.compaction_active.load(Ordering::Acquire),
            "Wait for the current operation to finish before using checkpoints"
        );
        if matches!(options, CheckpointOptions::Restore { .. }) {
            ensure!(
                *self.bash_control.active_count.borrow() == 0
                    && self.background_subagents.active_count() == 0
                    && !self
                        .command_executor
                        .background_processes()
                        .iter()
                        .any(|process| process.is_running())
                    && !super::workflow::workflow_runs(&self.workflows)
                        .iter()
                        .any(|run| run.is_active()),
                "Wait for background work to finish before restoring a checkpoint"
            );
        }
        let location = self.checkpoint_location();
        let memory = self.read_snapshot.clone();
        let persistence = self.persistence.clone().filter(Persistence::is_persisted);
        let reply = tokio::task::spawn_blocking(move || -> Result<_> {
            let _writer = persistence
                .as_ref()
                .map(Persistence::acquire_writer)
                .transpose()?;
            let snapshot = if let Some(p) = &persistence {
                p.store.load(p.id)?
            } else {
                memory
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            };
            let workspace = location.as_ref().and_then(|l| l.open().ok().flatten());
            run_checkpoint(
                options,
                workspace.as_ref(),
                persistence.as_ref(),
                &memory,
                snapshot,
            )
        })
        .await??;
        if matches!(reply, CheckpointReply::Applied { .. }) {
            self.refresh_from_active_branch()?;
            self.refresh_request_session_id();
        }
        Ok(reply)
    }
}

fn return_point(entry: &SessionEntry, session: SessionId) -> Option<ReturnPoint> {
    if entry.kind != "workspace_checkpoint" {
        return None;
    }
    serde_json::from_value::<ReturnPoint>(entry.data.clone())
        .ok()
        .filter(|point| point.session == session)
}

fn user_input(entry: &SessionEntry) -> Option<CheckpointPrompt> {
    if entry.kind != "message" {
        return None;
    }
    let user = model::user_entry_content(&entry.data)?;
    (!user.rpc_bash).then(|| CheckpointPrompt {
        text: user.text.unwrap_or_default().to_owned(),
        images: user.images.to_vec(),
    })
}

fn batch_id(entry: &SessionEntry, session: SessionId) -> Option<EntryId> {
    if let Some(point) = return_point(entry, session) {
        return point.files.then_some(point.operation);
    }
    (entry.kind == "message"
        && entry.data["type"] == "assistant"
        && entry.data["payload"]["tool_calls"]
            .as_array()
            .is_some_and(|calls| {
                calls
                    .iter()
                    .any(|c| may_write(c["name"].as_str().unwrap_or_default(), &c["input"]))
            }))
    .then_some(entry.id)
}

fn points(
    snapshot: &SessionSnapshot,
    workspace: Option<&WorkspaceSnapshots>,
) -> Vec<CheckpointPoint> {
    let mut result = Vec::new();
    let mut available = workspace.is_some();
    let mut changed = false;
    for entry in snapshot.entries.iter().rev() {
        if available
            && let Some(id) = batch_id(entry, snapshot.id)
            && let Some(w) = workspace
        {
            match read_record::<Record>(&record_path(w, snapshot.id, id)) {
                Ok(Some(Record::Unchanged)) => {}
                Ok(Some(_)) => changed = true,
                _ => available = false,
            }
        }
        let label = if let Some(point) = return_point(entry, snapshot.id) {
            format!("Before restore · {}", point.label)
        } else if let Some(input) = user_input(entry) {
            let text = input.text.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                "(image message)".to_owned()
            } else {
                text
            }
        } else {
            continue;
        };
        result.push(CheckpointPoint {
            id: entry.id.to_string(),
            label: label.chars().take(120).collect(),
            files: available && changed,
        });
    }
    result
}

fn unavailable(message: impl Into<String>) -> CheckpointReply {
    CheckpointReply::Unavailable {
        message: message.into(),
    }
}

fn run_checkpoint(
    options: CheckpointOptions,
    workspace: Option<&WorkspaceSnapshots>,
    persistence: Option<&Persistence>,
    memory: &ReadSnapshot,
    snapshot: SessionSnapshot,
) -> Result<CheckpointReply> {
    let CheckpointOptions::Restore {
        target_id,
        scope,
        confirmation,
    } = options
    else {
        return Ok(CheckpointReply::List {
            points: points(&snapshot, workspace),
        });
    };
    let target: EntryId = target_id.parse().context("invalid checkpoint ID")?;
    let Some(index) = snapshot.entries.iter().position(|e| e.id == target) else {
        return Ok(unavailable("This checkpoint is no longer available"));
    };
    let entry = &snapshot.entries[index];
    let (mut leaf, mut prompt, label) = if let Some(point) = return_point(entry, snapshot.id) {
        (point.from, None, point.label)
    } else if let Some(input) = user_input(entry) {
        let label = input.text.chars().take(100).collect();
        (entry.parent_id, Some(input), label)
    } else {
        return Ok(unavailable("Choose a prompt or a return point"));
    };
    if scope == CheckpointScope::Files {
        leaf = snapshot.active_leaf;
        prompt = None;
    }
    let mut changes = Changes::new();
    let mut kept = BTreeSet::new();
    let mut position = None;
    let mut committed = false;
    let mut git_index = None;
    let (_store_lock, _idle);
    if scope != CheckpointScope::Conversation {
        let (Some(w), Some(p)) = (workspace, persistence) else {
            return Ok(unavailable(
                "File checkpoints require a trusted writable Git workspace and a saved session",
            ));
        };
        _store_lock = w.lock_store()?;
        let Some(idle) = w.try_idle()? else {
            return Ok(unavailable(
                "Wait for active workspace tool batches to finish",
            ));
        };
        _idle = idle;
        if let Some(notice) = recover(w, &p.store)?.notice {
            return Ok(unavailable(format!(
                "{notice}. Preview the checkpoint again."
            )));
        }
        let baseline = match collect_changes(
            w,
            snapshot.id,
            &snapshot.entries[index..],
            &mut changes,
            &mut kept,
        ) {
            Ok(position) => position,
            Err(error) => {
                return Ok(unavailable(format!("{error:#}. Choose conversation only.")));
            }
        };
        let current = w.position()?;
        let paths = changes.keys().map(String::as_str).collect::<BTreeSet<_>>();
        let git = w.git_paths(&current, &paths)?;
        let baseline_files = baseline
            .head
            .as_deref()
            .map(|head| w.source_tree_paths(head, &paths))
            .transpose()?
            .unwrap_or_default();
        let mut conflicts = Vec::new();
        for (path, change) in &changes {
            let file = &git[path];
            if current.branch != baseline.branch
                || (current.branch.is_none() && current.head != baseline.head)
                || file.unmerged
                || file.index != file.head
                || !matches!(w.current(path),Ok(actual) if actual==change.before)
            {
                conflicts.push(path.clone());
            }
            committed |= file.head.as_ref() != baseline_files.get(path);
        }
        if !conflicts.is_empty() {
            return Ok(CheckpointReply::Conflict {
                message: "The workspace, branch or index changed. No files were restored.".into(),
                paths: conflicts,
            });
        }
        position = Some(current);
        git_index = Some(git);
    }
    let token = super::host_task_files::digest(&serde_json::to_vec(&(
        snapshot.id,
        snapshot.active_leaf,
        snapshot.entries.len(),
        target,
        scope,
        leaf,
        &position,
        &changes,
        &kept,
    ))?);
    let Some(confirmation) = confirmation else {
        let mut message = match scope {
            CheckpointScope::Files => format!(
                "Restore {} file(s) and keep the conversation?",
                changes.len()
            ),
            CheckpointScope::Conversation => {
                "Restore the conversation and keep the current files?".into()
            }
            CheckpointScope::Both => {
                format!("Restore the conversation and {} file(s)?", changes.len())
            }
        };
        if committed {
            message.push_str(" This includes changes already committed to Git.");
        }
        if changes.len() > MAX_PREVIEW_PATCHES {
            message.push_str(" Showing the first 32 diffs and up to 256 paths.");
        }
        if !kept.is_empty() {
            message.push_str(&format!(" {}.", untouched(&kept)));
        }
        let files = if let Some(w) = workspace.filter(|_| !changes.is_empty()) {
            preview(w, &changes)?
        } else {
            Vec::new()
        };
        return Ok(CheckpointReply::Confirm {
            confirmation: token,
            message,
            files,
        });
    };
    if confirmation != token {
        return Ok(unavailable(
            "The restore preview has changed. Preview the checkpoint again.",
        ));
    }
    let operation = EntryId::new();
    let files = changes.len();
    let data = serde_json::to_value(ReturnPoint {
        session: snapshot.id,
        operation,
        from: snapshot.active_leaf,
        label,
        files: files != 0,
    })?;
    let commit = || -> Result<bool> {
        if let (Some(w), Some(current), Some(git)) = (workspace, &position, &git_index) {
            let paths = git.keys().map(String::as_str).collect();
            ensure!(
                w.position()? == *current && w.git_paths(current, &paths)? == *git,
                "Git changed during restore"
            );
        }
        if let Some(p) = persistence {
            return Ok(p.store.commit_checkpoint(&snapshot, leaf, data)?);
        }
        let mut live = memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if live.active_leaf != snapshot.active_leaf || live.entries.len() != snapshot.entries.len()
        {
            return Ok(false);
        }
        live.apply_branch_navigation(leaf, [("workspace_checkpoint".into(), data)])?;
        Ok(true)
    };
    if files == 0 {
        ensure!(commit()?, "The session changed during restore");
    } else {
        let w = workspace.context("missing workspace")?;
        let store = &persistence.context("missing session store")?.store;
        write_record(
            &record_path(w, snapshot.id, operation),
            &Record::Restore {
                position: position.clone().context("missing Git position")?,
                files: changes.clone(),
            },
        )?;
        let journal = Journal {
            session: snapshot.id,
            workspace: w.key.clone(),
            operation,
            files: changes,
        };
        apply(w, store, &journal, commit)?;
    }
    Ok(CheckpointReply::Applied { files, prompt })
}

fn named<'a>(paths: impl IntoIterator<Item = &'a String>) -> String {
    let mut paths = paths.into_iter();
    let mut names = paths
        .by_ref()
        .take(MAX_NAMED_PATHS)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let more = paths.count();
    if more > 0 {
        names.push_str(&format!(" and {more} more"));
    }
    names
}

fn untouched(kept: &BTreeSet<String>) -> String {
    format!(
        "{} file(s) stay as they are, because a checkpoint did not cover them, for example while Git ignored them: {}",
        kept.len(),
        named(kept)
    )
}

// Walk backwards through actual writes. A later restore is itself a write, so
// it can be reversed even if the user has since continued on a new branch.
// Files that no restore may touch go to `kept` instead of `changes`.
fn collect_changes(
    w: &WorkspaceSnapshots,
    session: SessionId,
    entries: &[SessionEntry],
    changes: &mut Changes,
    kept: &mut BTreeSet<String>,
) -> Result<GitPosition> {
    let mut writes = Vec::new();
    for id in entries.iter().rev().filter_map(|e| batch_id(e, session)) {
        let record = read_record::<Record>(&record_path(w, session, id))?
            .context("A tool batch has no workspace checkpoint, or it has expired")?;
        match record {
            Record::Unchanged => {}
            Record::Restore { position, files } => writes.push((position, files)),
            Record::Batch {
                before,
                after,
                kept: recorded,
            } => {
                let (before, after) = (before.unpack(), after.unpack());
                if let Some(reason) = before.incomplete.as_ref().or(after.incomplete.as_ref()) {
                    bail!("{reason}");
                }
                ensure!(
                    before.position.branch == after.position.branch,
                    "The Git branch changed during a tool call"
                );
                let mut files = Changes::new();
                if !before.same_files(&after) {
                    let from = w.files(&before).context("The checkpoint has expired")?;
                    let to = w.files(&after).context("The checkpoint has expired")?;
                    for path in from.keys().chain(to.keys()) {
                        if from.get(path) != to.get(path) {
                            files.insert(
                                path.clone(),
                                Change {
                                    before: from.get(path).cloned(),
                                    after: to.get(path).cloned(),
                                },
                            );
                        }
                    }
                }
                let recorded = recorded.unwrap_or_else(|| undecided(w, &files));
                if let Some(reason) = before
                    .changed_omission(&after, &recorded)
                    .or_else(|| before.changed_exclusion(&after, &recorded))
                {
                    bail!("{reason}");
                }
                kept.extend(recorded);
                if !files.is_empty() {
                    writes.push((before.position, files));
                }
            }
        }
    }
    let mut baseline: Option<GitPosition> = None;
    for (position, files) in writes {
        ensure!(
            baseline
                .as_ref()
                .is_none_or(|p| p.branch == position.branch),
            "The Git branch changed between checkpoints"
        );
        baseline = Some(position);
        for (path, change) in files {
            // What happened to the file while it was out of view is unknown,
            // so the versions on either side of that do not connect.
            if kept.contains(&path) {
                continue;
            }
            if let Some(latest) = changes.get_mut(&path) {
                ensure!(
                    latest.after == change.after,
                    "{path} changed outside a tool batch"
                );
                latest.after = change.before;
            } else {
                changes.insert(
                    path,
                    Change {
                        before: change.after,
                        after: change.before,
                    },
                );
            }
        }
    }
    // A repository that was created in the meantime owns the files in it.
    changes.retain(|path, change| {
        let changed = change.before != change.after;
        let nested = changed && w.in_nested_repository(path);
        if nested {
            kept.insert(path.clone());
        }
        changed && !nested
    });
    if changes.is_empty() {
        ensure!(kept.is_empty(), "Nothing to restore. {}", untouched(kept));
        bail!("No file changes to restore");
    }
    baseline.context("No workspace checkpoint")
}

/// The files of an older record that a restore has to leave alone.
///
/// Such a record does not say whether a file that shows up in only one of its
/// captures was hidden in the other. A new file may have existed before, so it
/// is never deleted, and a missing one is recreated only if nothing is there.
fn undecided(w: &WorkspaceSnapshots, files: &Changes) -> BTreeSet<String> {
    files
        .iter()
        .filter(|(path, change)| {
            change.before.is_none() || (change.after.is_none() && w.occupied(path))
        })
        .map(|(path, _)| path.clone())
        .collect()
}

fn preview(
    workspace: &WorkspaceSnapshots,
    changes: &BTreeMap<String, Change>,
) -> Result<Vec<CheckpointFilePreview>> {
    changes
        .iter()
        .take(MAX_PREVIEW_PATHS)
        .enumerate()
        .map(|(i, (path, change))| {
            let action = match (&change.before, &change.after) {
                (None, Some(_)) => "create",
                (Some(_), None) => "delete",
                _ => "modify",
            }
            .to_owned();
            Ok(CheckpointFilePreview {
                path: path.clone(),
                action,
                patch: if i < MAX_PREVIEW_PATCHES {
                    workspace.diff(change.before.as_ref(), change.after.as_ref())?
                } else {
                    String::new()
                },
            })
        })
        .collect()
}

fn apply(
    workspace: &WorkspaceSnapshots,
    store: &SessionStore,
    journal: &Journal,
    set_leaf: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    let path = workspace.journal();
    let progress = path.with_extension("progress");
    ensure!(!path.exists(), "Another workspace restore is pending");
    write_record(&progress, &0_usize)?;
    write_record(&path, journal)?;
    let result = (|| -> Result<()> {
        for (index, (path, version)) in journal.files.iter().enumerate() {
            write_record(&progress, &(index + 1))?;
            workspace.restore(path, version.before.as_ref(), version.after.as_ref())?;
        }
        for (path, change) in &journal.files {
            ensure!(
                workspace.current(path)? == change.after,
                "{path} changed during restore"
            );
        }
        ensure!(set_leaf()?, "The session changed before restore");
        Ok(())
    })();
    // The operation ID in the session distinguishes a durable commit from a
    // crash between writing files and moving the leaf.
    match (result, recover(workspace, store)) {
        (Ok(()), Err(error)) => {
            // The session has committed. A later recovery can retry cleanup.
            log::warn!("vanora: workspace restore cleanup is pending: {error:#}");
            Ok(())
        }
        (_, Ok(recovery)) if recovery.committed => Ok(()),
        (Ok(()), Ok(_)) => bail!("The session changed during restore"),
        (Err(error), Ok(recovery)) => match recovery.notice {
            Some(notice) => bail!("{error:#}. {notice}"),
            None => Err(error),
        },
        (Err(error), Err(recovery)) => {
            Err(error.context(format!("Restore recovery is pending: {recovery:#}")))
        }
    }
}

/// How an interrupted restore ended.
#[derive(Default)]
struct Recovery {
    /// The session holds the return point, so the restored files are right.
    committed: bool,
    /// What the user has to know about files that were not put back.
    notice: Option<String>,
}

/// End the restore that the journal describes, if there is one.
///
/// A restore that did not reach its session is undone, also for a session with
/// another scope in the same worktree. A file that matches neither recorded
/// version was changed by someone else and stays as it is. The journal is then
/// set aside, because keeping it would block every later capture and restore.
///
/// Every step can be repeated, so a crash here only means that the next call
/// starts again. A file system error keeps the journal for the same reason.
fn recover(workspace: &WorkspaceSnapshots, store: &SessionStore) -> Result<Recovery> {
    let path = workspace.journal();
    let progress = path.with_extension("progress");
    let journal = match read_record::<Journal>(&path) {
        Ok(Some(journal)) => journal,
        Ok(None) => return Ok(Recovery::default()),
        Err(error) if is_io(&error) => return Err(error),
        Err(_) => {
            retire_journal(&path, &path.with_extension("unreadable"))?;
            return Ok(Recovery {
                committed: false,
                notice: Some(
                    "A file restore was interrupted, and its journal is damaged. The files stay as they are"
                        .to_owned(),
                ),
            });
        }
    };
    let started = match read_record::<usize>(&progress) {
        Ok(Some(started)) => started,
        Err(error) if is_io(&error) => return Err(error),
        // Without a usable count, look at every file.
        _ => journal.files.len(),
    };
    let committed = match store.load(journal.session) {
        Ok(snapshot) => Some(snapshot.entries.iter().any(|entry| {
            return_point(entry, journal.session)
                .is_some_and(|point| point.operation == journal.operation)
        })),
        // Without its session, only a restore that did not get to its last
        // file is known to be unfinished.
        Err(SessionError::SessionNotFound(_)) => (started < journal.files.len()).then_some(false),
        Err(error) => {
            let error = anyhow::Error::from(error);
            if is_io(&error) {
                return Err(error);
            }
            // A damaged session does not tell which versions are right.
            None
        }
    };
    let mut left = Vec::new();
    if committed != Some(true) {
        let scoped = if journal.workspace == workspace.key {
            Some(workspace.clone())
        } else if let Some(path) = journal.files.keys().next() {
            workspace.rescope(&journal.workspace, path)?
        } else {
            None
        };
        let mut failed = None;
        let files = journal.files.iter().take(started).collect::<Vec<_>>();
        for (path, change) in files.into_iter().rev() {
            let (Some(false), Some(workspace)) = (committed, &scoped) else {
                left.push(path);
                continue;
            };
            let undone = workspace.current(path).and_then(|current| {
                if current == change.before {
                    return Ok(());
                }
                workspace.restore(path, change.after.as_ref(), change.before.as_ref())
            });
            match undone {
                Ok(()) => {}
                Err(error) if is_io(&error) => {
                    failed.get_or_insert_with(|| {
                        error.context(format!("undo the interrupted restore of {path}"))
                    });
                }
                Err(_) => left.push(path),
            }
        }
        if let Some(error) = failed {
            return Err(error);
        }
    }
    if left.is_empty() {
        fs::remove_file(&path)?;
        let _ = fs::remove_file(progress);
        sync_directory(path.parent().context("missing restore directory")?)?;
        return Ok(Recovery {
            committed: committed == Some(true),
            notice: None,
        });
    }
    // The journal names the stored versions of the files that were not put
    // back. It stays with the other records of its session.
    let aside = path
        .with_file_name(&journal.workspace)
        .join(journal.session.to_string())
        .join(format!("{}.interrupted", journal.operation));
    retire_journal(&path, &aside)?;
    left.sort_unstable();
    Ok(Recovery {
        committed: false,
        notice: Some(format!(
            "A file restore was interrupted. Its files were put back, except for {} that changed since or cannot be checked and stay as they are: {}",
            left.len(),
            named(left)
        )),
    })
}

fn retire_journal(path: &Path, aside: &Path) -> Result<()> {
    create_private_dir(aside.parent().context("missing restore record directory")?)?;
    crate::file_replace::rename(path, aside)?;
    let _ = fs::remove_file(path.with_extension("progress"));
    sync_directory(path.parent().context("missing restore directory")?)
}

/// Drop the records that no restore can use any more, because their session or
/// the snapshots they refer to are gone. `evicted` is when the newest of the
/// removed snapshots was taken.
fn drop_stale_records(
    workspace: &WorkspaceSnapshots,
    store: &SessionStore,
    evicted: SystemTime,
) -> Result<()> {
    let journal = workspace.journal();
    for scope in folders(journal.parent().context("missing restore directory")?)? {
        for records in folders(&scope)? {
            let Some(session) = records
                .file_name()
                .and_then(|name| name.to_str()?.parse::<SessionId>().ok())
            else {
                continue;
            };
            if !store.session_path(session).try_exists()? {
                fs::remove_dir_all(&records)?;
                continue;
            }
            for entry in fs::read_dir(&records)? {
                let entry = entry?;
                let metadata = entry.metadata()?;
                // A store at its limit evicts a snapshot for every capture, so
                // read as few records as possible. Most batches change nothing,
                // and their records are too short to name a snapshot. A record
                // that is newer than the evicted snapshots can wait until its
                // own ones are due.
                if metadata.len() < 32 || metadata.modified()? > evicted {
                    continue;
                }
                let usable = match read_record::<Record>(&entry.path()) {
                    Ok(Some(Record::Batch { before, after, .. })) => {
                        workspace.has_snapshot(before.tree())
                            && workspace.has_snapshot(after.tree())
                    }
                    Ok(Some(Record::Restore { files, .. })) => files
                        .values()
                        .flat_map(|change| [&change.before, &change.after])
                        .flatten()
                        .all(|version| workspace.has_blob(&version.oid)),
                    _ => true,
                };
                if !usable {
                    fs::remove_file(entry.path())?;
                }
            }
        }
    }
    Ok(())
}

/// Delete the records of a session in every worktree it was used in.
pub(super) fn remove_records(store: &SessionStore, session: SessionId) -> Result<()> {
    let Some(checkpoints) = store.checkpoints_dir() else {
        return Ok(());
    };
    for worktree in folders(&checkpoints.join("worktrees"))? {
        for scope in folders(&worktree)? {
            match fs::remove_dir_all(scope.join(session.to_string())) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
        }
    }
    Ok(())
}

fn folders(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut folders = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            folders.push(entry.path());
        }
    }
    Ok(folders)
}

fn write_record(path: &Path, record: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("missing restore record directory")?;
    create_private_dir(parent)?;
    // tempfile passes both paths directly to Win32 when persisting a file.
    // Canonicalize the parent so those paths support long checkpoint names.
    #[cfg(windows)]
    let canonical_parent = parent.canonicalize()?;
    #[cfg(windows)]
    let parent = canonical_parent.as_path();
    #[cfg(windows)]
    let path = &parent.join(path.file_name().context("missing restore record name")?);
    let mut temp = NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, record)?;
    temp.as_file().sync_all()?;
    crate::file_replace::persist(temp, path)?;
    sync_directory(parent)?;
    Ok(())
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{SessionMetadata, session_tree::branch_navigation_tests::run_config};
    use serde_json::json;

    /// A Git worktree with one saved session, whose store lies outside of it.
    struct Project {
        directory: tempfile::TempDir,
        store: SessionStore,
        session: SessionId,
    }

    impl Project {
        fn new() -> Result<Self> {
            let directory = tempfile::tempdir()?;
            ensure!(
                std::process::Command::new("git")
                    .args(["init", "--quiet"])
                    .arg(directory.path().join("work"))
                    .status()?
                    .success(),
                "could not initialize the workspace"
            );
            let store = SessionStore::from_data_dir(directory.path().join("state"));
            let session = store.create(SessionMetadata::empty())?.id;
            Ok(Self {
                directory,
                store,
                session,
            })
        }

        fn path(&self, path: &str) -> PathBuf {
            self.directory.path().join("work").join(path)
        }

        fn write(&self, path: &str, text: &str) -> Result<()> {
            let path = self.path(path);
            fs::create_dir_all(path.parent().context("file has no folder")?)?;
            Ok(fs::write(path, text)?)
        }

        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.path(path)).ok()
        }

        fn location(&self, scope: &str) -> Location {
            Location {
                root: self.path(scope),
                store: self.store.clone(),
                rules: PermissionRules::default(),
            }
        }

        fn workspace(&self, scope: &str) -> Result<WorkspaceSnapshots> {
            self.location(scope).open()?.context("no Git workspace")
        }

        /// Save a request and a response with a call that may write.
        fn respond(&self, scope: &str) -> Result<(EntryId, Recorder)> {
            let request = self.store.append(
                self.session,
                "message",
                json!({"type": "user", "payload": "go"}),
            )?;
            let call = json!({"id": "call", "name": "write", "input": {}});
            self.store.append(
                self.session,
                "message",
                json!({"type": "assistant", "payload": {"text": "", "tool_calls": [call]}}),
            )?;
            let recorder = Recorder {
                location: self.location(scope),
                snapshot: Arc::new(Mutex::new(self.store.load(self.session)?)),
                pending: None,
            };
            Ok((request.id, recorder))
        }

        /// Run a batch that makes `change`, and return the request before it.
        async fn batch(&self, change: impl FnOnce() -> Result<()>) -> Result<EntryId> {
            let (request, mut recorder) = self.respond("")?;
            let notice = recorder.begin(&CancellationToken::new()).await?;
            ensure!(notice.is_none(), "unexpected notice: {notice:?}");
            change()?;
            recorder.finish().await?;
            Ok(request)
        }

        /// The record of the newest batch.
        fn record(&self) -> Result<PathBuf> {
            let snapshot = self.store.load(self.session)?;
            let batch = snapshot.entries.last().context("no batch")?.id;
            Ok(record_path(&self.workspace("")?, self.session, batch))
        }

        fn request(
            &self,
            target: EntryId,
            confirmation: Option<String>,
        ) -> Result<CheckpointReply> {
            let snapshot = self.store.load(self.session)?;
            run_checkpoint(
                CheckpointOptions::Restore {
                    target_id: target.to_string(),
                    scope: CheckpointScope::Files,
                    confirmation,
                },
                Some(&self.workspace("")?),
                Some(&Persistence::existing(self.store.clone(), self.session)),
                &Arc::new(Mutex::new(snapshot.clone())),
                snapshot,
            )
        }

        /// Preview and confirm a file restore, and return what the preview said.
        fn restore(&self, target: EntryId) -> Result<String> {
            let preview = self.request(target, None)?;
            let CheckpointReply::Confirm {
                confirmation,
                message,
                ..
            } = preview
            else {
                bail!("expected a preview: {preview:?}");
            };
            let reply = self.request(target, Some(confirmation))?;
            ensure!(
                matches!(reply, CheckpointReply::Applied { .. }),
                "not restored: {reply:?}"
            );
            Ok(message)
        }
    }

    #[tokio::test]
    async fn restore_leaves_files_alone_that_came_into_or_out_of_view() -> Result<()> {
        let project = Project::new()?;
        project.write(".gitignore", "data/\n")?;
        project.write("data/old.csv", "mine")?;
        project.write("cache.txt", "cached")?;
        project.write("notes.txt", "first")?;

        let lifted_a_rule = project
            .batch(|| {
                project.write(".gitignore", "")?;
                project.write("notes.txt", "second")?;
                project.write("made.txt", "new")
            })
            .await?;
        let message = project.restore(lifted_a_rule)?;
        assert!(message.contains("data/old.csv"), "{message}");
        assert_eq!(project.read("data/old.csv").as_deref(), Some("mine"));
        assert_eq!(project.read(".gitignore").as_deref(), Some("data/\n"));
        assert_eq!(project.read("notes.txt").as_deref(), Some("first"));
        assert_eq!(project.read("made.txt"), None);

        let added_a_rule = project
            .batch(|| {
                project.write(".gitignore", "data/\ncache.txt\n")?;
                project.write("notes.txt", "second")
            })
            .await?;
        let message = project.restore(added_a_rule)?;
        assert!(message.contains("cache.txt"), "{message}");
        assert_eq!(project.read("cache.txt").as_deref(), Some("cached"));
        assert_eq!(project.read("notes.txt").as_deref(), Some("first"));

        // A record from an older version does not say which files were hidden,
        // so the new file could have been there before.
        let in_an_older_version = project
            .batch(|| {
                project.write("notes.txt", "second")?;
                project.write("made.txt", "new")
            })
            .await?;
        let path = project.record()?;
        let mut record: Value = read_record(&path)?.context("missing record")?;
        record["Batch"]
            .as_object_mut()
            .and_then(|batch| batch.remove("kept"))
            .context("missing list of hidden files")?;
        write_record(&path, &record)?;
        let message = project.restore(in_an_older_version)?;
        assert!(message.contains("made.txt"), "{message}");
        assert_eq!(project.read("made.txt").as_deref(), Some("new"));
        assert_eq!(project.read("notes.txt").as_deref(), Some("first"));
        Ok(())
    }

    // A crash leaves the journal and the files that were restored until then.
    // The next session in the worktree can be opened in any of its folders.
    #[tokio::test]
    async fn interrupted_restore_is_undone_around_files_that_changed_since() -> Result<()> {
        for scope in ["sub", "", "other"] {
            let project = Project::new()?;
            project.write("other/file.txt", "")?;
            let paths = ["sub/a.txt", "sub/b.txt", "sub/c.txt"];
            let capture = |text: &str| -> Result<Vec<Option<FileVersion>>> {
                for path in paths {
                    project.write(path, text)?;
                }
                let workspace = project.workspace("sub")?;
                workspace.capture(&CancellationToken::new())?;
                paths.iter().map(|path| workspace.current(path)).collect()
            };
            let older = capture("older")?;
            let latest = capture("latest")?;
            let interrupted = project.workspace("sub")?;
            let operation = EntryId::new();
            let files = paths
                .iter()
                .zip(latest.into_iter().zip(older))
                .map(|(path, (before, after))| ((*path).to_owned(), Change { before, after }))
                .collect();
            write_record(&interrupted.journal().with_extension("progress"), &2_usize)?;
            write_record(
                &interrupted.journal(),
                &Journal {
                    session: project.session,
                    workspace: interrupted.key.clone(),
                    operation,
                    files,
                },
            )?;
            project.write("sub/a.txt", "older")?;
            project.write("sub/b.txt", "edited")?;

            let (_, mut recorder) = project.respond(scope)?;
            let notice = recorder
                .begin(&CancellationToken::new())
                .await?
                .context("the user has to know about the edited file")?;
            assert!(
                notice.contains("sub/b.txt") && !notice.contains("sub/a.txt"),
                "{notice}"
            );
            assert_eq!(
                paths.map(|path| project.read(path).unwrap_or_default()),
                ["latest", "edited", "latest"],
                "scope {scope:?}"
            );
            // Nothing blocks later batches, and the journal is not lost.
            assert!(!interrupted.journal().exists());
            assert!(
                record_path(&interrupted, project.session, operation)
                    .with_extension("interrupted")
                    .is_file()
            );
            assert!(
                recorder
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.before.is_some())
            );
            recorder.finish().await?;
        }
        Ok(())
    }

    #[test]
    fn session_opens_and_reports_a_restore_that_cannot_be_undone() -> Result<()> {
        let project = Project::new()?;
        let journal = project.workspace("")?.journal();
        fs::create_dir_all(journal.parent().context("journal has no folder")?)?;
        fs::write(&journal, "{")?;

        let session = AgentSession::resume_with_tool_dir(
            run_config(&project.path("")),
            project.store.clone(),
            project.session,
        )?;
        assert_eq!(session.pending_notices.len(), 1);
        assert!(!journal.exists());
        Ok(())
    }

    #[tokio::test]
    async fn records_go_with_their_snapshots_and_their_session() -> Result<()> {
        let project = Project::new()?;
        project.write("a.txt", "one")?;
        project.batch(|| project.write("a.txt", "two")).await?;
        let expired = project.record()?;
        project.batch(|| project.write("a.txt", "three")).await?;
        let current = project.record()?;

        let Some(Record::Batch { before, .. }) = read_record(&expired)? else {
            bail!("missing batch record");
        };
        let snapshot = project
            .workspace("")?
            .journal()
            .with_file_name("objects.git")
            .join("refs/vanora/snapshots")
            .join(before.tree());
        let long_ago = SystemTime::now() - std::time::Duration::from_secs(365 * 24 * 60 * 60);
        for path in [&snapshot, &expired, &current] {
            fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .set_modified(long_ago)?;
        }
        project.batch(|| project.write("a.txt", "four")).await?;
        assert!(!expired.exists());
        assert!(current.exists());

        project.store.delete_session(project.session)?;
        assert!(!current.parent().context("record has no folder")?.exists());
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_batch_keeps_earlier_points_restorable() -> Result<()> {
        let project = Project::new()?;
        project.write("a.txt", "one")?;
        let request = project.batch(|| project.write("a.txt", "two")).await?;

        let (_, mut recorder) = project.respond("")?;
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        recorder.begin(&cancellation).await?;
        assert!(recorder.pending.is_none());

        project.restore(request)?;
        assert_eq!(project.read("a.txt").as_deref(), Some("one"));
        Ok(())
    }

    // A group-writable checkout, the default of many Linux systems, has other
    // permissions than Git records for every single file.
    #[cfg(unix)]
    #[tokio::test]
    async fn records_name_only_changed_files_and_keep_their_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let project = Project::new()?;
        for name in ["a.txt", "bystander.txt"] {
            project.write(name, "one")?;
            fs::set_permissions(project.path(name), fs::Permissions::from_mode(0o664))?;
        }
        let request = project.batch(|| project.write("a.txt", "two")).await?;
        let record = fs::read_to_string(project.record()?)?;
        assert!(record.contains("a.txt"), "{record}");
        assert!(!record.contains("bystander.txt"), "{record}");

        project.restore(request)?;
        assert_eq!(project.read("a.txt").as_deref(), Some("one"));
        let mode = fs::metadata(project.path("a.txt"))?.permissions().mode();
        assert_eq!(mode & 0o777, 0o664);
        Ok(())
    }
}
