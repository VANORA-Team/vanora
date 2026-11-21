//! Plugin directory discovery and project trust checks.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use super::{
    PluginError, PluginErrorCode, PluginManager, PluginManifest, PluginResult,
    trust::{compute_plugin_hash, compute_plugin_hash_uncached},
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
    pub root: PathBuf,
    pub source: PluginSource,
}

pub(crate) struct DiscoveryConfig<'a> {
    pub workspace: &'a Path,
    pub user_config_dir: &'a Path,
    pub settings: &'a VanoraSettings,
    pub cli_plugins: &'a [PathBuf],
    pub trust_project: bool,
}

/// Discover plugins in precedence order: CLI, settings, project, global.
///
/// Duplicate plugin names keep the first occurrence. Invalid manifests and
/// missing directories are skipped with a diagnostic on stderr.
pub(crate) fn discover(config: &DiscoveryConfig<'_>) -> Vec<DiscoveredPlugin> {
    let mut plugins = Vec::new();
    let mut names = HashSet::new();

    for path in config.cli_plugins {
        add_plugin(path, PluginSource::Cli, &mut plugins, &mut names);
    }
    for path in config.settings.plugins.as_deref().unwrap_or_default() {
        let path = resolve_setting_path(config.workspace, path);
        add_plugin(&path, PluginSource::Settings, &mut plugins, &mut names);
    }
    add_directory(
        &config.workspace.join(".vanora/plugins"),
        PluginSource::Project,
        &mut plugins,
        &mut names,
    );
    add_directory(
        &config.user_config_dir.join("plugins"),
        PluginSource::Global,
        &mut plugins,
        &mut names,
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
                errors.push(PluginError::for_plugin(
                    PluginErrorCode::TrustRequired,
                    plugin.manifest.name.clone(),
                    format!("project plugin {} is not trusted", plugin.root.display()),
                ));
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

fn is_trusted(plugin: &DiscoveredPlugin, config: &DiscoveryConfig<'_>) -> PluginResult<bool> {
    if plugin.source != PluginSource::Project {
        return Ok(true);
    }
    if config.trust_project {
        return Ok(true);
    }
    // The display cache only proves the tree looked unchanged by size and
    // mtime; loading a plugin must hash the bytes it is about to execute.
    let hash = compute_plugin_hash_uncached(&plugin.root)?;
    Ok(config
        .settings
        .trusted_plugins
        .get(&plugin.manifest.name)
        .is_some_and(|trusted| trusted == &hash))
}

/// Hashes every plugin under the workspace's project plugin directory.
///
/// Only `<workspace>/.vanora/plugins` is scanned. Invalid manifests are skipped
/// like discovery does, duplicate names keep the first directory in sorted
/// order, and the result is sorted by plugin name.
pub fn project_plugin_hashes(workspace: &Path) -> PluginResult<Vec<(String, String)>> {
    let mut plugins = Vec::new();
    let mut names = HashSet::new();
    add_directory(
        &workspace.join(".vanora/plugins"),
        PluginSource::Project,
        &mut plugins,
        &mut names,
    );

    let mut hashes = plugins
        .into_iter()
        .map(|plugin| {
            let hash = compute_plugin_hash(&plugin.root)?;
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
) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut paths = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            add_plugin(&path, source, plugins, names);
        }
    }
}

fn add_plugin(
    root: &Path,
    source: PluginSource,
    plugins: &mut Vec<DiscoveredPlugin>,
    names: &mut HashSet<String>,
) {
    let manifest_path = root.join("plugin.json");
    let contents = match fs::read_to_string(&manifest_path) {
        Ok(contents) => contents,
        Err(error) => {
            eprintln!(
                "vanora: could not read plugin manifest {}: {error}",
                manifest_path.display()
            );
            return;
        }
    };
    let manifest: PluginManifest = match serde_json::from_str(&contents) {
        Ok(manifest) => manifest,
        Err(error) => {
            eprintln!(
                "vanora: invalid plugin manifest {}: {error}",
                manifest_path.display()
            );
            return;
        }
    };
    if !names.insert(manifest.name.clone()) {
        eprintln!(
            "vanora: plugin {} already loaded from a higher-precedence source; skipping {}",
            manifest.name,
            root.display()
        );
        return;
    }
    plugins.push(DiscoveredPlugin {
        manifest,
        root: root.to_path_buf(),
        source,
    });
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
}
