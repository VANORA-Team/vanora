//! An exclusive lease over a database lock file.

use std::fs::File;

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
