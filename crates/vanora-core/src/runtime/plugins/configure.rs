//! Persistent configuration for enabled plugins installed in the user agent
//! directory.
//!
//! [`read`] returns what the plugin would receive, with schema defaults applied.
//! [`apply`] validates a replacement against the installed package's schema and
//! atomically replaces the lockfile entry. When it also updates `agentService`
//! bindings, a failure in the second write restores the lockfile. Only enabled,
//! installed user-level packages can be changed.

use std::{fs, path::Path};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{PluginManifest, PluginsLockFile, read_plugins_lock, validate_package_id};
use crate::{
    im::ImConfig,
    runtime::settings::{lock_settings_file, write_settings_file},
};

/// The managed, enabled IM channels that should use this plugin service.
/// Channels assigned to another service are never overwritten; unmanaged or
/// disabled channels are never modified.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Bindings {
    pub service: String,
    pub channels: Vec<String>,
}

fn effective_config(manifest: &PluginManifest, config: &Value) -> Result<Value> {
    tenon::validate_and_apply_defaults(config, manifest.config_schema.as_ref()).map_err(|error| {
        anyhow!(
            "invalid configuration for plugin {:?}: {error}",
            manifest.id
        )
    })
}

/// Read the enabled user plugin's manifest from the directory discovery loads.
fn installed_manifest(user_dir: &Path, id: &str, lock: &PluginsLockFile) -> Result<PluginManifest> {
    validate_package_id(id)?;
    let entry = lock
        .plugins
        .get(id)
        .with_context(|| format!("plugin {id:?} is not installed in the user agent directory"))?;
    ensure!(entry.enabled, "plugin {id:?} is disabled");
    let path = user_dir.join("plugins").join(id).join("plugin.json");
    let raw = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    let manifest: PluginManifest = serde_json::from_slice(&raw)
        .with_context(|| format!("invalid plugin manifest {}", path.display()))?;
    ensure!(
        manifest.id == id,
        "plugin manifest id {:?} does not match {id:?}",
        manifest.id
    );
    ensure!(
        matches!(manifest.api_version, 1 | 2),
        "unsupported apiVersion {}",
        manifest.api_version
    );
    Ok(manifest)
}

/// Return the configuration the plugin receives, including schema defaults.
pub fn read(user_dir: &Path, id: &str) -> Result<Value> {
    let lock = read_plugins_lock(user_dir)?;
    let manifest = installed_manifest(user_dir, id, &lock)?;
    let config = lock.plugins[id].config.as_ref();
    effective_config(&manifest, config.unwrap_or(&json!({})))
}

/// Replace the plugin configuration. Omit bindings to leave IM settings alone,
/// or pass an empty channel list to disconnect just the specified service.
pub fn apply(user_dir: &Path, id: &str, config: Value, bindings: Option<Bindings>) -> Result<()> {
    update(user_dir, id, Some(config), bindings)
}

/// Change only the service's bindings without pinning current schema defaults.
pub fn bind(user_dir: &Path, id: &str, bindings: Bindings) -> Result<()> {
    update(user_dir, id, None, Some(bindings))
}

fn update(
    user_dir: &Path,
    id: &str,
    config: Option<Value>,
    bindings: Option<Bindings>,
) -> Result<()> {
    let path = user_dir.join("plugins.lock");
    let _guard = lock_settings_file(&path)?;
    let original = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let lock: PluginsLockFile = serde_json::from_str(&original).context("invalid plugins.lock")?;
    let manifest = installed_manifest(user_dir, id, &lock)?;
    let stored = lock.plugins[id].config.as_ref();
    // The lockfile uses null for an absent configuration. It cannot represent
    // an explicit JSON null as a plugin's root value.
    let raw = config.as_ref().or(stored);
    ensure!(
        !raw.is_some_and(Value::is_null),
        "plugin config cannot be null"
    );
    effective_config(&manifest, raw.unwrap_or(&json!({})))?;
    let edit = if let Some(Bindings { service, channels }) = bindings {
        ensure!(
            !service.trim().is_empty()
                && manifest.runtime.is_some()
                && manifest.provides.contains(&service),
            "plugin {id:?} does not provide service {service:?}"
        );
        ImConfig::prepare_agent_service(user_dir.join("im.json"), &service, &channels)?
    } else {
        None
    };
    ensure!(
        fs::read_to_string(&path)? == original,
        "plugins.lock changed during setup. Try again."
    );
    let Some(config) = config.filter(|value| Some(value) != stored) else {
        return match edit {
            Some(edit) => edit.save(),
            None => Ok(()),
        };
    };

    // Edit just this field to keep every other entry and any additional lock
    // metadata intact. Persist raw values so new defaults can apply on upgrade.
    let mut document: Value = serde_json::from_str(&original)?;
    let entry = document
        .get_mut("plugins")
        .and_then(|plugins| plugins.get_mut(id))
        .and_then(Value::as_object_mut)
        .context("invalid plugins.lock entry")?;
    entry.insert("config".into(), config);
    let mut updated = serde_json::to_string_pretty(&document)?;
    updated.push('\n');
    let result = write_settings_file(&path, &updated).and_then(|()| match edit {
        Some(edit) => edit.save(),
        None => Ok(()),
    });
    if let Err(error) = result {
        // The atomic writer may also report a directory sync failure after
        // replacement. Never roll back over a concurrent package update.
        if fs::read_to_string(&path)? == updated {
            write_settings_file(&path, &original)
                .with_context(|| format!("{error:#}. Failed to restore plugins.lock"))?;
        }
        return Err(error);
    }
    Ok(())
}
