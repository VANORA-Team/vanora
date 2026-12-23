//! Deterministic plugin package hashing for project trust.

use std::{
    collections::{BTreeMap, HashMap},
    fmt, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::SystemTime,
};

use crate::protocol::{PluginSignatureStatus, ProjectPluginTrust};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::discovery::project_plugin_hashes_with;
use super::{PluginError, PluginErrorCode, PluginResult};
use crate::runtime::settings::{edit_settings_value_at, read_settings_value_at};

const TRUSTED_PLUGINS: &str = "trustedPlugins";
const TRUSTED_SIGNERS: &str = "trustedPluginSigners";
pub(super) const SIGNATURE_FILE: &str = "plugin.sig";
const SIGNATURE_DOMAIN: &str = "vanora-plugin-signature-v1\n";
const MAX_SIGNATURE_BYTES: u64 = 4096;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PackageSignature {
    signer: String,
    signature: String,
}

fn trusted_signers(settings_path: &Path) -> Result<BTreeMap<String, String>> {
    match read_settings_value_at(settings_path)?.get(TRUSTED_SIGNERS) {
        Some(signers) => serde_json::from_value(signers.clone())
            .context("trustedPluginSigners must map signer names to base64 Ed25519 public keys"),
        None => Ok(BTreeMap::new()),
    }
}

fn signature_payload(mut files: Vec<(String, sha2::digest::Output<Sha256>)>) -> String {
    files.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let mut hasher = Sha256::new();
    hasher.update((files.len() as u64).to_le_bytes());
    for (path, digest) in files {
        hasher.update((path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        hasher.update(digest);
    }
    format!("{SIGNATURE_DOMAIN}{}", format_digest(hasher))
}

fn verify_signature(
    signature: &[u8],
    payload: &str,
    signers: &BTreeMap<String, String>,
) -> PluginSignatureStatus {
    let Ok(PackageSignature { signer, signature }) = serde_json::from_slice(signature) else {
        return PluginSignatureStatus::Invalid;
    };
    let Some(key) = signers.get(&signer) else {
        return PluginSignatureStatus::UnknownSigner { signer };
    };
    match (STANDARD.decode(key), STANDARD.decode(signature)) {
        (Ok(key), Ok(signature))
            if UnparsedPublicKey::new(&ED25519, &key)
                .verify(payload.as_bytes(), &signature)
                .is_ok() =>
        {
            PluginSignatureStatus::Verified { signer }
        }
        _ => PluginSignatureStatus::Invalid,
    }
}

/// Sign the package files and return the signer's base64 Ed25519 public key.
pub fn sign_plugin_package(
    root: &Path,
    files: &[(String, Vec<u8>)],
    signer: &str,
    pkcs8: &[u8],
) -> Result<String> {
    ensure!(!signer.trim().is_empty(), "plugin signer name is required");
    let key = Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8)
        .map_err(|error| anyhow::anyhow!("invalid PKCS#8 Ed25519 private key: {error}"))?;
    let payload = signature_payload(
        files
            .iter()
            .filter(|(path, _)| path != SIGNATURE_FILE)
            .map(|(path, bytes)| (path.clone(), Sha256::digest(bytes)))
            .collect(),
    );
    let signature = PackageSignature {
        signer: signer.to_owned(),
        signature: STANDARD.encode(key.sign(payload.as_bytes())),
    };
    let bytes = serde_json::to_vec_pretty(&signature)?;
    ensure!(
        bytes.len() as u64 <= MAX_SIGNATURE_BYTES,
        "plugin signer name is too long"
    );
    let mut output = tempfile::NamedTempFile::new_in(root)?;
    std::io::Write::write_all(&mut output, &bytes)?;
    crate::file_replace::persist(output, &root.join(SIGNATURE_FILE))?;
    Ok(STANDARD.encode(key.public_key()))
}

pub(super) fn verified_package_digest(
    root: &Path,
    settings: &Path,
) -> PluginResult<Option<String>> {
    match fs::symlink_metadata(root.join(SIGNATURE_FILE)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(PluginError::new(
                PluginErrorCode::Io,
                format!("read plugin signature: {error}"),
            ));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(PluginError::new(
                PluginErrorCode::TrustRequired,
                "plugin.sig must be a regular file",
            ));
        }
        Ok(_) => {}
    }
    let signers = trusted_signers(settings).map_err(|error| {
        PluginError::new(
            PluginErrorCode::TrustRequired,
            format!("read plugin signers: {error}"),
        )
    })?;
    let (digest, signature) = review_package(root, &signers)?;
    if matches!(signature, PluginSignatureStatus::Verified { .. }) {
        Ok(Some(digest.current))
    } else {
        Err(PluginError::new(
            PluginErrorCode::TrustRequired,
            format!(
                "plugin at {} has no verified signature from a trusted signer",
                root.display()
            ),
        ))
    }
}

