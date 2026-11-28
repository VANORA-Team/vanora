//! Plugin directory discovery and project trust checks.

use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

use super::{
    PluginError, PluginErrorCode, PluginLoadConfig, PluginManager, PluginManifest, PluginResult,
    PluginTuiEntry,
    trust::{compute_plugin_hash, compute_plugin_hash_uncached, hash_with_tui_sources},
};
use crate::settings::VanoraSettings;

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
    eprintln!("vanora: {error}");
}

/// Discover plugins in precedence order: CLI, settings, project, global.
///
/// Duplicate plugin names keep the first occurrence. Invalid manifests and
/// missing directories are skipped with a diagnostic on stderr.
pub(crate) fn discover(config: &DiscoveryConfig<'_>) -> Vec<DiscoveredPlugin> {
    discover_with_diagnostics(config, &mut stderr_diagnostic)
}

fn discover_with_diagnostics(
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

/// Load every trusted plugin into `manager`.
pub(crate) async fn load_plugins(
    manager: &mut PluginManager,
    config: &DiscoveryConfig<'_>,
) -> Vec<PluginError> {
    let mut errors = Vec::new();
    for plugin in discover(config) {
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
        if let Err(error) = manager
            .load_plugin(plugin.manifest.clone(), plugin.root.clone())
            .await
        {
            errors.push(error);
        }
    }
    errors
}

fn needs_saved_trust(plugin: &DiscoveredPlugin, config: &DiscoveryConfig<'_>) -> bool {
    plugin.source == PluginSource::Project && !config.trust_project
}

fn has_saved_trust(plugin: &DiscoveredPlugin, config: &DiscoveryConfig<'_>, hash: &str) -> bool {
    config
        .settings
        .trusted_plugins
        .get(&plugin.manifest.name)
        .is_some_and(|trusted| trusted == hash)
}

fn trust_required(plugin: &DiscoveredPlugin) -> PluginError {
    PluginError::for_plugin(
        PluginErrorCode::TrustRequired,
        plugin.manifest.name.clone(),
        format!("project plugin {} is not trusted", plugin.root.display()),
    )
}

fn is_trusted(plugin: &DiscoveredPlugin, config: &DiscoveryConfig<'_>) -> PluginResult<bool> {
    if !needs_saved_trust(plugin, config) {
        return Ok(true);
    }
    // The display cache only proves the tree looked unchanged by size and
    // mtime; loading a plugin must hash the bytes it is about to execute.
    let hash = compute_plugin_hash_uncached(&plugin.root)?;
    Ok(has_saved_trust(plugin, config, &hash))
}

const MAX_TUI_SOURCE_BYTES: usize = 1024 * 1024;

pub(crate) fn discover_tui_plugins(
    config: &DiscoveryConfig<'_>,
) -> (Vec<PluginTuiEntry>, Vec<PluginError>) {
    let mut errors = Vec::new();
    let mut entries = Vec::new();
    for plugin in discover_with_diagnostics(config, &mut |error| errors.push(error)) {
        let Some(tui) = &plugin.manifest.tui else {
            continue;
        };
        match load_tui_entry(&plugin, &tui.entry, config) {
            Ok(entry) => entries.push(entry),
            Err(error) => errors.push(error),
        }
    }
    (entries, errors)
}

fn load_tui_entry(
    plugin: &DiscoveredPlugin,
    entry: &Path,
    config: &DiscoveryConfig<'_>,
) -> PluginResult<PluginTuiEntry> {
    let error =
        |code, message| PluginError::for_plugin(code, plugin.manifest.name.clone(), message);
    if plugin.manifest.api_version != 1 {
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
            "tui.entry must be a relative path inside the plugin root".to_owned(),
        ));
    }
    let entry: PathBuf = entry
        .components()
        .filter(|part| *part != Component::CurDir)
        .collect();
    let source = if needs_saved_trust(plugin, config) {
        if !config
            .settings
            .trusted_plugins
            .contains_key(&plugin.manifest.name)
        {
            return Err(trust_required(plugin));
        }
        // Use the same bytes for the trust digest and evaluation, even if a file
        // is replaced between discovery and loading.
        let snapshot = hash_with_tui_sources(&plugin.root, &entry)?;
        if !has_saved_trust(plugin, config, &snapshot.digest) {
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
                "tui.entry must name a regular file inside the plugin root".to_owned(),
            ));
        }
        let mut source = Vec::new();
        fs::File::open(&path)
            .and_then(|file| {
                file.take((MAX_TUI_SOURCE_BYTES + 1) as u64)
                    .read_to_end(&mut source)
            })
            .map_err(|cause| {
                error(
                    PluginErrorCode::Io,
                    format!("cannot read TUI entry {}: {cause}", path.display()),
                )
            })?;
        source
    };
    if source.len() > MAX_TUI_SOURCE_BYTES {
        return Err(error(
            PluginErrorCode::ResourceLimit,
            format!("TUI entry exceeds {MAX_TUI_SOURCE_BYTES} bytes"),
        ));
    }
    let source = String::from_utf8(source).map_err(|cause| {
        error(
            PluginErrorCode::InvalidManifest,
            format!("TUI entry must be UTF-8: {cause}"),
        )
    })?;
    Ok(PluginTuiEntry {
        plugin: plugin.manifest.name.clone().into(),
        source,
        session_access: plugin.manifest.permissions.session,
    })
}

