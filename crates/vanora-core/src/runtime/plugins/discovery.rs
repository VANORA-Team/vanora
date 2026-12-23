//! Plugin directory discovery, `plugins.lock` overlay, TUI `.wasm` entry loading,
//! and project trust checks.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    time::Duration,
};

use indexmap::IndexMap;
use serde_json::json;

use super::{
    LockedPluginEntry, PluginError, PluginErrorCode, PluginLoadConfig, PluginManager,
    PluginManifest, PluginPackageError, PluginResult, PluginRuntime, PluginTuiWasmEntry, UnitMeta,
    canonical_permissions_hash, read_plugins_lock,
    trust::{
        PluginDigest, compute_plugin_digest_uncached, compute_plugin_hash, hash_with_tui_sources,
        verified_package_digest,
    },
    wasm_driver::{VanoraHostSpec, build_driver_for_manifest},
};
use crate::runtime::settings::VanoraSettings;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PluginSource {
    Cli,
    Settings,
    Project,
    Global,
}

#[derive(Clone, Debug)]
pub(crate) struct DiscoveredPlugin {
    pub manifest: PluginManifest,
    manifest_json: String,
    pub root: PathBuf,
    pub source: PluginSource,
    /// The user's installed plugin with the ID of this project plugin. It loads
    /// when the project plugin does not.
    installed: Option<Box<DiscoveredPlugin>>,
}

pub(crate) struct DiscoveryConfig<'a> {
    pub workspace: &'a Path,
    pub user_config_dir: &'a Path,
    pub settings: &'a VanoraSettings,
    pub cli_plugins: &'a [PathBuf],
    pub workspace_trusted: bool,
    pub trust_project: bool,
}

impl<'a> From<&PluginLoadConfig<'a>> for DiscoveryConfig<'a> {
    fn from(config: &PluginLoadConfig<'a>) -> Self {
        Self {
            workspace: config.workspace,
            user_config_dir: config.user_config_dir,
            settings: config.settings,
            cli_plugins: config.cli_plugins,
            workspace_trusted: config.workspace_trusted,
            trust_project: config.trust_project,
        }
    }
}

fn stderr_diagnostic(error: PluginError) {
    log::warn!("vanora: {error}");
}

/// Discover plugins in precedence order: CLI, settings, project, global.
///
/// Duplicate plugin IDs keep the first occurrence. Only a project plugin also
/// carries the global one it would replace, because its trust is checked later.
/// Invalid manifests and missing directories are skipped with a diagnostic on
/// stderr.
#[cfg(test)]
pub(crate) fn discover(config: &DiscoveryConfig<'_>) -> Vec<DiscoveredPlugin> {
    discover_with_diagnostics(config, &mut stderr_diagnostic)
}

pub(crate) fn discover_with_diagnostics(
    config: &DiscoveryConfig<'_>,
    report: &mut impl FnMut(PluginError),
) -> Vec<DiscoveredPlugin> {
    let mut plugins = Vec::new();
    let mut names = HashSet::new();

    for path in config.cli_plugins {
        add_plugin(path, PluginSource::Cli, &mut plugins, &mut names, report);
    }
    let paths = config.settings.plugins.as_deref().unwrap_or_default();
    if !config.settings.plugins_from_project {
        for path in paths {
            let path = resolve_setting_path(config.workspace, path);
            add_plugin(
                &path,
                PluginSource::Settings,
                &mut plugins,
                &mut names,
                report,
            );
        }
    }
    if config.workspace_trusted {
        add_project_plugins(
            config.workspace,
            if config.settings.plugins_from_project {
                paths
            } else {
                &[]
            },
            &mut plugins,
            &mut names,
            report,
        );
    }
    add_directory(
        &config.user_config_dir.join("plugins"),
        PluginSource::Global,
        &mut plugins,
        &mut names,
        report,
    );

    plugins
}

/// The entries of both lock files. Each file only speaks for the plugins next to
/// it, so that a repository can neither disable nor configure a plugin of the
/// user.
#[derive(Default)]
struct PluginLocks {
    user: BTreeMap<String, LockedPluginEntry>,
    project: BTreeMap<String, LockedPluginEntry>,
}

impl PluginLocks {
    fn read(config: &DiscoveryConfig<'_>, errors: &mut Vec<PluginError>) -> Self {
        let mut read = |directory: &Path| match read_plugins_lock(directory) {
            Ok(lock) => lock.plugins,
            Err(err) => {
                errors.push(err);
                BTreeMap::new()
            }
        };
        Self {
            user: read(config.user_config_dir),
            project: if config.workspace_trusted {
                read(&config.workspace.join(".vanora"))
            } else {
                BTreeMap::new()
            },
        }
    }

    fn entry(&self, plugin: &DiscoveredPlugin) -> Option<&LockedPluginEntry> {
        let entries = if plugin.source == PluginSource::Project {
            &self.project
        } else {
            &self.user
        };
        entries.get(&plugin.manifest.id)
    }
}

type DesiredUnits = (
    Vec<tenon::BatchUnitSpec<VanoraHostSpec>>,
    IndexMap<tenon::PluginId, UnitMeta>,
    Vec<PluginError>,
);

pub(crate) fn build_desired_units(config: &DiscoveryConfig<'_>) -> DesiredUnits {
    let mut errors = Vec::new();
    let locks = PluginLocks::read(config, &mut errors);
    let discovered = discover_with_diagnostics(config, &mut |err| errors.push(err));
    units_from_discovered(discovered, &locks, config, errors)
}

/// Select enabled Wasm providers of the requested services and their dependencies.
pub(crate) fn build_user_service_units(
    config: &DiscoveryConfig<'_>,
    services: &[&str],
    observers: &[&str],
) -> DesiredUnits {
    let locks = match read_plugins_lock(config.user_config_dir) {
        Ok(lock) => PluginLocks {
            user: lock.plugins,
            ..Default::default()
        },
        // A broken lockfile must not activate a provider the user disabled.
        Err(error) => return (Vec::new(), IndexMap::new(), vec![error]),
    };
    let mut errors = Vec::new();
    let mut discovered = discover_with_diagnostics(config, &mut |error| errors.push(error));
    discovered.retain(|plugin| {
        // Only code-bearing wasm providers can be bridged; a declarative plugin
        // publishes no service. Do not select one, even if another selected
        // plugin requires its service.
        matches!(&plugin.manifest.runtime, Some(PluginRuntime::Wasm { .. }))
            && locks.entry(plugin).is_none_or(|entry| entry.enabled)
    });
    let mut needed = HashSet::new();
    let observing = |plugin: &DiscoveredPlugin| {
        observers.contains(&plugin.manifest.id.as_str())
            && plugin
                .manifest
                .permissions
                .events
                .iter()
                .any(|name| name == "im.message.received")
    };
    let mut pending = services.to_vec();
    for plugin in discovered.iter().filter(|plugin| observing(plugin)) {
        pending.extend(plugin.manifest.requires.iter().map(String::as_str));
    }
    while let Some(service) = pending.pop() {
        if needed.insert(service.to_owned()) {
            for plugin in &discovered {
                if plugin.manifest.provides.iter().any(|key| key == service) {
                    pending.extend(plugin.manifest.requires.iter().map(String::as_str));
                }
            }
        }
    }
    discovered.retain(|plugin| {
        observing(plugin)
            || plugin
                .manifest
                .provides
                .iter()
                .any(|key| needed.contains(key))
    });
    units_from_discovered(discovered, &locks, config, errors)
}

