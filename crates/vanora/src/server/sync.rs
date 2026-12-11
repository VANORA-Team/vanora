//! Locks shared by server databases and workers.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use anyhow::{Context, Result};

pub(crate) fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn mutex_lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Declare this field after its database connection so the connection closes first.
pub(crate) struct DatabaseLock(File);

impl DatabaseLock {
    pub(crate) fn try_acquire(file: File) -> std::io::Result<Self> {
        fs2::FileExt::try_lock_exclusive(&file)?;
        Ok(Self(file))
    }
}

impl Drop for DatabaseLock {
    fn drop(&mut self) {
        // Concurrent child processes may retain this file description until exec.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// A lease for Core startup recovery, independent of ordinary SQLite clients.
#[derive(Clone)]
pub(super) struct CoreDatabase {
    path: PathBuf,
    _owner: Arc<DatabaseLock>,
}

impl CoreDatabase {
    pub(super) fn acquire(path: &Path) -> Result<Self> {
        if let Some(directory) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(directory)?;
        }
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)
            .with_context(|| format!("open the Core state lock for {}", path.display()))?;
        let owner = DatabaseLock::try_acquire(file)
            .with_context(|| format!("another Core owns {}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            _owner: Arc::new(owner),
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(all(test, unix))]
#[test]
fn a_database_can_reopen_while_a_child_still_holds_its_descriptor() -> std::io::Result<()> {
    let path = tempfile::NamedTempFile::new()?;
    let lock = DatabaseLock::try_acquire(path.reopen()?)?;
    let _inherited = lock.0.try_clone()?;
    assert!(DatabaseLock::try_acquire(path.reopen()?).is_err());
    drop(lock);
    DatabaseLock::try_acquire(path.reopen()?)?;
    Ok(())
}