fn review_package(
    root: &Path,
    signers: &BTreeMap<String, String>,
) -> PluginResult<(PluginDigest, PluginSignatureStatus)> {
    let files = sorted_plugin_files(root)?;
    let Some(signature) = files.iter().find(|file| file.relative == SIGNATURE_FILE) else {
        return Ok((
            plugin_digest(&files, read_plugin_file)?,
            PluginSignatureStatus::Unsigned,
        ));
    };
    if signature.len > MAX_SIGNATURE_BYTES {
        return Ok((
            plugin_digest(&files, read_plugin_file)?,
            PluginSignatureStatus::Invalid,
        ));
    }
    let mut signed_files = Vec::with_capacity(files.len() - 1);
    let mut signature_bytes = None;
    let digest = plugin_digest(&files, |file| {
        let bytes = read_plugin_file(file)?;
        if file.relative == SIGNATURE_FILE {
            signature_bytes = Some(Arc::clone(&bytes));
        } else {
            signed_files.push((file.relative.clone(), Sha256::digest(&bytes)));
        }
        Ok(bytes)
    })?;
    let status = signature_bytes
        .filter(|bytes| bytes.len() as u64 <= MAX_SIGNATURE_BYTES)
        .map_or(PluginSignatureStatus::Invalid, |bytes| {
            verify_signature(&bytes, &signature_payload(signed_files), signers)
        });
    Ok((digest, status))
}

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

#[derive(Debug)]
pub struct NoVerifiedPluginSignatures;

impl fmt::Display for NoVerifiedPluginSignatures {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("No project plugin has a verified signature from a trusted signer")
    }
}

impl std::error::Error for NoVerifiedPluginSignatures {}

pub fn project_plugin_trust(workspace: &Path, settings_path: &Path) -> Result<ProjectPluginTrust> {
    let signers = trusted_signers(settings_path)?;
    let mut plugins = Vec::new();
    let mut signatures = BTreeMap::new();
    let mut digests = BTreeMap::new();
    for (name, (digest, signature)) in
        project_plugin_hashes_with(workspace, |root| review_package(root, &signers))?
    {
        signatures.insert(name.clone(), signature);
        plugins.push((name.clone(), digest.current.clone()));
        digests.insert(name, digest);
    }
    let saved = if plugins.is_empty() {
        BTreeMap::new()
    } else {
        trusted_plugin_hashes(settings_path)?
    };
    let trusted = plugins
        .iter()
        .filter(|(name, _)| {
            saved
                .get(name)
                .zip(digests.get(name))
                .is_some_and(|(saved, digest)| digest.approved_by(saved))
                && matches!(
                    signatures.get(name),
                    Some(PluginSignatureStatus::Unsigned | PluginSignatureStatus::Verified { .. })
                )
        })
        .cloned()
        .collect();
    Ok(ProjectPluginTrust {
        workspace: workspace.to_string_lossy().into_owned(),
        plugins,
        trusted,
        signatures,
    })
}

