//! Deterministic plugin package hashing for project trust.

use std::{
    collections::{BTreeMap, HashMap},
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::SystemTime,
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vanora_protocol::ProjectPluginTrust;

use super::discovery::project_plugin_hashes_uncached;
use super::{PluginError, PluginErrorCode, PluginResult};
use crate::settings::{edit_settings_value_at, read_settings_value_at};

const TRUSTED_PLUGINS: &str = "trustedPlugins";

pub fn trusted_plugin_hashes(path: &Path) -> Result<BTreeMap<String, String>> {
    let settings = read_settings_value_at(path)?;
    match settings.get(TRUSTED_PLUGINS) {
        None => Ok(BTreeMap::new()),
        Some(trusted) => serde_json::from_value(trusted.clone())
            .context("Vanora trustedPlugins setting must map plugin names to hashes"),
    }
}

/// Save explicitly approved hashes while preserving unrelated entries.
pub fn merge_trusted_plugins(path: &Path, plugins: &[(String, String)]) -> Result<()> {
    edit_settings_value_at(path, TRUSTED_PLUGINS, |trusted| {
        let trusted = trusted
            .get_or_insert_with(|| json!({}))
            .as_object_mut()
            .context("Vanora trustedPlugins setting must contain a JSON object")?;
        for (name, hash) in plugins {
            trusted.insert(name.clone(), Value::String(hash.clone()));
        }
        Ok(())
    })
}

pub fn remove_trusted_plugins(path: &Path, names: &[String]) -> Result<()> {
    edit_settings_value_at(path, TRUSTED_PLUGINS, |trusted| {
        if let Some(trusted) = trusted {
            let trusted = trusted
                .as_object_mut()
                .context("Vanora trustedPlugins setting must contain a JSON object")?;
            for name in names {
                trusted.remove(name);
            }
        }
        Ok(())
    })
}

#[derive(Debug)]
pub struct ProjectPluginTrustChanged;

impl fmt::Display for ProjectPluginTrustChanged {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Project plugins changed. Open /trust to review them again")
    }
}

impl std::error::Error for ProjectPluginTrustChanged {}

pub fn project_plugin_trust(workspace: &Path, settings_path: &Path) -> Result<ProjectPluginTrust> {
    let plugins = project_plugin_hashes_uncached(workspace).context("hash project plugins")?;
    let saved = if plugins.is_empty() {
        BTreeMap::new()
    } else {
        trusted_plugin_hashes(settings_path)?
    };
    let trusted = plugins
        .iter()
        .filter(|(name, hash)| saved.get(name) == Some(hash))
        .cloned()
        .collect();
    Ok(ProjectPluginTrust {
        workspace: workspace.to_string_lossy().into_owned(),
        plugins,
        trusted,
    })
}

/// Recheck the review against the actual workspace before saving the decision.
pub fn update_project_plugin_trust(
    workspace: &Path,
    settings_path: &Path,
    reviewed: &[(String, String)],
    trusted: bool,
) -> Result<usize> {
    let authoritative = project_plugin_hashes_uncached(workspace)?;
    if authoritative != reviewed {
        return Err(ProjectPluginTrustChanged.into());
    }
    if !authoritative.is_empty() {
        if trusted {
            merge_trusted_plugins(settings_path, &authoritative)?;
        } else {
            let names = authoritative
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            remove_trusted_plugins(settings_path, &names)?;
        }
    }
    Ok(authoritative.len())
}

/// One regular file's identity inside a plugin tree.
#[derive(Clone, Eq, Hash, PartialEq)]
struct PluginFileSignature {
    relative: String,
    len: u64,
    modified: Option<SystemTime>,
}

/// Everything the package digest depends on: the root plus each file's
/// relative path, size, and modification time.
#[derive(Clone, Eq, Hash, PartialEq)]
struct PluginTreeSignature {
    root: PathBuf,
    files: Vec<PluginFileSignature>,
}

struct PluginFile {
    relative: String,
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

struct CachedPluginFile {
    len: u64,
    modified: Option<SystemTime>,
    contents: Arc<[u8]>,
}

#[derive(Default)]
struct PluginFileCache {
    files: HashMap<PathBuf, CachedPluginFile>,
    bytes: usize,
}

/// Keep long-lived processes that hash changing plugin trees bounded.
const MAX_CACHED_PLUGIN_TREES: usize = 64;
const MAX_CACHED_PLUGIN_FILES: usize = 4_096;
const MAX_CACHED_PLUGIN_FILE_BYTES: usize = 32 * 1024 * 1024;

/// Plugin digests keyed by the stat identity of every file in the tree.
///
/// A hit means the tree was not modified since it was last hashed, so callers
/// only pay for the directory walk and file stats.
fn plugin_digest_cache() -> &'static Mutex<HashMap<PluginTreeSignature, String>> {
    static CACHE: OnceLock<Mutex<HashMap<PluginTreeSignature, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// File contents keyed by path and validated by size and modification time.
///
/// Content is cached rather than a per-file SHA-256 digest because the package
/// digest hashes the raw bytes; substituting a file digest would change the
/// resulting package hash.
fn plugin_file_cache() -> &'static Mutex<PluginFileCache> {
    static CACHE: OnceLock<Mutex<PluginFileCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PluginFileCache::default()))
}

