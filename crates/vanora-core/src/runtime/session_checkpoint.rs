//! Prompt checkpoints and reversible workspace restores.
//!
//! The transcript's tree describes conversation history. The order in which
//! entries were written describes file history, even after a conversation-only
//! branch change. Each restore appends a return point to that same timeline.
//! File versions live outside the transcript so importing a conversation cannot
//! supply file contents or paths for a restore.

use super::{
    AgentSession, EntryId, SessionEntry, SessionId, SessionSnapshot, SessionStore,
    checkpoint_snapshot::{
        Capture, FileVersion, GitPosition, PackedCapture, WorkspaceLock, WorkspaceSnapshots,
        create_private_dir, sync_directory,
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
};
use tempfile::NamedTempFile;

const MAX_PREVIEW_PATCHES: usize = 32;
const MAX_PREVIEW_PATHS: usize = 256;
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
        let storage = self.store.sessions_dir().join(".checkpoints");
        Ok(WorkspaceSnapshots::discover(self.root.clone(), &storage)?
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

impl Recorder {
    pub(super) async fn begin(&mut self) -> Result<()> {
        let location = self.location.clone();
        let (session, entry) = {
            let snapshot = self
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(entry) = snapshot
                .entries
                .iter()
                .rev()
                .find(|e| e.kind == "message" && e.data["type"] == "assistant")
            else {
                return Ok(());
            };
            (snapshot.id, entry.id)
        };
        let (pending, outcome) = tokio::task::spawn_blocking(move || -> Result<_> {
            let Some(workspace) = location.open()? else {
                return Ok((None, Ok(())));
            };
            let _store_lock = workspace.lock_store()?;
            let idle = workspace.try_idle()?;
            let overlap = workspace.overlap_marker();
            let before = if idle.is_some() {
                (|| -> Result<_> {
                    match fs::remove_file(&overlap) {
                        Ok(()) => {}
                        Err(error) if error.kind() == ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                    recover(&workspace, &location.store)?;
                    Ok(Some((
                        workspace.capture()?,
                        record_path(&workspace, session, entry),
                    )))
                })()
            } else {
                // Both batches may change the same checkout. Invalidate the
                // earlier capture even if this batch finishes first.
                File::create(&overlap)
                    .context("mark overlapping workspace tool batches")
                    .map(|_| None)
            };
            drop(idle);
            // Even a batch without a capture can write files. Track its
            // lifetime so a third batch cannot mistake the checkout for idle.
            let active = workspace.mark_active()?;
            let (before, outcome) = match before {
                Ok(before) => (before, Ok(())),
                Err(error) => (None, Err(error)),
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
        tokio::task::spawn_blocking(move || -> Result<()> {
            let Pending {
                workspace,
                _active,
                before,
            } = pending;
            let Some((before, path)) = before else {
                return Ok(());
            };
            let _store_lock = workspace.lock_store()?;
            if workspace.overlap_marker().try_exists()? {
                return Ok(());
            }
            let after = workspace.capture()?;
            let record = if before == after && before.incomplete.is_none() {
                Record::Unchanged
            } else {
                Record::Batch {
                    before: Box::new(before.pack()),
                    after: Box::new(after.pack()),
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

    pub(super) fn recover_checkpoint(&self) -> Result<()> {
        if let Some(location) = self.checkpoint_location()
            && location.store.sessions_dir().join(".checkpoints").is_dir()
            && let Some(workspace) = location.open()?
            && workspace.journal().exists()
        {
            let _store_lock = workspace.lock_store()?;
            if let Some(_idle) = workspace.try_idle()? {
                recover(&workspace, &location.store)?;
            }
        }
        Ok(())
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
        recover(w, &p.store)?;
        let baseline =
            match collect_changes(w, snapshot.id, &snapshot.entries[index..], &mut changes) {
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

// Walk backwards through actual writes. A later restore is itself a write, so
// it can be reversed even if the user has since continued on a new branch.
fn collect_changes(
    w: &WorkspaceSnapshots,
    session: SessionId,
    entries: &[SessionEntry],
    changes: &mut Changes,
) -> Result<GitPosition> {
    let mut baseline: Option<GitPosition> = None;
    for id in entries.iter().rev().filter_map(|e| batch_id(e, session)) {
        let record = read_record::<Record>(&record_path(w, session, id))?
            .context("A tool batch has no workspace checkpoint")?;
        let (position, files) = match record {
            Record::Unchanged => continue,
            Record::Restore { position, files } => (position, files),
            Record::Batch { before, after } => {
                let (before, after) = (before.unpack(), after.unpack());
                if let Some(reason) = before.incomplete.as_ref().or(after.incomplete.as_ref()) {
                    bail!("{reason}");
                }
                if let Some(reason) = before
                    .changed_omission(&after)
                    .or_else(|| before.changed_exclusion(&after))
                {
                    bail!("{reason}");
                }
                ensure!(
                    before.position.branch == after.position.branch,
                    "The Git branch changed during a tool call"
                );
                if before.same_files(&after) {
                    continue;
                }
                let from = w.files(&before).context("The checkpoint has expired")?;
                let to = w.files(&after).context("The checkpoint has expired")?;
                let mut files = Changes::new();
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
                (before.position, files)
            }
        };
        ensure!(
            baseline
                .as_ref()
                .is_none_or(|p| p.branch == position.branch),
            "The Git branch changed between checkpoints"
        );
        baseline = Some(position);
        for (path, change) in files {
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
    changes.retain(|_, change| change.before != change.after);
    ensure!(!changes.is_empty(), "No file changes to restore");
    baseline.context("No workspace checkpoint")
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
        (_, Ok(true)) => Ok(()),
        (result, Ok(false)) => result,
        (Err(error), Err(recovery)) => {
            Err(error.context(format!("Restore recovery is pending: {recovery:#}")))
        }
    }
}

fn recover(workspace: &WorkspaceSnapshots, store: &SessionStore) -> Result<bool> {
    let path = workspace.journal();
    let Some(journal) = read_record::<Journal>(&path)? else {
        return Ok(false);
    };
    ensure!(
        journal.workspace == workspace.key,
        "A restore is pending in another workspace scope"
    );
    let committed = match store.load(journal.session) {
        Ok(snapshot) => snapshot.entries.iter().any(|entry| {
            return_point(entry, journal.session)
                .is_some_and(|point| point.operation == journal.operation)
        }),
        Err(crate::runtime::storage::transcript::SessionError::SessionNotFound(_)) => false,
        Err(error) => return Err(error.into()),
    };
    let progress = path.with_extension("progress");
    if !committed {
        let started =
            read_record::<usize>(&progress)?.context("missing workspace restore progress")?;
        ensure!(
            started <= journal.files.len(),
            "invalid workspace restore progress"
        );
        let prefix = journal.files.iter().take(started);
        let mut conflicts = Vec::new();
        for (path, change) in prefix.clone() {
            if !matches!(workspace.current(path), Ok(current) if current == change.before || current == change.after)
            {
                conflicts.push(path.as_str());
            }
        }
        if !conflicts.is_empty() {
            bail!(
                "Workspace restore recovery stopped. Changed paths: {}",
                conflicts.join(", ")
            );
        }
        for (path, change) in prefix.collect::<Vec<_>>().into_iter().rev() {
            if workspace.current(path)? == change.after {
                workspace.restore(path, change.after.as_ref(), change.before.as_ref())?;
            }
        }
    }
    fs::remove_file(&path)?;
    let _ = fs::remove_file(progress);
    sync_directory(path.parent().context("missing restore directory")?)?;
    Ok(committed)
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
    match File::open(path) {
        Ok(file) => Ok(serde_json::from_reader(file)?),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
