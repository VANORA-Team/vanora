//! Removal of downloaded attachments after their retention period.
//!
//! Adapters write inbound attachments below the spool directory and the bridge
//! hands their paths to the agent. Nothing else deletes them, so the bridge
//! prunes files older than the configured retention.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::im::channel::sdk::INBOUND_JOURNAL_DIRECTORY;
use tokio::task::JoinHandle;

/// How often the spool directory is pruned while the bridge runs.
pub const PRUNE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Delete files below `root` last modified more than `max_age` before `now`.
///
/// Symbolic links are removed like files and never followed. Errors on single
/// entries are skipped so one unreadable file does not stop the sweep.
/// Returns the number of removed files.
pub fn prune(root: &Path, max_age: Duration, now: SystemTime) -> usize {
    let Some(cutoff) = now.checked_sub(max_age) else {
        return 0;
    };
    let mut removed = 0;
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_name() == INBOUND_JOURNAL_DIRECTORY {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                directories.push(path);
                continue;
            }
            let expired = metadata
                .modified()
                .map(|modified| modified < cutoff)
                .unwrap_or(false);
            if expired && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Prune `root` now and then every [`PRUNE_INTERVAL`].
pub fn spawn_pruner(root: PathBuf, max_age: Duration) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let directory = root.clone();
            let removed =
                tokio::task::spawn_blocking(move || prune(&directory, max_age, SystemTime::now()))
                    .await
                    .unwrap_or_default();
            if removed > 0 {
                eprintln!("vanora im: removed {removed} expired attachment(s) from the spool");
            }
            tokio::time::sleep(PRUNE_INTERVAL).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_older_than_the_retention_are_removed() {
        let directory = tempfile::tempdir().expect("spool");
        let nested = directory.path().join("telegram");
        fs::create_dir_all(&nested).expect("channel spool");
        let old = nested.join("old.jpg");
        let fresh = nested.join("fresh.jpg");
        fs::write(&old, b"old").expect("old file");
        fs::write(&fresh, b"fresh").expect("fresh file");
        let now = SystemTime::now();
        fs::File::options()
            .write(true)
            .open(&old)
            .expect("open old file")
            .set_modified(now - Duration::from_secs(10 * 24 * 60 * 60))
            .expect("age the old file");

        let removed = prune(directory.path(), Duration::from_secs(7 * 24 * 60 * 60), now);

        assert_eq!(removed, 1);
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(nested.exists(), "directories are kept");
    }

    #[test]
    fn attachment_retention_does_not_remove_the_inbound_journal() {
        let root = tempfile::tempdir().expect("spool");
        let journal = root.path().join("telegram").join(INBOUND_JOURNAL_DIRECTORY);
        fs::create_dir_all(&journal).expect("journal directory");
        let pending = journal.join("events.sqlite");
        fs::write(&pending, b"pending").expect("journal");
        let future = SystemTime::now() + Duration::from_secs(100);
        assert_eq!(prune(root.path(), Duration::ZERO, future), 0);
        assert!(pending.is_file());
    }

    #[test]
    fn a_missing_spool_is_not_an_error() {
        let directory = tempfile::tempdir().expect("parent");
        let missing = directory.path().join("missing");
        assert_eq!(prune(&missing, Duration::ZERO, SystemTime::now()), 0);
    }
}
