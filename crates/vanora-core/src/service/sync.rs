//! Locks shared by server databases and workers.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::runtime::storage::lock::DatabaseLock;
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

/// A lease for Core startup recovery, independent of ordinary SQLite clients.
#[derive(Clone)]
pub(crate) struct CoreDatabase {
    path: PathBuf,
    _owner: Arc<DatabaseLock>,
}

impl CoreDatabase {
    pub(crate) fn acquire(path: &Path) -> Result<Self> {
        if let Some(directory) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(directory)?;
        }
        let lock_path = crate::runtime::storage::state::lock_path(path);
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

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}