fn file_stamp_matches(path: &Path, len: u64, modified: Option<SystemTime>) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.len() == len && metadata.modified().ok() == modified)
}

/// Compute the canonical package hash described by ADR-026.
///
/// Every regular file below `root` participates, sorted by its UTF-8 relative
/// path. Symlinks and other non-regular entries are rejected.
///
/// Repeated calls for a tree with the same file paths, sizes, and modification
/// times reuse the digest and only walk and stat its files. The cache answers
/// "unchanged since it was hashed" from filesystem metadata; it cannot prove
/// the bytes are unchanged, so trust decisions use
/// [`compute_plugin_hash_uncached`].
pub(crate) fn compute_plugin_hash(root: &Path) -> PluginResult<String> {
    let files = sorted_plugin_files(root)?;

    let signature = PluginTreeSignature {
        root: root.to_path_buf(),
        files: files
            .iter()
            .map(|file| PluginFileSignature {
                relative: file.relative.clone(),
                len: file.len,
                modified: file.modified,
            })
            .collect(),
    };
    // Without a modification time a file cannot be invalidated, so never cache
    // a tree whose stamp is incomplete.
    let cacheable = files.iter().all(|file| file.modified.is_some());
    if cacheable {
        let cached = plugin_digest_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&signature)
            .cloned();
        if let Some(digest) = cached {
            return Ok(digest);
        }
    }

    let digest = hash_plugin_files(&files, plugin_file_contents)?;
    if cacheable {
        let mut cache = plugin_digest_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= MAX_CACHED_PLUGIN_TREES {
            cache.clear();
        }
        cache.insert(signature, digest.clone());
    }
    Ok(digest)
}

/// Compute the package digest without consulting or populating either cache.
///
/// Trust decisions use this path: a cached digest only proves the tree looked
/// unchanged by size and modification time, not that its bytes are the ones the
/// runtime is about to load.
pub(crate) fn compute_plugin_hash_uncached(root: &Path) -> PluginResult<String> {
    let files = sorted_plugin_files(root)?;
    hash_plugin_files(&files, read_plugin_file)
}

/// Frontend loader snapshot of the files bound to the package digest.
pub(crate) struct TuiSources {
    pub digest: String,
    pub manifest: Option<Arc<[u8]>>,
    pub source: Option<Arc<[u8]>>,
}

pub(crate) fn hash_with_tui_sources(root: &Path, entry: &Path) -> PluginResult<TuiSources> {
    let files = sorted_plugin_files(root)?;
    let mut manifest = None;
    let mut source = None;
    let digest = hash_plugin_files(&files, |file| {
        let bytes = read_plugin_file(file)?;
        let relative = Path::new(&file.relative);
        if relative == Path::new("plugin.json") {
            manifest = Some(Arc::clone(&bytes));
        }
        if relative == entry {
            source = Some(Arc::clone(&bytes));
        }
        Ok(bytes)
    })?;
    Ok(TuiSources {
        digest,
        manifest,
        source,
    })
}

fn sorted_plugin_files(root: &Path) -> PluginResult<Vec<PluginFile>> {
    let mut files = Vec::new();
    collect_files(root, root, &mut files)?;
    files.sort_by(|left, right| left.relative.cmp(&right.relative));
    Ok(files)
}

fn hash_plugin_files(
    files: &[PluginFile],
    mut contents: impl FnMut(&PluginFile) -> PluginResult<Arc<[u8]>>,
) -> PluginResult<String> {
    let mut hasher = Sha256::new();
    hasher.update((files.len() as u64).to_le_bytes());
    for file in files {
        let contents = contents(file)?;
        hasher.update((file.relative.len() as u64).to_le_bytes());
        hasher.update(file.relative.as_bytes());
        hasher.update((contents.len() as u64).to_le_bytes());
        hasher.update(&contents);
    }
    let digest = hasher.finalize();
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("sha256:{hex}"))
}

fn read_plugin_file(file: &PluginFile) -> PluginResult<Arc<[u8]>> {
    let bytes = fs::read(&file.path).map_err(|error| {
        PluginError::new(
            PluginErrorCode::Io,
            format!("cannot read {}: {error}", file.path.display()),
        )
    })?;
    Ok(Arc::from(bytes))
}

