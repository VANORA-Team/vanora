//! `vanora plugin` package manager and WebAssembly plugin developer toolchain.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    time::{Duration, SystemTime},
};

use crate::runtime::plugins::{
    LockedPluginEntry, MAX_PACKAGE_BYTES as MAX_VPKG_BYTES, PluginResources, merge_trusted_plugins,
    project_plugin_hashes, read_plugins_lock, remove_trusted_plugins, sign_plugin_package,
    trusted_plugin_hashes, validate_package_id as validate_plugin_id,
    validate_package_path as validate_archive_rel_path, write_plugins_lock,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::cli::{daemon::live_daemon_endpoint, load_workspace_settings, user_config_dir};

/// Magic header prefix identifying a v1 `.vpkg` plugin archive.
pub const VPKG_MAGIC: &[u8; 5] = b"VPKG\x01";

const DEFAULT_TOKEN_ENV: &str = "VANORA_SERVER_TOKEN";

#[derive(Debug, Parser)]
#[command(
    name = "vanora plugin",
    bin_name = "vanora plugin",
    version,
    about = "Scaffold, pack, install, inspect, and develop Vanora plugins"
)]
struct PluginArgs {
    /// Directory for Vanora configuration, settings, and global plugins.
    #[arg(long, global = true, value_name = "DIR")]
    agent_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: PluginSubcommand,
}

