//! Reversible session boundaries and recovery of worktree updates.

use crate::protocol::{UndoDirection, UndoFilePreview, UndoOptions, UndoPrompt, UndoReply};
use crate::runtime::storage::transcript::WORKSPACE_UNDO_METADATA;
use crate::runtime::{
    AgentSession, CancellationToken, EntryId, SessionId, SessionSnapshot, SessionStore, model,
    persistence::{Persistence, append_session_entry},
    undo_snapshot::{
        Capture, FileVersion, GitPosition, PackedCapture, WorkspaceLock, WorkspaceSnapshots,
        sync_directory,
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::ErrorKind,
    path::Path,
    sync::{Arc, Mutex, atomic::Ordering},
};
use tempfile::NamedTempFile;

const STEP_KIND: &str = "workspace_checkpoint";
const MAX_PREVIEW_PATCHES: usize = 32;
const MAX_PREVIEW_PATHS: usize = 256;
type ReadSnapshot = Arc<Mutex<SessionSnapshot>>;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Step {
    session: SessionId,
    workspace: String,
    #[serde(flatten)]
    checkpoint: Checkpoint,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "format", rename_all = "snake_case")]
enum Checkpoint {
    Unchanged {
        position: GitPosition,
        tree: String,
    },
    Snapshots {
        before: Option<Box<PackedCapture>>,
        after: Option<Box<PackedCapture>>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        same_modes: bool,
    },
}

impl Step {
    fn new(
        session: SessionId,
        workspace: String,
        before: Option<Capture>,
        after: Option<Capture>,
    ) -> Self {
        let checkpoint = match (before, after) {
            (Some(before), Some(after)) if before == after && before.incomplete.is_none() => {
                Checkpoint::Unchanged {
                    position: before.position,
                    tree: before.tree,
                }
            }
            (before, after) => {
                let before = before.map(|capture| Box::new(capture.pack()));
                let mut after = after.map(|capture| Box::new(capture.pack()));
                let same_modes = match (&before, &mut after) {
                    (Some(before), Some(after))
                        if !before.modes.is_empty() && before.modes == after.modes =>
                    {
                        after.modes.clear();
                        true
                    }
                    _ => false,
                };
                Checkpoint::Snapshots {
                    before,
                    after,
                    same_modes,
                }
            }
        };
        Self {
            session,
            workspace,
            checkpoint,
        }
    }
}

