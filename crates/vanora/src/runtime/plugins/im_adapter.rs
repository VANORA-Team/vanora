//! Resolve an ordinary package's native adapter only when an IM instance selects it.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{
    PluginError, PluginErrorCode, PluginManifest, PluginResult, read_plugins_lock,
    trust::{stage_installed_package, verified_package_digest},
    validate_package_id, validate_package_path,
};

/// A private package snapshot that stays available for the adapter's lifetime.
#[derive(Debug)]
pub(crate) struct InstalledImAdapter {
    pub(crate) program: PathBuf,
    _snapshot: tempfile::TempDir,
}

/// Resolve only a user-installed, enabled package whose bytes match the lockfile.
/// A concurrent install may replace the source, but never the verified snapshot.
pub(crate) fn resolve_installed_im_adapter(
    user_dir: &Path,
    id: &str,
) -> PluginResult<InstalledImAdapter> {
    let error = |code, message: String| PluginError::for_plugin(code, id.to_owned(), message);
    validate_package_id(id)
        .map_err(|cause| error(PluginErrorCode::InvalidParams, cause.to_string()))?;
    let lock = read_plugins_lock(user_dir)?;
    let entry = lock.plugins.get(id).ok_or_else(|| {
        error(
            PluginErrorCode::InvalidParams,
            "plugin is not installed in the user agent directory".to_owned(),
        )
    })?;
    if !entry.enabled {
        return Err(error(
            PluginErrorCode::PermissionDenied,
            "plugin is disabled".to_owned(),
        ));
    }

    let plugins = user_dir.join("plugins");
    let root = plugins.join(id);
    for dir in [&plugins, &root] {
        let metadata = fs::symlink_metadata(dir).map_err(|cause| {
            error(
                PluginErrorCode::Io,
                format!("inspect {}: {cause}", dir.display()),
            )
        })?;
        if !metadata.is_dir() {
            return Err(error(
                PluginErrorCode::PermissionDenied,
                format!("{} must be a directory, not a symlink", dir.display()),
            ));
        }
    }
    let snapshot = tempfile::Builder::new()
        .prefix(".im-adapter-")
        .tempdir_in(user_dir)
        .map_err(|cause| {
            error(
                PluginErrorCode::Io,
                format!("create private adapter snapshot: {cause}"),
            )
        })?;
    if stage_installed_package(&root, Some(snapshot.path()))? != entry.sha256 {
        return Err(error(
            PluginErrorCode::TrustRequired,
            "installed plugin bytes do not match plugins.lock; reinstall the package".to_owned(),
        ));
    }
    let root = snapshot.path();
    // Parse and verify the same snapshot that the supervisor will launch.
    verified_package_digest(root, &user_dir.join("settings.json"))?;

    let raw = fs::read(root.join("plugin.json"))
        .map_err(|cause| error(PluginErrorCode::Io, format!("read plugin.json: {cause}")))?;
    let manifest: PluginManifest = serde_json::from_slice(&raw).map_err(|cause| {
        error(
            PluginErrorCode::InvalidManifest,
            format!("invalid plugin.json: {cause}"),
        )
    })?;
    if manifest.id != id || !matches!(manifest.api_version, 1 | 2) {
        return Err(error(
            PluginErrorCode::InvalidManifest,
            "unexpected plugin ID or manifest version".to_owned(),
        ));
    }
    let relative = manifest
        .resources
        .im_adapter
        .as_deref()
        .and_then(Path::to_str)
        .ok_or_else(|| {
            error(
                PluginErrorCode::InvalidManifest,
                "plugin does not declare a resources.imAdapter path".to_owned(),
            )
        })?;
    let relative = relative.strip_prefix("./").unwrap_or(relative);
    validate_package_path(relative).map_err(|cause| {
        error(
            PluginErrorCode::InvalidManifest,
            format!("invalid resources.imAdapter: {cause}"),
        )
    })?;
    if !manifest.permissions.allows_seam("im_channel") {
        return Err(error(
            PluginErrorCode::PermissionDenied,
            "resources.imAdapter requires im_channel in permissions.seams".to_owned(),
        ));
    }

    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path).map_err(|cause| {
        error(
            PluginErrorCode::Io,
            format!("inspect adapter {}: {cause}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(error(
            PluginErrorCode::InvalidManifest,
            "resources.imAdapter must name a regular file".to_owned(),
        ));
    }
    let root = root
        .canonicalize()
        .map_err(|cause| error(PluginErrorCode::Io, format!("resolve plugin root: {cause}")))?;
    let adapter = path
        .canonicalize()
        .map_err(|cause| error(PluginErrorCode::Io, format!("resolve adapter: {cause}")))?;
    if !adapter.starts_with(root) {
        return Err(error(
            PluginErrorCode::PermissionDenied,
            "resources.imAdapter escapes its package".to_owned(),
        ));
    }
    mark_executable(&adapter).map_err(|cause| {
        error(
            PluginErrorCode::Io,
            format!("mark adapter executable: {cause}"),
        )
    })?;
    Ok(InstalledImAdapter {
        program: adapter,
        _snapshot: snapshot,
    })
}