#[derive(Debug, Subcommand)]
enum PluginSubcommand {
    /// Scaffold a new Rust WebAssembly plugin crate.
    New {
        /// Plugin identifier (for example `demo-plug`).
        name: String,
        /// Parent directory in which `<name>/` is created.
        #[arg(long, default_value = ".", value_name = "DIR")]
        dir: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Validate and deterministically package a plugin directory into a `.vpkg` archive.
    Pack {
        /// Plugin root directory containing `plugin.json`.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Output `.vpkg` path (defaults to `<id>-<version>.vpkg`).
        #[arg(short = 'o', long = "output", value_name = "OUT.vpkg")]
        output: Option<PathBuf>,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Write a detached Ed25519 signature for a plugin directory.
    Sign {
        /// Plugin root directory containing plugin.json.
        path: PathBuf,
        /// Trust-store name for the signer.
        #[arg(long)]
        signer: String,
        /// Path to the signer's PKCS#8 DER private key, stored outside the plugin.
        #[arg(long)]
        key: PathBuf,
    },
    /// Install a plugin from a local `.vpkg`, directory, HTTPS URL, or `github:owner/repo@tag`.
    Add {
        /// Package source path, URL, or `github:owner/repo@tag`.
        source: String,
        /// Install into `<workspace>/.vanora/plugins/<id>` instead of the user global directory.
        #[arg(long)]
        project: bool,
        /// Workspace root used with `--project`.
        #[arg(long, default_value = ".", value_name = "DIR")]
        workspace: PathBuf,
        /// Approve new or escalated plugin permissions without prompting.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Uninstall an installed plugin and remove its lock entry.
    Remove {
        /// Installed plugin identifier.
        id: String,
        /// Remove from `<workspace>/.vanora/plugins/<id>`.
        #[arg(long)]
        project: bool,
        /// Workspace root used with `--project`.
        #[arg(long, default_value = ".", value_name = "DIR")]
        workspace: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Mark a plugin enabled in `plugins.lock`.
    Enable {
        /// Plugin identifier.
        id: String,
        /// Update `<workspace>/.vanora/plugins.lock`.
        #[arg(long)]
        project: bool,
        /// Workspace root used with `--project`.
        #[arg(long, default_value = ".", value_name = "DIR")]
        workspace: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Mark a plugin disabled in `plugins.lock`.
    Disable {
        /// Plugin identifier.
        id: String,
        /// Update `<workspace>/.vanora/plugins.lock`.
        #[arg(long)]
        project: bool,
        /// Workspace root used with `--project`.
        #[arg(long, default_value = ".", value_name = "DIR")]
        workspace: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// List discovered and locked plugins.
    List {
        /// Show only project-scoped plugins.
        #[arg(long)]
        project: bool,
        /// Workspace root for project plugin discovery.
        #[arg(long, default_value = ".", value_name = "DIR")]
        workspace: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Show detailed metadata, hashes, trust, and permissions for one plugin.
    Info {
        /// Plugin identifier.
        id: String,
        /// Inspect only project-scoped plugins.
        #[arg(long)]
        project: bool,
        /// Workspace root for project plugin discovery.
        #[arg(long, default_value = ".", value_name = "DIR")]
        workspace: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Compute the current hash of a project plugin and save it into user `trustedPlugins`.
    Trust {
        /// Project plugin identifier.
        id: String,
        /// Workspace root containing `.vanora/plugins/<id>`.
        #[arg(long, default_value = ".", value_name = "DIR")]
        workspace: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Trigger live plugin reload on a running Vanora server or local daemon.
    Reload {
        /// Server base URL (defaults to `$VANORA_SERVER_URL` or active local daemon).
        #[arg(long, value_name = "URL")]
        server: Option<String>,
        /// Explicit owner bearer token (overrides `--token-env`).
        #[arg(long)]
        token: Option<String>,
        /// Environment variable holding the server owner bearer token.
        #[arg(long, default_value = DEFAULT_TOKEN_ENV, value_name = "ENV")]
        token_env: String,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Re-fetch and update one or all plugins recorded in `plugins.lock`.
    Update {
        /// Optional plugin identifier (updates all locked plugins when omitted).
        id: Option<String>,
        /// Update project-scoped plugins in `<workspace>/.vanora`.
        #[arg(long)]
        project: bool,
        /// Workspace root used with `--project`.
        #[arg(long, default_value = ".", value_name = "DIR")]
        workspace: PathBuf,
        /// Approve changed plugin permissions without prompting.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Build a Rust WebAssembly plugin, sync `plugin.wasm`, and optionally watch for changes.
    Dev {
        /// Plugin crate directory containing `plugin.json`.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Run a single build + sync pass and exit cleanly.
        #[arg(long)]
        once: bool,
        /// Optional running Vanora server URL to reload after each build.
        #[arg(long, value_name = "URL")]
        server: Option<String>,
        /// Explicit owner bearer token (overrides `--token-env`).
        #[arg(long)]
        token: Option<String>,
        /// Environment variable holding the server owner bearer token.
        #[arg(long, default_value = DEFAULT_TOKEN_ENV, value_name = "ENV")]
        token_env: String,
    },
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
struct ManifestDoc {
    api_version: u32,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    version: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    runtime: Option<ManifestRuntimeDoc>,
    #[serde(default)]
    provides: Vec<String>,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default = "empty_object")]
    permissions: Value,
    #[serde(default)]
    resources: PluginResources,
}

fn empty_object() -> Value {
    json!({})
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestRuntimeDoc {
    kind: String,
    #[serde(default)]
    entry: Option<PathBuf>,
    #[serde(default)]
    command: Option<Vec<String>>,
}

impl ManifestDoc {
    fn resolved_id(&self) -> Result<String> {
        let raw = self
            .id
            .as_deref()
            .or(self.name.as_deref())
            .ok_or_else(|| anyhow!("plugin.json must declare `id` or `name`"))?;
        validate_plugin_id(raw)?;
        if let (Some(id), Some(name)) = (&self.id, &self.name)
            && id != name
        {
            validate_plugin_id(name)?;
        }
        Ok(raw.to_owned())
    }

    fn resolved_name(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.id.clone())
            .unwrap_or_default()
    }

    fn runtime_kind(&self) -> &str {
        self.runtime
            .as_ref()
            .map(|rt| rt.kind.as_str())
            .unwrap_or("none")
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginInspectRecord {
    id: String,
    name: String,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    runtime_kind: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    package_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    root: Option<PathBuf>,
    installed: bool,
    locked: bool,
    enabled: bool,
    trusted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approved_permissions_hash: Option<String>,
    provides: Vec<String>,
    requires: Vec<String>,
    permissions: Value,
}

pub async fn run(argv: impl IntoIterator<Item = OsString>) -> Result<ExitCode> {
    let args = PluginArgs::parse_from(argv);
    if args.agent_dir.is_some() {
        crate::runtime::set_agent_dir_override(args.agent_dir.clone());
    }
    match args.command {
        PluginSubcommand::New { name, dir, json } => cmd_new(&name, &dir, json),
        PluginSubcommand::Pack { path, output, json } => cmd_pack(&path, output.as_deref(), json),
        PluginSubcommand::Sign { path, signer, key } => {
            let path = path.canonicalize().context("resolve plugin directory")?;
            let key = key.canonicalize().context("resolve signing key path")?;
            ensure!(
                !key.starts_with(&path),
                "the signing key must be outside the plugin directory"
            );
            let manifest = path.join("plugin.json");
            parse_and_validate_manifest_bytes(
                &fs::read(&manifest)?,
                &manifest.display().to_string(),
            )?;
            let files = collect_package_entries(&path, true)?;
            let public_key = sign_plugin_package(&path, &files, &signer, &fs::read(key)?)?;
            println!("{}", json!({"signer": signer, "publicKey": public_key}));
            Ok(ExitCode::SUCCESS)
        }
        PluginSubcommand::Add {
            source,
            project,
            workspace,
            yes,
            json,
        } => cmd_add(&source, project, &workspace, yes, json).await,
        PluginSubcommand::Remove {
            id,
            project,
            workspace,
            json,
        } => cmd_remove(&id, project, &workspace, json),
        PluginSubcommand::Enable {
            id,
            project,
            workspace,
            json,
        } => cmd_set_enabled(&id, true, project, &workspace, json),
        PluginSubcommand::Disable {
            id,
            project,
            workspace,
            json,
        } => cmd_set_enabled(&id, false, project, &workspace, json),
        PluginSubcommand::List {
            project,
            workspace,
            json,
        } => cmd_list(project, &workspace, json),
        PluginSubcommand::Info {
            id,
            project,
            workspace,
            json,
        } => cmd_info(&id, project, &workspace, json),
        PluginSubcommand::Trust {
            id,
            workspace,
            json,
        } => cmd_trust(&id, &workspace, json),
        PluginSubcommand::Reload {
            server,
            token,
            token_env,
            json,
        } => cmd_reload(server.as_deref(), token.as_deref(), &token_env, json).await,
        PluginSubcommand::Update {
            id,
            project,
            workspace,
            yes,
            json,
        } => cmd_update(id.as_deref(), project, &workspace, yes, json).await,
        PluginSubcommand::Dev {
            path,
            once,
            server,
            token,
            token_env,
        } => cmd_dev(&path, once, server.as_deref(), token.as_deref(), &token_env).await,
    }
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn write_canonical_json(value: &Value, buf: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_writer(buf, value)?;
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
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            buf.push(b'{');
            for (idx, (key, val)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    buf.push(b',');
                }
                serde_json::to_writer(&mut *buf, key)?;
                buf.push(b':');
                write_canonical_json(val, buf)?;
            }
            buf.push(b'}');
        }
    }
    Ok(())
}

pub(crate) fn canonical_permissions_hash(permissions: &Value) -> Result<String> {
    let mut canonical = Vec::new();
    write_canonical_json(permissions, &mut canonical)?;
    Ok(sha256_prefixed(&canonical))
}

fn parse_and_validate_manifest_bytes(
    raw: &[u8],
    context_label: &str,
) -> Result<(ManifestDoc, Value)> {
    let raw_value: Value =
        serde_json::from_slice(raw).with_context(|| format!("invalid JSON in {context_label}"))?;
    let doc: ManifestDoc = serde_json::from_slice(raw)
        .with_context(|| format!("invalid plugin manifest in {context_label}"))?;
    ensure!(
        matches!(doc.api_version, 1 | 2),
        "{context_label}: unsupported apiVersion {} (expected 1 or 2)",
        doc.api_version
    );
    let _ = doc.resolved_id()?;
    ensure!(
        !doc.version.trim().is_empty(),
        "{context_label}: version must not be empty"
    );
    if let Some(runtime) = &doc.runtime {
        match runtime.kind.as_str() {
            "wasm" | "inprocess-quickjs" => {
                let entry = runtime.entry.as_ref().ok_or_else(|| {
                    anyhow!(
                        "{context_label}: runtime kind {:?} requires `entry`",
                        runtime.kind
                    )
                })?;
                let entry_str = entry
                    .to_str()
                    .ok_or_else(|| anyhow!("{context_label}: runtime.entry must be UTF-8"))?;
                let normalized = entry_str.strip_prefix("./").unwrap_or(entry_str);
                validate_archive_rel_path(normalized)
                    .with_context(|| format!("{context_label}: invalid runtime.entry"))?;
            }
            "process" => {
                let command = runtime.command.as_ref().ok_or_else(|| {
                    anyhow!("{context_label}: process runtime requires `command`")
                })?;
                ensure!(
                    !command.is_empty() && !command[0].trim().is_empty(),
                    "{context_label}: process runtime command must not be empty"
                );
            }
            other => bail!("{context_label}: unsupported runtime kind {other:?}"),
        }
    }
    ensure!(
        doc.permissions.is_object(),
        "{context_label}: `permissions` must be a JSON object"
    );
    let permissions = raw_value
        .get("permissions")
        .cloned()
        .unwrap_or_else(|| doc.permissions.clone());
    Ok((doc, permissions))
}

fn verify_runtime_entry_exists(root: &Path, doc: &ManifestDoc) -> Result<()> {
    if let Some(runtime) = &doc.runtime
        && let Some(entry) = &runtime.entry
    {
        let entry_str = entry
            .to_str()
            .ok_or_else(|| anyhow!("runtime.entry must be UTF-8"))?;
        let normalized = entry_str.strip_prefix("./").unwrap_or(entry_str);
        validate_archive_rel_path(normalized)?;
        let full = root.join(normalized);
        let meta = fs::symlink_metadata(&full).with_context(|| {
            format!(
                "declared runtime.entry {:?} does not exist inside {}",
                normalized,
                root.display()
            )
        })?;
        ensure!(
            meta.is_file(),
            "declared runtime.entry {:?} must be a regular file",
            normalized
        );
    }
    Ok(())
}

/// Validated `resources.imAdapter` relative path, if the manifest declares one.
fn validated_im_adapter_path(
    context_label: &str,
    doc: &ManifestDoc,
    permissions: &Value,
) -> Result<Option<String>> {
    let Some(declared) = doc.resources.im_adapter.as_deref() else {
        return Ok(None);
    };
    let declared = declared
        .to_str()
        .ok_or_else(|| anyhow!("{context_label}: resources.imAdapter must be UTF-8"))?;
    let normalized = declared.strip_prefix("./").unwrap_or(declared);
    validate_archive_rel_path(normalized)
        .with_context(|| format!("{context_label}: invalid resources.imAdapter"))?;
    let seams = permissions.get("seams").and_then(Value::as_array);
    ensure!(
        seams
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|seam| seam.replace('-', "_") == "im_channel"),
        "{context_label}: resources.imAdapter requires \"im_channel\" in permissions.seams"
    );
    Ok(Some(normalized.to_owned()))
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
) -> Result<Vec<(String, Vec<u8>)>> {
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
) -> Result<()> {
    let mut dir_entries = fs::read_dir(dir)
        .with_context(|| format!("read plugin directory {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("list entries in {}", dir.display()))?;
    dir_entries.sort_by_key(|entry| entry.file_name());

    for entry in dir_entries {
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .with_context(|| format!("path {} escaped {}", path.display(), root.display()))?;
        let rel_slash = rel
            .components()
            .map(|comp| {
                comp.as_os_str()
                    .to_str()
                    .ok_or_else(|| anyhow!("plugin path is not valid UTF-8: {}", path.display()))
            })
            .collect::<Result<Vec<_>>>()?
            .join("/");
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        if filter_pack_excludes && should_exclude_pack_entry(&rel_slash, file_type.is_dir()) {
            continue;
        }
        ensure!(
            !file_type.is_symlink(),
            "plugin package must not contain symlinks: {}",
            path.display()
        );
        if file_type.is_dir() {
            collect_package_entries_rec(root, &path, filter_pack_excludes, out, total_bytes)?;
            continue;
        }
        ensure!(
            file_type.is_file(),
            "plugin package contains non-regular file: {}",
            path.display()
        );
        validate_archive_rel_path(&rel_slash)?;
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        *total_bytes = total_bytes
            .checked_add(bytes.len())
            .ok_or_else(|| anyhow!("plugin package size overflow"))?;
        ensure!(
            *total_bytes <= MAX_VPKG_BYTES,
            "plugin package exceeds maximum unpacked size of {MAX_VPKG_BYTES} bytes"
        );
        out.push((rel_slash, bytes));
    }
    Ok(())
}

/// Computes the canonical ADR-026 package digest over sorted `(relative_path, bytes)` entries.
pub(crate) fn compute_entries_tree_sha256(entries: &[(String, Vec<u8>)]) -> String {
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
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn compute_tree_sha256(root: &Path) -> Result<String> {
    let entries = collect_package_entries(root, false)?;
    Ok(compute_entries_tree_sha256(&entries))
}

/// Encodes sorted `(relative_path, bytes)` entries into a deterministic zstd `.vpkg` archive.
pub(crate) fn encode_vpkg(
    id: &str,
    version: &str,
    mut entries: Vec<(String, Vec<u8>)>,
) -> Result<Vec<u8>> {
    validate_plugin_id(id)?;
    ensure!(
        !version.trim().is_empty(),
        "plugin version must not be empty"
    );
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut seen = BTreeSet::new();
    let mut total_bytes = 0usize;
    let mut metas = Vec::with_capacity(entries.len());
    for (rel, bytes) in &entries {
        validate_archive_rel_path(rel)?;
        ensure!(
            seen.insert(rel.clone()),
            "duplicate archive entry path {rel:?}"
        );
        total_bytes = total_bytes
            .checked_add(bytes.len())
            .ok_or_else(|| anyhow!("archive payload size overflow"))?;
        ensure!(
            total_bytes <= MAX_VPKG_BYTES,
            "archive payload exceeds maximum limit of {MAX_VPKG_BYTES} bytes"
        );
        metas.push(VpkgFileMeta {
            path: rel.clone(),
            size: bytes.len() as u64,
            sha256: sha256_prefixed(bytes),
        });
    }
    ensure!(
        seen.contains("plugin.json"),
        ".vpkg archive must contain plugin.json at its root"
    );

    let header = VpkgHeader {
        format_version: 1,
        id: id.to_owned(),
        version: version.to_owned(),
        files: metas,
    };
    let mut header_bytes = Vec::new();
    let header_value = serde_json::to_value(&header)?;
    write_canonical_json(&header_value, &mut header_bytes)?;
    let header_len =
        u32::try_from(header_bytes.len()).context("vpkg header exceeds u32 maximum byte length")?;

    let mut payload = Vec::with_capacity(4 + header_bytes.len() + total_bytes);
    payload.extend_from_slice(&header_len.to_le_bytes());
    payload.extend_from_slice(&header_bytes);
    for (_, bytes) in &entries {
        payload.extend_from_slice(bytes);
    }
    ensure!(
        payload.len() <= MAX_VPKG_BYTES,
        "uncompressed vpkg payload exceeds {MAX_VPKG_BYTES} bytes"
    );

    let compressed =
        zstd::encode_all(payload.as_slice(), 3).context("compress .vpkg payload with zstd")?;
    let mut archive = Vec::with_capacity(VPKG_MAGIC.len() + compressed.len());
    archive.extend_from_slice(VPKG_MAGIC);
    archive.extend_from_slice(&compressed);
    Ok(archive)
}

/// Decodes and validates a `.vpkg` archive, enforcing bounds and path-safety checks.
fn decode_vpkg(raw: &[u8]) -> Result<UnpackedVpkg> {
    ensure!(
        raw.len() <= MAX_VPKG_BYTES,
        ".vpkg archive exceeds {MAX_VPKG_BYTES} bytes"
    );
    ensure!(
        raw.len() > VPKG_MAGIC.len() && &raw[..VPKG_MAGIC.len()] == VPKG_MAGIC,
        "invalid .vpkg magic header (expected VPKG\\x01)"
    );

    let mut decoder =
        zstd::Decoder::new(&raw[VPKG_MAGIC.len()..]).context("initialize zstd decoder")?;
    let mut payload = Vec::new();
    decoder
        .by_ref()
        .take((MAX_VPKG_BYTES + 1) as u64)
        .read_to_end(&mut payload)
        .context("decompress .vpkg archive")?;
    ensure!(
        payload.len() <= MAX_VPKG_BYTES,
        "uncompressed .vpkg payload exceeds {MAX_VPKG_BYTES} bytes"
    );
    ensure!(
        payload.len() >= 4,
        "truncated .vpkg payload (missing header length)"
    );

    let header_len = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    let header_end = 4usize
        .checked_add(header_len)
        .ok_or_else(|| anyhow!("invalid .vpkg header length"))?;
    ensure!(
        header_end <= payload.len(),
        "truncated .vpkg header ({header_len} bytes)"
    );

    let header: VpkgHeader =
        serde_json::from_slice(&payload[4..header_end]).context("decode .vpkg header JSON")?;
    ensure!(
        header.format_version == 1,
        "unsupported .vpkg formatVersion {} (expected 1)",
        header.format_version
    );
    validate_plugin_id(&header.id)?;
    ensure!(
        !header.version.trim().is_empty(),
        ".vpkg header version must not be empty"
    );

    let mut cursor = header_end;
    let mut prev_path: Option<&str> = None;
    let mut files = Vec::with_capacity(header.files.len());
    for meta in &header.files {
        validate_archive_rel_path(&meta.path)?;
        if let Some(prev) = prev_path {
            ensure!(
                prev < meta.path.as_str(),
                ".vpkg file entries must be strictly sorted and unique ({prev:?} vs {:?})",
                meta.path
            );
        }
        prev_path = Some(&meta.path);
        let size = usize::try_from(meta.size).context(".vpkg entry size overflow")?;
        let next = cursor
            .checked_add(size)
            .ok_or_else(|| anyhow!(".vpkg entry offset overflow"))?;
        ensure!(
            next <= payload.len(),
            "truncated .vpkg file data for {:?}",
            meta.path
        );
        let slice = &payload[cursor..next];
        let actual_hash = sha256_prefixed(slice);
        ensure!(
            actual_hash == meta.sha256,
            "checksum mismatch for {:?} (expected {}, got {actual_hash})",
            meta.path,
            meta.sha256
        );
        files.push((meta.path.clone(), slice.to_vec()));
        cursor = next;
    }
    ensure!(
        cursor == payload.len(),
        "trailing bytes ({}) at end of .vpkg payload",
        payload.len() - cursor
    );
    ensure!(
        files.iter().any(|(path, _)| path == "plugin.json"),
        ".vpkg archive does not contain plugin.json"
    );

    Ok(UnpackedVpkg { header, files })
}

fn starter_wasm_bytes(name: &str) -> Result<Vec<u8>> {
    let registrations = json!({
        "tools": [],
        "commands": [{
            "name": name,
            "description": format!("Run the {name} starter command.")
        }],
        "events": [],
        "seams": [],
        "tuiPanels": []
    });
    let spec = crate::wasm_host::ScriptedPluginSpec {
        activate: crate::wasm_host::ScriptedAction::ok(registrations.to_string()),
        default_command: Some(crate::wasm_host::ScriptedAction::ok(
            json!({ "prompt": format!("Hello from {name}!") }).to_string(),
        )),
        ..Default::default()
    };
    crate::wasm_host::build_json_scripted_component(&spec)
        .context("build starter plugin.wasm component")
}

fn to_pascal_case(name: &str) -> String {
    let mut out = String::new();
    for segment in name.split(['-', '_']) {
        let mut chars = segment.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            for ch in chars {
                out.push(ch);
            }
        }
    }
    if out.is_empty() || out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert_str(0, "Plugin");
    }
    out
}

fn detect_sdk_dependency_line(plugin_dir: &Path) -> String {
    if let Ok(explicit) = env::var("VANORA_PLUGIN_SDK_PATH")
        && !explicit.trim().is_empty()
    {
        return format!("vanora-plugin-sdk = {{ path = {:?} }}", explicit.trim());
    }
    if let Ok(parent_abs) = plugin_dir
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()
    {
        let mut ancestor: Option<&Path> = Some(&parent_abs);
        while let Some(candidate) = ancestor {
            let sdk = candidate.join("crates/vanora-plugin-sdk");
            if sdk.join("Cargo.toml").is_file() {
                return format!(
                    "vanora-plugin-sdk = {{ path = {:?} }}",
                    sdk.display().to_string()
                );
            }
            ancestor = candidate.parent();
        }
    }
    "vanora-plugin-sdk = { version = \"0.1.0\" }".to_owned()
}

fn cmd_new(name: &str, dir: &Path, json_out: bool) -> Result<ExitCode> {
    validate_plugin_id(name)?;
    let root = dir.join(name);
    if root.exists() {
        let mut entries = fs::read_dir(&root)
            .with_context(|| format!("inspect existing directory {}", root.display()))?;
        ensure!(
            entries.next().is_none(),
            "destination directory {} already exists and is not empty",
            root.display()
        );
    }
    fs::create_dir_all(root.join("src"))
        .with_context(|| format!("create plugin scaffold directory {}", root.display()))?;

    let manifest = json!({
        "apiVersion": 2,
        "id": name,
        "name": name,
        "version": "0.1.0",
        "description": format!("Vanora WebAssembly plugin {name}."),
        "runtime": {
            "kind": "wasm",
            "entry": "plugin.wasm"
        },
        "permissions": {
            "tools": [],
            "session": "none",
            "fs": false,
            "exec": false
        }
    });
    fs::write(
        root.join("plugin.json"),
        format!("{}\n", serde_json::to_string_pretty(&manifest)?),
    )
    .context("write plugin.json")?;

    let crate_name = format!("vanora-plugin-{}", name.replace('_', "-"));
    let sdk_dep = detect_sdk_dependency_line(&root);
    let cargo_toml = format!(
        "[package]\n\
         name = {crate_name:?}\n\
         version = \"0.1.0\"\n\
         edition = \"2024\"\n\
         license = \"GPL-3.0-or-later\"\n\
         \n\
         [workspace]\n\
         \n\
         [lib]\n\
         crate-type = [\"cdylib\", \"rlib\"]\n\
         \n\
         [dependencies]\n\
         serde = {{ version = \"1\", features = [\"derive\"] }}\n\
         serde_json = \"1\"\n\
         {sdk_dep}\n"
    );
    fs::write(root.join("Cargo.toml"), cargo_toml).context("write Cargo.toml")?;

    let struct_name = format!("{}Plugin", to_pascal_case(name));
    let lib_rs = format!(
        "use vanora_plugin_sdk::{{CommandOutput, CommandSpec, EmptyConfig, Plugin, PluginError, PluginResult, Registrar, SessionCtx, export_plugin}};\n\
         \n\
         #[derive(Default)]\n\
         pub struct {struct_name};\n\
         \n\
         impl Plugin for {struct_name} {{\n\
             type Config = EmptyConfig;\n\
         \n\
             fn register(&self, reg: &mut Registrar, _config: &Self::Config) -> PluginResult<()> {{\n\
                 reg.command(CommandSpec::new({name:?}, \"Run the {name} starter command.\"));\n\
                 Ok(())\n\
             }}\n\
         \n\
             fn execute_command(\n\
                 &self,\n\
                 cmd: &str,\n\
                 args: &str,\n\
                 _ctx: &SessionCtx,\n\
             ) -> PluginResult<CommandOutput> {{\n\
                 if cmd != {name:?} {{\n\
                     return Err(PluginError::unsupported(format!(\"unknown command: {{cmd}}\")));\n\
                 }}\n\
                 let suffix = if args.trim().is_empty() {{\n\
                     String::new()\n\
                 }} else {{\n\
                     format!(\" ({{}})\", args.trim())\n\
                 }};\n\
                 Ok(CommandOutput::prompt(format!(\"Hello from {name}{{suffix}}!\")))\n\
             }}\n\
         }}\n\
         \n\
         export_plugin!({struct_name});\n"
    );
    fs::write(root.join("src/lib.rs"), lib_rs).context("write src/lib.rs")?;

    let readme = format!(
        "# {name}\n\n\
         Vanora v2 WebAssembly plugin (`vanora:plugin@2.0.0`).\n\n\
         ## Develop & Package\n\n\
         ```sh\n\
         vanora plugin dev --once\n\
         vanora plugin pack\n\
         vanora plugin add {name}-0.1.0.vpkg --yes\n\
         ```\n"
    );
    fs::write(root.join("README.md"), readme).context("write README.md")?;

    let wasm = starter_wasm_bytes(name)?;
    fs::write(root.join("plugin.wasm"), wasm).context("write starter plugin.wasm")?;

    if json_out {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "id": name,
                "version": "0.1.0",
                "path": root,
            }))?
        );
    } else {
        println!("Scaffolded plugin {name} at {}", root.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_pack(path: &Path, output: Option<&Path>, json_out: bool) -> Result<ExitCode> {
    let manifest_path = path.join("plugin.json");
    let manifest_raw =
        fs::read(&manifest_path).with_context(|| format!("read {}", manifest_path.display()))?;
    let (doc, permissions) =
        parse_and_validate_manifest_bytes(&manifest_raw, &manifest_path.display().to_string())?;
    verify_runtime_entry_exists(path, &doc)?;
    let id = doc.resolved_id()?;
    let entries = collect_package_entries(path, true)?;
    if let Some(adapter) =
        validated_im_adapter_path(&manifest_path.display().to_string(), &doc, &permissions)?
    {
        ensure!(
            entries.iter().any(|(relative, _)| relative == &adapter),
            "declared resources.imAdapter {adapter:?} must be a regular file included in the package"
        );
    }
    let file_count = entries.len();
    let tree_sha256 = compute_entries_tree_sha256(&entries);
    let archive_bytes = encode_vpkg(&id, &doc.version, entries)?;
    let archive_sha256 = sha256_prefixed(&archive_bytes);

    let out_path = output
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(format!("{id}-{}.vpkg", doc.version)));
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create output directory {}", parent.display()))?;
    }
    fs::write(&out_path, &archive_bytes)
        .with_context(|| format!("write {}", out_path.display()))?;

    if json_out {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "id": id,
                "version": doc.version,
                "output": out_path,
                "sizeBytes": archive_bytes.len(),
                "fileCount": file_count,
                "sha256": archive_sha256,
                "treeSha256": tree_sha256,
            }))?
        );
    } else {
        println!(
            "Packed {} v{} -> {} ({} bytes, {})",
            id,
            doc.version,
            out_path.display(),
            archive_bytes.len(),
            archive_sha256
        );
    }
    Ok(ExitCode::SUCCESS)
}

struct FetchedPackage {
    normalized_source: String,
    files: Vec<(String, Vec<u8>)>,
}

async fn fetch_package_source(source: &str) -> Result<FetchedPackage> {
    if let Some(rest) = source.strip_prefix("github:") {
        let (repo_part, tag) = rest.split_once('@').ok_or_else(|| {
            anyhow!("github source must have the form `github:owner/repo@tag`, got {source:?}")
        })?;
        let (owner, repo) = repo_part.split_once('/').ok_or_else(|| {
            anyhow!("github source must have the form `github:owner/repo@tag`, got {source:?}")
        })?;
        ensure!(
            !owner.is_empty() && !repo.is_empty() && !tag.is_empty() && !repo.contains('/'),
            "invalid github source {source:?}"
        );
        let client = reqwest::Client::builder()
            .user_agent("vanora-plugin-cli")
            .timeout(Duration::from_secs(30))
            .build()
            .context("build HTTP client")?;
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
            let response = client
                .get(url)
                .send()
                .await
                .with_context(|| format!("fetch {url}"))?;
            if response.status().is_success() {
                let bytes = read_bounded_response(response, url).await?;
                let unpacked = decode_vpkg(&bytes)
                    .with_context(|| format!("decode .vpkg downloaded from {url}"))?;
                ensure!(
                    !unpacked.header.id.is_empty(),
                    "empty .vpkg header id from {url}"
                );
                return Ok(FetchedPackage {
                    normalized_source: source.to_owned(),
                    files: unpacked.files,
                });
            }
            last_status = Some(response.status());
        }
        bail!(
            "could not find `{repo}.vpkg` or `plugin.vpkg` in GitHub release {source} (last HTTP status: {last_status:?})"
        );
    }

    if source.starts_with("https://") || source.starts_with("http://") {
        if source.starts_with("http://") {
            let parsed =
                url::Url::parse(source).with_context(|| format!("invalid URL {source}"))?;
            let host = parsed.host_str().unwrap_or_default();
            ensure!(
                matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]"),
                "remote plugin URLs must use https:// (got {source})"
            );
        }
        let client = reqwest::Client::builder()
            .user_agent("vanora-plugin-cli")
            .timeout(Duration::from_secs(30))
            .build()
            .context("build HTTP client")?;
        let response = client
            .get(source)
            .send()
            .await
            .with_context(|| format!("fetch {source}"))?
            .error_for_status()
            .with_context(|| format!("download {source}"))?;
        let bytes = read_bounded_response(response, source).await?;
        let unpacked =
            decode_vpkg(&bytes).with_context(|| format!("decode .vpkg from {source}"))?;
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
    let canonical = local_path
        .canonicalize()
        .with_context(|| format!("resolve plugin source {}", local_path.display()))?;
    let meta = fs::symlink_metadata(&canonical)
        .with_context(|| format!("stat {}", canonical.display()))?;
    if meta.is_dir() {
        let entries = collect_package_entries(&canonical, true)?;
        return Ok(FetchedPackage {
            normalized_source: canonical.display().to_string(),
            files: entries,
        });
    }
    ensure!(
        meta.is_file(),
        "plugin source {} must be a .vpkg file or plugin directory",
        canonical.display()
    );
    let raw = fs::read(&canonical).with_context(|| format!("read {}", canonical.display()))?;
    let unpacked = decode_vpkg(&raw).with_context(|| format!("decode {}", canonical.display()))?;
    Ok(FetchedPackage {
        normalized_source: canonical.display().to_string(),
        files: unpacked.files,
    })
}

async fn read_bounded_response(mut response: reqwest::Response, label: &str) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length() {
        ensure!(
            len <= MAX_VPKG_BYTES as u64,
            "remote .vpkg {label} exceeds {MAX_VPKG_BYTES} bytes ({len} bytes)"
        );
    }
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("stream response body from {label}"))?
    {
        ensure!(
            out.len().saturating_add(chunk.len()) <= MAX_VPKG_BYTES,
            "remote .vpkg {label} exceeds {MAX_VPKG_BYTES} bytes"
        );
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn scope_dirs(project: bool, workspace: &Path, user_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    if project {
        fs::create_dir_all(workspace)
            .with_context(|| format!("access workspace {}", workspace.display()))?;
        let ws = workspace
            .canonicalize()
            .with_context(|| format!("resolve workspace {}", workspace.display()))?;
        let dot_vanora = ws.join(".vanora");
        Ok((dot_vanora.join("plugins"), dot_vanora))
    } else {
        Ok((user_dir.join("plugins"), user_dir.to_path_buf()))
    }
}

fn confirm_permission_escalation(id: &str, permissions: &Value, yes: bool) -> Result<()> {
    if yes {
        return Ok(());
    }
    if io::stdin().is_terminal() && io::stderr().is_terminal() {
        eprintln!(
            "Plugin {id:?} requests updated permissions: {}",
            serde_json::to_string(permissions).unwrap_or_else(|_| "{}".to_owned())
        );
        eprint!("Approve new permissions for {id:?}? [y/N]: ");
        io::stderr().flush()?;
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Ok(());
        }
        bail!("aborted: permission escalation for plugin {id:?} was not approved");
    }
    bail!(
        "plugin {id:?} requested changed permissions ({}); pass --yes to approve permission changes in non-interactive mode",
        serde_json::to_string(permissions).unwrap_or_else(|_| "{}".to_owned())
    )
}

fn write_entries_atomically(
    plugins_parent: &Path,
    id: &str,
    files: &[(String, Vec<u8>)],
    doc: &ManifestDoc,
    im_adapter: Option<&str>,
) -> Result<PathBuf> {
    fs::create_dir_all(plugins_parent)
        .with_context(|| format!("create {}", plugins_parent.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(&format!(".staging-{id}-"))
        .tempdir_in(plugins_parent)
        .with_context(|| format!("create staging directory in {}", plugins_parent.display()))?;

    for (rel, bytes) in files {
        validate_archive_rel_path(rel)?;
        let target = staging.path().join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        // Even distinct portable names can collide on case-insensitive
        // filesystems. Never overwrite one extracted archive entry with another.
        fs::File::options()
            .write(true)
            .create_new(true)
            .open(&target)
            .and_then(|mut file| file.write_all(bytes))
            .with_context(|| format!("write {}", target.display()))?;
    }
    verify_runtime_entry_exists(staging.path(), doc)?;
    if let Some(relative) = im_adapter {
        // Mark the staged adapter executable before the rename: a failure here
        // aborts the install while the current plugin directory is untouched.
        // Only this file changes mode, so the package digest is unaffected.
        crate::runtime::plugins::mark_executable(&staging.path().join(relative))
            .with_context(|| format!("mark resources.imAdapter {relative:?} executable"))?;
    }

    let dest = plugins_parent.join(id);
    let staged_path = staging.keep();
    let backup = plugins_parent.join(format!(".backup-{id}-{}", std::process::id()));
    if backup.exists() {
        let _ = fs::remove_dir_all(&backup);
    }
    let had_existing = dest.exists();
    if had_existing {
        fs::rename(&dest, &backup)
            .with_context(|| format!("stage backup of {}", dest.display()))?;
    }
    if let Err(err) = fs::rename(&staged_path, &dest) {
        if had_existing {
            let _ = fs::rename(&backup, &dest);
        }
        let _ = fs::remove_dir_all(&staged_path);
        return Err(err).with_context(|| format!("activate staged plugin at {}", dest.display()));
    }
    if had_existing {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(dest)
}

struct InstalledSummary {
    id: String,
    version: String,
    source: String,
    root: PathBuf,
    sha256: String,
    approved_permissions_hash: String,
    enabled: bool,
}

async fn install_package_into_scope(
    source: &str,
    expected_id: Option<&str>,
    project: bool,
    workspace: &Path,
    user_dir: &Path,
    yes: bool,
) -> Result<InstalledSummary> {
    let fetched = fetch_package_source(source).await?;
    let (_, manifest_bytes) = fetched
        .files
        .iter()
        .find(|(rel, _)| rel == "plugin.json")
        .ok_or_else(|| anyhow!("package from {source} is missing plugin.json"))?;
    let (doc, permissions) = parse_and_validate_manifest_bytes(manifest_bytes, source)?;
    let id = doc.resolved_id()?;
    if let Some(expected) = expected_id {
        ensure!(
            id == expected,
            "package id {id:?} does not match expected plugin id {expected:?}"
        );
    }

    let im_adapter = validated_im_adapter_path(source, &doc, &permissions)?;
    if let Some(relative) = &im_adapter {
        ensure!(
            fetched.files.iter().any(|(rel, _)| rel == relative),
            "package from {source} declares resources.imAdapter {relative:?} but does not contain it"
        );
    }

    let approved_permissions_hash = canonical_permissions_hash(&permissions)?;
    let (plugins_parent, lock_dir) = scope_dirs(project, workspace, user_dir)?;
    let mut lock = read_plugins_lock(&lock_dir)
        .map_err(|err| anyhow!("read plugins.lock in {}: {err}", lock_dir.display()))?;

    let (enabled, preserved_config) = if let Some(existing) = lock.plugins.get(&id) {
        if !existing.approved_permissions_hash.is_empty()
            && existing.approved_permissions_hash != approved_permissions_hash
        {
            confirm_permission_escalation(&id, &permissions, yes)?;
        }
        (existing.enabled, existing.config.clone())
    } else if plugins_parent.join(&id).join("plugin.json").is_file() {
        let existing_raw = fs::read(plugins_parent.join(&id).join("plugin.json"))?;
        let (_, existing_perms) =
            parse_and_validate_manifest_bytes(&existing_raw, "installed plugin.json")?;
        let existing_perm_hash = canonical_permissions_hash(&existing_perms)?;
        if existing_perm_hash != approved_permissions_hash {
            confirm_permission_escalation(&id, &permissions, yes)?;
        }
        (true, None)
    } else {
        (true, None)
    };

    let installed_root = write_entries_atomically(
        &plugins_parent,
        &id,
        &fetched.files,
        &doc,
        im_adapter.as_deref(),
    )?;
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
    write_plugins_lock(&lock_dir, &lock)
        .map_err(|err| anyhow!("write plugins.lock in {}: {err}", lock_dir.display()))?;

    if project {
        let ws = workspace.canonicalize()?;
        let trust_hash = project_plugin_hashes(&ws)
            .ok()
            .and_then(|pairs| {
                pairs
                    .into_iter()
                    .find(|(name, _)| name == &doc.resolved_name() || name == &id)
                    .map(|(_, hash)| hash)
            })
            .unwrap_or_else(|| tree_sha256.clone());
        let settings_path = user_dir.join("settings.json");
        merge_trusted_plugins(&settings_path, &[(doc.resolved_name(), trust_hash)])
            .context("record trusted project plugin hash")?;
    }

    Ok(InstalledSummary {
        id,
        version: doc.version,
        source: fetched.normalized_source,
        root: installed_root,
        sha256: tree_sha256,
        approved_permissions_hash,
        enabled,
    })
}

async fn cmd_add(
    source: &str,
    project: bool,
    workspace: &Path,
    yes: bool,
    json_out: bool,
) -> Result<ExitCode> {
    let user_dir = user_config_dir()?;
    let summary =
        install_package_into_scope(source, None, project, workspace, &user_dir, yes).await?;
    if json_out {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "id": summary.id,
                "version": summary.version,
                "source": summary.source,
                "scope": if project { "project" } else { "global" },
                "root": summary.root,
                "sha256": summary.sha256,
                "approvedPermissionsHash": summary.approved_permissions_hash,
                "enabled": summary.enabled,
            }))?
        );
    } else {
        println!(
            "Installed {} v{} ({}) at {}",
            summary.id,
            summary.version,
            if project { "project" } else { "global" },
            summary.root.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_remove(id: &str, project: bool, workspace: &Path, json_out: bool) -> Result<ExitCode> {
    validate_plugin_id(id)?;
    let user_dir = user_config_dir()?;
    let (plugins_parent, lock_dir) = scope_dirs(project, workspace, &user_dir)?;
    let plugin_dir = plugins_parent.join(id);
    let mut removed_any = false;
    let mut manifest_name = id.to_owned();

    if plugin_dir.exists() {
        if let Ok(raw) = fs::read(plugin_dir.join("plugin.json"))
            && let Ok((doc, _)) = parse_and_validate_manifest_bytes(&raw, "plugin.json")
        {
            manifest_name = doc.resolved_name();
        }
        fs::remove_dir_all(&plugin_dir)
            .with_context(|| format!("remove {}", plugin_dir.display()))?;
        removed_any = true;
    }

    let mut lock = read_plugins_lock(&lock_dir)
        .map_err(|err| anyhow!("read plugins.lock in {}: {err}", lock_dir.display()))?;
    if lock.plugins.remove(id).is_some() {
        write_plugins_lock(&lock_dir, &lock)
            .map_err(|err| anyhow!("write plugins.lock in {}: {err}", lock_dir.display()))?;
        removed_any = true;
    }

    ensure!(
        removed_any,
        "plugin {id:?} is not installed in {} scope",
        if project { "project" } else { "global" }
    );

    if project {
        let mut names = vec![id.to_owned()];
        if manifest_name != id {
            names.push(manifest_name);
        }
        let settings_path = user_dir.join("settings.json");
        if settings_path.exists() {
            remove_trusted_plugins(&settings_path, &names)
                .context("remove project plugin trust hash")?;
        }
    }

    if json_out {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "id": id,
                "removed": true,
                "scope": if project { "project" } else { "global" },
            }))?
        );
    } else {
        println!("Removed plugin {id}");
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_set_enabled(
    id: &str,
    enabled: bool,
    project: bool,
    workspace: &Path,
    json_out: bool,
) -> Result<ExitCode> {
    validate_plugin_id(id)?;
    let user_dir = user_config_dir()?;
    let (plugins_parent, lock_dir) = scope_dirs(project, workspace, &user_dir)?;
    let mut lock = read_plugins_lock(&lock_dir)
        .map_err(|err| anyhow!("read plugins.lock in {}: {err}", lock_dir.display()))?;

    if let Some(entry) = lock.plugins.get_mut(id) {
        entry.enabled = enabled;
    } else {
        let plugin_dir = plugins_parent.join(id);
        let manifest_path = plugin_dir.join("plugin.json");
        ensure!(
            manifest_path.is_file(),
            "plugin {id:?} is not installed in {} scope",
            if project { "project" } else { "global" }
        );
        let raw = fs::read(&manifest_path)
            .with_context(|| format!("read {}", manifest_path.display()))?;
        let (doc, perms) =
            parse_and_validate_manifest_bytes(&raw, &manifest_path.display().to_string())?;
        let sha256 = compute_tree_sha256(&plugin_dir)?;
        let approved_permissions_hash = canonical_permissions_hash(&perms)?;
        lock.plugins.insert(
            id.to_owned(),
            LockedPluginEntry {
                version: doc.version,
                source: plugin_dir.display().to_string(),
                sha256,
                approved_permissions_hash,
                enabled,
                config: None,
            },
        );
    }

    write_plugins_lock(&lock_dir, &lock)
        .map_err(|err| anyhow!("write plugins.lock in {}: {err}", lock_dir.display()))?;

    if json_out {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "id": id,
                "enabled": enabled,
                "scope": if project { "project" } else { "global" },
            }))?
        );
    } else {
        println!(
            "{} plugin {id}",
            if enabled { "Enabled" } else { "Disabled" }
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn collect_inspected_plugins(
    project_only: bool,
    workspace: &Path,
    user_dir: &Path,
) -> Result<Vec<PluginInspectRecord>> {
    let settings_path = user_dir.join("settings.json");
    let trusted_map = if settings_path.exists() {
        trusted_plugin_hashes(&settings_path).unwrap_or_default()
    } else {
        BTreeMap::new()
    };

    let mut records = Vec::new();
    let mut seen_ids = BTreeSet::new();

    // 1. Project plugins (`<workspace>/.vanora/plugins` + `<workspace>/.vanora/plugins.lock`).
    if let Ok(ws) = workspace.canonicalize() {
        let project_dot = ws.join(".vanora");
        let project_plugins = project_dot.join("plugins");
        let project_lock = read_plugins_lock(&project_dot).unwrap_or_default();
        inspect_directory_scope(
            &project_plugins,
            "project",
            &project_lock.plugins,
            Some(&trusted_map),
            &mut seen_ids,
            &mut records,
        );
        append_lock_only_records(
            "project",
            &project_lock.plugins,
            &mut seen_ids,
            &mut records,
        );
    }

    if !project_only {
        // 2. Settings-configured plugin paths.
        if let Ok((settings, _)) = load_workspace_settings(workspace, user_dir)
            && let Some(paths) = &settings.plugins
        {
            for raw_path in paths {
                let candidate = Path::new(raw_path);
                let resolved = if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    workspace.join(candidate)
                };
                let source_kind = if settings.plugins_from_project {
                    "project"
                } else {
                    "settings"
                };
                inspect_single_plugin_dir(
                    &resolved,
                    source_kind,
                    &BTreeMap::new(),
                    if source_kind == "project" {
                        Some(&trusted_map)
                    } else {
                        None
                    },
                    &mut seen_ids,
                    &mut records,
                );
            }
        }

        // 3. Global plugins (`<user_dir>/plugins` + `<user_dir>/plugins.lock`).
        let global_lock = read_plugins_lock(user_dir).unwrap_or_default();
        inspect_directory_scope(
            &user_dir.join("plugins"),
            "global",
            &global_lock.plugins,
            None,
            &mut seen_ids,
            &mut records,
        );
        append_lock_only_records("global", &global_lock.plugins, &mut seen_ids, &mut records);
    }

    records.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(records)
}

fn inspect_directory_scope(
    plugins_dir: &Path,
    source_kind: &str,
    locked_map: &BTreeMap<String, LockedPluginEntry>,
    trusted_map: Option<&BTreeMap<String, String>>,
    seen_ids: &mut BTreeSet<String>,
    records: &mut Vec<PluginInspectRecord>,
) {
    let Ok(entries) = fs::read_dir(plugins_dir) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        inspect_single_plugin_dir(
            &dir,
            source_kind,
            locked_map,
            trusted_map,
            seen_ids,
            records,
        );
    }
}