/// Choose between a project plugin and the installed one with the same ID.
///
/// The project plugin replaces the other only when it really loads. A copy that
/// nobody trusts, or that is disabled, must not switch off the user's plugin.
fn choose_copy(
    mut plugin: DiscoveredPlugin,
    locks: &PluginLocks,
    config: &DiscoveryConfig<'_>,
    errors: &mut Vec<PluginError>,
) -> DiscoveredPlugin {
    let Some(installed) = plugin.installed.take() else {
        return plugin;
    };
    let refused = match is_trusted(&plugin, config) {
        Ok(true) if locks.entry(&plugin).is_none_or(|entry| entry.enabled) => {
            errors.push(duplicate_plugin(&installed.manifest.id, &installed.root));
            return plugin;
        }
        Ok(true) => PluginError::for_plugin(
            PluginErrorCode::InvalidState,
            plugin.manifest.id.clone(),
            format!("project plugin {} is disabled", plugin.root.display()),
        ),
        Ok(false) => trust_required(&plugin),
        Err(error) => error,
    };
    errors.push(PluginError {
        message: format!(
            "{}; the installed plugin {} stays active",
            refused.message,
            installed.root.display()
        ),
        ..refused
    });
    *installed
}

/// Refuse an installed plugin whose manifest asks for permissions that nobody
/// approved.
///
/// An install or update records what the user approved. A plugin that was put in
/// place by hand, or whose lock entry has no such record, was never approved
/// through one of them and loads as before.
fn check_approved_permissions(
    plugin: &DiscoveredPlugin,
    lock_entry: Option<&LockedPluginEntry>,
) -> PluginResult<()> {
    let approved = match lock_entry {
        Some(entry) if plugin.source == PluginSource::Global => &entry.approved_permissions_hash,
        _ => return Ok(()),
    };
    if approved.is_empty() {
        return Ok(());
    }
    let error = |code, message| PluginError::for_plugin(code, plugin.manifest.id.clone(), message);
    let manifest: serde_json::Value = serde_json::from_str(&plugin.manifest_json)
        .map_err(|cause| error(PluginErrorCode::InvalidManifest, cause.to_string()))?;
    let permissions = manifest
        .get("permissions")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let requested = canonical_permissions_hash(&permissions)
        .map_err(|cause| error(PluginErrorCode::InvalidManifest, cause.to_string()))?;
    if requested == *approved {
        return Ok(());
    }
    let refused = PluginPackageError::PermissionApprovalRequired {
        plugin_id: plugin.manifest.id.clone(),
        permissions,
    };
    Err(error(
        PluginErrorCode::PermissionDenied,
        refused.to_string(),
    ))
}

fn units_from_discovered(
    discovered: Vec<DiscoveredPlugin>,
    locks: &PluginLocks,
    config: &DiscoveryConfig<'_>,
    mut errors: Vec<PluginError>,
) -> DesiredUnits {
    let mut specs = Vec::new();
    let mut meta = IndexMap::new();

    for plugin in discovered {
        let plugin = choose_copy(plugin, locks, config, &mut errors);
        match is_trusted(&plugin, config) {
            Ok(true) => {}
            Ok(false) => {
                errors.push(trust_required(&plugin));
                continue;
            }
            Err(error) => {
                errors.push(error);
                continue;
            }
        }

        let lock_entry = locks.entry(&plugin);
        if let Err(error) = check_approved_permissions(&plugin, lock_entry) {
            errors.push(error);
            continue;
        }
        let enabled = lock_entry.is_none_or(|entry| entry.enabled);
        let raw_config = lock_entry
            .and_then(|entry| entry.config.clone())
            .unwrap_or_else(|| json!({}));

        let mut descriptor =
            tenon::UnitDescriptor::new(plugin.manifest.id.clone(), plugin.manifest.version.clone())
                .with_provides(plugin.manifest.provides.iter().cloned())
                .with_requires(plugin.manifest.requires.iter().cloned())
                .with_volatile_paths(plugin.manifest.volatile_config.iter().cloned())
                .with_activation_timeout(Duration::from_secs(10));
        if let Some(desc) = &plugin.manifest.description {
            descriptor = descriptor.with_description(desc.clone());
        }
        if let Some(schema) = &plugin.manifest.config_schema {
            descriptor = descriptor.with_config_schema(schema.clone());
        }

        let driver = build_driver_for_manifest(&plugin.manifest, &plugin.root);
        let tenon_id = tenon::PluginId::new(plugin.manifest.id.clone());
        meta.insert(
            tenon_id,
            UnitMeta {
                manifest: plugin.manifest,
                root: plugin.root,
                source: plugin.source,
            },
        );
        specs.push(tenon::BatchUnitSpec::new(
            descriptor, driver, raw_config, enabled,
        ));
    }

    (specs, meta, errors)
}

/// Load every trusted plugin into `manager`.
pub(crate) async fn load_plugins(
    manager: &mut PluginManager,
    config: &DiscoveryConfig<'_>,
) -> Vec<PluginError> {
    manager.reload_from_discovery(config).await
}

fn needs_saved_trust(plugin: &DiscoveredPlugin, config: &DiscoveryConfig<'_>) -> bool {
    plugin.source == PluginSource::Project && !config.trust_project
}

fn has_saved_trust(
    plugin: &DiscoveredPlugin,
    config: &DiscoveryConfig<'_>,
    digest: &PluginDigest,
) -> bool {
    config
        .settings
        .trusted_plugins
        .get(&plugin.manifest.id)
        .is_some_and(|trusted| digest.approved_by(trusted))
}

fn trust_required(plugin: &DiscoveredPlugin) -> PluginError {
    PluginError::for_plugin(
        PluginErrorCode::TrustRequired,
        plugin.manifest.id.clone(),
        format!("project plugin {} is not trusted", plugin.root.display()),
    )
}