/// Recheck the review against the actual workspace before saving the decision.
pub fn update_project_plugin_trust(
    workspace: &Path,
    settings_path: &Path,
    reviewed: &[(String, String)],
    trusted: bool,
) -> Result<usize> {
    let authoritative = project_plugin_trust(workspace, settings_path)?;
    if authoritative.plugins != reviewed {
        return Err(ProjectPluginTrustChanged.into());
    }
    if trusted {
        let verified = authoritative
            .plugins
            .into_iter()
            .filter(|(name, _)| {
                matches!(
                    authoritative.signatures.get(name),
                    Some(PluginSignatureStatus::Verified { .. })
                )
            })
            .collect::<Vec<_>>();
        if verified.is_empty() {
            return Err(NoVerifiedPluginSignatures.into());
        }
        merge_trusted_plugins(settings_path, &verified)?;
        return Ok(verified.len());
    }
    let names = authoritative
        .plugins
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    if !names.is_empty() {
        remove_trusted_plugins(settings_path, &names)?;
    }
    Ok(names.len())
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
/// [`compute_plugin_digest_uncached`].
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
pub(crate) fn compute_plugin_digest_uncached(root: &Path) -> PluginResult<PluginDigest> {
    let files = sorted_plugin_files(root)?;
    plugin_digest(&files, read_plugin_file)
}

/// A plugin's package digest, with the digest an older Windows build saved
/// for the same files.
pub(crate) struct PluginDigest {
    /// The digest that trust entries are saved with.
    pub current: String,
    /// Windows builds named files by their platform path, with `\` between
    /// folders, until the digest became the same on every platform. A plugin
    /// with subfolders that the user trusted on such a build has a saved entry
    /// in that encoding. It binds the same file names and bytes, so it keeps
    /// approving the unchanged plugin instead of asking for a second review
    /// after an update; trusting the plugin again saves the current digest.
    /// Other platforms always used `/`, and without subfolders both encodings
    /// give one digest, so this is `None` there.
    legacy: Option<String>,
}

impl PluginDigest {
    /// Whether a saved `trustedPlugins` entry approves exactly these files.
    pub(crate) fn approved_by(&self, saved: &str) -> bool {
        saved == self.current || self.legacy.as_deref() == Some(saved)
    }
}

/// Hash files into their current digest and, on Windows, the legacy one.
///
/// Both come from the same bytes, so a file replaced between two reads cannot
/// pass under one digest and run under the other.
fn plugin_digest(
    files: &[PluginFile],
    mut contents: impl FnMut(&PluginFile) -> PluginResult<Arc<[u8]>>,
) -> PluginResult<PluginDigest> {
    let has_legacy = cfg!(windows) && files.iter().any(|file| file.relative.contains('/'));
    let mut read = Vec::new();
    let current = hash_plugin_files(files, |file| {
        let bytes = contents(file)?;
        if has_legacy {
            read.push((file.relative.replace('/', "\\"), Arc::clone(&bytes)));
        }
        Ok(bytes)
    })?;
    let legacy = has_legacy.then(|| {
        read.sort_by(|left, right| left.0.cmp(&right.0));
        let mut hasher = Sha256::new();
        hasher.update((read.len() as u64).to_le_bytes());
        for (relative, contents) in &read {
            hash_package_file(&mut hasher, relative, contents);
        }
        format_digest(hasher)
    });
    Ok(PluginDigest { current, legacy })
}

/// Hash an installed package in the lockfile's portable archive format.
pub(super) fn stage_installed_package(
    root: &Path,
    destination: Option<&Path>,
) -> PluginResult<String> {
    let files = sorted_plugin_files(root)?;
    let mut remaining = super::MAX_PACKAGE_BYTES;
    hash_plugin_files(&files, |file| {
        let mut bytes = Vec::new();
        fs::File::open(&file.path)
            .and_then(|file| file.take((remaining + 1) as u64).read_to_end(&mut bytes))
            .map_err(|error| {
                PluginError::new(
                    PluginErrorCode::Io,
                    format!("read {}: {error}", file.path.display()),
                )
            })?;
        remaining = remaining.checked_sub(bytes.len()).ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::ResourceLimit,
                "installed plugin exceeds the package size limit",
            )
        })?;
        if let Some(destination) = destination {
            let target = destination.join(&file.relative);
            let save = || -> std::io::Result<()> {
                fs::create_dir_all(target.parent().expect("path inside staging directory"))?;
                fs::File::options()
                    .write(true)
                    .create_new(true)
                    .open(&target)?
                    .write_all(&bytes)
            };
            save().map_err(|error| {
                PluginError::new(
                    PluginErrorCode::Io,
                    format!("stage {}: {error}", file.relative),
                )
            })?;
        }
        Ok(Arc::from(bytes))
    })
}

/// Frontend loader snapshot of the files bound to the package digest.
pub(crate) struct TuiSources {
    pub digest: PluginDigest,
    pub manifest: Option<Arc<[u8]>>,
    pub source: Option<Arc<[u8]>>,
}

