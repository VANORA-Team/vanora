//! Workspace trust decisions belong to the Core that opens the directory.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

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
        let trusted = self.read()?.get(&workspace).copied();
        Ok(WorkspaceTrust { workspace, trusted })
    }

    pub fn set(&self, workspace: &Path, trusted: bool) -> Result<WorkspaceTrust> {
        let workspace = resolve_workspace(workspace)?;
        fs::create_dir_all(&self.config_dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.config_dir.join("workspace-trust.lock"))?;
        lock.lock()?;
        let mut decisions = self.read()?;
        decisions.insert(workspace.clone(), trusted);
        let mut staged = tempfile::NamedTempFile::new_in(&self.config_dir)?;
        serde_json::to_writer_pretty(&mut staged, &decisions)?;
        staged.write_all(b"\n")?;
        staged.as_file().sync_all()?;
        staged
            .persist(self.path())
            .context("save workspace trust")?;
        Ok(WorkspaceTrust {
            workspace,
            trusted: Some(trusted),
        })
    }

    pub fn list(&self) -> Result<Vec<WorkspaceTrust>> {
        Ok(self
            .read()?
            .into_iter()
            .map(|(workspace, trusted)| WorkspaceTrust {
                workspace,
                trusted: Some(trusted),
            })
            .collect())
    }

    fn path(&self) -> PathBuf {
        self.config_dir.join("workspace-trust.json")
    }

    fn read(&self) -> Result<BTreeMap<PathBuf, bool>> {
        let path = self.path();
        match fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw)
                .with_context(|| format!("read workspace trust from {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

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
        Ok(())
    }
}
