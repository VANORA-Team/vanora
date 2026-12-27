//! Discover old per-project history and adopt selected sessions into the Core store.

use std::{fs, io::ErrorKind};

use super::*;

impl SessionManager {
    pub(super) fn legacy_workspace_summaries(
        &self,
        workspace: &Path,
        grants: &SessionGrantStore,
    ) -> Result<Vec<SessionListItem>> {
        let Some(store) = self.legacy_store(workspace) else {
            return Ok(Vec::new());
        };
        let ids = match store.list_session_ids() {
            Ok(ids) => ids,
            Err(error) => {
                eprintln!("vanora: could not list old workspace history: {error:#}");
                return Ok(Vec::new());
            }
        };
        let mut summaries = Vec::new();
        for id in ids {
            if let Some(summary) = legacy_summary(&store, id, workspace)
                && self.can_recover_legacy_session(id, grants)?
            {
                summaries.push(session_list_item(summary, None));
            }
        }
        if !self.legacy_workspace_is_trusted(workspace) {
            summaries.clear();
        }
        Ok(summaries)
    }

    pub(super) fn find_legacy_session(
        &self,
        id: SessionId,
        grants: &SessionGrantStore,
    ) -> Result<Option<(PathBuf, SessionStore)>> {
        if !self.can_recover_legacy_session(id, grants)? {
            return Ok(None);
        }
        for decision in self.workspace_trust_store().list()? {
            if decision.allows_project_resources()
                && let Some(store) = self.legacy_store(&decision.workspace)
                && legacy_summary(&store, id, &decision.workspace).is_some()
                && self.legacy_workspace_is_trusted(&decision.workspace)
            {
                return Ok(Some((decision.workspace, store)));
            }
        }
        Ok(None)
    }

    pub(super) fn recover_legacy_session(
        &self,
        id: SessionId,
        grants: &SessionGrantStore,
    ) -> std::result::Result<
        Arc<crate::runtime::storage::transcript::index::IndexedSession>,
        SessionAccessError,
    > {
        let (workspace, store) = self
            .find_legacy_session(id, grants)
            .map_err(SessionAccessError::Failed)?
            .ok_or(SessionAccessError::NotFound(id))?;
        let import = store.load_for_import(id)?;
        if !self.legacy_workspace_is_trusted(&workspace)
            || !recorded_in_workspace(import.cwd(), &workspace)
        {
            return Err(SessionAccessError::NotFound(id));
        }
        // The attachment and workspace gates are held by the caller. A recovery
        // must pass the same identity checks as an explicit session import.
        match self.persist_session_import(import, grants, false) {
            Ok(_) | Err(SessionImportError::AlreadyExists(_)) => {
                self.store.load_index(id).map_err(SessionAccessError::from)
            }
            Err(SessionImportError::Archived(_)) => Err(SessionAccessError::Archived(id)),
            Err(SessionImportError::Retired(_)) => Err(SessionAccessError::NotFound(id)),
            Err(SessionImportError::Invalid(error)) => Err(error.into()),
            Err(SessionImportError::Failed(error)) => Err(SessionAccessError::Failed(error)),
        }
    }

    fn legacy_store(&self, workspace: &Path) -> Option<SessionStore> {
        if !self.legacy_workspace_is_trusted(workspace) {
            return None;
        }
        let store = match VanoraSettings::project_session_store(workspace) {
            Ok(store) => store?,
            Err(error) => {
                eprintln!("vanora: could not read old workspace history settings: {error:#}");
                return None;
            }
        };
        // An obsolete setting may point at the managed store itself. Its
        // records already participate in ordinary workspace filtering.
        (!same_workspace(store.sessions_dir(), self.store.sessions_dir())).then_some(store)
    }

    fn legacy_workspace_is_trusted(&self, workspace: &Path) -> bool {
        self.workspace_trust_store()
            .status(workspace)
            .is_ok_and(|decision| {
                decision.workspace == workspace && decision.allows_project_resources()
            })
    }

    fn can_recover_legacy_session(
        &self,
        id: SessionId,
        grants: &SessionGrantStore,
    ) -> Result<bool> {
        match fs::symlink_metadata(self.store.session_path(id)) {
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("check saved session destination"),
        }
        match self.check_session_import_slot(id, grants) {
            Ok(()) => Ok(true),
            Err(
                SessionImportError::AlreadyExists(_)
                | SessionImportError::Archived(_)
                | SessionImportError::Retired(_),
            ) => Ok(false),
            Err(SessionImportError::Failed(error)) => Err(error),
            Err(SessionImportError::Invalid(error)) => Err(error.into()),
        }
    }
}

fn legacy_summary(
    store: &SessionStore,
    id: SessionId,
    workspace: &Path,
) -> Option<crate::runtime::SessionSummary> {
    if !fs::symlink_metadata(store.session_path(id)).is_ok_and(|metadata| metadata.is_file()) {
        return None;
    }
    let metadata = store.scan_session_metadata(id)?;
    if !recorded_in_workspace(metadata.cwd(), workspace) {
        return None;
    }
    let summary = store.session_summary(id).ok()?;
    recorded_in_workspace(summary.cwd.as_deref().map(Path::new), workspace).then_some(summary)
}

fn recorded_in_workspace(cwd: Option<&Path>, workspace: &Path) -> bool {
    cwd.is_some_and(|cwd| cwd.is_absolute() && same_workspace(cwd, workspace))
}