fn duplicate_plugin(id: &str, skipped: &Path) -> PluginError {
    PluginError::new(
        PluginErrorCode::InvalidManifest,
        format!(
            "plugin {id} already loaded from a higher-precedence source; skipping {}",
            skipped.display(),
        ),
    )
}

pub(crate) fn is_trusted(
    plugin: &DiscoveredPlugin,
    config: &DiscoveryConfig<'_>,
) -> PluginResult<bool> {
    let signed_digest =
        verified_package_digest(&plugin.root, &config.user_config_dir.join("settings.json"))?;
    if !needs_saved_trust(plugin, config) {
        return Ok(true);
    }
    // The display cache only proves the tree looked unchanged by size and
    // mtime; loading a plugin must hash the bytes it is about to execute.
    let digest = compute_plugin_digest_uncached(&plugin.root)?;
    Ok(signed_digest.is_none_or(|signed| signed == digest.current)
        && has_saved_trust(plugin, config, &digest))
}

const MAX_TUI_WASM_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn discover_tui_wasm_plugins(
    config: &DiscoveryConfig<'_>,
) -> (Vec<PluginTuiWasmEntry>, Vec<PluginError>) {
    let mut errors = Vec::new();
    let locks = PluginLocks::read(config, &mut errors);
    let mut entries = Vec::new();

    for plugin in discover_with_diagnostics(config, &mut |error| errors.push(error)) {
        let plugin = choose_copy(plugin, &locks, config, &mut errors);
        let lock_entry = locks.entry(&plugin);
        if lock_entry.is_some_and(|entry| !entry.enabled) {
            continue;
        }

        let resolved_entry =
            if let Some(ui_tui) = plugin.manifest.ui.as_ref().and_then(|ui| ui.tui.as_ref()) {
                match ui_tui
                    .entry
                    .clone()
                    .or_else(|| match &plugin.manifest.runtime {
                        Some(PluginRuntime::Wasm { entry, .. }) => Some(entry.clone()),
                        _ => None,
                    }) {
                    Some(entry) => Some(entry),
                    None => {
                        errors.push(PluginError::for_plugin(
                            PluginErrorCode::InvalidManifest,
                            plugin.manifest.id.clone(),
                            "ui.tui requires an explicit entry or a wasm runtime entry",
                        ));
                        continue;
                    }
                }
            } else {
                plugin.manifest.tui.as_ref().map(|tui| tui.entry.clone())
            };

        let Some(entry_path) = resolved_entry else {
            continue;
        };

        let raw_config = lock_entry
            .and_then(|entry| entry.config.clone())
            .unwrap_or_else(|| json!({}));

        match check_approved_permissions(&plugin, lock_entry)
            .and_then(|()| load_tui_entry(&plugin, &entry_path, &raw_config, config))
        {
            Ok(entry) => entries.push(entry),
            Err(error) => errors.push(error),
        }
    }
    (entries, errors)
}

fn load_tui_entry(
    plugin: &DiscoveredPlugin,
    entry: &Path,
    raw_config: &serde_json::Value,
    config: &DiscoveryConfig<'_>,
) -> PluginResult<PluginTuiWasmEntry> {
    let error = |code, message| PluginError::for_plugin(code, plugin.manifest.id.clone(), message);
    if !matches!(plugin.manifest.api_version, 1 | 2) {
        return Err(error(
            PluginErrorCode::InvalidManifest,
            format!("unsupported apiVersion {}", plugin.manifest.api_version),
        ));
    }
    if entry.as_os_str().is_empty()
        || entry
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(error(
            PluginErrorCode::InvalidManifest,
            "tui entry must be a relative path inside the plugin root".to_owned(),
        ));
    }
    let entry: PathBuf = entry
        .components()
        .filter(|part| *part != Component::CurDir)
        .collect();

    let effective_config =
        tenon::validate_and_apply_defaults(raw_config, plugin.manifest.config_schema.as_ref())
            .map_err(|msg| {
                error(
                    PluginErrorCode::InvalidParams,
                    format!("invalid plugin config: {msg}"),
                )
            })?;
    let config_json = serde_json::to_string(&effective_config).unwrap_or_else(|_| "{}".to_owned());

    let signed_digest =
        verified_package_digest(&plugin.root, &config.user_config_dir.join("settings.json"))
            .map_err(|failure| error(PluginErrorCode::TrustRequired, failure.to_string()))?;
    let check_saved_trust = needs_saved_trust(plugin, config);
    if check_saved_trust
        && !config
            .settings
            .trusted_plugins
            .contains_key(&plugin.manifest.id)
    {
        return Err(trust_required(plugin));
    }
    let wasm_bytes = if check_saved_trust || signed_digest.is_some() {
        // Use the same bytes for the trust digest and Wasm compilation, even if
        // a file is replaced between discovery and loading.
        let snapshot = hash_with_tui_sources(&plugin.root, &entry)?;
        if (check_saved_trust && !has_saved_trust(plugin, config, &snapshot.digest))
            || signed_digest
                .as_ref()
                .is_some_and(|digest| digest != &snapshot.digest.current)
        {
            return Err(trust_required(plugin));
        }
        if snapshot.manifest.as_deref() != Some(plugin.manifest_json.as_bytes()) {
            return Err(error(
                PluginErrorCode::InvalidManifest,
                "plugin.json changed while loading the TUI entry".to_owned(),
            ));
        }
        snapshot
            .source
            .ok_or_else(|| {
                error(
                    PluginErrorCode::Io,
                    format!("cannot find TUI entry {}", entry.display()),
                )
            })?
            .to_vec()
    } else {
        let root = plugin.root.canonicalize().map_err(|cause| {
            error(
                PluginErrorCode::Io,
                format!("cannot resolve plugin root: {cause}"),
            )
        })?;
        let path = root.join(&entry).canonicalize().map_err(|cause| {
            error(
                PluginErrorCode::Io,
                format!("cannot resolve TUI entry {}: {cause}", entry.display()),
            )
        })?;
        if !path.starts_with(&root) || !path.is_file() {
            return Err(error(
                PluginErrorCode::InvalidManifest,
                "tui entry must name a regular file inside the plugin root".to_owned(),
            ));
        }
        let mut bytes = Vec::new();
        fs::File::open(&path)
            .and_then(|file| {
                file.take((MAX_TUI_WASM_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)
            })
            .map_err(|cause| {
                error(
                    PluginErrorCode::Io,
                    format!("cannot read TUI entry {}: {cause}", path.display()),
                )
            })?;
        bytes
    };

    if wasm_bytes.len() > MAX_TUI_WASM_BYTES {
        return Err(error(
            PluginErrorCode::ResourceLimit,
            format!("TUI entry exceeds {MAX_TUI_WASM_BYTES} bytes"),
        ));
    }

    let mut tui_permissions = plugin.manifest.permissions.tui.clone();
    if let Some(ui_tui) = plugin.manifest.ui.as_ref().and_then(|ui| ui.tui.as_ref()) {
        for cap in &ui_tui.capabilities {
            if !tui_permissions.contains(cap) {
                tui_permissions.push(cap.clone());
            }
        }
    }

    Ok(PluginTuiWasmEntry {
        plugin: plugin.manifest.id.clone().into(),
        wasm_bytes,
        config_json,
        cache_dir: Some(config.user_config_dir.join("cache").join("wasm")),
        session_access: plugin.manifest.permissions.session,
        tui_permissions,
    })
}