/// Hashes conventionally placed and explicitly configured project plugins.
///
/// Uses the same workspace boundary and project precedence as plugin discovery.
/// The result is sorted by plugin name.
pub fn project_plugin_hashes(workspace: &Path) -> PluginResult<Vec<(String, String)>> {
    project_plugin_hashes_with(workspace, compute_plugin_hash)
}

pub(super) fn project_plugin_hashes_uncached(
    workspace: &Path,
) -> PluginResult<Vec<(String, String)>> {
    project_plugin_hashes_with(workspace, compute_plugin_hash_uncached)
}

fn project_plugin_hashes_with(
    workspace: &Path,
    hash: impl Fn(&Path) -> PluginResult<String>,
) -> PluginResult<Vec<(String, String)>> {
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
            let hash = hash(&plugin.root)?;
            Ok((plugin.manifest.name, hash))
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
    if let Err(reason) = validate_plugin_name(&manifest.name) {
        report(PluginError::new(
            PluginErrorCode::InvalidManifest,
            format!(
                "invalid plugin manifest {}: {reason}",
                manifest_path.display()
            ),
        ));
        return;
    }
    if !names.insert(manifest.name.clone()) {
        report(PluginError::new(
            PluginErrorCode::InvalidManifest,
            format!(
                "plugin {} already loaded from a higher-precedence source; skipping {}",
                manifest.name,
                root.display(),
            ),
        ));
        return;
    }
    plugins.push(DiscoveredPlugin {
        manifest,
        manifest_json: contents,
        root: root.to_path_buf(),
        source,
    });
}

fn validate_plugin_name(name: &str) -> Result<(), String> {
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
    use std::fs;
    use tempfile::tempdir;

    fn write_plugin(root: &Path, name: &str) -> PathBuf {
        let directory = root.join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("plugin.json"),
            serde_json::json!({
                "apiVersion": 1,
                "name": name,
                "version": "0.1.0",
                "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            directory.join("index.js"),
            "module.exports = function () {};",
        )
        .unwrap();
        directory
    }

    #[test]
    fn frontend_discovery_rechecks_project_source_on_reload() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let plugins = workspace.path().join(".vanora/plugins");
        write_plugin(&plugins, "legacy");
        let project = write_plugin(&plugins, "frontend");
        fs::write(
            project.join("plugin.json"),
            serde_json::json!({
                "apiVersion": 1,
                "name": "frontend",
                "version": "0.1.0",
                "tui": { "entry": "./tui.js" },
                "permissions": { "session": "read" }
            })
            .to_string(),
        )
        .unwrap();
        let first = "module.exports = () => 1;";
        fs::write(project.join("tui.js"), first).unwrap();
        let settings = VanoraSettings::default();
        let config = DiscoveryConfig {
            workspace: workspace.path(),
            user_config_dir: user.path(),
            settings: &settings,
            cli_plugins: &[],
            workspace_trusted: true,
            trust_project: false,
        };
        let (entries, errors) = discover_tui_plugins(&config);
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
        let (entries, errors) = discover_tui_plugins(&config);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, first);
        assert_eq!(entries[0].session_access, super::super::SessionAccess::Read);

        fs::write(project.join("tui.js"), "module.exports = () => 2;").unwrap();
        let (entries, errors) = discover_tui_plugins(&config);
        assert!(entries.is_empty());
        assert_eq!(errors[0].code, PluginErrorCode::TrustRequired);
    }

    #[test]
    fn explicit_plugin_cannot_point_its_frontend_outside_the_package() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let package = write_plugin(workspace.path(), "frontend");
        fs::write(
            package.join("plugin.json"),
            serde_json::json!({
                "apiVersion": 1,
                "name": "frontend",
                "version": "0.1.0",
                "tui": { "entry": "../outside.js" }
            })
            .to_string(),
        )
        .unwrap();
        let (entries, errors) = discover_tui_plugins(&DiscoveryConfig {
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
        let discovered = discover(&config);
        let names = discovered
            .iter()
            .map(|plugin| plugin.manifest.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["shared", "settings-only", "project-only"]);
        assert_eq!(discovered[0].source, PluginSource::Cli);
        assert_eq!(discovered[1].source, PluginSource::Settings);
        assert_eq!(discovered[2].source, PluginSource::Project);

        // The global duplicate is not loaded.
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
                    "apiVersion": 1,
                    "name": "shared",
                    "version": "0.1.0",
                    "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
                })
                .to_string(),
            )
            .unwrap();
        }
        fs::write(second.join("index.js"), "module.exports = 1;").unwrap();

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

        // A content change invalidates the saved hash.
        fs::write(project.join("index.js"), "module.exports = 1;").unwrap();
        let discovered = discover(&config);
        assert!(!is_trusted(&discovered[0], &config).unwrap());

        config.trust_project = true;
        assert!(is_trusted(&discovered[0], &config).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn trust_decision_ignores_a_stale_display_hash() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let project = write_plugin(&workspace.path().join(".vanora/plugins"), "project");
        let index = project.join("index.js");

        // Populate the display cache with the approved bytes.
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

        // Same length and the original mtime: the display cache still returns
        // the approved digest, but the trust decision must hash the new bytes.
        let original = fs::metadata(&index).unwrap().modified().unwrap();
        let mut changed = fs::read(&index).unwrap();
        changed[0] = b'M';
        fs::write(&index, &changed).unwrap();
        let handle = fs::File::options().write(true).open(&index).unwrap();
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
                    "apiVersion": 1,
                    "name": bad_name,
                    "version": "0.1.0",
                    "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
                })
                .to_string(),
            )
            .unwrap();
            fs::write(dir.join("index.js"), "module.exports = function () {};").unwrap();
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
}