fn plugin_file_contents(file: &PluginFile) -> PluginResult<Arc<[u8]>> {
    if file.modified.is_some() {
        let cached = {
            let cache = plugin_file_cache()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache
                .files
                .get(&file.path)
                .filter(|cached| cached.len == file.len && cached.modified == file.modified)
                .map(|cached| Arc::clone(&cached.contents))
        };
        if let Some(contents) = cached {
            return Ok(contents);
        }
    }

    let contents = read_plugin_file(file)?;

    // Store only when the file still matches the stamp this hash was built
    // from; otherwise a read raced a write and the entry would be stale. A
    // single file larger than the whole budget is never cached.
    if file.modified.is_none()
        || contents.len() > MAX_CACHED_PLUGIN_FILE_BYTES
        || !file_stamp_matches(&file.path, file.len, file.modified)
    {
        return Ok(contents);
    }
    let entry = CachedPluginFile {
        len: file.len,
        modified: file.modified,
        contents: Arc::clone(&contents),
    };
    let mut cache = plugin_file_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.files.len() >= MAX_CACHED_PLUGIN_FILES
        || cache.bytes.saturating_add(contents.len()) > MAX_CACHED_PLUGIN_FILE_BYTES
    {
        cache.files.clear();
        cache.bytes = 0;
    }
    if let Some(previous) = cache.files.insert(file.path.clone(), entry) {
        cache.bytes = cache.bytes.saturating_sub(previous.contents.len());
    }
    cache.bytes += contents.len();
    Ok(contents)
}

fn collect_files(root: &Path, directory: &Path, files: &mut Vec<PluginFile>) -> PluginResult<()> {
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
        let metadata = entry.metadata().map_err(|error| {
            PluginError::new(
                PluginErrorCode::Io,
                format!("cannot stat {}: {error}", path.display()),
            )
        })?;
        files.push(PluginFile {
            relative: relative.to_owned(),
            path,
            len: metadata.len(),
            modified: metadata.modified().ok(),
        });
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
        fs::write(root.join("plugin.json"), r#"{"id":"x"}"#).unwrap();
        fs::write(root.join("plugin.wasm"), b"\0asm\x01\0\0\0").unwrap();
        fs::create_dir(root.join("skills")).unwrap();
        fs::write(root.join("skills/a.md"), "a").unwrap();

        let first = compute_plugin_hash(root).expect("hash");
        let second = compute_plugin_hash(root).expect("hash");
        assert_eq!(first, second);
        assert!(first.starts_with("sha256:"));

        // Change the length as well as the bytes so invalidation does not
        // depend on the filesystem's mtime granularity.
        fs::write(root.join("skills/a.md"), "changed").unwrap();
        let changed = compute_plugin_hash(root).expect("hash");
        assert_ne!(first, changed);
    }

    #[test]
    fn hash_matches_the_adr_026_golden_value() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::write(root.join("b.txt"), "b").unwrap();
        assert_eq!(
            compute_plugin_hash(root).unwrap(),
            "sha256:318b98701cd67b1d9f8765fb92ff023c1c9807ab01c361578e98f570626a43a7"
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_stamp_matches_rejects_a_raced_write() {
        use std::time::Duration;

        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("plugin.wasm");
        fs::write(&path, "first").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let len = metadata.len();
        let modified = metadata.modified().unwrap();
        assert!(file_stamp_matches(&path, len, Some(modified)));

        // A write between the key stamp and the post-read stat must fail the
        // guard when either the size or the mtime diverges.
        fs::write(&path, "other").unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(modified + Duration::from_secs(1))
            .unwrap();
        assert!(!file_stamp_matches(&path, len, Some(modified)));

        fs::write(&path, "longer").unwrap();
        file.set_modified(modified).unwrap();
        assert!(!file_stamp_matches(&path, len, Some(modified)));
    }

    #[cfg(unix)]
    #[test]
    fn cache_reuses_the_digest_until_size_or_mtime_changes() {
        use std::time::Duration;

        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        let path = root.join("plugin.wasm");
        fs::write(&path, "first").unwrap();
        let first = compute_plugin_hash(root).unwrap();
        let original = fs::metadata(&path).unwrap().modified().unwrap();

        // Same length and the same mtime: both caches must reuse their values.
        fs::write(&path, "other").unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(original).unwrap();
        assert_eq!(compute_plugin_hash(root).unwrap(), first);

        file.set_modified(original + Duration::from_secs(1))
            .unwrap();
        assert_ne!(compute_plugin_hash(root).unwrap(), first);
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
        fs::write(root.join("plugin.wasm"), b"").unwrap();
        symlink(root.join("plugin.wasm"), root.join("link.wasm")).unwrap();
        let error = compute_plugin_hash(root).expect_err("symlink must be rejected");
        assert!(error.to_string().contains("symlink"));
    }
}
