//! Worktree checkpoints captured around each agent step.

use crate::{
    AgentSession, CancellationToken, SessionId, SessionSnapshot,
    persistence::{Persistence, append_session_entry},
    undo_snapshot::{Capture, WorkspaceSnapshots},
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    sync::{Arc, Mutex},
};

const STEP_KIND: &str = "workspace_checkpoint";
type ReadSnapshot = Arc<Mutex<SessionSnapshot>>;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Step {
    session: SessionId,
    workspace: String,
    before: Option<Capture>,
    after: Option<Capture>,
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
}
