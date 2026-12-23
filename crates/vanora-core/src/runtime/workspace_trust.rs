//! Workspace trust decisions belong to the Core that opens the directory.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::storage::state;

/// The working directory as resolved by its Core and its last saved decision.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTrust {
    pub workspace: PathBuf,
    /// `None` means the directory has not been reviewed.
    pub trusted: Option<bool>,
}

impl WorkspaceTrust {
    pub fn allows_project_resources(&self) -> bool {
        self.trusted == Some(true)
    }
}

/// User-owned trust decisions, shared by local frontends running as this user.
#[derive(Clone, Debug)]
pub struct WorkspaceTrustStore {
    config_dir: PathBuf,
}

impl WorkspaceTrustStore {
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
        }
    }

    pub fn status(&self, workspace: &Path) -> Result<WorkspaceTrust> {
        let workspace = resolve_workspace(workspace)?;
        let trusted = match state::open_existing(&state::path(&self.config_dir))? {
            Some(connection) => connection
                .query_row(
                    "SELECT trusted FROM workspace_trust WHERE workspace = ?1",
                    [workspace.to_str().context("workspace path is not UTF-8")?],
                    |row| row.get(0),
                )
                .optional()?,
            None => None,
        };
        Ok(WorkspaceTrust { workspace, trusted })
    }

    pub fn set(&self, workspace: &Path, trusted: bool) -> Result<WorkspaceTrust> {
        let workspace = resolve_workspace(workspace)?;
        self.save(workspace, trusted)
    }

    /// A directory shown in a review may have been replaced by a symlink before
    /// confirmation. Never apply that decision to a different workspace.
    pub fn set_reviewed(&self, workspace: &Path, trusted: bool) -> Result<WorkspaceTrust> {
        let resolved = resolve_workspace(workspace)?;
        ensure!(resolved == workspace, "workspace changed since review");
        self.save(resolved, trusted)
    }

    fn save(&self, workspace: PathBuf, trusted: bool) -> Result<WorkspaceTrust> {
        let key = workspace.to_str().context("workspace path is not UTF-8")?;
        state::open(&state::path(&self.config_dir))?.execute(
            "INSERT INTO workspace_trust (workspace, trusted) VALUES (?1, ?2)
             ON CONFLICT(workspace) DO UPDATE SET trusted = excluded.trusted",
            params![key, trusted],
        )?;
        Ok(WorkspaceTrust {
            workspace,
            trusted: Some(trusted),
        })
    }

    /// Use the stored key verbatim so a moved or deleted directory can still
    /// be forgotten without following a replacement link to another entry.
    pub fn forget(&self, workspace: &Path) -> Result<()> {
        if let Some(connection) = state::open_existing(&state::path(&self.config_dir))? {
            connection.execute(
                "DELETE FROM workspace_trust WHERE workspace = ?1",
                [workspace.to_str().context("workspace path is not UTF-8")?],
            )?;
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<WorkspaceTrust>> {
        let Some(connection) = state::open_existing(&state::path(&self.config_dir))? else {
            return Ok(Vec::new());
        };
        let mut query = connection
            .prepare("SELECT workspace, trusted FROM workspace_trust ORDER BY workspace")?;
        let rows = query.query_map([], |row| {
            Ok(WorkspaceTrust {
                workspace: PathBuf::from(row.get::<_, String>(0)?),
                trusted: Some(row.get(1)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

pub fn resolve_workspace(workspace: &Path) -> Result<PathBuf> {
    let resolved = dunce::canonicalize(workspace)
        .with_context(|| format!("resolve workspace directory {}", workspace.display()))?;
    ensure!(
        resolved.is_dir(),
        "workspace path {} is not a directory",
        resolved.display()
    );
    Ok(resolved)
}

/// Whether `path` spells the directory it `resolved` to, rather than a link
/// that leads there.
///
/// Windows opens one directory under many spellings, and clients send some that
/// [`resolve_workspace`] never returns: the desktop keeps the folder of a
/// project in lower case with `/`, and a session records its own with the
/// `\\?\` prefix.
pub(crate) fn spells_resolved_workspace(path: &Path, resolved: &Path) -> bool {
    if !cfg!(windows) {
        return path == resolved;
    }
    let comparable = |path: &Path| {
        let path = dunce::simplified(path).to_string_lossy().to_lowercase();
        // A resolved network share keeps its prefix.
        match path.strip_prefix(r"\\?\unc\") {
            Some(share) => PathBuf::from(format!(r"\\{share}")),
            None => PathBuf::from(path),
        }
    };
    comparable(path) == comparable(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn decisions_persist_per_directory_and_can_be_revoked() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("user");
        let workspace = temp.path().join("project");
        let checkout = workspace.join(".vanora/host-tasks/task/checkout");
        fs::create_dir_all(&checkout)?;
        let trust = WorkspaceTrustStore::new(&config);
        assert_eq!(trust.status(&workspace)?.trusted, None);
        trust.set(&workspace.join("."), true)?;

        let restored = WorkspaceTrustStore::new(config);
        assert!(restored.status(&workspace)?.allows_project_resources());
        assert_eq!(restored.status(&checkout)?.trusted, None);
        assert_eq!(restored.list()?.len(), 1);
        restored.set(&workspace, false)?;
        assert_eq!(trust.status(&workspace)?.trusted, Some(false));
        assert!(!trust.status(&workspace)?.allows_project_resources());
        fs::remove_dir_all(&workspace)?;
        restored.forget(&workspace)?;
        assert!(trust.list()?.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_path_uses_the_actual_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("project");
        let other = temp.path().join("other");
        let link = temp.path().join("link");
        fs::create_dir(&workspace)?;
        fs::create_dir(&other)?;
        std::os::unix::fs::symlink(&workspace, &link)?;
        let trust = WorkspaceTrustStore::new(temp.path().join("user"));
        trust.set(&link, true)?;
        assert!(trust.status(&workspace)?.allows_project_resources());
        fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&other, &link)?;
        assert_eq!(trust.status(&link)?.trusted, None);
        let reviewed = trust.status(&workspace)?.workspace;
        fs::remove_dir(&workspace)?;
        std::os::unix::fs::symlink(&other, &workspace)?;
        assert!(trust.set_reviewed(&reviewed, true).is_err());
        assert_eq!(trust.status(&other)?.trusted, None);
        trust.set(&other, false)?;
        trust.forget(&reviewed)?;
        assert_eq!(trust.list()?, [trust.status(&other)?]);
        Ok(())
    }
}
