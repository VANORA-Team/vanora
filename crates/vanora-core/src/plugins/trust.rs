//! Deterministic plugin package hashing for project trust.

use std::{
    fs,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use super::{PluginError, PluginErrorCode, PluginResult};

/// Compute the canonical package hash described by ADR-026.
///
/// Every regular file below `root` participates, sorted by its UTF-8 relative
/// path. Symlinks and other non-regular entries are rejected.
pub(crate) fn compute_plugin_hash(root: &Path) -> PluginResult<String> {
    let mut files = Vec::new();
    collect_files(root, root, &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));

    let mut hasher = Sha256::new();
    hasher.update((files.len() as u64).to_le_bytes());
    for (relative, path) in files {
        let bytes = fs::read(&path).map_err(|error| {
            PluginError::new(
                PluginErrorCode::Io,
                format!("cannot read {}: {error}", path.display()),
            )
        })?;
        hasher.update((relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("sha256:{hex}"))
}

fn collect_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> PluginResult<()> {
    let entries = fs::read_dir(directory).map_err(|error| {
        PluginError::new(
            PluginErrorCode::Io,
            format!(
                "cannot read plugin directory {}: {error}",
                directory.display()
            ),
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            PluginError::new(
                PluginErrorCode::Io,
                format!("cannot read plugin directory entry: {error}"),
            )
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| {
            PluginError::new(
                PluginErrorCode::Io,
                format!("cannot stat {}: {error}", path.display()),
            )
        })?;
        if file_type.is_symlink() {
            return Err(PluginError::new(
                PluginErrorCode::InvalidManifest,
                format!("plugin contains a symlink: {}", path.display()),
            ));
        }
        if file_type.is_dir() {
            collect_files(root, &path, files)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(PluginError::new(
                PluginErrorCode::InvalidManifest,
                format!("plugin contains a non-regular file: {}", path.display()),
            ));
        }
        let relative = path.strip_prefix(root).map_err(|_| {
            PluginError::new(
                PluginErrorCode::InvalidManifest,
                format!("plugin path escaped its root: {}", path.display()),
            )
        })?;
        let relative = relative.to_str().ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::InvalidManifest,
                format!("plugin path is not valid UTF-8: {}", path.display()),
            )
        })?;
        files.push((relative.to_owned(), path));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn hash_is_deterministic_and_changes_with_content() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::write(root.join("plugin.json"), r#"{"name":"x"}"#).unwrap();
        fs::write(root.join("index.js"), "module.exports = () => {};").unwrap();
        fs::create_dir(root.join("skills")).unwrap();
        fs::write(root.join("skills/a.md"), "a").unwrap();

        let first = compute_plugin_hash(root).expect("hash");
        let second = compute_plugin_hash(root).expect("hash");
        assert_eq!(first, second);
        assert!(first.starts_with("sha256:"));

        fs::write(root.join("skills/a.md"), "b").unwrap();
        let changed = compute_plugin_hash(root).expect("hash");
        assert_ne!(first, changed);
    }

    #[test]
    fn hash_is_independent_of_file_creation_order() {
        let first = tempdir().expect("tempdir");
        let second = tempdir().expect("tempdir");
        for root in [first.path(), second.path()] {
            fs::write(root.join("a.txt"), "a").unwrap();
            fs::write(root.join("b.txt"), "b").unwrap();
        }
        // Recreate `second` in the opposite order to make the intent explicit.
        fs::remove_file(second.path().join("a.txt")).unwrap();
        fs::remove_file(second.path().join("b.txt")).unwrap();
        fs::write(second.path().join("b.txt"), "b").unwrap();
        fs::write(second.path().join("a.txt"), "a").unwrap();

        assert_eq!(
            compute_plugin_hash(first.path()).unwrap(),
            compute_plugin_hash(second.path()).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_rejected() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::write(root.join("index.js"), "").unwrap();
        symlink(root.join("index.js"), root.join("link.js")).unwrap();
        let error = compute_plugin_hash(root).expect_err("symlink must be rejected");
        assert!(error.to_string().contains("symlink"));
    }
}
