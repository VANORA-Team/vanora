//! Reversible conversation boundaries and worktree checkpoints.

use crate::{
    AgentSession, CancellationToken, EntryId, SessionId, SessionSnapshot, model,
    persistence::{Persistence, append_session_entry},
    undo_snapshot::{Capture, WorkspaceSnapshots},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    sync::{Arc, Mutex, atomic::Ordering},
};

use serde_json::Value;
use vanora_protocol::{UndoDirection, UndoOptions, UndoPrompt, UndoReply};
use vanora_session::WORKSPACE_UNDO_METADATA;

const STEP_KIND: &str = "workspace_checkpoint";
type ReadSnapshot = Arc<Mutex<SessionSnapshot>>;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Step {
    session: SessionId,
    workspace: String,
    before: Option<Capture>,
    after: Option<Capture>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Boundary {
    original_leaf: EntryId,
    leaf: Option<EntryId>,
    original: Option<Capture>,
    workspace: Option<String>,
    rounds: usize,
    files: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct State {
    operation: uuid::Uuid,
    boundary: Option<Boundary>,
}

pub(crate) struct WorkspaceRecorder {
    workspace: WorkspaceSnapshots,
    persistence: Persistence,
    snapshot: ReadSnapshot,
    opening: Option<tokio::task::JoinHandle<Result<Recording>>>,
    current: Option<Recording>,
}

struct Recording {
    lock: Option<File>,
    before: Option<Capture>,
}

impl WorkspaceRecorder {
    pub(crate) fn begin(&mut self, cancellation: &CancellationToken) {
        let workspace = self.workspace.clone();
        let cancellation = cancellation.clone();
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
        let step = Step {
            session: self.persistence.id,
            workspace: step_workspace,
            before,
            after,
        };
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
        let snapshot = self.active_session_snapshot()?;
        let Some((leaf, boundary, rounds, prompt)) = (match direction {
            UndoDirection::Undo => {
                if let Some((entry, prompt)) = snapshot
                    .active_branch()?
                    .into_iter()
                    .rev()
                    .find_map(|entry| user_input(entry).map(|prompt| (entry, prompt)))
                {
                    let previous = active_boundary(&snapshot);
                    let original_leaf = previous
                        .as_ref()
                        .map(|boundary| boundary.original_leaf)
                        .or(snapshot.active_leaf)
                        .context("missing undo source")?;
                    let rounds = previous.map_or(1, |boundary| boundary.rounds + 1);
                    let boundary = Boundary {
                        original_leaf,
                        leaf: entry.parent_id,
                        original: None,
                        workspace: None,
                        rounds,
                        files: BTreeMap::new(),
                    };
                    Some((entry.parent_id, Some(boundary), rounds, Some(prompt)))
                } else {
                    None
                }
            }
            UndoDirection::Redo => active_boundary(&snapshot)
                .map(|boundary| (Some(boundary.original_leaf), None, boundary.rounds, None)),
        }) else {
            return Ok(unavailable(match direction {
                UndoDirection::Undo => "There is no user request to undo",
                UndoDirection::Redo => "There is no staged undo to redo",
            }));
        };

        let token = confirmation(&snapshot, direction)?;
        if direction == UndoDirection::Undo && !options.conversation_only {
            return Ok(UndoReply::Confirm {
                confirmation: token,
                message: "Workspace snapshots are unavailable. Undo only the conversation?"
                    .to_owned(),
                conversation_only: true,
                files: Vec::new(),
            });
        }
        if options
            .confirmation
            .as_ref()
            .is_some_and(|expected| expected != &token)
        {
            return Ok(unavailable(
                "The restore preview is out of date. Run the command again.",
            ));
        }
        let metadata = serde_json::to_value(State {
            operation: uuid::Uuid::new_v4(),
            boundary,
        })?;
        let old = snapshot.metadata.0.get(WORKSPACE_UNDO_METADATA);
        let changed = if let Some(persistence) =
            self.persistence.as_ref().filter(|item| item.is_persisted())
        {
            persistence.store.compare_and_apply_workspace_undo(
                snapshot.id,
                snapshot.active_leaf,
                old,
                leaf,
                metadata,
            )?
        } else {
            self.read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .compare_and_apply_workspace_undo(snapshot.active_leaf, old, leaf, metadata)?
        };
        ensure!(changed, "The session changed before restore");
        self.refresh_from_active_branch()?;
        self.refresh_request_session_id();
        Ok(UndoReply::Applied {
            rounds,
            files: 0,
            prompt,
        })
    }
}

fn undo_state(snapshot: &SessionSnapshot) -> Option<State> {
    serde_json::from_value(snapshot.metadata.0.get(WORKSPACE_UNDO_METADATA)?.clone()).ok()
}

fn active_boundary(snapshot: &SessionSnapshot) -> Option<Boundary> {
    undo_state(snapshot)?
        .boundary
        .filter(|boundary| boundary.leaf == snapshot.active_leaf)
}

fn user_input(entry: &vanora_session::SessionEntry) -> Option<UndoPrompt> {
    let user = model::user_entry_content(&entry.data)?;
    (!user.rpc_bash && entry.kind == "message").then(|| UndoPrompt {
        text: user.text.unwrap_or_default().to_owned(),
        images: user.images.to_vec(),
    })
}

fn confirmation(snapshot: &SessionSnapshot, direction: UndoDirection) -> Result<String> {
    let state = snapshot.metadata.0.get(WORKSPACE_UNDO_METADATA);
    let encoded = serde_json::to_vec(&(
        snapshot.id,
        snapshot.active_leaf,
        state,
        direction,
        Option::<()>::None,
        BTreeMap::<String, Value>::new(),
    ))?;
    Ok(crate::host_task_files::digest(&encoded))
}

fn unavailable(message: &str) -> UndoReply {
    UndoReply::Unavailable {
        message: message.to_owned(),
    }
}