/// Upgrade a single checkpoint without requiring the referenced Git trees to still exist.
pub(crate) fn migrate_checkpoint(
    entry: &mut crate::runtime::storage::transcript::SessionEntry,
) -> Result<bool> {
    if entry.kind != STEP_KIND {
        return Ok(false);
    }
    if entry.data.get("format").is_some() {
        serde_json::from_value::<Step>(entry.data.clone())?;
        return Ok(false);
    }
    #[derive(Deserialize)]
    struct LegacyCheckpoint {
        session: SessionId,
        workspace: String,
        before: Option<Capture>,
        after: Option<Capture>,
    }
    let old: LegacyCheckpoint = serde_json::from_value(entry.data.clone())?;
    entry.data =
        serde_json::to_value(Step::new(old.session, old.workspace, old.before, old.after))?;
    Ok(true)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Change {
    before: Option<FileVersion>,
    after: Option<FileVersion>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Boundary {
    original_leaf: EntryId,
    leaf: Option<EntryId>,
    original: Option<Capture>,
    workspace: Option<String>,
    rounds: usize,
    // These versions are in undo order, from the original state to the boundary.
    files: BTreeMap<String, Change>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct State {
    operation: uuid::Uuid,
    boundary: Option<Boundary>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    session: SessionId,
    workspace: String,
    operation: uuid::Uuid,
    keep_pin: bool,
    files: BTreeMap<String, Change>,
}

struct RestorePlan {
    leaf: Option<EntryId>,
    boundary: Option<Boundary>,
    changes: BTreeMap<String, Change>,
    baseline: Option<GitPosition>,
    rounds: usize,
    prompt: Option<UndoPrompt>,
}

pub(crate) struct WorkspaceRecorder {
    workspace: WorkspaceSnapshots,
    persistence: Persistence,
    snapshot: ReadSnapshot,
    opening: Option<tokio::task::JoinHandle<Result<Recording>>>,
    cleanup_pins: bool,
    current: Option<Recording>,
}

struct Recording {
    lock: Option<WorkspaceLock>,
    before: Option<Capture>,
}

impl WorkspaceRecorder {
    pub(crate) fn begin(&mut self, cancellation: &CancellationToken) {
        let workspace = self.workspace.clone();
        let store = self.persistence.store.clone();
        let session = self.persistence.id;
        let cancellation = cancellation.clone();
        let cleanup_pins = std::mem::take(&mut self.cleanup_pins);
        self.opening = Some(tokio::task::spawn_blocking(move || -> Result<_> {
            let lock = loop {
                if let Some(lock) = workspace.try_lock()? {
                    break lock;
                }
                if cancellation.is_cancelled() {
                    return Ok(Recording {
                        lock: None,
                        before: None,
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            };
            recover(&workspace, &store)?;
            if cleanup_pins
                && let Ok(snapshot) = store.load(session)
                && active_boundary(&snapshot).is_none()
            {
                workspace.remove_revert_pins(session, None)?;
            }
            Ok(Recording {
                lock: Some(lock),
                before: workspace.capture().ok(),
            })
        }));
    }

    /// The provider may stream while we capture. Wait before running any tool
    /// so its writes always follow the starting snapshot.
    pub(crate) async fn wait_for_start(&mut self) -> Result<()> {
        if let Some(job) = self.opening.take() {
            self.current = Some(job.await.context("start workspace checkpoint")??);
        }
        Ok(())
    }

    pub(crate) async fn finish(&mut self) -> Result<()> {
        self.wait_for_start().await?;
        let Some(recording) = self.current.take() else {
            return Ok(());
        };
        let workspace = self.workspace.clone();
        let step_workspace = workspace.key.clone();
        let (_lock, before, after) = tokio::task::spawn_blocking(move || {
            let after = recording
                .before
                .as_ref()
                .and_then(|_| workspace.capture().ok());
            (recording.lock, recording.before, after)
        })
        .await
        .context("finish workspace checkpoint")?;
        let step = Step::new(self.persistence.id, step_workspace, before, after);
        append_session_entry(
            Some(&self.persistence),
            &self.snapshot,
            STEP_KIND,
            serde_json::to_value(step)?,
        )?;
        Ok(())
    }
}

impl AgentSession {
    /// Resolve a pending worktree transaction before reopening a saved session.
    pub(crate) fn recover_workspace_undo(&self) -> Result<()> {
        let Some((root, storage)) = self.undo_workspace_paths() else {
            return Ok(());
        };
        if !storage.is_dir() {
            return Ok(());
        }
        let Some(workspace) = WorkspaceSnapshots::discover(root, &storage)? else {
            return Ok(());
        };
        if workspace.journal().exists()
            && let Some(_lock) = workspace.try_lock()?
            && let Some(persistence) = &self.persistence
        {
            recover(&workspace, &persistence.store)?;
        }
        Ok(())
    }

    pub(crate) fn commit_staged_undo(&mut self) -> Result<()> {
        let snapshot = self.active_session_snapshot()?;
        let Some(mut state) = undo_state(&snapshot).filter(|state| state.boundary.is_some()) else {
            return Ok(());
        };
        state.boundary = None;
        let metadata = serde_json::to_value(state)?;
        let old = snapshot.metadata.0.get(WORKSPACE_UNDO_METADATA);
        let changed = if let Some(persistence) =
            self.persistence.as_ref().filter(|item| item.is_persisted())
        {
            persistence.store.compare_and_apply_workspace_undo(
                snapshot.id,
                snapshot.active_leaf,
                old,
                snapshot.active_leaf,
                metadata,
            )?
        } else {
            self.read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .compare_and_apply_workspace_undo(
                    snapshot.active_leaf,
                    old,
                    snapshot.active_leaf,
                    metadata,
                )?
        };
        ensure!(
            changed,
            "The session changed before the new request was started"
        );
        if let Some(persistence) = self.persistence.as_ref().filter(|item| item.is_persisted()) {
            *self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                persistence.store.load(snapshot.id)?;
        }
        Ok(())
    }

    fn undo_workspace_paths(&self) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        let persistence = self.persistence.as_ref()?;
        let root = self
            .tool_workspace
            .local_root()
            .filter(|_| self.workspace_trusted)?;
        Some((root, persistence.store.sessions_dir().join(".undo")))
    }

    async fn undo_workspace(&self) -> Result<Option<WorkspaceSnapshots>> {
        let Some((root, storage)) = self.undo_workspace_paths() else {
            return Ok(None);
        };
        tokio::task::spawn_blocking(move || WorkspaceSnapshots::discover(root, &storage))
            .await
            .context("open workspace snapshots")?
    }

    pub(crate) async fn workspace_recorder(&self) -> Result<Option<WorkspaceRecorder>> {
        let Some(workspace) = self.undo_workspace().await? else {
            return Ok(None);
        };
        let persistence = self
            .persistence
            .as_ref()
            .context("workspace checkpoints need a saved session")?;
        Ok(Some(WorkspaceRecorder {
            workspace,
            persistence: persistence.clone(),
            snapshot: Arc::clone(&self.read_snapshot),
            opening: None,
            cleanup_pins: true,
            current: None,
        }))
    }

    /// Stage another undo or clear the entire staged boundary.
    pub async fn undo_or_redo(
        &mut self,
        direction: UndoDirection,
        options: UndoOptions,
    ) -> Result<UndoReply> {
        if direction == UndoDirection::Undo
            && options.confirmation.is_none()
            && !options.conversation_only
            && let Some(prompt) = self.queue.take_undo_prompt()
        {
            return Ok(UndoReply::QueuedPrompt { prompt });
        }
        ensure!(
            !self.queue.snapshot().running && !self.compaction_active.load(Ordering::Acquire),
            "Wait for the current operation to finish before restoring the session"
        );
        self.bash_control.wait_for_idle().await;
        let workspace = self.undo_workspace().await?;
        let snapshot = self.active_session_snapshot()?;
        let persistence = self.persistence.clone();
        let memory = Arc::clone(&self.read_snapshot);
        let rules = (!self.permission.plan.is_active()
            && self.permission.effective_sandbox_mode()
                != crate::runtime::permissions::SandboxMode::ReadOnly)
            .then(|| self.permission.rules.clone());
        let reply = tokio::task::spawn_blocking(move || {
            run_restore(
                workspace.as_ref(),
                persistence.as_ref(),
                &memory,
                snapshot,
                direction,
                options,
                rules.as_ref(),
            )
        })
        .await
        .context("restore workspace worker")??;
        if matches!(reply, UndoReply::Applied { .. }) {
            self.refresh_from_active_branch()?;
            self.refresh_request_session_id();
        }
        Ok(reply)
    }
}

fn run_restore(
    workspace: Option<&WorkspaceSnapshots>,
    persistence: Option<&Persistence>,
    memory: &ReadSnapshot,
    mut snapshot: SessionSnapshot,
    direction: UndoDirection,
    options: UndoOptions,
    rules: Option<&crate::runtime::permissions::PermissionRules>,
) -> Result<UndoReply> {
    let _lock = if let Some(workspace) = workspace {
        let Some(lock) = workspace.try_lock()? else {
            return Ok(unavailable(
                "The Git worktree is busy with another Vanora operation",
            ));
        };
        Some(lock)
    } else {
        None
    };
    if let (Some(workspace), Some(persistence)) = (workspace, persistence) {
        recover(workspace, &persistence.store)?;
        if persistence.is_persisted() {
            snapshot = persistence.store.load(persistence.id)?;
        }
    }
    let old_metadata = snapshot.metadata.0.get(WORKSPACE_UNDO_METADATA);
    let boundary = active_boundary(&snapshot);
    let available = workspace.filter(|_| rules.is_some());
    let mut plan = match direction {
        UndoDirection::Undo => {
            let Some(target) = snapshot
                .active_branch()?
                .into_iter()
                .rev()
                .find_map(|entry| {
                    user_input(entry).map(|prompt| (entry.id, entry.parent_id, prompt))
                })
            else {
                return Ok(unavailable("There is no user request to undo"));
            };
            match plan_undo(
                &snapshot,
                boundary,
                available,
                target,
                options.conversation_only,
            )? {
                Ok(plan) => plan,
                Err(message) => {
                    let token = confirmation(&snapshot, direction, None, &BTreeMap::new())?;
                    return Ok(UndoReply::Confirm {
                        confirmation: token,
                        message,
                        conversation_only: true,
                        files: Vec::new(),
                    });
                }
            }
        }
        UndoDirection::Redo => {
            let Some(boundary) = boundary else {
                return Ok(unavailable("There is no staged undo to redo"));
            };
            if !options.conversation_only
                && !boundary.files.is_empty()
                && available
                    .is_none_or(|workspace| Some(&workspace.key) != boundary.workspace.as_ref())
            {
                return Ok(unavailable("The worktree used for undo is unavailable"));
            }
            RestorePlan {
                leaf: Some(boundary.original_leaf),
                changes: boundary
                    .files
                    .into_iter()
                    .filter(|_| !options.conversation_only)
                    .map(|(path, change)| {
                        (
                            path,
                            Change {
                                before: change.after,
                                after: change.before,
                            },
                        )
                    })
                    .collect(),
                baseline: boundary.original.map(|capture| capture.position),
                rounds: boundary.rounds,
                boundary: None,
                prompt: None,
            }
        }
    };
    let mut git_position = None;
    let mut git_index = None;
    let mut committed = false;
    let paths = plan
        .changes
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if let Some((workspace, rules)) = available.zip(rules).filter(|_| !plan.changes.is_empty()) {
        let position = workspace.position()?;
        let index = workspace.git_paths(&position, &paths)?;
        let (conflicts, needs_confirmation) =
            preflight(workspace, &plan, &position, rules, &index)?;
        if !conflicts.is_empty() {
            return Ok(UndoReply::Conflict {
                message: "Restore stopped because the workspace changed".to_owned(),
                paths: conflicts,
            });
        }
        git_position = Some(position);
        git_index = Some(index);
        committed = needs_confirmation;
    }
    let token = confirmation(&snapshot, direction, git_position.as_ref(), &plan.changes)?;
    if options
        .confirmation
        .as_ref()
        .is_some_and(|expected| expected != &token)
    {
        return Ok(unavailable(
            "The restore preview is out of date. Run the command again.",
        ));
    }
    if committed && options.confirmation.is_none() {
        let mut message = format!(
            "This changes files that have been committed. Apply the worktree diff to {} file(s)?",
            plan.changes.len()
        );
        if plan.changes.len() > MAX_PREVIEW_PATCHES {
            message.push_str(&format!(" Showing the first {MAX_PREVIEW_PATCHES} diffs."));
        }
        if plan.changes.len() > MAX_PREVIEW_PATHS {
            message.push_str(&format!(" Showing the first {MAX_PREVIEW_PATHS} paths."));
        }
        let workspace = available.context("missing restore workspace")?;
        return Ok(UndoReply::Confirm {
            confirmation: token,
            message,
            conversation_only: false,
            files: preview(workspace, &plan.changes)?,
        });
    }
    drop(paths);
    plan.changes
        .retain(|_, change| change.before != change.after);
    let operation = uuid::Uuid::new_v4();
    let pin = plan.boundary.as_ref().and_then(|boundary| {
        let original = boundary.original.as_ref()?;
        (!boundary.files.is_empty()).then_some((original, &boundary.files))
    });
    if let (Some(workspace), Some((original, files))) = (available, pin)
        && !plan.changes.is_empty()
    {
        workspace.pin_revert(
            snapshot.id,
            operation,
            original,
            files
                .values()
                .flat_map(|change| change.before.iter().chain(change.after.iter())),
        )?;
    }
    let keep_pin = pin.is_some();
    let metadata = serde_json::to_value(State {
        operation,
        boundary: plan.boundary,
    })?;
    let set_leaf = || -> Result<bool> {
        if let Some((workspace, (position, index))) =
            available.zip(git_position.as_ref().zip(git_index.as_ref()))
        {
            let paths = index.keys().map(String::as_str).collect();
            ensure!(
                workspace.position()? == *position
                    && workspace.git_paths(position, &paths)? == *index,
                "Git changed during restore"
            );
        }
        if let Some(persistence) = persistence.filter(|persistence| persistence.is_persisted()) {
            Ok(persistence.store.compare_and_apply_workspace_undo(
                snapshot.id,
                snapshot.active_leaf,
                old_metadata,
                plan.leaf,
                metadata,
            )?)
        } else {
            Ok(memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .compare_and_apply_workspace_undo(
                    snapshot.active_leaf,
                    old_metadata,
                    plan.leaf,
                    metadata,
                )?)
        }
    };
    let files = plan.changes.len();
    if files == 0 {
        ensure!(set_leaf()?, "The session changed before restore");
    } else {
        let workspace = available.context("missing restore workspace")?;
        let store = &persistence.context("missing restore session store")?.store;
        let journal = Journal {
            session: snapshot.id,
            workspace: workspace.key.clone(),
            operation,
            keep_pin,
            files: plan.changes,
        };
        apply(workspace, store, &journal, set_leaf)?;
    }
    Ok(UndoReply::Applied {
        rounds: plan.rounds,
        files,
        prompt: plan.prompt,
    })
}

fn undo_state(snapshot: &SessionSnapshot) -> Option<State> {
    serde_json::from_value(snapshot.metadata.0.get(WORKSPACE_UNDO_METADATA)?.clone()).ok()
}

fn active_boundary(snapshot: &SessionSnapshot) -> Option<Boundary> {
    undo_state(snapshot)?
        .boundary
        .filter(|boundary| boundary.leaf == snapshot.active_leaf)
}

fn user_input(entry: &crate::runtime::storage::transcript::SessionEntry) -> Option<UndoPrompt> {
    let user = model::user_entry_content(&entry.data)?;
    (!user.rpc_bash && entry.kind == "message").then(|| UndoPrompt {
        text: user.text.unwrap_or_default().to_owned(),
        images: user.images.to_vec(),
    })
}

fn plan_undo(
    snapshot: &SessionSnapshot,
    previous: Option<Boundary>,
    workspace: Option<&WorkspaceSnapshots>,
    (target, leaf, prompt): (EntryId, Option<EntryId>, UndoPrompt),
    conversation_only: bool,
) -> Result<Result<RestorePlan, String>> {
    let original_leaf = previous.as_ref().map_or_else(
        || snapshot.active_leaf.context("missing undo source"),
        |boundary| Ok(boundary.original_leaf),
    )?;
    let branch = snapshot.branch_to(original_leaf)?;
    let start = branch
        .iter()
        .position(|entry| entry.id == target)
        .context("undo point is outside the original branch")?;
    let rounds = branch[start..]
        .iter()
        .filter(|entry| user_input(entry).is_some())
        .count();
    let mut boundary = previous.unwrap_or_else(|| Boundary {
        original_leaf,
        leaf,
        original: None,
        workspace: None,
        rounds,
        files: BTreeMap::new(),
    });
    boundary.leaf = leaf;
    boundary.rounds = rounds;
    let mut changes = BTreeMap::new();
    let mut baseline = None;
    if !conversation_only {
        let Some(workspace) = workspace else {
            return Ok(Err(
                "Workspace snapshots are unavailable. Undo only the conversation?".to_owned(),
            ));
        };
        let (tracked, start_position) =
            match tracked_changes(snapshot.id, workspace, &branch[start..])? {
                Ok(changes) => changes,
                Err(reason) => return Ok(Err(format!("{reason}. Undo only the conversation?"))),
            };
        baseline = Some(start_position);
        if !tracked.is_empty() || !boundary.files.is_empty() {
            if let Some(key) = &boundary.workspace
                && key != &workspace.key
            {
                return Ok(Err(
                    "The worktree used for undo is unavailable. Undo only the conversation?"
                        .to_owned(),
                ));
            }
            let original = if let Some(original) = boundary.original.clone() {
                original
            } else {
                workspace.capture()?
            };
            if let Some(reason) = original.incomplete.as_ref() {
                return Ok(Err(format!("{reason}. Undo only the conversation?")));
            }
            let original_files = workspace.files(&original)?;
            let mut target_files = BTreeMap::new();
            for (path, change) in tracked {
                let previous = boundary.files.get(&path);
                let from = previous.map_or(change.after.clone(), |change| change.after.clone());
                let to = change.before;
                changes.insert(
                    path.clone(),
                    Change {
                        before: from,
                        after: to.clone(),
                    },
                );
                let original = original_files.get(&path).cloned();
                if original != to {
                    target_files.insert(
                        path,
                        Change {
                            before: original,
                            after: to,
                        },
                    );
                }
            }
            for (path, old) in &boundary.files {
                if !changes.contains_key(path) {
                    changes.insert(
                        path.clone(),
                        Change {
                            before: old.after.clone(),
                            after: old.before.clone(),
                        },
                    );
                }
            }
            boundary.original = Some(original);
            boundary.workspace = Some(workspace.key.clone());
            boundary.files = target_files;
        }
    }
    Ok(Ok(RestorePlan {
        leaf,
        boundary: Some(boundary),
        changes,
        baseline,
        rounds,
        prompt: Some(prompt),
    }))
}

type TrackedChanges = Result<(BTreeMap<String, Change>, GitPosition), String>;

fn tracked_changes(
    session: SessionId,
    workspace: &WorkspaceSnapshots,
    entries: &[&crate::runtime::storage::transcript::SessionEntry],
) -> Result<TrackedChanges> {
    let mut changes = BTreeMap::<String, Change>::new();
    let mut baseline = None;
    let mut pending_user = false;
    let mut uncovered_work = false;
    for entry in entries {
        if user_input(entry).is_some() {
            if pending_user && uncovered_work {
                return Ok(Err(
                    "A request in this range has no workspace checkpoint".to_owned()
                ));
            }
            pending_user = true;
            uncovered_work = false;
            continue;
        }
        if entry.kind == "message"
            && !entry.data.get("payload").is_some_and(|payload| {
                matches!(
                    payload.get("stop_reason").and_then(Value::as_str),
                    Some("error" | "aborted")
                ) && payload
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
            })
        {
            uncovered_work = true;
        }
        if entry.kind != STEP_KIND {
            continue;
        }
        let step: Step = serde_json::from_value(entry.data.clone()).context(
            "read workspace checkpoint; upgrade older checkpoints with `vanora migrate`",
        )?;
        if step.session != session || step.workspace != workspace.key {
            return Ok(Err(
                "A workspace checkpoint belongs to another session or worktree".to_owned(),
            ));
        }
        let (before, after) = match step.checkpoint {
            Checkpoint::Unchanged { position, .. } => {
                if baseline
                    .as_ref()
                    .is_some_and(|earlier: &GitPosition| earlier.branch != position.branch)
                {
                    return Ok(Err(
                        "A Git branch switch occurred during the request".to_owned()
                    ));
                }
                baseline.get_or_insert(position);
                uncovered_work = false;
                continue;
            }
            Checkpoint::Snapshots {
                before: Some(before),
                after: Some(mut after),
                same_modes,
            } => {
                if same_modes {
                    after.modes.clone_from(&before.modes);
                }
                (before.unpack(), after.unpack())
            }
            Checkpoint::Snapshots { .. } => {
                return Ok(Err(
                    "A workspace checkpoint could not be captured".to_owned()
                ));
            }
        };
        if let Some(reason) = before.incomplete.as_ref().or(after.incomplete.as_ref()) {
            return Ok(Err(reason.clone()));
        }
        if let Some(reason) = before.changed_omission(&after) {
            return Ok(Err(reason));
        }
        if before.position.branch != after.position.branch
            || baseline
                .as_ref()
                .is_some_and(|position: &GitPosition| position.branch != before.position.branch)
        {
            return Ok(Err(
                "A Git branch switch occurred during the request".to_owned()
            ));
        }
        baseline.get_or_insert_with(|| before.position.clone());
        uncovered_work = false;
        if before.same_files(&after) {
            continue;
        }
        let (Ok(before_files), Ok(after_files)) =
            (workspace.files(&before), workspace.files(&after))
        else {
            return Ok(Err(
                "A workspace checkpoint has expired or could not be read".to_owned(),
            ));
        };
        for path in before_files
            .keys()
            .chain(after_files.keys())
            .collect::<BTreeSet<_>>()
        {
            let before = before_files.get(path);
            let after = after_files.get(path);
            if before == after {
                continue;
            }
            if let Some(change) = changes.get_mut(path) {
                if change.after.as_ref() != before {
                    return Ok(Err(format!("{path} changed between workspace checkpoints")));
                }
                change.after = after.cloned();
            } else {
                changes.insert(
                    path.clone(),
                    Change {
                        before: before.cloned(),
                        after: after.cloned(),
                    },
                );
            }
        }
    }
    if uncovered_work {
        return Ok(Err(
            "A request in this range has work after its last workspace checkpoint".to_owned(),
        ));
    }
    let Some(baseline) = baseline else {
        return Ok(Err("This request has no workspace checkpoint".to_owned()));
    };
    changes.retain(|_, change| change.before != change.after);
    Ok(Ok((changes, baseline)))
}

fn preflight(
    workspace: &WorkspaceSnapshots,
    plan: &RestorePlan,
    current: &GitPosition,
    rules: &crate::runtime::permissions::PermissionRules,
    index: &BTreeMap<String, crate::runtime::undo_snapshot::GitPath>,
) -> Result<(Vec<String>, bool)> {
    let baseline = plan
        .baseline
        .as_ref()
        .context("missing Git baseline for file restore")?;
    let branch_changed = current.branch != baseline.branch
        || (current.branch.is_none() && current.head != baseline.head);
    let mut conflicts = Vec::new();
    let mut committed = false;
    let paths = plan
        .changes
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let baseline_files = baseline
        .head
        .as_deref()
        .map(|head| workspace.source_tree_paths(head, &paths))
        .transpose()?
        .unwrap_or_default();
    for (path, change) in &plan.changes {
        let policy = serde_json::json!({"path": workspace.policy_path(path)?});
        let denied = ["read", "edit", "write"].iter().any(|tool| {
            rules
                .deny_match(&crate::runtime::permissions::PermissionCall::new(
                    tool, &policy,
                ))
                .is_some()
        });
        if branch_changed
            || denied
            || !matches!(workspace.current(path), Ok(current) if current == change.before)
        {
            conflicts.push(path.clone());
            continue;
        }
        let git = &index[path];
        if git.unmerged || git.index != git.head {
            conflicts.push(path.clone());
        } else {
            committed |= git.head.as_ref() != baseline_files.get(path);
        }
    }
    Ok((conflicts, committed))
}

fn preview(
    workspace: &WorkspaceSnapshots,
    changes: &BTreeMap<String, Change>,
) -> Result<Vec<UndoFilePreview>> {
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
            Ok(UndoFilePreview {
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

fn confirmation(
    snapshot: &SessionSnapshot,
    direction: UndoDirection,
    position: Option<&GitPosition>,
    changes: &BTreeMap<String, Change>,
) -> Result<String> {
    let state = snapshot.metadata.0.get(WORKSPACE_UNDO_METADATA);
    let encoded = serde_json::to_vec(&(
        snapshot.id,
        snapshot.active_leaf,
        state,
        direction,
        position,
        changes,
    ))?;
    Ok(crate::runtime::host_task_files::digest(&encoded))
}

fn unavailable(message: &str) -> UndoReply {
    UndoReply::Unavailable {
        message: message.to_owned(),
    }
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
        Ok(snapshot) => {
            snapshot
                .metadata
                .0
                .get(WORKSPACE_UNDO_METADATA)
                .and_then(|value| value.get("operation"))
                .and_then(Value::as_str)
                .and_then(|value| uuid::Uuid::parse_str(value).ok())
                == Some(journal.operation)
        }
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
    if committed {
        workspace.remove_revert_pins(
            journal.session,
            journal.keep_pin.then_some(journal.operation),
        )?;
    } else {
        workspace.remove_revert_pin(journal.session, journal.operation)?;
    }
    fs::remove_file(&path)?;
    let _ = fs::remove_file(progress);
    sync_directory(path.parent().context("missing restore directory")?)?;
    Ok(committed)
}

fn write_record(path: &Path, record: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("missing restore record directory")?;
    let mut temp = NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, record)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::SessionMetadata;
    use serde_json::json;
    use std::{path::PathBuf, process::Command};
    use tempfile::TempDir;

    struct Fixture {
        _directory: TempDir,
        root: PathBuf,
        workspace: WorkspaceSnapshots,
        persistence: Persistence,
        snapshot: ReadSnapshot,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let directory = tempfile::tempdir()?;
            let root = directory.path().join("worktree");
            fs::create_dir(&root)?;
            git(&root, &["init", "-q"])?;
            let store = SessionStore::from_data_dir(directory.path().join("private"));
            let snapshot = store.create(SessionMetadata::empty())?;
            let workspace =
                WorkspaceSnapshots::discover(root.clone(), &store.sessions_dir().join(".undo"))?
                    .context("fixture Git worktree")?;
            let persistence = Persistence::existing(store, snapshot.id);
            Ok(Self {
                _directory: directory,
                root,
                workspace,
                persistence,
                snapshot: Arc::new(Mutex::new(snapshot)),
            })
        }

        fn id(&self) -> SessionId {
            self.persistence.id
        }

        fn append(&self, kind: &str, data: Value) -> Result<()> {
            self.persistence.store.append(self.id(), kind, data)?;
            Ok(())
        }

        fn request(&self, prompt: &str, writes: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
            self.append("message", json!({"type": "user", "payload": prompt}))?;
            let lock = self.workspace.lock()?;
            let before = self.workspace.capture()?;
            writes(&self.root)?;
            let after = self.workspace.capture()?;
            self.append(
                "message",
                serde_json::to_value(model::Message::Assistant {
                    text: "Done".to_owned(),
                    tool_calls: Vec::new(),
                    usage: None,
                    stop_reason: None,
                    response_id: None,
                    replay: None,
                })?,
            )?;
            self.append(
                STEP_KIND,
                serde_json::to_value(Step::new(
                    self.id(),
                    self.workspace.key.clone(),
                    Some(before),
                    Some(after),
                ))?,
            )?;
            drop(lock);
            Ok(())
        }

        fn restore(&self, direction: UndoDirection, options: UndoOptions) -> Result<UndoReply> {
            let snapshot = self.persistence.store.load(self.id())?;
            run_restore(
                Some(&self.workspace),
                Some(&self.persistence),
                &self.snapshot,
                snapshot,
                direction,
                options,
                Some(&crate::runtime::permissions::PermissionRules::default()),
            )
        }
    }

    fn git(root: &Path, args: &[&str]) -> Result<String> {
        let output = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "user.name=Fixture",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    #[test]
    fn workspace_undo_multiple_rounds_redo_once() -> Result<()> {
        let fixture = Fixture::new()?;
        fs::write(fixture.root.join("tracked.txt"), b"initial\r\n")?;
        git(&fixture.root, &["add", "."])?;
        git(&fixture.root, &["commit", "-qm", "initial"])?;
        fixture.request("first", |root| {
            fs::write(root.join("tracked.txt"), b"first\r\n")?;
            fs::write(root.join("new.txt"), b"new\0file")?;
            Ok(())
        })?;
        fixture.request("second", |root| {
            fs::rename(root.join("new.txt"), root.join("renamed.txt"))?;
            fs::write(root.join("tracked.txt"), b"second\r\n")?;
            Ok(())
        })?;
        let original = fixture.persistence.store.load(fixture.id())?.active_leaf;
        assert!(matches!(
            fixture.restore(UndoDirection::Undo, UndoOptions::default())?,
            UndoReply::Applied {
                rounds: 1,
                files: 3,
                ..
            }
        ));
        assert_eq!(fs::read(fixture.root.join("tracked.txt"))?, b"first\r\n");
        assert_eq!(fs::read(fixture.root.join("new.txt"))?, b"new\0file");
        fs::write(fixture.root.join("unrelated.txt"), "keep")?;
        assert!(matches!(
            fixture.restore(UndoDirection::Undo, UndoOptions::default())?,
            UndoReply::Applied { rounds: 2, .. }
        ));
        assert_eq!(fs::read(fixture.root.join("tracked.txt"))?, b"initial\r\n");
        assert!(!fixture.root.join("new.txt").exists());
        assert!(!fixture.root.join("renamed.txt").exists());
        assert!(matches!(
            fixture.restore(UndoDirection::Redo, UndoOptions::default())?,
            UndoReply::Applied {
                rounds: 2,
                files: 2,
                ..
            }
        ));
        assert_eq!(fs::read(fixture.root.join("tracked.txt"))?, b"second\r\n");
        assert_eq!(fs::read(fixture.root.join("renamed.txt"))?, b"new\0file");
        assert_eq!(
            fs::read_to_string(fixture.root.join("unrelated.txt"))?,
            "keep"
        );
        assert_eq!(
            fixture.persistence.store.load(fixture.id())?.active_leaf,
            original
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn migrated_workspace_checkpoints_restore_permission_changes_across_unchanged_turns()
    -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new()?;
        let file = fixture.root.join("tracked.txt");
        fs::write(&file, "content")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o664))?;
        git(&fixture.root, &["add", "tracked.txt"])?;
        git(&fixture.root, &["commit", "-qm", "initial"])?;

        for (prompt, mode) in [("change permissions", 0o640), ("leave unchanged", 0o640)] {
            fixture.append("message", json!({"type": "user", "payload": prompt}))?;
            let before = fixture.workspace.capture()?;
            fs::set_permissions(&file, fs::Permissions::from_mode(mode))?;
            let after = fixture.workspace.capture()?;
            fixture.append(
                "message",
                json!({"type": "assistant", "payload": {"text": "Done", "tool_calls": []}}),
            )?;
            fixture.append(
                STEP_KIND,
                json!({
                    "session": fixture.id(), "workspace": fixture.workspace.key,
                    "before": before, "after": after,
                }),
            )?;
        }

        let directory = fixture.persistence.store.sessions_dir().parent().unwrap();
        crate::runtime::storage::migration::migrate(directory, None)?;
        assert!(matches!(
            fixture.restore(UndoDirection::Undo, UndoOptions::default())?,
            UndoReply::Applied { files: 0, .. }
        ));
        assert!(matches!(
            fixture.restore(UndoDirection::Undo, UndoOptions::default())?,
            UndoReply::Applied { files: 1, .. }
        ));
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o664);
        assert!(matches!(
            fixture.restore(UndoDirection::Redo, UndoOptions::default())?,
            UndoReply::Applied { files: 1, .. }
        ));
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o640);
        Ok(())
    }

    #[test]
    fn workspace_undo_preview_preserves_project_git_history_and_staging() -> Result<()> {
        let fixture = Fixture::new()?;
        fs::write(fixture.root.join("tracked.txt"), "before\n")?;
        git(&fixture.root, &["add", "."])?;
        git(&fixture.root, &["commit", "-qm", "initial"])?;
        fixture.request("edit and commit", |root| {
            fs::write(root.join("tracked.txt"), "after\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "agent edit"])?;
            Ok(())
        })?;
        fs::write(fixture.root.join("independent.txt"), "staged")?;
        git(&fixture.root, &["add", "independent.txt"])?;
        let head = git(&fixture.root, &["rev-parse", "HEAD"])?;
        let index = git(&fixture.root, &["ls-files", "--stage"])?;
        let UndoReply::Confirm {
            confirmation,
            files,
            ..
        } = fixture.restore(UndoDirection::Undo, UndoOptions::default())?
        else {
            bail!("committed undo should require confirmation")
        };
        assert_eq!(files.len(), 1);
        assert!(files[0].patch.contains("-after"));
        assert!(files[0].patch.contains("+before"));
        assert_eq!(
            fs::read_to_string(fixture.root.join("tracked.txt"))?,
            "after\n"
        );
        let options = UndoOptions {
            confirmation: Some(confirmation),
            conversation_only: false,
        };
        let reply = fixture.restore(UndoDirection::Undo, options)?;
        assert!(matches!(reply, UndoReply::Applied { .. }), "{reply:?}");
        assert_eq!(git(&fixture.root, &["rev-parse", "HEAD"])?, head);
        assert_eq!(git(&fixture.root, &["ls-files", "--stage"])?, index);
        assert_eq!(
            fs::read_to_string(fixture.root.join("tracked.txt"))?,
            "before\n"
        );
        assert!(matches!(
            fixture.restore(UndoDirection::Redo, UndoOptions::default())?,
            UndoReply::Applied { .. }
        ));
        assert_eq!(
            fs::read_to_string(fixture.root.join("tracked.txt"))?,
            "after\n"
        );
        Ok(())
    }

    #[test]
    fn workspace_undo_rolls_back_files_if_the_session_commit_fails() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.request("create a file", |root| {
            fs::write(root.join("created.txt"), b"agent bytes")?;
            Ok(())
        })?;
        let _lock = fixture.workspace.lock()?;
        let capture = fixture.workspace.capture()?;
        let before = fixture.workspace.files(&capture)?.remove("created.txt");
        let journal = Journal {
            session: fixture.id(),
            workspace: fixture.workspace.key.clone(),
            operation: uuid::Uuid::new_v4(),
            keep_pin: false,
            files: BTreeMap::from([(
                "created.txt".to_owned(),
                Change {
                    before,
                    after: None,
                },
            )]),
        };
        let result = apply(
            &fixture.workspace,
            &fixture.persistence.store,
            &journal,
            || Ok(false),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(fixture.root.join("created.txt"))?, b"agent bytes");
        assert!(!fixture.workspace.journal().exists());
        Ok(())
    }

    #[test]
    fn workspace_undo_checks_all_paths_before_recovery_or_restore() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.request("create files", |root| {
            fs::write(root.join("a.txt"), b"one")?;
            fs::write(root.join("b.txt"), b"two")?;
            Ok(())
        })?;
        let leaf = fixture.persistence.store.load(fixture.id())?.active_leaf;
        fs::write(fixture.root.join("b.txt"), "manual changes")?;
        assert!(matches!(
            fixture.restore(UndoDirection::Undo, UndoOptions::default())?,
            UndoReply::Conflict { paths, .. } if paths == ["b.txt"]
        ));
        assert_eq!(fs::read(fixture.root.join("a.txt"))?, b"one");
        assert_eq!(
            fixture.persistence.store.load(fixture.id())?.active_leaf,
            leaf
        );
        let _lock = fixture.workspace.lock()?;
        let capture = fixture.workspace.capture()?;
        let files = fixture.workspace.files(&capture)?;
        let original = files.get("a.txt").cloned();
        let path = fixture.workspace.journal();
        write_record(&path.with_extension("progress"), &1_usize)?;
        write_record(
            &path,
            &Journal {
                session: fixture.id(),
                workspace: fixture.workspace.key.clone(),
                operation: uuid::Uuid::new_v4(),
                keep_pin: false,
                files: BTreeMap::from([(
                    "a.txt".to_owned(),
                    Change {
                        before: original.clone(),
                        after: None,
                    },
                )]),
            },
        )?;
        fixture
            .workspace
            .restore("a.txt", original.as_ref(), None)?;
        recover(&fixture.workspace, &fixture.persistence.store)?;
        assert_eq!(fs::read(fixture.root.join("a.txt"))?, b"one");
        assert!(!path.exists());
        Ok(())
    }
}
