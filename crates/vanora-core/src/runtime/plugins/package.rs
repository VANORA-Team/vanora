//! Plugin package management shared by the Core HTTP API and local tooling.
//!
//! Packages are installed into the user-global plugin directory or a
//! workspace's `.vanora/plugins` directory from a local `.vpkg`/directory,
//! an HTTPS URL, or a GitHub release source. Every installation records its
//! package digest and approved permissions in `plugins.lock`; changing a
//! plugin's permissions requires explicit approval. Project plugins also need
//! a trusted digest in the user's `settings.json`.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write as _,
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    LockedPluginEntry, MAX_PACKAGE_BYTES, PluginError, PluginErrorCode, PluginManifest,
    PluginResources, PluginRuntime, PluginUnitSummary, merge_trusted_plugins, read_plugins_lock,
    remove_trusted_plugins, validate_package_id, validate_package_path, write_plugins_lock,
};

/// Magic header prefix identifying a v1 `.vpkg` plugin archive.
pub const VPKG_MAGIC: &[u8; 5] = b"VPKG\x01";

/// The only executable backend a packaged plugin may declare.
const WASM_RUNTIME_KIND: &str = "wasm";

/// Installation scope for a plugin package.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginScope {
    /// `<user_config_dir>/plugins` and `<user_config_dir>/plugins.lock`.
    #[default]
    Global,
    /// `<workspace>/.vanora/plugins` and `<workspace>/.vanora/plugins.lock`.
    Project,
}

impl PluginScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }
}

/// Structured errors produced by plugin package operations.
#[derive(Debug, thiserror::Error)]
pub enum PluginPackageError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    InvalidPluginId(String),
    #[error("{0}")]
    InvalidWorkspace(String),
    #[error("{0}")]
    InvalidManifest(String),
    #[error("{0}")]
    InvalidPackage(String),
    #[error("{0}")]
    UnsupportedSource(String),
    #[error("{0}")]
    SourceNotFound(String),
    #[error("{0}")]
    PluginNotFound(String),
    #[error(
        "plugin {plugin_id:?} requested changed permissions; approve permission changes to continue"
    )]
    PermissionApprovalRequired {
        plugin_id: String,
        permissions: Value,
    },
    #[error("{0}")]
    ResourceLimit(String),
    #[error("{0}")]
    FetchFailed(String),
    #[error("{0}")]
    TrustFailed(String),
    #[error("{0}")]
    Io(String),
}

/// Result of installing or updating one plugin package.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPlugin {
    pub id: String,
    pub version: String,
    pub source: String,
    pub scope: PluginScope,
    pub root: PathBuf,
    pub sha256: String,
    pub approved_permissions_hash: String,
    pub enabled: bool,
}

/// Result of removing one plugin package.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovedPlugin {
    pub id: String,
    pub removed: bool,
    pub scope: PluginScope,
}

/// Result of trusting one project plugin's current package digest.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedProjectPlugin {
    pub id: String,
    pub sha256: String,
    pub trusted: bool,
    pub workspace: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VpkgHeader {
    format_version: u32,
    id: String,
    version: String,
    files: Vec<VpkgFileMeta>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VpkgFileMeta {
    path: String,
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug)]
struct UnpackedVpkg {
    header: VpkgHeader,
    files: Vec<(String, Vec<u8>)>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageManifest {
    api_version: u32,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    version: String,
    #[serde(default)]
    runtime: Option<PackageRuntime>,
    #[serde(default = "empty_permissions")]
    permissions: Value,
    #[serde(default, rename = "resources")]
    _resources: PluginResources,
}

fn empty_permissions() -> Value {
    json!({})
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageRuntime {
    kind: String,
    #[serde(default)]
    entry: Option<PathBuf>,
}

impl PackageManifest {
    fn resolved_id(&self) -> Result<String, String> {
        let raw = self
            .id
            .as_deref()
            .or(self.name.as_deref())
            .ok_or_else(|| "plugin.json must declare `id` or `name`".to_owned())?;
        validate_package_id(raw).map_err(|err| format!("{err:#}"))?;
        if let (Some(id), Some(name)) = (&self.id, &self.name)
            && id != name
        {
            validate_package_id(name).map_err(|err| format!("{err:#}"))?;
        }
        Ok(raw.to_owned())
    }

    fn resolved_name(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.id.clone())
            .unwrap_or_default()
    }
}

struct FetchedPackage {
    normalized_source: String,
    files: Vec<(String, Vec<u8>)>,
}

struct ScopePaths {
    plugins_parent: PathBuf,
    lock_dir: PathBuf,
    project_workspace: Option<PathBuf>,
}

fn package_operation_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    &LOCK
}

fn map_plugin_error(error: PluginError) -> PluginPackageError {
    match error.code {
        PluginErrorCode::InvalidManifest => PluginPackageError::InvalidManifest(error.message),
        PluginErrorCode::InvalidParams => PluginPackageError::InvalidRequest(error.message),
        PluginErrorCode::ResourceLimit => PluginPackageError::ResourceLimit(error.message),
        PluginErrorCode::TrustRequired | PluginErrorCode::PermissionDenied => {
            PluginPackageError::TrustFailed(error.message)
        }
        _ => PluginPackageError::Io(error.message),
    }
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn write_canonical_json(value: &Value, buf: &mut Vec<u8>) -> Result<(), PluginPackageError> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_writer(buf, value).map_err(|err| {
                PluginPackageError::InvalidManifest(format!(
                    "cannot serialize canonical permissions JSON: {err}"
                ))
            })?;
        }
        Value::Array(items) => {
            buf.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    buf.push(b',');
                }
                write_canonical_json(item, buf)?;
            }
            buf.push(b']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&str, &Value> = map
                .iter()
                .map(|(key, value)| (key.as_str(), value))
                .collect();
            buf.push(b'{');
            for (idx, (key, value)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    buf.push(b',');
                }
                serde_json::to_writer(&mut *buf, key).map_err(|err| {
                    PluginPackageError::InvalidManifest(format!(
                        "cannot serialize canonical permissions JSON: {err}"
                    ))
                })?;
                buf.push(b':');
                write_canonical_json(value, buf)?;
            }
            buf.push(b'}');
        }
    }
    Ok(())
}

/// Computes the canonical permission digest stored in `plugins.lock`.
pub fn canonical_permissions_hash(permissions: &Value) -> Result<String, PluginPackageError> {
    let mut canonical = Vec::new();
    write_canonical_json(permissions, &mut canonical)?;
    Ok(sha256_prefixed(&canonical))
}

fn parse_and_validate_manifest_bytes(
    raw: &[u8],
    context_label: &str,
) -> Result<(PackageManifest, Value), PluginPackageError> {
    let raw_value: Value = serde_json::from_slice(raw).map_err(|err| {
        PluginPackageError::InvalidManifest(format!("invalid JSON in {context_label}: {err}"))
    })?;
    let doc: PackageManifest = serde_json::from_slice(raw).map_err(|err| {
        PluginPackageError::InvalidManifest(format!(
            "invalid plugin manifest in {context_label}: {err}"
        ))
    })?;
    if !matches!(doc.api_version, 1 | 2) {
        return Err(PluginPackageError::InvalidManifest(format!(
            "{context_label}: unsupported apiVersion {} (expected 1 or 2)",
            doc.api_version
        )));
    }
    let _ = doc
        .resolved_id()
        .map_err(|err| PluginPackageError::InvalidManifest(format!("{context_label}: {err}")))?;
    if doc.version.trim().is_empty() {
        return Err(PluginPackageError::InvalidManifest(format!(
            "{context_label}: version must not be empty"
        )));
    }
    if let Some(runtime) = &doc.runtime {
        // Installed plugins execute only as WebAssembly Components. Reject
        // removed runtimes here, where a package is first accepted.
        if runtime.kind != WASM_RUNTIME_KIND {
            return Err(PluginPackageError::InvalidManifest(format!(
                "{context_label}: unsupported runtime kind {:?}; only {WASM_RUNTIME_KIND:?} plugins can be packed or installed",
                runtime.kind
            )));
        }
        let entry = runtime.entry.as_ref().ok_or_else(|| {
            PluginPackageError::InvalidManifest(format!(
                "{context_label}: runtime kind {:?} requires `entry`",
                runtime.kind
            ))
        })?;
        let entry_str = entry.to_str().ok_or_else(|| {
            PluginPackageError::InvalidManifest(format!(
                "{context_label}: runtime.entry must be UTF-8"
            ))
        })?;
        let normalized = entry_str.strip_prefix("./").unwrap_or(entry_str);
        validate_package_path(normalized).map_err(|err| {
            PluginPackageError::InvalidManifest(format!(
                "{context_label}: invalid runtime.entry: {err:#}"
            ))
        })?;
    }
    if !doc.permissions.is_object() {
        return Err(PluginPackageError::InvalidManifest(format!(
            "{context_label}: `permissions` must be a JSON object"
        )));
    }
    let permissions = raw_value
        .get("permissions")
        .cloned()
        .unwrap_or_else(|| doc.permissions.clone());
    Ok((doc, permissions))
}