fn inspect_single_plugin_dir(
    dir: &Path,
    source_kind: &str,
    locked_map: &BTreeMap<String, LockedPluginEntry>,
    trusted_map: Option<&BTreeMap<String, String>>,
    seen_ids: &mut BTreeSet<String>,
    records: &mut Vec<PluginInspectRecord>,
) {
    let manifest_path = dir.join("plugin.json");
    let Ok(raw) = fs::read(&manifest_path) else {
        return;
    };
    let Ok((doc, permissions)) =
        parse_and_validate_manifest_bytes(&raw, &manifest_path.display().to_string())
    else {
        return;
    };
    let Ok(id) = doc.resolved_id() else {
        return;
    };
    if !seen_ids.insert(id.clone()) {
        return;
    }
    let name = doc.resolved_name();
    let tree_hash = compute_tree_sha256(dir).ok();
    let perm_hash = canonical_permissions_hash(&permissions).ok();
    let locked = locked_map.get(&id);
    let enabled = locked.is_none_or(|entry| entry.enabled);
    let trusted = match trusted_map {
        None => true,
        Some(saved) => tree_hash
            .as_ref()
            .is_some_and(|hash| saved.get(&name) == Some(hash) || saved.get(&id) == Some(hash)),
    };

    records.push(PluginInspectRecord {
        id,
        name,
        version: doc.version.clone(),
        description: doc.description.clone(),
        runtime_kind: doc.runtime_kind().to_owned(),
        source: source_kind.to_owned(),
        package_source: locked.map(|entry| entry.source.clone()),
        root: Some(dir.to_path_buf()),
        installed: true,
        locked: locked.is_some(),
        enabled,
        trusted,
        sha256: tree_hash.or_else(|| locked.map(|entry| entry.sha256.clone())),
        approved_permissions_hash: perm_hash
            .or_else(|| locked.map(|entry| entry.approved_permissions_hash.clone())),
        provides: doc.provides,
        requires: doc.requires,
        permissions,
    });
}