/// Hashes conventionally placed and explicitly configured project plugins.
///
/// Uses the same workspace boundary and project precedence as plugin discovery.
/// The result is sorted by plugin ID.
pub fn project_plugin_hashes(workspace: &Path) -> PluginResult<Vec<(String, String)>> {
    project_plugin_hashes_with(workspace, compute_plugin_hash)
}

pub(super) fn project_plugin_hashes_with<T>(
    workspace: &Path,
    inspect: impl Fn(&Path) -> PluginResult<T>,
) -> PluginResult<Vec<(String, T)>> {
    let mut plugins = Vec::new();
    let mut names = HashSet::new();
    add_project_plugins(
        workspace,
        &VanoraSettings::project_plugin_paths(workspace),
        &mut plugins,
        &mut names,
        &mut stderr_diagnostic,
    );

    let mut hashes = plugins
        .into_iter()
        .map(|plugin| {
            let hash = inspect(&plugin.root)?;
            Ok((plugin.manifest.id, hash))
        })
        .collect::<PluginResult<Vec<_>>>()?;
    hashes.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(hashes)
}

fn resolve_setting_path(workspace: &Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        workspace.join(path)
    }
}

fn add_directory(
    directory: &Path,
    source: PluginSource,
    plugins: &mut Vec<DiscoveredPlugin>,
    names: &mut HashSet<String>,
    report: &mut impl FnMut(PluginError),
) {
    for path in plugin_directories(directory) {
        add_plugin(&path, source, plugins, names, report);
    }
}