fn verify_runtime_entry_exists(
    root: &Path,
    doc: &PackageManifest,
) -> Result<(), PluginPackageError> {
    if let Some(runtime) = &doc.runtime
        && let Some(entry) = &runtime.entry
    {
        let entry_str = entry.to_str().ok_or_else(|| {
            PluginPackageError::InvalidManifest("runtime.entry must be UTF-8".to_owned())
        })?;
        let normalized = entry_str.strip_prefix("./").unwrap_or(entry_str);
        validate_package_path(normalized).map_err(|err| {
            PluginPackageError::InvalidManifest(format!("invalid runtime.entry: {err:#}"))
        })?;
        let full = root.join(normalized);
        let meta = fs::symlink_metadata(&full).map_err(|err| {
            PluginPackageError::InvalidManifest(format!(
                "declared runtime.entry {:?} does not exist inside {}: {err}",
                normalized,
                root.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(PluginPackageError::InvalidManifest(format!(
                "declared runtime.entry {:?} must be a regular file",
                normalized
            )));
        }
    }
    Ok(())
}

fn should_exclude_pack_entry(rel_slash: &str, is_dir: bool) -> bool {
    let first = rel_slash.split('/').next().unwrap_or(rel_slash);
    if matches!(first, "target" | ".git" | ".vanora") {
        return true;
    }
    if is_dir
        && rel_slash
            .split('/')
            .any(|seg| matches!(seg, "target" | ".git" | ".vanora"))
    {
        return true;
    }
    !is_dir && rel_slash.ends_with(".vpkg")
}

fn collect_package_entries(
    root: &Path,
    filter_pack_excludes: bool,
) -> Result<Vec<(String, Vec<u8>)>, PluginPackageError> {
    let mut files = Vec::new();
    let mut total_bytes = 0usize;
    collect_package_entries_rec(
        root,
        root,
        filter_pack_excludes,
        &mut files,
        &mut total_bytes,
    )?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

fn collect_package_entries_rec(
    root: &Path,
    dir: &Path,
    filter_pack_excludes: bool,
    out: &mut Vec<(String, Vec<u8>)>,
    total_bytes: &mut usize,
) -> Result<(), PluginPackageError> {
    let mut dir_entries = fs::read_dir(dir)
        .map_err(|err| {
            PluginPackageError::Io(format!("read plugin directory {}: {err}", dir.display()))
        })?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|err| {
            PluginPackageError::Io(format!("list entries in {}: {err}", dir.display()))
        })?;
    dir_entries.sort_by_key(|entry| entry.file_name());

    for entry in dir_entries {
        let path = entry.path();
        let rel = path.strip_prefix(root).map_err(|_| {
            PluginPackageError::InvalidPackage(format!(
                "path {} escaped {}",
                path.display(),
                root.display()
            ))
        })?;
        let rel_slash = rel
            .components()
            .map(|comp| {
                comp.as_os_str().to_str().ok_or_else(|| {
                    PluginPackageError::InvalidPackage(format!(
                        "plugin path is not valid UTF-8: {}",
                        path.display()
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?
            .join("/");
        let file_type = entry
            .file_type()
            .map_err(|err| PluginPackageError::Io(format!("stat {}: {err}", path.display())))?;
        if filter_pack_excludes && should_exclude_pack_entry(&rel_slash, file_type.is_dir()) {
            continue;
        }
        if file_type.is_symlink() {
            return Err(PluginPackageError::InvalidPackage(format!(
                "plugin package must not contain symlinks: {}",
                path.display()
            )));
        }
        if file_type.is_dir() {
            collect_package_entries_rec(root, &path, filter_pack_excludes, out, total_bytes)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(PluginPackageError::InvalidPackage(format!(
                "plugin package contains non-regular file: {}",
                path.display()
            )));
        }
        validate_package_path(&rel_slash)
            .map_err(|err| PluginPackageError::InvalidPackage(format!("{err:#}")))?;
        let bytes = fs::read(&path)
            .map_err(|err| PluginPackageError::Io(format!("read {}: {err}", path.display())))?;
        *total_bytes = total_bytes.checked_add(bytes.len()).ok_or_else(|| {
            PluginPackageError::ResourceLimit("plugin package size overflow".to_owned())
        })?;
        if *total_bytes > MAX_PACKAGE_BYTES {
            return Err(PluginPackageError::ResourceLimit(format!(
                "plugin package exceeds maximum unpacked size of {MAX_PACKAGE_BYTES} bytes"
            )));
        }
        out.push((rel_slash, bytes));
    }
    Ok(())
}

/// Computes the canonical ADR-026 package digest over sorted `(relative_path, bytes)` entries.
pub fn compute_entries_tree_sha256(entries: &[(String, Vec<u8>)]) -> String {
    let mut sorted: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|(rel, bytes)| (rel.as_str(), bytes.as_slice()))
        .collect();
    sorted.sort_by(|left, right| left.0.cmp(right.0));

    let mut hasher = Sha256::new();
    hasher.update((sorted.len() as u64).to_le_bytes());
    for (rel, bytes) in sorted {
        hasher.update((rel.len() as u64).to_le_bytes());
        hasher.update(rel.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    sha256_prefixed(&hasher.finalize())
}

/// Computes the canonical package digest of an installed plugin tree.
pub fn compute_tree_sha256(root: &Path) -> Result<String, PluginPackageError> {
    super::trust::compute_plugin_digest_uncached(root)
        .map(|digest| digest.current)
        .map_err(map_plugin_error)
}

/// Encodes sorted `(relative_path, bytes)` entries into a deterministic zstd `.vpkg` archive.
pub fn encode_vpkg(
    id: &str,
    version: &str,
    mut entries: Vec<(String, Vec<u8>)>,
) -> Result<Vec<u8>, PluginPackageError> {
    validate_package_id(id)
        .map_err(|err| PluginPackageError::InvalidPluginId(format!("{err:#}")))?;
    if version.trim().is_empty() {
        return Err(PluginPackageError::InvalidPackage(
            "plugin version must not be empty".to_owned(),
        ));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut seen = BTreeSet::new();
    let mut total_bytes = 0usize;
    let mut metas = Vec::with_capacity(entries.len());
    for (rel, bytes) in &entries {
        validate_package_path(rel)
            .map_err(|err| PluginPackageError::InvalidPackage(format!("{err:#}")))?;
        if !seen.insert(rel.clone()) {
            return Err(PluginPackageError::InvalidPackage(format!(
                "duplicate archive entry path {rel:?}"
            )));
        }
        total_bytes = total_bytes.checked_add(bytes.len()).ok_or_else(|| {
            PluginPackageError::ResourceLimit("archive payload size overflow".to_owned())
        })?;
        if total_bytes > MAX_PACKAGE_BYTES {
            return Err(PluginPackageError::ResourceLimit(format!(
                "archive payload exceeds maximum limit of {MAX_PACKAGE_BYTES} bytes"
            )));
        }
        metas.push(VpkgFileMeta {
            path: rel.clone(),
            size: bytes.len() as u64,
            sha256: sha256_prefixed(bytes),
        });
    }
    if !seen.contains("plugin.json") {
        return Err(PluginPackageError::InvalidPackage(
            ".vpkg archive must contain plugin.json at its root".to_owned(),
        ));
    }

    let header = VpkgHeader {
        format_version: 1,
        id: id.to_owned(),
        version: version.to_owned(),
        files: metas,
    };
    let mut header_bytes = Vec::new();
    let header_value = serde_json::to_value(&header).map_err(|err| {
        PluginPackageError::InvalidPackage(format!("serialize .vpkg header: {err}"))
    })?;
    write_canonical_json(&header_value, &mut header_bytes)?;
    let header_len = u32::try_from(header_bytes.len()).map_err(|_| {
        PluginPackageError::InvalidPackage("vpkg header exceeds u32 maximum byte length".to_owned())
    })?;

    let mut payload = Vec::with_capacity(4 + header_bytes.len() + total_bytes);
    payload.extend_from_slice(&header_len.to_le_bytes());
    payload.extend_from_slice(&header_bytes);
    for (_, bytes) in &entries {
        payload.extend_from_slice(bytes);
    }
    if payload.len() > MAX_PACKAGE_BYTES {
        return Err(PluginPackageError::ResourceLimit(format!(
            "uncompressed vpkg payload exceeds {MAX_PACKAGE_BYTES} bytes"
        )));
    }

    let compressed = zstd::encode_all(payload.as_slice(), 3).map_err(|err| {
        PluginPackageError::InvalidPackage(format!("compress .vpkg payload: {err}"))
    })?;
    let mut archive = Vec::with_capacity(VPKG_MAGIC.len() + compressed.len());
    archive.extend_from_slice(VPKG_MAGIC);
    archive.extend_from_slice(&compressed);
    Ok(archive)
}

/// Decodes and validates a `.vpkg` archive, enforcing bounds and path-safety checks.
fn decode_vpkg(raw: &[u8]) -> Result<UnpackedVpkg, PluginPackageError> {
    if raw.len() > MAX_PACKAGE_BYTES {
        return Err(PluginPackageError::ResourceLimit(format!(
            ".vpkg archive exceeds {MAX_PACKAGE_BYTES} bytes"
        )));
    }
    if raw.len() <= VPKG_MAGIC.len() || &raw[..VPKG_MAGIC.len()] != VPKG_MAGIC {
        return Err(PluginPackageError::InvalidPackage(
            "invalid .vpkg magic header (expected VPKG\\x01)".to_owned(),
        ));
    }

    let mut decoder = zstd::Decoder::new(&raw[VPKG_MAGIC.len()..]).map_err(|err| {
        PluginPackageError::InvalidPackage(format!("initialize zstd decoder: {err}"))
    })?;
    let mut payload = Vec::new();
    decoder
        .by_ref()
        .take((MAX_PACKAGE_BYTES_PLUS_ONE) as u64)
        .read_to_end(&mut payload)
        .map_err(|err| {
            PluginPackageError::InvalidPackage(format!("decompress .vpkg archive: {err}"))
        })?;
    if payload.len() > MAX_PACKAGE_BYTES {
        return Err(PluginPackageError::ResourceLimit(format!(
            "uncompressed .vpkg payload exceeds {MAX_PACKAGE_BYTES} bytes"
        )));
    }
    if payload.len() < 4 {
        return Err(PluginPackageError::InvalidPackage(
            "truncated .vpkg payload (missing header length)".to_owned(),
        ));
    }

    let header_len = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    let header_end = 4usize.checked_add(header_len).ok_or_else(|| {
        PluginPackageError::InvalidPackage("invalid .vpkg header length".to_owned())
    })?;
    if header_end > payload.len() {
        return Err(PluginPackageError::InvalidPackage(format!(
            "truncated .vpkg header ({header_len} bytes)"
        )));
    }

    let header: VpkgHeader = serde_json::from_slice(&payload[4..header_end]).map_err(|err| {
        PluginPackageError::InvalidPackage(format!("decode .vpkg header JSON: {err}"))
    })?;
    if header.format_version != 1 {
        return Err(PluginPackageError::InvalidPackage(format!(
            "unsupported .vpkg formatVersion {} (expected 1)",
            header.format_version
        )));
    }
    validate_package_id(&header.id)
        .map_err(|err| PluginPackageError::InvalidPackage(format!("{err:#}")))?;
    if header.version.trim().is_empty() {
        return Err(PluginPackageError::InvalidPackage(
            ".vpkg header version must not be empty".to_owned(),
        ));
    }

    let mut cursor = header_end;
    let mut prev_path: Option<&str> = None;
    let mut files = Vec::with_capacity(header.files.len());
    for meta in &header.files {
        validate_package_path(&meta.path)
            .map_err(|err| PluginPackageError::InvalidPackage(format!("{err:#}")))?;
        if let Some(prev) = prev_path
            && prev >= meta.path.as_str()
        {
            return Err(PluginPackageError::InvalidPackage(format!(
                ".vpkg file entries must be strictly sorted and unique ({prev:?} vs {:?})",
                meta.path
            )));
        }
        prev_path = Some(&meta.path);
        let size = usize::try_from(meta.size).map_err(|_| {
            PluginPackageError::InvalidPackage(".vpkg entry size overflow".to_owned())
        })?;
        let next = cursor.checked_add(size).ok_or_else(|| {
            PluginPackageError::InvalidPackage(".vpkg entry offset overflow".to_owned())
        })?;
        if next > payload.len() {
            return Err(PluginPackageError::InvalidPackage(format!(
                "truncated .vpkg file data for {:?}",
                meta.path
            )));
        }
        let slice = &payload[cursor..next];
        let actual_hash = sha256_prefixed(slice);
        if actual_hash != meta.sha256 {
            return Err(PluginPackageError::InvalidPackage(format!(
                "checksum mismatch for {:?} (expected {}, got {actual_hash})",
                meta.path, meta.sha256
            )));
        }
        files.push((meta.path.clone(), slice.to_vec()));
        cursor = next;
    }
    if cursor != payload.len() {
        return Err(PluginPackageError::InvalidPackage(format!(
            "trailing bytes ({}) at end of .vpkg payload",
            payload.len() - cursor
        )));
    }
    if !files.iter().any(|(path, _)| path == "plugin.json") {
        return Err(PluginPackageError::InvalidPackage(
            ".vpkg archive does not contain plugin.json".to_owned(),
        ));
    }

    Ok(UnpackedVpkg { header, files })
}

const MAX_PACKAGE_BYTES_PLUS_ONE: usize = MAX_PACKAGE_BYTES + 1;

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

async fn fetch_package_source(source: &str) -> Result<FetchedPackage, PluginPackageError> {
    if source.trim().is_empty() {
        return Err(PluginPackageError::InvalidRequest(
            "plugin source must not be empty".to_owned(),
        ));
    }
    if source.len() > 4096 || source.chars().any(|ch| ch.is_control() || ch == '\0') {
        return Err(PluginPackageError::InvalidRequest(
            "plugin source is not a valid path or URL".to_owned(),
        ));
    }

    if let Some(rest) = source.strip_prefix("github:") {
        let (repo_part, tag) = rest.split_once('@').ok_or_else(|| {
            PluginPackageError::UnsupportedSource(format!(
                "github source must have the form `github:owner/repo@tag`, got {source:?}"
            ))
        })?;
        let (owner, repo) = repo_part.split_once('/').ok_or_else(|| {
            PluginPackageError::UnsupportedSource(format!(
                "github source must have the form `github:owner/repo@tag`, got {source:?}"
            ))
        })?;
        if owner.is_empty() || repo.is_empty() || tag.is_empty() || repo.contains('/') {
            return Err(PluginPackageError::UnsupportedSource(format!(
                "invalid github source {source:?}"
            )));
        }
        let client = reqwest::Client::builder()
            .user_agent("vanora-core")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|err| PluginPackageError::FetchFailed(format!("build HTTP client: {err}")))?;
        let base_url =
            env::var("VANORA_GITHUB_BASE_URL").unwrap_or_else(|_| "https://github.com".to_owned());
        let candidates = [
            format!(
                "{}/{owner}/{repo}/releases/download/{tag}/{repo}.vpkg",
                base_url.trim_end_matches('/')
            ),
            format!(
                "{}/{owner}/{repo}/releases/download/{tag}/plugin.vpkg",
                base_url.trim_end_matches('/')
            ),
        ];
        let mut last_status = None;
        for url in &candidates {
            let response =
                client.get(url).send().await.map_err(|err| {
                    PluginPackageError::FetchFailed(format!("fetch {url}: {err}"))
                })?;
            if response.status().is_success() {
                let bytes = read_bounded_response(response, url).await?;
                let unpacked = decode_vpkg(&bytes).map_err(|err| {
                    PluginPackageError::InvalidPackage(format!(
                        "decode .vpkg downloaded from {url}: {err}"
                    ))
                })?;
                if unpacked.header.id.is_empty() {
                    return Err(PluginPackageError::InvalidPackage(format!(
                        "empty .vpkg header id from {url}"
                    )));
                }
                return Ok(FetchedPackage {
                    normalized_source: source.to_owned(),
                    files: unpacked.files,
                });
            }
            last_status = Some(response.status());
        }
        return Err(PluginPackageError::FetchFailed(format!(
            "could not find `{repo}.vpkg` or `plugin.vpkg` in GitHub release {source} (last HTTP status: {last_status:?})"
        )));
    }

    if source.starts_with("https://") || source.starts_with("http://") {
        if source.starts_with("http://") {
            let parsed = url::Url::parse(source).map_err(|err| {
                PluginPackageError::UnsupportedSource(format!("invalid URL {source}: {err}"))
            })?;
            if !parsed.host_str().is_some_and(is_loopback_host) {
                return Err(PluginPackageError::UnsupportedSource(format!(
                    "remote plugin URLs must use https:// (got {source})"
                )));
            }
        }
        let client = reqwest::Client::builder()
            .user_agent("vanora-core")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|err| PluginPackageError::FetchFailed(format!("build HTTP client: {err}")))?;
        let response = client
            .get(source)
            .send()
            .await
            .map_err(|err| PluginPackageError::FetchFailed(format!("fetch {source}: {err}")))?;
        let response = response
            .error_for_status()
            .map_err(|err| PluginPackageError::FetchFailed(format!("download {source}: {err}")))?;
        if response.url().scheme() == "http"
            && !response.url().host_str().is_some_and(is_loopback_host)
        {
            return Err(PluginPackageError::UnsupportedSource(format!(
                "remote plugin URL redirected to insecure http:// ({})",
                response.url()
            )));
        }
        let bytes = read_bounded_response(response, source).await?;
        let unpacked = decode_vpkg(&bytes).map_err(|err| {
            PluginPackageError::InvalidPackage(format!("decode .vpkg from {source}: {err}"))
        })?;
        return Ok(FetchedPackage {
            normalized_source: source.to_owned(),
            files: unpacked.files,
        });
    }

    let local_path = if let Some(stripped) = source.strip_prefix("file://") {
        PathBuf::from(stripped)
    } else {
        PathBuf::from(source)
    };
    if !local_path.is_absolute() {
        return Err(PluginPackageError::InvalidRequest(format!(
            "local plugin source {source:?} must be an absolute path"
        )));
    }
    let canonical = local_path.canonicalize().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            PluginPackageError::SourceNotFound(format!(
                "plugin source {} does not exist",
                local_path.display()
            ))
        } else {
            PluginPackageError::Io(format!(
                "resolve plugin source {}: {err}",
                local_path.display()
            ))
        }
    })?;
    let meta = fs::symlink_metadata(&canonical)
        .map_err(|err| PluginPackageError::Io(format!("stat {}: {err}", canonical.display())))?;
    if meta.is_dir() {
        let entries = collect_package_entries(&canonical, true)?;
        return Ok(FetchedPackage {
            normalized_source: canonical.display().to_string(),
            files: entries,
        });
    }
    if !meta.is_file() {
        return Err(PluginPackageError::InvalidPackage(format!(
            "plugin source {} must be a .vpkg file or plugin directory",
            canonical.display()
        )));
    }
    let raw = fs::read(&canonical)
        .map_err(|err| PluginPackageError::Io(format!("read {}: {err}", canonical.display())))?;
    let unpacked = decode_vpkg(&raw).map_err(|err| {
        PluginPackageError::InvalidPackage(format!("decode {}: {err}", canonical.display()))
    })?;
    Ok(FetchedPackage {
        normalized_source: canonical.display().to_string(),
        files: unpacked.files,
    })
}

async fn read_bounded_response(
    mut response: reqwest::Response,
    label: &str,
) -> Result<Vec<u8>, PluginPackageError> {
    if let Some(len) = response.content_length()
        && len > MAX_PACKAGE_BYTES as u64
    {
        return Err(PluginPackageError::ResourceLimit(format!(
            "remote .vpkg {label} exceeds {MAX_PACKAGE_BYTES} bytes ({len} bytes)"
        )));
    }
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        PluginPackageError::FetchFailed(format!("stream response body from {label}: {err}"))
    })? {
        if out.len().saturating_add(chunk.len()) > MAX_PACKAGE_BYTES {
            return Err(PluginPackageError::ResourceLimit(format!(
                "remote .vpkg {label} exceeds {MAX_PACKAGE_BYTES} bytes"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn resolve_scope_paths(
    scope: PluginScope,
    workspace: &Path,
    user_config_dir: &Path,
) -> Result<ScopePaths, PluginPackageError> {
    match scope {
        PluginScope::Global => Ok(ScopePaths {
            plugins_parent: user_config_dir.join("plugins"),
            lock_dir: user_config_dir.to_path_buf(),
            project_workspace: None,
        }),
        PluginScope::Project => {
            let ws =
                crate::runtime::workspace_trust::resolve_workspace(workspace).map_err(|err| {
                    PluginPackageError::InvalidWorkspace(format!(
                        "resolve workspace {}: {err:#}",
                        workspace.display()
                    ))
                })?;
            let dot_vanora = ws.join(".vanora");
            Ok(ScopePaths {
                plugins_parent: dot_vanora.join("plugins"),
                lock_dir: dot_vanora,
                project_workspace: Some(ws),
            })
        }
    }
}

fn write_entries_atomically(
    plugins_parent: &Path,
    id: &str,
    files: &[(String, Vec<u8>)],
    doc: &PackageManifest,
) -> Result<PathBuf, PluginPackageError> {
    fs::create_dir_all(plugins_parent).map_err(|err| {
        PluginPackageError::Io(format!("create {}: {err}", plugins_parent.display()))
    })?;
    let staging = tempfile::Builder::new()
        .prefix(&format!(".staging-{id}-"))
        .tempdir_in(plugins_parent)
        .map_err(|err| {
            PluginPackageError::Io(format!(
                "create staging directory in {}: {err}",
                plugins_parent.display()
            ))
        })?;

    for (rel, bytes) in files {
        validate_package_path(rel)
            .map_err(|err| PluginPackageError::InvalidPackage(format!("{err:#}")))?;
        let target = staging.path().join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                PluginPackageError::Io(format!("create {}: {err}", parent.display()))
            })?;
        }
        // Even distinct portable names can collide on case-insensitive
        // filesystems. Never overwrite one extracted archive entry with another.
        fs::File::options()
            .write(true)
            .create_new(true)
            .open(&target)
            .and_then(|mut file| std::io::Write::write_all(&mut file, bytes))
            .map_err(|err| PluginPackageError::Io(format!("write {}: {err}", target.display())))?;
    }
    verify_runtime_entry_exists(staging.path(), doc)?;

    let dest = plugins_parent.join(id);
    let staged_path = staging.keep();
    let backup = plugins_parent.join(format!(".backup-{id}-{}", std::process::id()));
    if backup.exists() {
        let _ = fs::remove_dir_all(&backup);
    }
    let had_existing = dest.exists();
    if had_existing {
        fs::rename(&dest, &backup).map_err(|err| {
            PluginPackageError::Io(format!("stage backup of {}: {err}", dest.display()))
        })?;
    }
    if let Err(err) = fs::rename(&staged_path, &dest) {
        if had_existing {
            let _ = fs::rename(&backup, &dest);
        }
        let _ = fs::remove_dir_all(&staged_path);
        return Err(PluginPackageError::Io(format!(
            "activate staged plugin at {}: {err}",
            dest.display()
        )));
    }
    if had_existing {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(dest)
}

async fn install_package_into_scope(
    source: &str,
    expected_id: Option<&str>,
    scope: PluginScope,
    workspace: &Path,
    user_config_dir: &Path,
    approve_permissions: bool,
) -> Result<InstalledPlugin, PluginPackageError> {
    let fetched = fetch_package_source(source).await?;
    let (_, manifest_bytes) = fetched
        .files
        .iter()
        .find(|(rel, _)| rel == "plugin.json")
        .ok_or_else(|| {
            PluginPackageError::InvalidPackage(format!(
                "package from {source} is missing plugin.json"
            ))
        })?;
    let (doc, permissions) = parse_and_validate_manifest_bytes(manifest_bytes, source)?;
    let id = doc
        .resolved_id()
        .map_err(|err| PluginPackageError::InvalidManifest(format!("{source}: {err}")))?;
    if let Some(expected) = expected_id
        && id != expected
    {
        return Err(PluginPackageError::InvalidPackage(format!(
            "package id {id:?} does not match expected plugin id {expected:?}"
        )));
    }

    let approved_permissions_hash = canonical_permissions_hash(&permissions)?;
    let scope_paths = resolve_scope_paths(scope, workspace, user_config_dir)?;
    let mut lock = read_plugins_lock(&scope_paths.lock_dir).map_err(map_plugin_error)?;

    let (enabled, preserved_config) = if let Some(existing) = lock.plugins.get(&id) {
        if !existing.approved_permissions_hash.is_empty()
            && existing.approved_permissions_hash != approved_permissions_hash
            && !approve_permissions
        {
            return Err(PluginPackageError::PermissionApprovalRequired {
                plugin_id: id,
                permissions,
            });
        }
        (existing.enabled, existing.config.clone())
    } else if scope_paths
        .plugins_parent
        .join(&id)
        .join("plugin.json")
        .is_file()
    {
        let existing_raw = fs::read(scope_paths.plugins_parent.join(&id).join("plugin.json"))
            .map_err(|err| PluginPackageError::Io(format!("read installed plugin.json: {err}")))?;
        let (_, existing_perms) =
            parse_and_validate_manifest_bytes(&existing_raw, "installed plugin.json")?;
        let existing_perm_hash = canonical_permissions_hash(&existing_perms)?;
        if existing_perm_hash != approved_permissions_hash && !approve_permissions {
            return Err(PluginPackageError::PermissionApprovalRequired {
                plugin_id: id,
                permissions,
            });
        }
        (true, None)
    } else {
        (true, None)
    };

    let installed_root =
        write_entries_atomically(&scope_paths.plugins_parent, &id, &fetched.files, &doc)?;
    let tree_sha256 = compute_tree_sha256(&installed_root)?;

    lock.plugins.insert(
        id.clone(),
        LockedPluginEntry {
            version: doc.version.clone(),
            source: fetched.normalized_source.clone(),
            sha256: tree_sha256.clone(),
            approved_permissions_hash: approved_permissions_hash.clone(),
            enabled,
            config: preserved_config,
        },
    );
    write_plugins_lock(&scope_paths.lock_dir, &lock).map_err(map_plugin_error)?;

    if scope_paths.project_workspace.is_some() {
        let settings_path = user_config_dir.join("settings.json");
        merge_trusted_plugins(&settings_path, &[(id.clone(), tree_sha256.clone())]).map_err(
            |err| {
                PluginPackageError::TrustFailed(format!(
                    "record trusted project plugin hash in {}: {err:#}",
                    settings_path.display()
                ))
            },
        )?;
    }

    Ok(InstalledPlugin {
        id,
        version: doc.version,
        source: fetched.normalized_source,
        scope,
        root: installed_root,
        sha256: tree_sha256,
        approved_permissions_hash,
        enabled,
    })
}

/// Installs a plugin package into global or project scope.
pub async fn install_plugin_package(
    source: &str,
    scope: PluginScope,
    workspace: &Path,
    user_config_dir: &Path,
    approve_permissions: bool,
) -> Result<InstalledPlugin, PluginPackageError> {
    let _guard = package_operation_lock().lock().await;
    install_package_into_scope(
        source,
        None,
        scope,
        workspace,
        user_config_dir,
        approve_permissions,
    )
    .await
}

/// Removes an installed plugin and its lock entry, including project trust.
pub async fn remove_plugin_package(
    id: &str,
    scope: PluginScope,
    workspace: &Path,
    user_config_dir: &Path,
) -> Result<RemovedPlugin, PluginPackageError> {
    let _guard = package_operation_lock().lock().await;
    validate_package_id(id)
        .map_err(|err| PluginPackageError::InvalidPluginId(format!("{err:#}")))?;
    let scope_paths = resolve_scope_paths(scope, workspace, user_config_dir)?;
    let plugin_dir = scope_paths.plugins_parent.join(id);
    let mut removed_any = false;
    let mut manifest_name = id.to_owned();

    if plugin_dir.exists() {
        if let Ok(raw) = fs::read(plugin_dir.join("plugin.json"))
            && let Ok((doc, _)) = parse_and_validate_manifest_bytes(&raw, "plugin.json")
        {
            manifest_name = doc.resolved_name();
        }
        fs::remove_dir_all(&plugin_dir).map_err(|err| {
            PluginPackageError::Io(format!("remove {}: {err}", plugin_dir.display()))
        })?;
        removed_any = true;
    }

    let mut lock = read_plugins_lock(&scope_paths.lock_dir).map_err(map_plugin_error)?;
    if lock.plugins.remove(id).is_some() {
        write_plugins_lock(&scope_paths.lock_dir, &lock).map_err(map_plugin_error)?;
        removed_any = true;
    }
    if !removed_any {
        return Err(PluginPackageError::PluginNotFound(format!(
            "plugin {id:?} is not installed in {} scope",
            scope.as_str()
        )));
    }

    if scope == PluginScope::Project {
        let mut names = vec![id.to_owned()];
        if manifest_name != id {
            names.push(manifest_name);
        }
        let settings_path = user_config_dir.join("settings.json");
        if settings_path.exists() {
            remove_trusted_plugins(&settings_path, &names).map_err(|err| {
                PluginPackageError::TrustFailed(format!(
                    "remove project plugin trust hash from {}: {err:#}",
                    settings_path.display()
                ))
            })?;
        }
    }

    Ok(RemovedPlugin {
        id: id.to_owned(),
        removed: true,
        scope,
    })
}

/// Persist the enabled flag for one installed plugin in its `plugins.lock`.
pub async fn set_plugin_package_enabled(
    id: &str,
    scope: PluginScope,
    workspace: &Path,
    user_config_dir: &Path,
    enabled: bool,
) -> Result<(), PluginPackageError> {
    let _guard = package_operation_lock().lock().await;
    validate_package_id(id)
        .map_err(|err| PluginPackageError::InvalidPluginId(format!("{err:#}")))?;
    let scope_paths = resolve_scope_paths(scope, workspace, user_config_dir)?;
    let mut lock = read_plugins_lock(&scope_paths.lock_dir).map_err(map_plugin_error)?;
    let entry = lock.plugins.get_mut(id).ok_or_else(|| {
        PluginPackageError::PluginNotFound(format!(
            "plugin {id:?} is not recorded in {} plugins.lock",
            scope.as_str()
        ))
    })?;
    entry.enabled = enabled;
    write_plugins_lock(&scope_paths.lock_dir, &lock).map_err(map_plugin_error)?;
    Ok(())
}

/// Describe an installation that this process has not loaded, from its package.
pub(crate) fn installed_plugin_summary(
    id: &str,
    scope: PluginScope,
    workspace: &Path,
    user_config_dir: &Path,
    enabled: bool,
) -> Result<PluginUnitSummary, PluginPackageError> {
    let scope_paths = resolve_scope_paths(scope, workspace, user_config_dir)?;
    let root = scope_paths.plugins_parent.join(id);
    let manifest: PluginManifest = fs::read_to_string(root.join("plugin.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let runtime_kind = manifest
        .runtime
        .as_ref()
        .map_or("declarative", PluginRuntime::kind_str);
    Ok(PluginUnitSummary {
        id: id.to_owned(),
        version: manifest.version,
        description: manifest.description,
        runtime_kind: runtime_kind.to_owned(),
        enabled,
        state: if enabled { "inactive" } else { "disabled" }.to_owned(),
        state_detail: enabled.then(|| "the Core itself has not loaded this plugin".to_owned()),
        generation: None,
        provides: manifest.provides,
        requires: manifest.requires,
        root,
    })
}

/// Re-fetches locked plugin packages and updates their lock entries.
pub async fn update_plugin_packages(
    target_id: Option<&str>,
    scope: PluginScope,
    workspace: &Path,
    user_config_dir: &Path,
    approve_permissions: bool,
) -> Result<Vec<InstalledPlugin>, PluginPackageError> {
    let _guard = package_operation_lock().lock().await;
    if let Some(id) = target_id {
        validate_package_id(id)
            .map_err(|err| PluginPackageError::InvalidPluginId(format!("{err:#}")))?;
    }
    let scope_paths = resolve_scope_paths(scope, workspace, user_config_dir)?;
    let lock = read_plugins_lock(&scope_paths.lock_dir).map_err(map_plugin_error)?;

    let targets: Vec<(String, String)> = match target_id {
        Some(id) => {
            let entry = lock.plugins.get(id).ok_or_else(|| {
                PluginPackageError::PluginNotFound(format!(
                    "plugin {id:?} is not recorded in {} plugins.lock",
                    scope.as_str()
                ))
            })?;
            vec![(id.to_owned(), entry.source.clone())]
        }
        None => lock
            .plugins
            .iter()
            .map(|(id, entry)| (id.clone(), entry.source.clone()))
            .collect(),
    };

    let mut updated = Vec::with_capacity(targets.len());
    for (id, recorded_source) in targets {
        let summary = install_package_into_scope(
            &recorded_source,
            Some(&id),
            scope,
            workspace,
            user_config_dir,
            approve_permissions,
        )
        .await?;
        updated.push(summary);
    }
    Ok(updated)
}

/// Saves the current digest of a project plugin into the user's `trustedPlugins`.
pub async fn trust_project_plugin(
    id: &str,
    workspace: &Path,
    user_config_dir: &Path,
) -> Result<TrustedProjectPlugin, PluginPackageError> {
    set_project_plugin_trust(id, workspace, user_config_dir, true).await
}

/// Adds or removes trust for one project plugin's current package digest.
pub async fn set_project_plugin_trust(
    id: &str,
    workspace: &Path,
    user_config_dir: &Path,
    trusted: bool,
) -> Result<TrustedProjectPlugin, PluginPackageError> {
    let _guard = package_operation_lock().lock().await;
    validate_package_id(id)
        .map_err(|err| PluginPackageError::InvalidPluginId(format!("{err:#}")))?;
    let ws = crate::runtime::workspace_trust::resolve_workspace(workspace).map_err(|err| {
        PluginPackageError::InvalidWorkspace(format!(
            "resolve workspace {}: {err:#}",
            workspace.display()
        ))
    })?;

    let candidate = ws.join(".vanora/plugins").join(id);
    let candidate_manifest_id = if candidate.join("plugin.json").is_file() {
        fs::read(candidate.join("plugin.json"))
            .ok()
            .and_then(|raw| parse_and_validate_manifest_bytes(&raw, "plugin.json").ok())
            .and_then(|(doc, _)| doc.resolved_id().ok())
    } else {
        None
    };

    let hashes = super::discovery::project_plugin_hashes_with(&ws, |root| {
        super::trust::compute_plugin_digest_uncached(root).map(|digest| digest.current)
    })
    .map_err(|err| {
        PluginPackageError::TrustFailed(format!("hash project plugins in {}: {err}", ws.display()))
    })?;
    let matched = hashes
        .into_iter()
        .find(|(name, _)| {
            name == id
                || candidate_manifest_id
                    .as_deref()
                    .is_some_and(|id| name == id)
        })
        .or_else(|| {
            if candidate_manifest_id.is_some() || candidate.join("plugin.json").is_file() {
                super::trust::compute_plugin_digest_uncached(&candidate)
                    .ok()
                    .map(|digest| {
                        (
                            candidate_manifest_id
                                .clone()
                                .unwrap_or_else(|| id.to_owned()),
                            digest.current,
                        )
                    })
            } else {
                None
            }
        })
        .ok_or_else(|| {
            PluginPackageError::PluginNotFound(format!(
                "project plugin {id:?} not found under {}",
                ws.join(".vanora/plugins").display()
            ))
        })?;

    let settings_path = user_config_dir.join("settings.json");
    if trusted {
        merge_trusted_plugins(&settings_path, std::slice::from_ref(&matched)).map_err(|err| {
            PluginPackageError::TrustFailed(format!(
                "save trustedPlugins in {}: {err:#}",
                settings_path.display()
            ))
        })?;
    } else {
        let mut names = vec![id.to_owned()];
        if let Some(manifest_id) = candidate_manifest_id.as_deref()
            && manifest_id != id
        {
            names.push(manifest_id.to_owned());
        }
        if matched.0 != id && !names.iter().any(|name| name == &matched.0) {
            names.push(matched.0.clone());
        }
        if settings_path.exists() {
            remove_trusted_plugins(&settings_path, &names).map_err(|err| {
                PluginPackageError::TrustFailed(format!(
                    "remove trustedPlugins in {}: {err:#}",
                    settings_path.display()
                ))
            })?;
        }
    }

    Ok(TrustedProjectPlugin {
        id: matched.0,
        sha256: matched.1,
        trusted,
        workspace: ws,
    })
}

/// Adds or removes trust for every project plugin's current package digest.
pub async fn set_all_project_plugin_trust(
    workspace: &Path,
    user_config_dir: &Path,
    trusted: bool,
) -> Result<Vec<TrustedProjectPlugin>, PluginPackageError> {
    let _guard = package_operation_lock().lock().await;
    let ws = crate::runtime::workspace_trust::resolve_workspace(workspace).map_err(|err| {
        PluginPackageError::InvalidWorkspace(format!(
            "resolve workspace {}: {err:#}",
            workspace.display()
        ))
    })?;
    let hashes = super::discovery::project_plugin_hashes_with(&ws, |root| {
        super::trust::compute_plugin_digest_uncached(root).map(|digest| digest.current)
    })
    .map_err(|err| {
        PluginPackageError::TrustFailed(format!("hash project plugins in {}: {err}", ws.display()))
    })?;

    let settings_path = user_config_dir.join("settings.json");
    if trusted {
        if !hashes.is_empty() {
            merge_trusted_plugins(&settings_path, &hashes).map_err(|err| {
                PluginPackageError::TrustFailed(format!(
                    "save trustedPlugins in {}: {err:#}",
                    settings_path.display()
                ))
            })?;
        }
    } else {
        let names: Vec<String> = hashes.iter().map(|(name, _)| name.clone()).collect();
        if !names.is_empty() && settings_path.exists() {
            remove_trusted_plugins(&settings_path, &names).map_err(|err| {
                PluginPackageError::TrustFailed(format!(
                    "remove trustedPlugins in {}: {err:#}",
                    settings_path.display()
                ))
            })?;
        }
    }

    Ok(hashes
        .into_iter()
        .map(|(id, sha256)| TrustedProjectPlugin {
            id,
            sha256,
            trusted,
            workspace: ws.clone(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{plugins::trusted_plugin_hashes, workspace_trust::resolve_workspace};

    fn manifest_json(id: &str, version: &str, permissions: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "apiVersion": 2,
            "id": id,
            "name": id,
            "version": version,
            "runtime": {"kind": "wasm", "entry": "plugin.wasm"},
            "permissions": permissions,
        }))
        .expect("serialize test manifest")
    }

    fn write_plugin_dir(dir: &Path, id: &str, version: &str, permissions: Value) {
        fs::create_dir_all(dir).expect("create plugin dir");
        fs::write(
            dir.join("plugin.json"),
            manifest_json(id, version, permissions),
        )
        .expect("write plugin.json");
        fs::write(dir.join("plugin.wasm"), b"component").expect("write plugin.wasm");
    }

    #[test]
    fn vpkg_pack_and_decode_are_deterministic_and_validate_entries() {
        let manifest = manifest_json("demo", "0.1.0", json!({"tools": []}));
        let entries = vec![
            ("plugin.json".to_owned(), manifest.clone()),
            ("plugin.wasm".to_owned(), b"component".to_vec()),
        ];
        let reversed = vec![entries[1].clone(), entries[0].clone()];

        let archive_a = encode_vpkg("demo", "0.1.0", entries).expect("encode vpkg");
        let archive_b = encode_vpkg("demo", "0.1.0", reversed).expect("encode reversed vpkg");
        assert_eq!(archive_a, archive_b);
        assert_eq!(&archive_a[..VPKG_MAGIC.len()], VPKG_MAGIC);

        let decoded = decode_vpkg(&archive_a).expect("decode vpkg");
        assert_eq!(decoded.header.id, "demo");
        assert_eq!(decoded.header.version, "0.1.0");
        assert_eq!(decoded.files.len(), 2);
        assert_eq!(decoded.files[0].0, "plugin.json");
        assert_eq!(decoded.files[0].1, manifest);
        assert_eq!(decoded.files[1].0, "plugin.wasm");
        assert_eq!(decoded.files[1].1, b"component");

        assert!(matches!(
            decode_vpkg(b"NOTVPKG"),
            Err(PluginPackageError::InvalidPackage(_))
        ));
        assert!(matches!(
            encode_vpkg(
                "demo",
                "0.1.0",
                vec![
                    ("../escape.wasm".to_owned(), Vec::new()),
                    ("plugin.json".to_owned(), manifest.clone()),
                ]
            ),
            Err(PluginPackageError::InvalidPackage(_))
        ));
        assert!(matches!(
            encode_vpkg(
                "demo",
                "0.1.0",
                vec![("README.md".to_owned(), b"# Demo\n".to_vec())]
            ),
            Err(PluginPackageError::InvalidPackage(_))
        ));
    }

    #[test]
    fn manifest_validation_accepts_wasm_and_declarative_and_rejects_removed_runtimes() {
        let valid = [
            r#"{"apiVersion":2,"id":"demo","version":"0.1.0","runtime":{"kind":"wasm","entry":"./plugin.wasm"}}"#,
            r#"{"apiVersion":1,"id":"demo","version":"0.1.0","runtime":{"kind":"wasm","entry":"plugin.wasm"}}"#,
            r#"{"apiVersion":2,"id":"demo","version":"0.1.0","resources":{"imSetupGuides":{"telegram":"Create a bot."}}}"#,
        ];
        for manifest in valid {
            parse_and_validate_manifest_bytes(manifest.as_bytes(), "fixture")
                .unwrap_or_else(|error| panic!("{manifest}: {error}"));
        }

        let invalid = [
            (
                "process",
                r#"{"kind":"process","command":["python3","plugin.py"]}"#,
            ),
            (
                "inprocess-quickjs",
                r#"{"kind":"inprocess-quickjs","entry":"plugin.js"}"#,
            ),
            ("wasm", r#"{"kind":"wasm"}"#),
            ("wasm", r#"{"kind":"wasm","entry":"../escape.wasm"}"#),
        ];
        for (kind, runtime) in invalid {
            let manifest =
                format!(r#"{{"apiVersion":2,"id":"demo","version":"0.1.0","runtime":{runtime}}}"#);
            let error = parse_and_validate_manifest_bytes(manifest.as_bytes(), "fixture")
                .expect_err(&format!("{kind} runtime {runtime} must be rejected"));
            assert!(
                error.to_string().contains(kind) || error.to_string().contains("runtime.entry"),
                "unexpected error for {manifest}: {error}"
            );
        }
        assert!(
            parse_and_validate_manifest_bytes(
                br#"{"apiVersion":2,"id":"demo","version":"0.1.0","resources":{"imAdapter":{"command":["x"]}}}"#,
                "fixture"
            )
            .is_err()
        );
        assert!(
            parse_and_validate_manifest_bytes(
                br#"{"apiVersion":2,"id":"demo","version":"0.1.0","permissions":[]}"#,
                "fixture"
            )
            .is_err()
        );
    }

    #[test]
    fn canonical_permissions_hash_ignores_object_key_order() {
        let first: Value =
            serde_json::from_str(r#"{"fs":true,"exec":false,"session":"read","tools":["a"]}"#)
                .unwrap();
        let second: Value =
            serde_json::from_str(r#"{"tools":["a"],"session":"read","exec":false,"fs":true}"#)
                .unwrap();
        assert_eq!(
            canonical_permissions_hash(&first).unwrap(),
            canonical_permissions_hash(&second).unwrap()
        );
    }

    #[tokio::test]
    async fn local_package_install_update_remove_and_trust_round_trip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let user_dir = temp.path().join("user");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&user_dir).expect("create user dir");

        let source = temp.path().join("source-demo");
        let permissions = json!({"tools": [], "session": "none"});
        write_plugin_dir(&source, "demo", "0.1.0", permissions.clone());
        let source_str = source.to_string_lossy().into_owned();
        let installed = install_plugin_package(
            &source_str,
            PluginScope::Global,
            &workspace,
            &user_dir,
            false,
        )
        .await
        .expect("install local directory");
        assert_eq!(installed.id, "demo");
        assert_eq!(installed.version, "0.1.0");
        assert_eq!(installed.scope, PluginScope::Global);
        assert_eq!(installed.root, user_dir.join("plugins/demo"));
        assert_eq!(
            installed.sha256,
            compute_tree_sha256(&installed.root).expect("hash installed plugin")
        );
        assert_eq!(
            installed.approved_permissions_hash,
            canonical_permissions_hash(&permissions).expect("hash permissions")
        );
        let lock = read_plugins_lock(&user_dir).expect("read lock");
        let entry = lock.plugins.get("demo").expect("locked demo plugin");
        assert_eq!(entry.version, "0.1.0");
        assert_eq!(
            entry.source,
            source
                .canonicalize()
                .expect("canonical source")
                .display()
                .to_string()
        );
        assert_eq!(entry.sha256, installed.sha256);
        assert!(entry.enabled);

        let changed_permissions = json!({"tools": [], "session": "none", "exec": true});
        write_plugin_dir(&source, "demo", "0.2.0", changed_permissions.clone());
        let error = update_plugin_packages(
            Some("demo"),
            PluginScope::Global,
            &workspace,
            &user_dir,
            false,
        )
        .await
        .expect_err("permission change requires approval");
        match error {
            PluginPackageError::PermissionApprovalRequired {
                plugin_id,
                permissions: requested,
            } => {
                assert_eq!(plugin_id, "demo");
                assert_eq!(requested, changed_permissions);
            }
            other => panic!("unexpected update error: {other}"),
        }
        assert_eq!(
            read_plugins_lock(&user_dir)
                .expect("read lock")
                .plugins
                .get("demo")
                .expect("locked demo plugin")
                .version,
            "0.1.0"
        );

        let updated = update_plugin_packages(
            Some("demo"),
            PluginScope::Global,
            &workspace,
            &user_dir,
            true,
        )
        .await
        .expect("update with approval");
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].version, "0.2.0");
        let entry = read_plugins_lock(&user_dir)
            .expect("read lock")
            .plugins
            .remove("demo")
            .expect("locked demo plugin");
        assert_eq!(entry.version, "0.2.0");
        assert_eq!(
            entry.approved_permissions_hash,
            canonical_permissions_hash(&changed_permissions).expect("hash permissions")
        );

        let removed = remove_plugin_package("demo", PluginScope::Global, &workspace, &user_dir)
            .await
            .expect("remove plugin");
        assert_eq!(removed.id, "demo");
        assert!(removed.removed);
        assert!(!user_dir.join("plugins/demo").exists());
        assert!(
            !read_plugins_lock(&user_dir)
                .expect("read lock")
                .plugins
                .contains_key("demo")
        );
        assert!(matches!(
            remove_plugin_package("demo", PluginScope::Global, &workspace, &user_dir).await,
            Err(PluginPackageError::PluginNotFound(_))
        ));

        let project_manifest = manifest_json("project-demo", "0.3.0", json!({"tools": []}));
        let project_vpkg = encode_vpkg(
            "project-demo",
            "0.3.0",
            vec![
                ("plugin.json".to_owned(), project_manifest),
                ("plugin.wasm".to_owned(), b"component".to_vec()),
            ],
        )
        .expect("encode project vpkg");
        let vpkg_path = temp.path().join("project-demo.vpkg");
        fs::write(&vpkg_path, project_vpkg).expect("write vpkg");
        let project = install_plugin_package(
            &vpkg_path.to_string_lossy(),
            PluginScope::Project,
            &workspace,
            &user_dir,
            false,
        )
        .await
        .expect("install project vpkg");
        assert_eq!(project.scope, PluginScope::Project);
        assert_eq!(
            project.root,
            resolve_workspace(&workspace)
                .expect("resolve workspace")
                .join(".vanora/plugins/project-demo")
        );
        let trusted =
            trusted_plugin_hashes(&user_dir.join("settings.json")).expect("read trusted hashes");
        assert_eq!(trusted.get("project-demo"), Some(&project.sha256));
        assert!(
            read_plugins_lock(&workspace.join(".vanora"))
                .expect("read project lock")
                .plugins
                .contains_key("project-demo")
        );

        let manual_dir = workspace.join(".vanora/plugins/manual");
        write_plugin_dir(&manual_dir, "manual", "0.1.0", json!({"tools": []}));
        let trusted_manual = trust_project_plugin("manual", &workspace, &user_dir)
            .await
            .expect("trust manual project plugin");
        assert_eq!(trusted_manual.id, "manual");
        assert!(trusted_manual.trusted);
        assert_eq!(
            trusted_manual.sha256,
            compute_tree_sha256(&manual_dir).expect("hash manual plugin")
        );
        let trusted =
            trusted_plugin_hashes(&user_dir.join("settings.json")).expect("read trusted hashes");
        assert_eq!(trusted.get("manual"), Some(&trusted_manual.sha256));

        remove_plugin_package("project-demo", PluginScope::Project, &workspace, &user_dir)
            .await
            .expect("remove project plugin");
        let trusted =
            trusted_plugin_hashes(&user_dir.join("settings.json")).expect("read trusted hashes");
        assert!(!trusted.contains_key("project-demo"));
        assert!(matches!(
            trust_project_plugin("missing", &workspace, &user_dir).await,
            Err(PluginPackageError::PluginNotFound(_))
        ));
    }

    #[tokio::test]
    async fn project_plugin_trust_can_be_revoked_individually_and_in_bulk() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let user_dir = temp.path().join("user");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&user_dir).expect("create user dir");
        let canonical_workspace = resolve_workspace(&workspace).expect("resolve workspace");
        let plugins_dir = canonical_workspace.join(".vanora/plugins");
        let alpha_dir = plugins_dir.join("alpha");
        let beta_dir = plugins_dir.join("beta");
        write_plugin_dir(&alpha_dir, "alpha", "0.1.0", json!({"tools": []}));
        write_plugin_dir(&beta_dir, "beta", "0.1.0", json!({"tools": []}));
        let alpha_hash = compute_tree_sha256(&alpha_dir).expect("hash alpha");
        let beta_hash = compute_tree_sha256(&beta_dir).expect("hash beta");
        let settings_path = user_dir.join("settings.json");

        let trusted = set_all_project_plugin_trust(&workspace, &user_dir, true)
            .await
            .expect("bulk trust project plugins");
        assert_eq!(trusted.len(), 2);
        assert!(trusted.iter().all(|plugin| plugin.trusted));
        assert_eq!(trusted[0].id, "alpha");
        assert_eq!(trusted[0].sha256, alpha_hash);
        assert_eq!(trusted[0].workspace, canonical_workspace);
        assert_eq!(trusted[1].id, "beta");
        assert_eq!(trusted[1].sha256, beta_hash);
        let saved = trusted_plugin_hashes(&settings_path).expect("read trusted hashes");
        assert_eq!(saved.get("alpha"), Some(&alpha_hash));
        assert_eq!(saved.get("beta"), Some(&beta_hash));

        let untrusted = set_project_plugin_trust("alpha", &workspace, &user_dir, false)
            .await
            .expect("untrust alpha");
        assert_eq!(untrusted.id, "alpha");
        assert_eq!(untrusted.sha256, alpha_hash);
        assert!(!untrusted.trusted);
        assert_eq!(untrusted.workspace, canonical_workspace);
        let saved = trusted_plugin_hashes(&settings_path).expect("read trusted hashes");
        assert!(!saved.contains_key("alpha"));
        assert_eq!(saved.get("beta"), Some(&beta_hash));

        assert!(matches!(
            set_project_plugin_trust("missing", &workspace, &user_dir, false).await,
            Err(PluginPackageError::PluginNotFound(_))
        ));

        let revoked = set_all_project_plugin_trust(&workspace, &user_dir, false)
            .await
            .expect("bulk untrust project plugins");
        assert_eq!(revoked.len(), 2);
        assert!(revoked.iter().all(|plugin| !plugin.trusted));
        let saved = trusted_plugin_hashes(&settings_path).expect("read trusted hashes");
        assert!(!saved.contains_key("alpha"));
        assert!(!saved.contains_key("beta"));

        let empty_workspace = temp.path().join("empty-workspace");
        fs::create_dir_all(&empty_workspace).expect("create empty workspace");
        assert!(
            set_all_project_plugin_trust(&empty_workspace, &user_dir, true)
                .await
                .expect("bulk trust empty workspace")
                .is_empty()
        );
        assert!(
            set_all_project_plugin_trust(&empty_workspace, &user_dir, false)
                .await
                .expect("bulk untrust empty workspace")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn set_plugin_package_enabled_persists_lock_state_per_scope() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let user_dir = temp.path().join("user");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&user_dir).expect("create user dir");
        let project_lock_dir = workspace
            .canonicalize()
            .expect("canonical workspace")
            .join(".vanora");

        let global_source = temp.path().join("source-global-toggle");
        write_plugin_dir(
            &global_source,
            "scoped-toggle",
            "0.1.0",
            json!({"tools": []}),
        );
        let installed = install_plugin_package(
            &global_source.to_string_lossy(),
            PluginScope::Global,
            &workspace,
            &user_dir,
            false,
        )
        .await
        .expect("install global plugin");
        assert!(installed.enabled);
        let initial_global = read_plugins_lock(&user_dir)
            .expect("read global lock")
            .plugins
            .remove("scoped-toggle")
            .expect("global lock entry");
        assert!(initial_global.enabled);

        let error = set_plugin_package_enabled(
            "scoped-toggle",
            PluginScope::Project,
            &workspace,
            &user_dir,
            false,
        )
        .await
        .expect_err("global-only plugin must be missing from project scope");
        match error {
            PluginPackageError::PluginNotFound(message) => {
                assert!(message.contains("project"), "unexpected message: {message}");
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(
            read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("scoped-toggle")
                .expect("global lock entry")
                .enabled
        );

        set_plugin_package_enabled(
            "scoped-toggle",
            PluginScope::Global,
            &workspace,
            &user_dir,
            false,
        )
        .await
        .expect("disable global plugin");
        let raw_global_lock =
            fs::read_to_string(user_dir.join("plugins.lock")).expect("read raw global lock");
        let raw_global_lock: Value =
            serde_json::from_str(&raw_global_lock).expect("parse raw global lock");
        assert_eq!(
            raw_global_lock["plugins"]["scoped-toggle"]["enabled"],
            false
        );
        let disabled_global = read_plugins_lock(&user_dir)
            .expect("read global lock")
            .plugins
            .remove("scoped-toggle")
            .expect("global lock entry");
        assert!(!disabled_global.enabled);
        assert_eq!(disabled_global.version, initial_global.version);
        assert_eq!(disabled_global.source, initial_global.source);
        assert_eq!(disabled_global.sha256, initial_global.sha256);
        assert_eq!(
            disabled_global.approved_permissions_hash,
            initial_global.approved_permissions_hash
        );
        set_plugin_package_enabled(
            "scoped-toggle",
            PluginScope::Global,
            &workspace,
            &user_dir,
            true,
        )
        .await
        .expect("re-enable global plugin");
        assert!(
            read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("scoped-toggle")
                .expect("global lock entry")
                .enabled
        );

        let project_source = temp.path().join("source-project-toggle");
        write_plugin_dir(
            &project_source,
            "scoped-toggle",
            "0.2.0",
            json!({"tools": []}),
        );
        let project = install_plugin_package(
            &project_source.to_string_lossy(),
            PluginScope::Project,
            &workspace,
            &user_dir,
            false,
        )
        .await
        .expect("install project plugin");
        assert!(project.enabled);
        let initial_project = read_plugins_lock(&project_lock_dir)
            .expect("read project lock")
            .plugins
            .remove("scoped-toggle")
            .expect("project lock entry");
        assert!(initial_project.enabled);

        set_plugin_package_enabled(
            "scoped-toggle",
            PluginScope::Project,
            &workspace,
            &user_dir,
            false,
        )
        .await
        .expect("disable project plugin");
        let raw_project_lock = fs::read_to_string(project_lock_dir.join("plugins.lock"))
            .expect("read raw project lock");
        let raw_project_lock: Value =
            serde_json::from_str(&raw_project_lock).expect("parse raw project lock");
        assert_eq!(
            raw_project_lock["plugins"]["scoped-toggle"]["enabled"],
            false
        );
        let disabled_project = read_plugins_lock(&project_lock_dir)
            .expect("read project lock")
            .plugins
            .remove("scoped-toggle")
            .expect("project lock entry");
        assert!(!disabled_project.enabled);
        assert_eq!(disabled_project.version, initial_project.version);
        assert_eq!(disabled_project.source, initial_project.source);
        assert_eq!(disabled_project.sha256, initial_project.sha256);
        assert_eq!(
            disabled_project.approved_permissions_hash,
            initial_project.approved_permissions_hash
        );
        assert!(
            read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("scoped-toggle")
                .expect("global lock entry")
                .enabled,
            "project toggle must not change global lock"
        );
        let trusted =
            trusted_plugin_hashes(&user_dir.join("settings.json")).expect("read trusted hashes");
        assert_eq!(trusted.get("scoped-toggle"), Some(&project.sha256));

        set_plugin_package_enabled(
            "scoped-toggle",
            PluginScope::Project,
            &workspace,
            &user_dir,
            true,
        )
        .await
        .expect("re-enable project plugin");
        assert!(
            read_plugins_lock(&project_lock_dir)
                .expect("read project lock")
                .plugins
                .get("scoped-toggle")
                .expect("project lock entry")
                .enabled
        );

        set_plugin_package_enabled(
            "scoped-toggle",
            PluginScope::Global,
            &workspace,
            &user_dir,
            false,
        )
        .await
        .expect("disable global plugin again");
        assert!(
            !read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("scoped-toggle")
                .expect("global lock entry")
                .enabled
        );
        assert!(
            read_plugins_lock(&project_lock_dir)
                .expect("read project lock")
                .plugins
                .get("scoped-toggle")
                .expect("project lock entry")
                .enabled,
            "global toggle must not change project lock"
        );
    }

    #[tokio::test]
    async fn set_plugin_package_enabled_reports_missing_plugin_and_invalid_id() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let user_dir = temp.path().join("user");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&user_dir).expect("create user dir");
        let project_lock_dir = workspace
            .canonicalize()
            .expect("canonical workspace")
            .join(".vanora");

        for (scope, label, lock_dir) in [
            (PluginScope::Global, "global", user_dir.as_path()),
            (PluginScope::Project, "project", project_lock_dir.as_path()),
        ] {
            let error =
                set_plugin_package_enabled("missing-toggle", scope, &workspace, &user_dir, false)
                    .await
                    .expect_err("missing plugin must fail");
            match error {
                PluginPackageError::PluginNotFound(message) => {
                    assert!(
                        message.contains("missing-toggle"),
                        "unexpected message: {message}"
                    );
                    assert!(message.contains(label), "unexpected message: {message}");
                }
                other => panic!("unexpected error: {other}"),
            }
            assert!(
                !read_plugins_lock(lock_dir)
                    .expect("read lock")
                    .plugins
                    .contains_key("missing-toggle")
            );
        }
        assert!(!user_dir.join("plugins.lock").exists());
        assert!(!project_lock_dir.join("plugins.lock").exists());

        let error =
            set_plugin_package_enabled("../bad", PluginScope::Global, &workspace, &user_dir, false)
                .await
                .expect_err("invalid plugin id must fail");
        assert!(
            matches!(error, PluginPackageError::InvalidPluginId(_)),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn url_fetch_accepts_loopback_and_rejects_plain_http_remote() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let user_dir = temp.path().join("user");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&user_dir).expect("create user dir");
        let archive = encode_vpkg(
            "url-demo",
            "0.1.0",
            vec![
                (
                    "plugin.json".to_owned(),
                    manifest_json("url-demo", "0.1.0", json!({"tools": []})),
                ),
                ("plugin.wasm".to_owned(), b"component".to_vec()),
            ],
        )
        .expect("encode vpkg");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind test HTTP server");
        let address = listener.local_addr().expect("test server address");
        let body = archive;
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.expect("accept request");
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket
                .write_all(headers.as_bytes())
                .await
                .expect("write response headers");
            socket.write_all(&body).await.expect("write response body");
            socket.shutdown().await.expect("close response");
        });

        let url = format!("http://{address}/url-demo.vpkg");
        let installed =
            install_plugin_package(&url, PluginScope::Global, &workspace, &user_dir, false)
                .await
                .expect("install loopback URL package");
        server.await.expect("join test HTTP server");
        assert_eq!(installed.id, "url-demo");
        assert_eq!(installed.source, url);
        assert_eq!(installed.root, user_dir.join("plugins/url-demo"));

        assert!(matches!(
            install_plugin_package(
                "http://example.com/url-demo.vpkg",
                PluginScope::Global,
                &workspace,
                &user_dir,
                false,
            )
            .await,
            Err(PluginPackageError::UnsupportedSource(_))
        ));
        let missing = temp.path().join("missing.vpkg");
        assert!(matches!(
            install_plugin_package(
                &missing.to_string_lossy(),
                PluginScope::Global,
                &workspace,
                &user_dir,
                false,
            )
            .await,
            Err(PluginPackageError::SourceNotFound(_))
        ));
        assert!(matches!(
            install_plugin_package(
                "relative.vpkg",
                PluginScope::Global,
                &workspace,
                &user_dir,
                false,
            )
            .await,
            Err(PluginPackageError::InvalidRequest(_))
        ));
    }
}