pub(crate) fn hash_with_tui_sources(root: &Path, entry: &Path) -> PluginResult<TuiSources> {
    let files = sorted_plugin_files(root)?;
    let mut manifest = None;
    let mut source = None;
    let digest = plugin_digest(&files, |file| {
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
        hash_package_file(&mut hasher, &file.relative, &contents(file)?);
    }
    Ok(format_digest(hasher))
}

fn hash_package_file(hasher: &mut Sha256, relative: &str, contents: &[u8]) {
    hasher.update((relative.len() as u64).to_le_bytes());
    hasher.update(relative.as_bytes());
    hasher.update((contents.len() as u64).to_le_bytes());
    hasher.update(contents);
}

fn format_digest(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("sha256:{hex}")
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
        // Files are named the way a package names them, with `/` between
        // folders, so the digest is the package tree hash on every platform
        // and a Windows path separator cannot make an installed plugin
        // differ from the one the user trusted.
        let relative = relative
            .components()
            .map(|component| component.as_os_str().to_str())
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.join("/"))
            .ok_or_else(|| {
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
            relative,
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
    fn project_review_authenticates_plugin_files_against_a_configured_signer() {
        let workspace = tempdir().unwrap();
        let plugin = workspace.path().join(".vanora/plugins/demo");
        fs::create_dir_all(&plugin).unwrap();
        let manifest = br#"{"apiVersion":2,"id":"demo","version":"0.1.0","runtime":{"kind":"wasm","entry":"plugin.wasm"}}"#;
        fs::write(plugin.join("plugin.json"), manifest).unwrap();
        fs::write(plugin.join("plugin.wasm"), b"component").unwrap();
        let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let public_key = sign_plugin_package(
            &plugin,
            &[
                ("plugin.json".to_owned(), manifest.to_vec()),
                ("plugin.wasm".to_owned(), b"component".to_vec()),
            ],
            "publisher",
            key.as_ref(),
        )
        .unwrap();
        let settings = workspace.path().join("settings.json");
        let first = project_plugin_trust(workspace.path(), &settings).unwrap();
        assert_eq!(
            first.signatures["demo"],
            PluginSignatureStatus::UnknownSigner {
                signer: "publisher".to_owned()
            }
        );
        assert!(
            update_project_plugin_trust(workspace.path(), &settings, &first.plugins, true).is_err()
        );
        fs::write(
            &settings,
            json!({"trustedPluginSigners":{"publisher":public_key}}).to_string(),
        )
        .unwrap();
        let verified = project_plugin_trust(workspace.path(), &settings).unwrap();
        assert_eq!(
            verified.signatures["demo"],
            PluginSignatureStatus::Verified {
                signer: "publisher".to_owned()
            }
        );
        assert_eq!(
            update_project_plugin_trust(workspace.path(), &settings, &verified.plugins, true)
                .unwrap(),
            1
        );
        fs::write(plugin.join("plugin.wasm"), b"unexpected component").unwrap();
        let tampered = project_plugin_trust(workspace.path(), &settings).unwrap();
        assert_eq!(tampered.signatures["demo"], PluginSignatureStatus::Invalid);
        assert!(tampered.trusted.is_empty());
        assert!(
            update_project_plugin_trust(workspace.path(), &settings, &tampered.plugins, true)
                .is_err()
        );
    }

    #[test]
    fn declining_project_plugins_forgets_only_this_projects_names() {
        let workspace = tempdir().unwrap();
        let plugin = workspace.path().join(".vanora/plugins/demo");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(
            plugin.join("plugin.json"),
            br#"{"apiVersion":2,"id":"demo","version":"0.1.0","runtime":{"kind":"wasm","entry":"plugin.wasm"}}"#,
        )
        .unwrap();
        fs::write(plugin.join("plugin.wasm"), b"component").unwrap();
        let settings = workspace.path().join("settings.json");
        fs::write(
            &settings,
            r#"{"theme":"light","trustedPlugins":{"old":"sha256:old","demo":"sha256:stale"}}"#,
        )
        .unwrap();

        let review = project_plugin_trust(workspace.path(), &settings).unwrap();
        update_project_plugin_trust(workspace.path(), &settings, &review.plugins, false).unwrap();

        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(value["theme"], "light");
        assert_eq!(value["trustedPlugins"]["old"], "sha256:old");
        assert!(
            value["trustedPlugins"].get("demo").is_none(),
            "declining removes only the current project's plugin names"
        );
    }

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