fn plugin_directories(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut paths = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

fn add_project_plugins(
    workspace: &Path,
    paths: &[String],
    plugins: &mut Vec<DiscoveredPlugin>,
    names: &mut HashSet<String>,
    report: &mut impl FnMut(PluginError),
) {
    let Ok(workspace) = workspace.canonicalize() else {
        return;
    };
    let conventional = workspace.join(".vanora/plugins");
    let directories = conventional
        .canonicalize()
        .ok()
        .filter(|directory| directory.starts_with(&workspace))
        .map(|directory| plugin_directories(&directory))
        .unwrap_or_default();
    let candidates = paths
        .iter()
        .map(|path| resolve_setting_path(&workspace, path))
        .chain(directories);
    for candidate in candidates {
        match candidate.canonicalize() {
            Ok(root) if root.starts_with(&workspace) => {
                add_plugin(&root, PluginSource::Project, plugins, names, report);
            }
            _ => report(PluginError::new(
                PluginErrorCode::PermissionDenied,
                format!(
                    "project plugin directory unavailable within workspace: {}",
                    candidate.display()
                ),
            )),
        }
    }
}

fn add_plugin(
    root: &Path,
    source: PluginSource,
    plugins: &mut Vec<DiscoveredPlugin>,
    names: &mut HashSet<String>,
    report: &mut impl FnMut(PluginError),
) {
    let manifest_path = root.join("plugin.json");
    if source == PluginSource::Project
        && !fs::symlink_metadata(&manifest_path).is_ok_and(|metadata| metadata.is_file())
    {
        report(PluginError::new(
            PluginErrorCode::InvalidManifest,
            format!(
                "project plugin manifest must be a regular file: {}",
                manifest_path.display()
            ),
        ));
        return;
    }
    let contents = match fs::read_to_string(&manifest_path) {
        Ok(contents) => contents,
        Err(error) => {
            report(PluginError::new(
                PluginErrorCode::Io,
                format!(
                    "could not read plugin manifest {}: {error}",
                    manifest_path.display()
                ),
            ));
            return;
        }
    };
    let manifest: PluginManifest = match serde_json::from_str(&contents) {
        Ok(manifest) => manifest,
        Err(error) => {
            report(PluginError::new(
                PluginErrorCode::InvalidManifest,
                format!(
                    "invalid plugin manifest {}: {error}",
                    manifest_path.display()
                ),
            ));
            return;
        }
    };
    if !matches!(manifest.api_version, 1 | 2) {
        report(PluginError::new(
            PluginErrorCode::InvalidManifest,
            format!(
                "invalid plugin manifest {}: unsupported apiVersion {}",
                manifest_path.display(),
                manifest.api_version,
            ),
        ));
        return;
    }
    if let Err(reason) = validate_plugin_name(&manifest.id) {
        report(PluginError::new(
            PluginErrorCode::InvalidManifest,
            format!(
                "invalid plugin manifest {}: {reason}",
                manifest_path.display()
            ),
        ));
        return;
    }
    let plugin = DiscoveredPlugin {
        manifest,
        manifest_json: contents,
        root: root.to_path_buf(),
        source,
        installed: None,
    };
    let id = &plugin.manifest.id;
    if names.insert(id.clone()) {
        plugins.push(plugin);
        return;
    }
    match plugins.iter_mut().find(|other| other.manifest.id == *id) {
        Some(project)
            if source == PluginSource::Global
                && project.source == PluginSource::Project
                && project.installed.is_none() =>
        {
            project.installed = Some(Box::new(plugin));
        }
        _ => report(duplicate_plugin(id, root)),
    }
}

pub(crate) fn validate_plugin_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("plugin name must not be empty".to_owned());
    }
    if name
        .chars()
        .any(|character| character.is_control() || matches!(character, '/' | '\\'))
    {
        return Err(format!(
            "plugin name {name:?} must not contain control characters or path separators"
        ));
    }
    if matches!(name, "." | "..") {
        return Err(format!(
            "plugin name {name:?} must not be a relative path segment"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::plugins::{LockedPluginEntry, PluginsLockFile, write_plugins_lock};
    use crate::wasm_host::{ScriptedAction, ScriptedPluginSpec, build_json_scripted_component};
    use std::fs;
    use tempfile::tempdir;

    fn dummy_wasm_bytes(tag: &str) -> Vec<u8> {
        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::ok(json!({ "tools": [], "commands": [] }).to_string());
        spec.default_tui_init = Some(ScriptedAction::ok(tag));
        build_json_scripted_component(&spec).expect("valid scripted wasm component")
    }

    fn write_plugin(root: &Path, name: &str) -> PathBuf {
        let directory = root.join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("plugin.json"),
            serde_json::json!({
                "apiVersion": 2,
                "id": name,
                "version": "0.1.0",
                "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(directory.join("plugin.wasm"), dummy_wasm_bytes(name)).unwrap();
        directory
    }

    #[test]
    fn frontend_discovery_rechecks_project_source_on_reload_and_applies_schema_defaults() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let plugins = workspace.path().join(".vanora/plugins");
        write_plugin(&plugins, "legacy");
        let project = write_plugin(&plugins, "frontend");
        let first_wasm = dummy_wasm_bytes("v1");
        fs::write(
            project.join("plugin.json"),
            serde_json::json!({
                "apiVersion": 2,
                "id": "frontend",
                "version": "0.1.0",
                "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
                "ui": {
                    "tui": {
                        "panels": [{ "id": "main", "title": "Main" }]
                    }
                },
                "configSchema": {
                    "type": "object",
                    "properties": {
                        "refreshMs": { "type": "integer", "default": 250 }
                    }
                },
                "permissions": {
                    "session": "read",
                    "tui": ["session.recentMessages", "draft.insert"]
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(project.join("plugin.wasm"), &first_wasm).unwrap();

        let settings = VanoraSettings::default();
        let config = DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &settings,
            cli_plugins: &[],
            workspace_trusted: true,
            trust_project: false,
        };
        let (entries, errors) = discover_tui_wasm_plugins(&config);
        assert!(entries.is_empty());
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, PluginErrorCode::TrustRequired);

        let settings = VanoraSettings {
            trusted_plugins: project_plugin_hashes(workspace.path())
                .unwrap()
                .into_iter()
                .collect(),
            ..VanoraSettings::default()
        };
        let config = DiscoveryConfig {
            settings: &settings,
            ..config
        };
        let (entries, errors) = discover_tui_wasm_plugins(&config);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].wasm_bytes, first_wasm);
        assert_eq!(entries[0].config_json, r#"{"refreshMs":250}"#);
        assert_eq!(
            entries[0].cache_dir,
            Some(user.path().join("cache").join("wasm"))
        );
        assert_eq!(entries[0].session_access, super::super::SessionAccess::Read);
        assert_eq!(
            entries[0].tui_permissions,
            vec!["session.recentMessages", "draft.insert"]
        );

        let second_wasm = dummy_wasm_bytes("v2-longer-tag");
        fs::write(project.join("plugin.wasm"), second_wasm).unwrap();
        let (entries, errors) = discover_tui_wasm_plugins(&config);
        assert!(entries.is_empty());
        assert_eq!(errors[0].code, PluginErrorCode::TrustRequired);
    }

    #[test]
    fn plugins_lock_disables_tui_entry_and_supplies_config() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let pkg = write_plugin(&user.path().join("plugins"), "configurable-tui");
        fs::write(
            pkg.join("plugin.json"),
            serde_json::json!({
                "apiVersion": 2,
                "id": "configurable-tui",
                "version": "0.2.0",
                "tui": { "entry": "./plugin.wasm" },
                "configSchema": {
                    "type": "object",
                    "properties": {
                        "theme": { "type": "string", "default": "dark" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut lock = PluginsLockFile {
            lock_version: 1,
            plugins: BTreeMap::new(),
        };
        lock.plugins.insert(
            "configurable-tui".to_owned(),
            LockedPluginEntry {
                version: "0.2.0".to_owned(),
                source: "local".to_owned(),
                sha256: "sha256:abc".to_owned(),
                approved_permissions_hash: String::new(),
                enabled: false,
                config: Some(json!({ "theme": "solarized" })),
            },
        );
        write_plugins_lock(user.path(), &lock).unwrap();

        let cfg = DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &VanoraSettings::default(),
            cli_plugins: &[],
            workspace_trusted: true,
            trust_project: false,
        };
        let (entries, errors) = discover_tui_wasm_plugins(&cfg);
        assert!(errors.is_empty());
        assert!(entries.is_empty());

        lock.plugins.get_mut("configurable-tui").unwrap().enabled = true;
        write_plugins_lock(user.path(), &lock).unwrap();

        let (entries, errors) = discover_tui_wasm_plugins(&cfg);
        assert!(errors.is_empty());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].config_json, r#"{"theme":"solarized"}"#);

        // Other permissions than those of the manifest were approved.
        let entry = lock.plugins.get_mut("configurable-tui").unwrap();
        entry.approved_permissions_hash = "sha256:def".to_owned();
        write_plugins_lock(user.path(), &lock).unwrap();
        let (entries, errors) = discover_tui_wasm_plugins(&cfg);
        assert!(entries.is_empty());
        assert_eq!(errors[0].code, PluginErrorCode::PermissionDenied);
    }

    fn locked(approved_permissions_hash: String) -> LockedPluginEntry {
        LockedPluginEntry {
            version: "0.1.0".to_owned(),
            source: "local".to_owned(),
            sha256: "sha256:abc".to_owned(),
            approved_permissions_hash,
            enabled: true,
            config: None,
        }
    }

    fn write_lock(directory: &Path, id: &str, entry: &LockedPluginEntry) {
        let lock = PluginsLockFile {
            lock_version: 1,
            plugins: [(id.to_owned(), entry.clone())].into(),
        };
        write_plugins_lock(directory, &lock).unwrap();
    }

    #[test]
    fn an_installed_plugin_does_not_load_with_permissions_nobody_approved() {
        let user = tempdir().unwrap();
        let manifest = |permissions: serde_json::Value| {
            service_manifest("guard", json!({ "permissions": permissions }))
        };
        let approved = json!({ "fs": "read" });
        let package = write_user_plugin(user.path(), "guard", manifest(approved.clone()));
        let load = || {
            build_desired_units(&DiscoveryConfig {
                workspace: user.path(),
                user_config_dir: user.path(),
                settings: &VanoraSettings::default(),
                cli_plugins: &[],
                workspace_trusted: false,
                trust_project: false,
            })
        };
        let mut entry = locked(canonical_permissions_hash(&approved).unwrap());
        write_lock(user.path(), "guard", &entry);
        let (specs, _, errors) = load();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(specs.len(), 1);

        let changed = manifest(json!({ "fs": "read", "exec": true }));
        fs::write(package.join("plugin.json"), changed.to_string()).unwrap();
        let (specs, _, errors) = load();
        assert!(specs.is_empty());
        assert_eq!(errors[0].code, PluginErrorCode::PermissionDenied);
        assert!(
            errors[0].message.contains("requested changed permissions"),
            "{}",
            errors[0]
        );

        // An entry that records no approval keeps the plugin working.
        entry.approved_permissions_hash.clear();
        write_lock(user.path(), "guard", &entry);
        assert_eq!(load().0.len(), 1);
    }

    #[test]
    fn a_project_plugin_replaces_an_installed_one_only_when_it_loads() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let installed = write_plugin(&user.path().join("plugins"), "guard");
        let project = write_plugin(&workspace.path().join(".vanora/plugins"), "guard");
        let project = project.canonicalize().unwrap();
        let load = |settings: &VanoraSettings| {
            let (specs, meta, errors) = build_desired_units(&DiscoveryConfig {
                workspace: workspace.path(),
                user_config_dir: user.path(),
                settings,
                cli_plugins: &[],
                workspace_trusted: true,
                trust_project: false,
            });
            assert_eq!(specs.len(), 1);
            assert!(specs[0].enabled);
            let message = errors[0].to_string();
            (meta[&tenon::PluginId::new("guard")].root.clone(), message)
        };
        // The lock file of the repository says nothing about the user's plugin.
        let mut entry = locked(String::new());
        entry.enabled = false;
        let project_state = workspace.path().join(".vanora");
        write_lock(&project_state, "guard", &entry);

        let (root, message) = load(&VanoraSettings::default());
        assert_eq!(root, installed);
        assert!(message.contains("is not trusted"), "{message}");
        assert!(message.contains("stays active"), "{message}");

        let trusted = VanoraSettings {
            trusted_plugins: project_plugin_hashes(workspace.path())
                .unwrap()
                .into_iter()
                .collect(),
            ..VanoraSettings::default()
        };
        let (root, message) = load(&trusted);
        assert_eq!(root, installed);
        assert!(message.contains("is disabled"), "{message}");

        entry.enabled = true;
        write_lock(&project_state, "guard", &entry);
        assert_eq!(load(&trusted).0, project);
    }

    #[test]
    fn explicit_plugin_cannot_point_its_frontend_outside_the_package() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let package = write_plugin(workspace.path(), "frontend");
        fs::write(
            package.join("plugin.json"),
            serde_json::json!({
                "apiVersion": 2,
                "id": "frontend",
                "version": "0.1.0",
                "tui": { "entry": "../outside.wasm" }
            })
            .to_string(),
        )
        .unwrap();
        let (entries, errors) = discover_tui_wasm_plugins(&DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &VanoraSettings::default(),
            cli_plugins: &[package],
            workspace_trusted: true,
            trust_project: false,
        });
        assert!(entries.is_empty());
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, PluginErrorCode::InvalidManifest);
    }

    #[test]
    fn discovery_uses_precedence_and_skips_duplicates() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let cli = tempdir().unwrap();
        let settings = tempdir().unwrap();

        let cli_plugin = write_plugin(cli.path(), "shared");
        let settings_plugin = write_plugin(settings.path(), "settings-only");
        let _project_plugin =
            write_plugin(&workspace.path().join(".vanora/plugins"), "project-only");
        let global_plugin = write_plugin(&user.path().join("plugins"), "shared");

        let settings_value = VanoraSettings {
            plugins: Some(vec![settings_plugin.to_string_lossy().into_owned()]),
            ..VanoraSettings::default()
        };
        let config = DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &settings_value,
            cli_plugins: std::slice::from_ref(&cli_plugin),
            workspace_trusted: true,
            trust_project: false,
        };
        let mut errors = Vec::new();
        let discovered = discover_with_diagnostics(&config, &mut |error| errors.push(error));
        let names = discovered
            .iter()
            .map(|plugin| plugin.manifest.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["shared", "settings-only", "project-only"]);
        assert_eq!(discovered[0].source, PluginSource::Cli);
        assert_eq!(discovered[1].source, PluginSource::Settings);
        assert_eq!(discovered[2].source, PluginSource::Project);
        assert!(!discovered.iter().any(|plugin| plugin.root == global_plugin));
    }

    #[test]
    fn project_plugin_hashes_cover_only_project_plugins() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let project = write_plugin(&workspace.path().join(".vanora/plugins"), "project");
        write_plugin(&user.path().join("plugins"), "global");

        let hashes = project_plugin_hashes(workspace.path()).unwrap();

        assert_eq!(
            hashes,
            vec![(
                String::from("project"),
                compute_plugin_hash(&project).unwrap()
            )]
        );
    }

    #[test]
    fn project_settings_cannot_grant_project_plugin_trust() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let declared = write_plugin(&workspace.path().join("extras"), "declared");
        let conventional = write_plugin(&workspace.path().join(".vanora/plugins"), "conventional");
        let outside = write_plugin(user.path(), "outside");
        let declared_hash = compute_plugin_hash(&declared).unwrap();
        let conventional_hash = compute_plugin_hash(&conventional).unwrap();
        fs::write(
            user.path().join("settings.json"),
            r#"{"trustedPlugins":{"user-entry":"saved-hash"}}"#,
        )
        .unwrap();
        fs::write(
            workspace.path().join(".vanora/settings.json"),
            serde_json::json!({
                "plugins": ["extras/declared", outside],
                "trustedPlugins": {
                    "declared": declared_hash,
                    "conventional": conventional_hash,
                    "user-entry": "project-override",
                },
            })
            .to_string(),
        )
        .unwrap();
        let settings = VanoraSettings::read_for_workspace(workspace.path(), user.path());
        assert_eq!(
            settings.trusted_plugins,
            [("user-entry".to_owned(), "saved-hash".to_owned())].into(),
        );
        let config = DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &settings,
            cli_plugins: &[],
            workspace_trusted: true,
            trust_project: false,
        };
        let plugins = discover(&config);
        assert_eq!(plugins.len(), 2);
        assert!(
            plugins
                .iter()
                .all(|plugin| plugin.source == PluginSource::Project
                    && !is_trusted(plugin, &config).unwrap())
        );
        assert_eq!(
            project_plugin_hashes(workspace.path()).unwrap(),
            [
                ("conventional".to_owned(), conventional_hash),
                ("declared".to_owned(), declared_hash),
            ],
        );
    }

    #[test]
    fn project_plugin_hashes_keep_the_first_duplicate_name() {
        let workspace = tempdir().unwrap();
        let plugins = workspace.path().join(".vanora/plugins");
        let first = write_plugin(&plugins, "a");
        let second = write_plugin(&plugins, "b");
        for directory in [&first, &second] {
            fs::write(
                directory.join("plugin.json"),
                serde_json::json!({
                    "apiVersion": 2,
                    "id": "shared",
                    "version": "0.1.0",
                    "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
                })
                .to_string(),
            )
            .unwrap();
        }
        fs::write(second.join("plugin.wasm"), dummy_wasm_bytes("different")).unwrap();

        assert_eq!(
            project_plugin_hashes(workspace.path()).unwrap(),
            vec![(String::from("shared"), compute_plugin_hash(&first).unwrap())]
        );
        assert_ne!(
            compute_plugin_hash(&first).unwrap(),
            compute_plugin_hash(&second).unwrap()
        );
    }

    #[test]
    fn project_trust_requires_matching_hash_or_cli_override() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let project = write_plugin(&workspace.path().join(".vanora/plugins"), "project");

        let hash = compute_plugin_hash(&project).unwrap();
        let trusted = VanoraSettings {
            trusted_plugins: [(String::from("project"), hash.clone())].into(),
            ..VanoraSettings::default()
        };
        let mut config = DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &trusted,
            cli_plugins: &[],
            workspace_trusted: true,
            trust_project: false,
        };
        let discovered = discover(&config);
        assert_eq!(discovered.len(), 1);
        assert!(is_trusted(&discovered[0], &config).unwrap());

        fs::write(project.join("plugin.wasm"), dummy_wasm_bytes("modified")).unwrap();
        let discovered = discover(&config);
        assert!(!is_trusted(&discovered[0], &config).unwrap());

        config.trust_project = true;
        assert!(is_trusted(&discovered[0], &config).unwrap());
    }

    /// Windows builds named a plugin's files with `\` in its trust digest until
    /// digests became the same on every platform. A plugin trusted on such a
    /// build stays trusted, for loading and in the trust review, while its
    /// files are unchanged.
    #[cfg(windows)]
    #[test]
    fn a_plugin_trusted_by_an_older_windows_build_stays_trusted() {
        use sha2::{Digest, Sha256};

        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let project = write_plugin(&workspace.path().join(".vanora/plugins"), "project");
        fs::create_dir(project.join("skills")).unwrap();
        fs::write(project.join("skills").join("guide.md"), "guide").unwrap();
        // The digest those builds saved: every file, sorted by its path with
        // `\` between folders, each name and body prefixed by its length.
        let files = ["plugin.json", "plugin.wasm", "skills\\guide.md"]
            .map(|name| (name, fs::read(project.join(name)).unwrap()));
        let mut hasher = Sha256::new();
        hasher.update((files.len() as u64).to_le_bytes());
        for (name, contents) in &files {
            hasher.update((name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update((contents.len() as u64).to_le_bytes());
            hasher.update(contents);
        }
        let hex = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let legacy = format!("sha256:{hex}");
        assert_ne!(legacy, compute_plugin_hash(&project).unwrap());

        let settings_path = user.path().join("settings.json");
        fs::write(
            &settings_path,
            json!({ "trustedPlugins": { "project": legacy } }).to_string(),
        )
        .unwrap();
        let trusted = VanoraSettings {
            trusted_plugins: [(String::from("project"), legacy)].into(),
            ..VanoraSettings::default()
        };
        let config = DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &trusted,
            cli_plugins: &[],
            workspace_trusted: true,
            trust_project: false,
        };
        let discovered = discover(&config);
        assert!(is_trusted(&discovered[0], &config).unwrap());
        let review =
            crate::runtime::plugins::project_plugin_trust(workspace.path(), &settings_path)
                .unwrap();
        assert!(review.trusted.contains_key("project"));

        fs::write(project.join("skills").join("guide.md"), "changed").unwrap();
        let discovered = discover(&config);
        assert!(!is_trusted(&discovered[0], &config).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn trust_decision_ignores_a_stale_display_hash() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let project = write_plugin(&workspace.path().join(".vanora/plugins"), "project");
        let wasm_file = project.join("plugin.wasm");

        let approved = compute_plugin_hash(&project).unwrap();
        let trusted = VanoraSettings {
            trusted_plugins: [(String::from("project"), approved.clone())].into(),
            ..VanoraSettings::default()
        };
        let config = DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &trusted,
            cli_plugins: &[],
            workspace_trusted: true,
            trust_project: false,
        };
        let discovered = discover(&config);
        assert!(is_trusted(&discovered[0], &config).unwrap());

        let original = fs::metadata(&wasm_file).unwrap().modified().unwrap();
        let mut changed = fs::read(&wasm_file).unwrap();
        let last_idx = changed.len() - 1;
        changed[last_idx] ^= 0xff;
        fs::write(&wasm_file, &changed).unwrap();
        let handle = fs::File::options().write(true).open(&wasm_file).unwrap();
        handle.set_modified(original).unwrap();

        assert_eq!(compute_plugin_hash(&project).unwrap(), approved);
        let discovered = discover(&config);
        assert!(!is_trusted(&discovered[0], &config).unwrap());
    }

    #[test]
    fn manifest_names_with_control_chars_or_path_separators_are_rejected() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let plugins = workspace.path().join(".vanora/plugins");
        for (index, bad_name) in [
            "evil\x00name",
            "evil\nname",
            "evil\x1b[31mname",
            "evil\x7fname",
            "evil\u{0085}name",
            "../escape",
            "a/b",
            "a\\b",
        ]
        .into_iter()
        .enumerate()
        {
            let dir = plugins.join(format!("bad-{index}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("plugin.json"),
                serde_json::json!({
                    "apiVersion": 2,
                    "name": bad_name,
                    "version": "0.1.0",
                    "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
                })
                .to_string(),
            )
            .unwrap();
            fs::write(dir.join("plugin.wasm"), dummy_wasm_bytes("bad")).unwrap();
        }
        let settings = VanoraSettings::default();
        let config = DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &settings,
            cli_plugins: &[],
            workspace_trusted: true,
            trust_project: false,
        };
        let mut errors = Vec::new();
        let discovered = discover_with_diagnostics(&config, &mut |error| errors.push(error));
        assert!(discovered.is_empty(), "{discovered:?}");
        assert_eq!(errors.len(), 8);
        assert!(
            errors
                .iter()
                .all(|error| error.code == PluginErrorCode::InvalidManifest)
        );
    }

    /// Writes a scripted Wasm package into the user-config `plugins/` directory.
    ///
    /// Each package gets a distinct scripted body: the plugin ID must match the
    /// manifest `id`, and duplicate digests would be indistinguishable packages.
    fn write_user_plugin(user_config_dir: &Path, id: &str, manifest: serde_json::Value) -> PathBuf {
        let package = user_config_dir.join("plugins").join(id);
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("plugin.json"), manifest.to_string()).unwrap();
        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::ok(json!({ "tools": [], "commands": [] }).to_string());
        spec.default_tui_init = Some(ScriptedAction::ok(id));
        fs::write(
            package.join("plugin.wasm"),
            build_json_scripted_component(&spec).expect("compile scripted wasm component"),
        )
        .unwrap();
        package
    }

    fn service_manifest(id: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut manifest = json!({
            "apiVersion": 2,
            "id": id,
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
        });
        let manifest_object = manifest.as_object_mut().unwrap();
        for (key, value) in extra.as_object().unwrap() {
            manifest_object.insert(key.clone(), value.clone());
        }
        manifest
    }

    /// `im-bridge` requires `im-presentation`'s service; `chat-export` is unrelated.
    fn write_messaging_fixture(user_config_dir: &Path) {
        write_user_plugin(
            user_config_dir,
            "im-presentation",
            service_manifest(
                "im-presentation",
                json!({ "provides": ["im.presentation"] }),
            ),
        );
        write_user_plugin(
            user_config_dir,
            "im-bridge",
            service_manifest(
                "im-bridge",
                json!({ "provides": ["im.bridge"], "requires": ["im.presentation"] }),
            ),
        );
        write_user_plugin(
            user_config_dir,
            "chat-export",
            service_manifest("chat-export", json!({ "provides": ["chat.export"] })),
        );
    }

    #[tokio::test]
    async fn user_service_activation_loads_selected_provider_and_its_dependencies() {
        let user = tempdir().unwrap();
        write_messaging_fixture(user.path());

        let (manager, errors) = PluginManager::load_user_plugin_services(
            user.path(),
            &VanoraSettings::default(),
            &["im.bridge"],
            &[],
        )
        .await;

        assert!(errors.is_empty(), "{errors:?}");
        let mut ids: Vec<String> = manager
            .unit_summaries()
            .iter()
            .map(|summary| summary.id.clone())
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["im-bridge", "im-presentation"]);

        manager.shutdown_all().await;
    }

    #[tokio::test]
    async fn user_service_activation_skips_unrelated_and_disabled_plugins() {
        let user = tempdir().unwrap();
        write_messaging_fixture(user.path());
        let mut lock = PluginsLockFile {
            lock_version: 1,
            plugins: BTreeMap::new(),
        };
        lock.plugins.insert(
            "im-presentation".to_owned(),
            LockedPluginEntry {
                version: "0.1.0".to_owned(),
                source: "local".to_owned(),
                sha256: "sha256:test".to_owned(),
                approved_permissions_hash: "sha256:test".to_owned(),
                enabled: false,
                config: None,
            },
        );
        write_plugins_lock(user.path(), &lock).unwrap();

        let (manager, _) = PluginManager::load_user_plugin_services(
            user.path(),
            &VanoraSettings::default(),
            &["im.bridge"],
            &[],
        )
        .await;

        // The disabled provider stays out of the manager, so its dependent never
        // activates and the unrelated plugin is never considered at all.
        assert_eq!(manager.len(), 0);

        manager.shutdown_all().await;
    }

    #[test]
    fn manifests_declaring_a_removed_runtime_are_skipped_with_a_diagnostic() {
        let user = tempdir().unwrap();
        let root = user.path().join("plugins/external");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("plugin.json"),
            service_manifest(
                "external",
                json!({ "provides": ["im.external"], "runtime": { "kind": "process", "command": ["unused"] } }),
            )
            .to_string(),
        )
        .unwrap();
        let mut errors = Vec::new();
        let discovered = discover_with_diagnostics(
            &DiscoveryConfig {
                workspace: user.path(),
                user_config_dir: user.path(),
                settings: &VanoraSettings::default(),
                cli_plugins: &[],
                workspace_trusted: false,
                trust_project: false,
            },
            &mut |error| errors.push(error),
        );

        // The manifest never reaches the kernel, so the package cannot activate
        // as a different runtime than the one it declares.
        assert!(discovered.is_empty(), "{discovered:?}");
        let error = errors
            .first()
            .expect("a diagnostic for the rejected manifest");
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);
        assert!(error.message.contains("process"), "{error}");
    }

    #[test]
    fn user_service_selection_excludes_declarative_plugins_and_their_dependents() {
        let user = tempdir().unwrap();
        let root = user.path().join("plugins/static-helper");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("plugin.json"),
            service_manifest(
                "static-helper",
                json!({ "provides": ["im.helper"], "runtime": null }),
            )
            .to_string(),
        )
        .unwrap();
        write_user_plugin(
            user.path(),
            "im-presentation",
            service_manifest(
                "im-presentation",
                json!({ "provides": ["im.presentation"], "requires": ["im.helper"] }),
            ),
        );
        let config = DiscoveryConfig {
            workspace: user.path(),
            user_config_dir: user.path(),
            settings: &VanoraSettings::default(),
            cli_plugins: &[],
            workspace_trusted: false,
            trust_project: false,
        };

        let (specs, meta, errors) =
            build_user_service_units(&config, &["im.helper", "im.presentation"], &[]);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(specs.len(), 1);
        assert!(meta.contains_key(&tenon::PluginId::new("im-presentation")));
    }

    #[tokio::test]
    async fn user_service_activation_has_no_workspace_context() {
        let user = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let provider = write_user_plugin(
            user.path(),
            "im-presentation",
            service_manifest(
                "im-presentation",
                json!({ "provides": ["im.presentation"], "permissions": { "fs": "read" } }),
            ),
        );
        // Activation must see the plugin's files, not anything in the config directory.
        fs::write(provider.join("package-data.txt"), "inside the plugin").unwrap();
        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::Sequence {
            steps: vec![
                ScriptedAction::HostFsReadUtf8 {
                    path: "package-data.txt".to_owned(),
                },
                ScriptedAction::ok("{}"),
            ],
        };
        fs::write(
            provider.join("plugin.wasm"),
            build_json_scripted_component(&spec).unwrap(),
        )
        .unwrap();
        // Discovery must not pick up project plugins even if one exists.
        write_plugin(&workspace.path().join(".vanora/plugins"), "project-only");

        let (manager, errors) = PluginManager::load_user_plugin_services(
            user.path(),
            &VanoraSettings::default(),
            &["im.presentation"],
            &[],
        )
        .await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(manager.len(), 1);

        let host_context = manager.kernel().host_context().await;
        assert_eq!(host_context.workspace_dir, None);
        assert_eq!(host_context.user_config_dir.as_deref(), Some(user.path()));

        manager.shutdown_all().await;
    }
}