fn append_lock_only_records(
    source_kind: &str,
    locked_map: &BTreeMap<String, LockedPluginEntry>,
    seen_ids: &mut BTreeSet<String>,
    records: &mut Vec<PluginInspectRecord>,
) {
    for (id, entry) in locked_map {
        if !seen_ids.insert(id.clone()) {
            continue;
        }
        records.push(PluginInspectRecord {
            id: id.clone(),
            name: id.clone(),
            version: entry.version.clone(),
            description: None,
            runtime_kind: "unknown".to_owned(),
            source: source_kind.to_owned(),
            package_source: Some(entry.source.clone()),
            root: None,
            installed: false,
            locked: true,
            enabled: entry.enabled,
            trusted: source_kind != "project",
            sha256: Some(entry.sha256.clone()),
            approved_permissions_hash: Some(entry.approved_permissions_hash.clone()),
            provides: Vec::new(),
            requires: Vec::new(),
            permissions: json!({}),
        });
    }
}

fn cmd_list(project_only: bool, workspace: &Path, json_out: bool) -> Result<ExitCode> {
    let user_dir = user_config_dir()?;
    let records = collect_inspected_plugins(project_only, workspace, &user_dir)?;
    if json_out {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "plugins": records,
            }))?
        );
    } else if records.is_empty() {
        println!("No plugins found.");
    } else {
        for rec in &records {
            let status = if rec.enabled { "enabled" } else { "disabled" };
            let trust = if rec.trusted { "trusted" } else { "untrusted" };
            println!(
                "{}\tv{}\t{}\t{}\t{}\t{}",
                rec.id, rec.version, rec.runtime_kind, rec.source, status, trust
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_info(id: &str, project_only: bool, workspace: &Path, json_out: bool) -> Result<ExitCode> {
    validate_plugin_id(id)?;
    let user_dir = user_config_dir()?;
    let records = collect_inspected_plugins(project_only, workspace, &user_dir)?;
    let record = records
        .into_iter()
        .find(|rec| rec.id == id || rec.name == id)
        .ok_or_else(|| anyhow!("plugin {id:?} not found"))?;
    if json_out {
        println!("{}", serde_json::to_string(&record)?);
    } else {
        println!("ID:          {}", record.id);
        println!("Name:        {}", record.name);
        println!("Version:     {}", record.version);
        if let Some(desc) = &record.description {
            println!("Description: {desc}");
        }
        println!("Runtime:     {}", record.runtime_kind);
        println!("Source:      {}", record.source);
        if let Some(root) = &record.root {
            println!("Root:        {}", root.display());
        }
        println!("Enabled:     {}", record.enabled);
        println!("Trusted:     {}", record.trusted);
        if let Some(sha) = &record.sha256 {
            println!("SHA-256:     {sha}");
        }
        println!("Provides:    {}", record.provides.join(", "));
        println!("Requires:    {}", record.requires.join(", "));
        println!(
            "Permissions: {}",
            serde_json::to_string(&record.permissions)?
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_trust(id: &str, workspace: &Path, json_out: bool) -> Result<ExitCode> {
    validate_plugin_id(id)?;
    let user_dir = user_config_dir()?;
    let ws = workspace
        .canonicalize()
        .with_context(|| format!("resolve workspace {}", workspace.display()))?;
    let hashes = project_plugin_hashes(&ws)
        .map_err(|err| anyhow!("hash project plugins in {}: {err}", ws.display()))?;
    let matched = hashes
        .into_iter()
        .find(|(name, _)| name == id)
        .or_else(|| {
            let candidate = ws.join(".vanora/plugins").join(id);
            if candidate.join("plugin.json").is_file() {
                compute_tree_sha256(&candidate)
                    .ok()
                    .map(|hash| (id.to_owned(), hash))
            } else {
                None
            }
        })
        .ok_or_else(|| {
            anyhow!(
                "project plugin {id:?} not found under {}",
                ws.join(".vanora/plugins").display()
            )
        })?;

    let settings_path = user_dir.join("settings.json");
    merge_trusted_plugins(&settings_path, std::slice::from_ref(&matched))
        .context("save trustedPlugins in user settings.json")?;

    if json_out {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "id": matched.0,
                "sha256": matched.1,
                "trusted": true,
                "workspace": ws,
            }))?
        );
    } else {
        println!("Trusted project plugin {} ({})", matched.0, matched.1);
    }
    Ok(ExitCode::SUCCESS)
}

fn resolve_server_endpoint(
    explicit_server: Option<&str>,
    explicit_token: Option<&str>,
    token_env: &str,
) -> Result<(String, String)> {
    let daemon = crate::runtime::daemon::daemon_file_path()
        .ok()
        .and_then(|path| live_daemon_endpoint(&path).ok().flatten());

    let url = explicit_server
        .map(str::to_owned)
        .or_else(|| env::var("VANORA_SERVER_URL").ok().filter(|v| !v.is_empty()))
        .or_else(|| daemon.as_ref().map(|ep| ep.url.clone()))
        .ok_or_else(|| {
            anyhow!(
                "no running Vanora server specified; pass --server <URL> or start `vanora daemon`"
            )
        })?;

    let token = explicit_token
        .map(str::to_owned)
        .or_else(|| env::var(token_env).ok().filter(|v| !v.is_empty()))
        .or_else(|| {
            daemon
                .as_ref()
                .filter(|ep| ep.url.trim_end_matches('/') == url.trim_end_matches('/'))
                .map(|ep| ep.token.clone())
        })
        .ok_or_else(|| anyhow!("missing server bearer token; set ${token_env} or pass --token"))?;

    Ok((url.trim_end_matches('/').to_owned(), token))
}

async fn trigger_server_reload(
    explicit_server: Option<&str>,
    explicit_token: Option<&str>,
    token_env: &str,
) -> Result<Value> {
    let (base_url, token) = resolve_server_endpoint(explicit_server, explicit_token, token_env)?;
    let reload_url = format!("{base_url}/v2/plugins/reload");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("build HTTP client")?;
    let response = client
        .post(&reload_url)
        .bearer_auth(token)
        .send()
        .await
        .with_context(|| format!("POST {reload_url}"))?
        .error_for_status()
        .with_context(|| format!("reload plugins via {reload_url}"))?;
    response
        .json::<Value>()
        .await
        .context("decode /v2/plugins/reload JSON response")
}

async fn cmd_reload(
    server: Option<&str>,
    token: Option<&str>,
    token_env: &str,
    json_out: bool,
) -> Result<ExitCode> {
    let body = trigger_server_reload(server, token, token_env).await?;
    if json_out {
        println!("{}", serde_json::to_string(&body)?);
    } else {
        let count = body
            .get("plugins")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let errors = body
            .get("errors")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        println!("Reloaded server plugins ({count} units, {errors} errors)");
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_update(
    target_id: Option<&str>,
    project: bool,
    workspace: &Path,
    yes: bool,
    json_out: bool,
) -> Result<ExitCode> {
    if let Some(id) = target_id {
        validate_plugin_id(id)?;
    }
    let user_dir = user_config_dir()?;
    let (_, lock_dir) = scope_dirs(project, workspace, &user_dir)?;
    let lock = read_plugins_lock(&lock_dir)
        .map_err(|err| anyhow!("read plugins.lock in {}: {err}", lock_dir.display()))?;

    let targets: Vec<(String, String)> = match target_id {
        Some(id) => {
            let entry = lock.plugins.get(id).ok_or_else(|| {
                anyhow!(
                    "plugin {id:?} is not recorded in {} plugins.lock",
                    if project { "project" } else { "global" }
                )
            })?;
            vec![(id.to_owned(), entry.source.clone())]
        }
        None => lock
            .plugins
            .iter()
            .map(|(id, entry)| (id.clone(), entry.source.clone()))
            .collect(),
    };

    let mut updated = Vec::new();
    for (id, recorded_source) in targets {
        let summary = install_package_into_scope(
            &recorded_source,
            Some(&id),
            project,
            workspace,
            &user_dir,
            yes,
        )
        .await?;
        updated.push(json!({
            "id": summary.id,
            "version": summary.version,
            "sha256": summary.sha256,
            "approvedPermissionsHash": summary.approved_permissions_hash,
        }));
    }

    if json_out {
        println!("{}", serde_json::to_string(&json!({ "updated": updated }))?);
    } else if updated.is_empty() {
        println!("No locked plugins to update.");
    } else {
        println!("Updated {} plugin(s).", updated.len());
    }
    Ok(ExitCode::SUCCESS)
}

fn detect_cargo_wasm_artifact_stem(plugin_dir: &Path) -> Result<Option<String>> {
    let cargo_toml_path = plugin_dir.join("Cargo.toml");
    if !cargo_toml_path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&cargo_toml_path)
        .with_context(|| format!("read {}", cargo_toml_path.display()))?;
    let parsed: toml::Value =
        toml::from_str(&raw).with_context(|| format!("parse {}", cargo_toml_path.display()))?;
    if let Some(lib_name) = parsed
        .get("lib")
        .and_then(|lib| lib.get("name"))
        .and_then(toml::Value::as_str)
    {
        return Ok(Some(lib_name.replace('-', "_")));
    }
    if let Some(pkg_name) = parsed
        .get("package")
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
    {
        return Ok(Some(pkg_name.replace('-', "_")));
    }
    Ok(None)
}

fn find_built_wasm_artifact(plugin_dir: &Path, stem: &str, target: &str) -> Option<PathBuf> {
    let file_name = format!("{stem}.wasm");
    if let Ok(target_dir) = env::var("CARGO_TARGET_DIR") {
        let candidate = PathBuf::from(target_dir)
            .join(target)
            .join("release")
            .join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let local = plugin_dir
        .join("target")
        .join(target)
        .join("release")
        .join(&file_name);
    if local.is_file() {
        return Some(local);
    }
    if let Ok(abs) = plugin_dir.canonicalize() {
        let mut cursor = abs.parent();
        while let Some(parent) = cursor {
            let ws_candidate = parent
                .join("target")
                .join(target)
                .join("release")
                .join(&file_name);
            if ws_candidate.is_file() {
                return Some(ws_candidate);
            }
            cursor = parent.parent();
        }
    }
    None
}

fn ensure_wasm_component_bytes(raw: &[u8]) -> Result<Vec<u8>> {
    // WebAssembly Component binaries carry layer version `0x0d 0x00 0x01 0x00` at bytes 4..8,
    // whereas core WebAssembly modules carry `0x01 0x00 0x00 0x00`.
    if raw.len() >= 8 && &raw[0..4] == b"\0asm" && &raw[4..8] == b"\x01\x00\x00\x00" {
        return crate::wasm_host::encode_core_wasm_to_component(raw)
            .context("adapt core Wasm module into vanora-plugin Component");
    }
    Ok(raw.to_vec())
}

fn run_dev_build_once(plugin_dir: &Path, entry_rel: &str) -> Result<PathBuf> {
    let dest = plugin_dir.join(entry_rel);
    if let Ok(custom_cmd) = env::var("VANORA_PLUGIN_BUILD_CMD")
        && !custom_cmd.trim().is_empty()
    {
        let status = if cfg!(windows) {
            Command::new("cmd")
                .args(["/C", &custom_cmd])
                .current_dir(plugin_dir)
                .status()
        } else {
            Command::new("sh")
                .args(["-c", &custom_cmd])
                .current_dir(plugin_dir)
                .status()
        }
        .with_context(|| format!("execute VANORA_PLUGIN_BUILD_CMD `{custom_cmd}`"))?;
        ensure!(
            status.success(),
            "VANORA_PLUGIN_BUILD_CMD failed with status {status}"
        );
        if let Some(stem) = detect_cargo_wasm_artifact_stem(plugin_dir)?
            && let Some(built) = find_built_wasm_artifact(plugin_dir, &stem, "wasm32-wasip2")
                .or_else(|| find_built_wasm_artifact(plugin_dir, &stem, "wasm32-unknown-unknown"))
        {
            let bytes = fs::read(&built)?;
            let component = ensure_wasm_component_bytes(&bytes)?;
            fs::write(&dest, component)?;
        } else if dest.is_file() {
            let bytes = fs::read(&dest)?;
            let component = ensure_wasm_component_bytes(&bytes)?;
            fs::write(&dest, component)?;
        }
        ensure!(
            dest.is_file(),
            "build finished but {} was not produced",
            dest.display()
        );
        return Ok(dest);
    }

    let status = Command::new("cargo")
        .args(["build", "--target", "wasm32-wasip2", "--release"])
        .current_dir(plugin_dir)
        .status()
        .context("run `cargo build --target wasm32-wasip2 --release`")?;
    ensure!(
        status.success(),
        "`cargo build --target wasm32-wasip2 --release` exited with {status}"
    );
    let stem = detect_cargo_wasm_artifact_stem(plugin_dir)?
        .ok_or_else(|| anyhow!("Cargo.toml not found in {}", plugin_dir.display()))?;
    let artifact =
        find_built_wasm_artifact(plugin_dir, &stem, "wasm32-wasip2").ok_or_else(|| {
            anyhow!("could not locate built {stem}.wasm under target/wasm32-wasip2/release")
        })?;
    let bytes = fs::read(&artifact).with_context(|| format!("read {}", artifact.display()))?;
    let component = ensure_wasm_component_bytes(&bytes)?;
    fs::write(&dest, component).with_context(|| format!("write {}", dest.display()))?;
    Ok(dest)
}

fn snapshot_source_mtimes(
    root: &Path,
    skip_entry: &str,
) -> BTreeMap<String, (u64, Option<SystemTime>)> {
    let mut map = BTreeMap::new();
    collect_mtimes_rec(root, root, skip_entry, &mut map);
    map
}

fn collect_mtimes_rec(
    root: &Path,
    dir: &Path,
    skip_entry: &str,
    out: &mut BTreeMap<String, (u64, Option<SystemTime>)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let Some(rel_str) = rel.to_str() else {
            continue;
        };
        let rel_slash = rel_str.replace('\\', "/");
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if should_exclude_pack_entry(&rel_slash, ft.is_dir()) || rel_slash == skip_entry {
            continue;
        }
        if ft.is_dir() {
            collect_mtimes_rec(root, &path, skip_entry, out);
        } else if ft.is_file()
            && let Ok(meta) = entry.metadata()
        {
            out.insert(rel_slash, (meta.len(), meta.modified().ok()));
        }
    }
}

async fn cmd_dev(
    path: &Path,
    once: bool,
    server: Option<&str>,
    token: Option<&str>,
    token_env: &str,
) -> Result<ExitCode> {
    let manifest_path = path.join("plugin.json");
    let raw =
        fs::read(&manifest_path).with_context(|| format!("read {}", manifest_path.display()))?;
    let (doc, _) = parse_and_validate_manifest_bytes(&raw, &manifest_path.display().to_string())?;
    let entry_rel = doc
        .runtime
        .as_ref()
        .and_then(|rt| rt.entry.as_ref())
        .and_then(|entry| entry.to_str())
        .map(|s| s.strip_prefix("./").unwrap_or(s).to_owned())
        .unwrap_or_else(|| "plugin.wasm".to_owned());
    validate_archive_rel_path(&entry_rel)?;

    let out = run_dev_build_once(path, &entry_rel)?;
    println!("Built and synced {}", out.display());
    if server.is_some() {
        trigger_server_reload(server, token, token_env).await?;
        println!("Reloaded server plugins.");
    }
    if once {
        return Ok(ExitCode::SUCCESS);
    }

    println!(
        "Watching {} for changes (Ctrl+C to stop)...",
        path.display()
    );
    let mut last_snapshot = snapshot_source_mtimes(path, &entry_rel);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            () = tokio::time::sleep(Duration::from_millis(500)) => {
                let current = snapshot_source_mtimes(path, &entry_rel);
                if current != last_snapshot {
                    last_snapshot = current;
                    match run_dev_build_once(path, &entry_rel) {
                        Ok(built) => {
                            println!("Rebuilt {}", built.display());
                            if server.is_some()
                                && let Err(err) = trigger_server_reload(server, token, token_env).await
                            {
                                eprintln!("vanora: reload failed: {err:#}");
                            }
                        }
                        Err(err) => eprintln!("vanora: build failed: {err:#}"),
                    }
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vpkg_pack_and_decode_are_deterministic() {
        let entries = vec![
            ("README.md".to_owned(), b"# Demo\n".to_vec()),
            (
                "plugin.json".to_owned(),
                br#"{"apiVersion":2,"id":"demo","name":"demo","version":"0.1.0"}"#.to_vec(),
            ),
        ];
        let reversed = vec![entries[1].clone(), entries[0].clone()];

        let archive_a = encode_vpkg("demo", "0.1.0", entries).unwrap();
        let archive_b = encode_vpkg("demo", "0.1.0", reversed).unwrap();
        assert_eq!(archive_a, archive_b);
        assert_eq!(&archive_a[..VPKG_MAGIC.len()], VPKG_MAGIC);

        // Check the encoded layout independently: the decompressed payload is
        // the little-endian header length, canonical header JSON, then the
        // sorted file bytes.
        let payload = zstd::decode_all(&archive_a[VPKG_MAGIC.len()..]).unwrap();
        let header_len = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
        let header: Value = serde_json::from_slice(&payload[4..4 + header_len]).unwrap();
        assert_eq!(header["formatVersion"], 1);
        assert_eq!(header["id"], "demo");
        assert_eq!(header["version"], "0.1.0");
        assert_eq!(header["files"].as_array().unwrap().len(), 2);
        assert_eq!(header["files"][0]["path"], "README.md");
        assert_eq!(header["files"][1]["path"], "plugin.json");
        assert_eq!(
            &payload[4 + header_len..],
            b"# Demo\n{\"apiVersion\":2,\"id\":\"demo\",\"name\":\"demo\",\"version\":\"0.1.0\"}"
        );

        // Decode a fixture assembled without encode_vpkg, so a shared encoder
        // and decoder bug cannot make both sides agree.
        let readme = b"# Demo\n".to_vec();
        let manifest =
            br#"{"apiVersion":2,"id":"demo","name":"demo","version":"0.1.0"}"#.to_vec();
        let fixture_header = json!({
            "formatVersion": 1,
            "id": "demo",
            "version": "0.1.0",
            "files": [
                {
                    "path": "README.md",
                    "size": readme.len(),
                    "sha256": sha256_prefixed(&readme)
                },
                {
                    "path": "plugin.json",
                    "size": manifest.len(),
                    "sha256": sha256_prefixed(&manifest)
                }
            ]
        });
        let header_bytes = serde_json::to_vec(&fixture_header).unwrap();
        let mut fixture_payload = Vec::new();
        fixture_payload.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
        fixture_payload.extend_from_slice(&header_bytes);
        fixture_payload.extend_from_slice(&readme);
        fixture_payload.extend_from_slice(&manifest);
        let mut fixture = VPKG_MAGIC.to_vec();
        fixture.extend(zstd::encode_all(fixture_payload.as_slice(), 3).unwrap());

        let decoded = decode_vpkg(&fixture).unwrap();
        assert_eq!(decoded.header.id, "demo");
        assert_eq!(decoded.header.version, "0.1.0");
        assert_eq!(decoded.files.len(), 2);
        assert_eq!(decoded.files[0].0, "README.md");
        assert_eq!(decoded.files[0].1, readme);
        assert_eq!(decoded.files[1].0, "plugin.json");
        assert_eq!(decoded.files[1].1, manifest);
    }

    #[test]
    fn vpkg_rejects_path_traversal_and_invalid_headers() {
        assert!(validate_archive_rel_path("../escape.wasm").is_err());
        assert!(validate_archive_rel_path("/etc/passwd").is_err());
        assert!(validate_archive_rel_path("sub/../../escape").is_err());
        assert!(validate_archive_rel_path("C:escape").is_err());

        let bad = b"NOTVPKG";
        assert!(decode_vpkg(bad).is_err());
    }

    fn manifest_with_adapter(adapter: &str, seams: &str) -> String {
        format!(
            r#"{{"apiVersion":2,"id":"telegram","version":"0.1.0","resources":{{"imAdapter":"{adapter}"}},"permissions":{{"seams":{seams}}}}}"#
        )
    }

    #[test]
    fn im_adapter_requires_portable_path_and_channel_seam() {
        let (doc, permissions) = parse_and_validate_manifest_bytes(
            manifest_with_adapter("bin/vanora-channel-telegram", r#"["im_channel"]"#).as_bytes(),
            "fixture",
        )
        .unwrap();
        assert_eq!(
            validated_im_adapter_path("fixture", &doc, &permissions)
                .unwrap()
                .as_deref(),
            Some("bin/vanora-channel-telegram")
        );

        let (dot_doc, dot_permissions) = parse_and_validate_manifest_bytes(
            manifest_with_adapter("./bin/adapter", r#"["im-channel"]"#).as_bytes(),
            "fixture",
        )
        .unwrap();
        assert_eq!(
            validated_im_adapter_path("fixture", &dot_doc, &dot_permissions)
                .unwrap()
                .as_deref(),
            Some("bin/adapter")
        );

        let (doc, permissions) = parse_and_validate_manifest_bytes(
            manifest_with_adapter("bin/adapter", r#"[]"#).as_bytes(),
            "fixture",
        )
        .unwrap();
        assert!(validated_im_adapter_path("fixture", &doc, &permissions).is_err());

        for unsafe_path in [
            "../adapter",
            "/usr/bin/adapter",
            "bin/../../adapter",
            "bin//adapter",
            "bin/./adapter",
        ] {
            let (doc, permissions) = parse_and_validate_manifest_bytes(
                manifest_with_adapter(unsafe_path, r#"["im_channel"]"#).as_bytes(),
                "fixture",
            )
            .unwrap();
            assert!(
                validated_im_adapter_path("fixture", &doc, &permissions).is_err(),
                "{unsafe_path:?} must be rejected"
            );
        }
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
}