/// Grant owner execute permission only to the declared adapter before installation.
pub(crate) fn mark_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::plugins::{LockedPluginEntry, PluginsLockFile, write_plugins_lock};
    use serde_json::json;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn write_adapter_plugin(
        user: &Path,
        id: &str,
        declared: serde_json::Value,
        seams: serde_json::Value,
    ) -> PathBuf {
        let root = user.join("plugins").join(id);
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(
            root.join("plugin.json"),
            json!({
                "apiVersion": 2,
                "id": id,
                "version": "0.1.0",
                "description": "im adapter fixture",
                "resources": { "imAdapter": declared },
                "permissions": { "seams": seams },
            })
            .to_string(),
        )
        .unwrap();
        fs::write(root.join("bin/adapter.exe"), b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                root.join("bin/adapter.exe"),
                fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
        root
    }

    fn lock_plugin(user: &Path, id: &str, root: &Path, enabled: bool) {
        let digest = stage_installed_package(root, None).unwrap();
        let mut lock = PluginsLockFile {
            lock_version: 1,
            plugins: BTreeMap::new(),
        };
        lock.plugins.insert(
            id.to_owned(),
            LockedPluginEntry {
                version: "0.1.0".to_owned(),
                source: "local".to_owned(),
                sha256: digest,
                approved_permissions_hash: "sha256:test".to_owned(),
                enabled,
                config: None,
            },
        );
        write_plugins_lock(user, &lock).unwrap();
    }

    #[test]
    fn resolves_the_enabled_installed_adapter() {
        let user = tempdir().unwrap();
        let root = write_adapter_plugin(
            user.path(),
            "telegram",
            json!("bin/adapter.exe"),
            json!(["im_channel"]),
        );
        lock_plugin(user.path(), "telegram", &root, true);
        let resolved = resolve_installed_im_adapter(user.path(), "telegram").unwrap();
        let adapter = root.join("bin/adapter.exe");
        assert_ne!(resolved.program, adapter.canonicalize().unwrap());
        let initial = fs::read(&adapter).unwrap();
        assert_eq!(fs::read(&resolved.program).unwrap(), initial);

        // Replacing the installed bytes after verification cannot change what
        // the supervisor runs with this launch handle.
        fs::write(&adapter, b"unverified replacement").unwrap();
        assert_eq!(fs::read(&resolved.program).unwrap(), initial);
        assert!(resolve_installed_im_adapter(user.path(), "telegram").is_err());
    }

    #[test]
    fn rejects_unsafe_ids_and_paths() {
        let user = tempdir().unwrap();
        for id in ["", "..", ".", "../telegram", "a/b", "a\\b"] {
            assert!(
                resolve_installed_im_adapter(user.path(), id).is_err(),
                "{id:?} must be rejected"
            );
        }
        let root = write_adapter_plugin(
            user.path(),
            "escape",
            json!("../outside"),
            json!(["im_channel"]),
        );
        lock_plugin(user.path(), "escape", &root, true);
        assert!(resolve_installed_im_adapter(user.path(), "escape").is_err());

        let root = write_adapter_plugin(
            user.path(),
            "absolute",
            json!("/bin/sh"),
            json!(["im_channel"]),
        );
        lock_plugin(user.path(), "absolute", &root, true);
        assert!(resolve_installed_im_adapter(user.path(), "absolute").is_err());
    }

    #[test]
    fn rejects_missing_seam_and_mismatched_digest() {
        let user = tempdir().unwrap();
        let root = write_adapter_plugin(user.path(), "noseam", json!("bin/adapter.exe"), json!([]));
        lock_plugin(user.path(), "noseam", &root, true);
        assert!(resolve_installed_im_adapter(user.path(), "noseam").is_err());

        let root = write_adapter_plugin(
            user.path(),
            "tampered",
            json!("bin/adapter.exe"),
            json!(["im_channel"]),
        );
        lock_plugin(user.path(), "tampered", &root, true);
        fs::write(root.join("bin/adapter.exe"), b"#!/bin/sh\necho replaced\n").unwrap();
        let error = resolve_installed_im_adapter(user.path(), "tampered").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::TrustRequired);
    }

    #[test]
    fn rejects_disabled_missing_and_symlinked_entries() {
        let user = tempdir().unwrap();
        let root = write_adapter_plugin(
            user.path(),
            "disabled",
            json!("bin/adapter.exe"),
            json!(["im_channel"]),
        );
        lock_plugin(user.path(), "disabled", &root, true);
        let mut lock = read_plugins_lock(user.path()).unwrap();
        lock.plugins.get_mut("disabled").unwrap().enabled = false;
        write_plugins_lock(user.path(), &lock).unwrap();
        assert!(resolve_installed_im_adapter(user.path(), "disabled").is_err());

        assert!(resolve_installed_im_adapter(user.path(), "unlocked").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let root = write_adapter_plugin(
                user.path(),
                "symlinked",
                json!("bin/adapter.exe"),
                json!(["im_channel"]),
            );
            lock_plugin(user.path(), "symlinked", &root, true);
            let outside = user.path().join("outside");
            fs::write(&outside, b"#!/bin/sh\n").unwrap();
            fs::remove_file(root.join("bin/adapter.exe")).unwrap();
            symlink(&outside, root.join("bin/adapter.exe")).unwrap();
            assert!(resolve_installed_im_adapter(user.path(), "symlinked").is_err());
        }
    }
}
