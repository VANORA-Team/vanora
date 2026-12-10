//! Resolve an ordinary package's native adapter only when an IM instance selects it.
//!
//! The same verified snapshot also serves `/im --guide`: it reads the package's
//! declared setup text from authenticated bytes without launching anything.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{
    PluginError, PluginErrorCode, PluginManifest, PluginResult, read_plugins_lock,
    trust::{stage_installed_package, verified_package_digest},
    validate_package_id, validate_package_path,
};

/// The longest setup guide `/im --guide` shows, in UTF-8 bytes.
pub(crate) const MAX_IM_SETUP_GUIDE_BYTES: usize = 512;

/// A private package snapshot that stays available for the adapter's lifetime.
#[derive(Debug)]
pub(crate) struct InstalledImAdapter {
    pub(crate) program: PathBuf,
    _snapshot: tempfile::TempDir,
}

/// A short, validated setup guide taken from a verified package manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ImSetupGuide {
    /// The installed package the guide came from.
    pub(crate) plugin: String,
    /// One line of plain text: no control characters, surrounding space trimmed.
    pub(crate) text: String,
}

/// A verified, enabled user-installed package snapshot plus its manifest.
pub(crate) struct InstalledPluginSnapshot {
    id: String,
    manifest: PluginManifest,
    snapshot: tempfile::TempDir,
}

impl InstalledPluginSnapshot {
    /// The package's private snapshot root; the directory is removed on drop.
    pub(crate) fn root(&self) -> &Path {
        self.snapshot.path()
    }

    fn error(&self, code: PluginErrorCode, message: impl Into<String>) -> PluginError {
        PluginError::for_plugin(code, self.id.clone(), message.into())
    }
}

impl std::fmt::Debug for InstalledPluginSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InstalledPluginSnapshot")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Copy only an enabled, user-installed package whose bytes match the lockfile
/// into a private snapshot, then decode that snapshot's manifest. A concurrent
/// install may replace the source, but never the verified snapshot.
pub(crate) fn resolve_installed_plugin_snapshot(
    user_dir: &Path,
    id: &str,
) -> PluginResult<InstalledPluginSnapshot> {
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
    Ok(InstalledPluginSnapshot {
        id: id.to_owned(),
        manifest,
        snapshot,
    })
}

/// Resolve only a user-installed, enabled package whose bytes match the lockfile.
/// A concurrent install may replace the source, but never the verified snapshot.
pub(crate) fn resolve_installed_im_adapter(
    user_dir: &Path,
    id: &str,
) -> PluginResult<InstalledImAdapter> {
    let installed = resolve_installed_plugin_snapshot(user_dir, id)?;
    let manifest = &installed.manifest;
    let relative = manifest
        .resources
        .im_adapter
        .as_deref()
        .and_then(Path::to_str)
        .ok_or_else(|| {
            installed.error(
                PluginErrorCode::InvalidManifest,
                "plugin does not declare a resources.imAdapter path",
            )
        })?;
    let relative = relative.strip_prefix("./").unwrap_or(relative);
    validate_package_path(relative).map_err(|cause| {
        installed.error(
            PluginErrorCode::InvalidManifest,
            format!("invalid resources.imAdapter: {cause}"),
        )
    })?;
    if !manifest.permissions.allows_seam("im_channel") {
        return Err(installed.error(
            PluginErrorCode::PermissionDenied,
            "resources.imAdapter requires im_channel in permissions.seams",
        ));
    }

    let root = installed.root();
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path).map_err(|cause| {
        installed.error(
            PluginErrorCode::Io,
            format!("inspect adapter {}: {cause}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(installed.error(
            PluginErrorCode::InvalidManifest,
            "resources.imAdapter must name a regular file",
        ));
    }
    let root = root.canonicalize().map_err(|cause| {
        installed.error(PluginErrorCode::Io, format!("resolve plugin root: {cause}"))
    })?;
    let adapter = path.canonicalize().map_err(|cause| {
        installed.error(PluginErrorCode::Io, format!("resolve adapter: {cause}"))
    })?;
    if !adapter.starts_with(&root) {
        return Err(installed.error(
            PluginErrorCode::PermissionDenied,
            "resources.imAdapter escapes its package",
        ));
    }
    mark_executable(&adapter).map_err(|cause| {
        installed.error(
            PluginErrorCode::Io,
            format!("mark adapter executable: {cause}"),
        )
    })?;
    let InstalledPluginSnapshot { snapshot, .. } = installed;
    Ok(InstalledImAdapter {
        program: adapter,
        _snapshot: snapshot,
    })
}

/// Read one platform's setup guide from a verified, enabled package manifest.
///
/// Only the manifest's inline `resources.imSetupGuides` text is used: the guide
/// path never requires `resources.imAdapter`, marks nothing executable, and
/// starts no process. Text that is unsafe to show is rejected rather than
/// partially rendered.
pub(crate) fn read_installed_im_setup_guide(
    user_dir: &Path,
    id: &str,
    platform: &str,
) -> PluginResult<ImSetupGuide> {
    let installed = resolve_installed_plugin_snapshot(user_dir, id)?;
    let Some(raw) = installed.manifest.resources.im_setup_guides.get(platform) else {
        return Err(installed.error(
            PluginErrorCode::InvalidManifest,
            format!("package does not declare a setup guide for {platform}"),
        ));
    };
    // Entries decode without failing the manifest, so check only the one requested:
    // an unusable entry for another platform never blocks this guide.
    let Some(raw) = raw.as_str() else {
        return Err(installed.error(
            PluginErrorCode::InvalidManifest,
            format!("the setup guide for {platform} must be a string"),
        ));
    };
    let text = sanitize_im_setup_guide(raw)
        .map_err(|reason| installed.error(PluginErrorCode::InvalidManifest, reason))?;
    Ok(ImSetupGuide {
        plugin: installed.id,
        text,
    })
}

/// Accept one short line of plain text: at most
/// [`MAX_IM_SETUP_GUIDE_BYTES`] bytes, no control characters, line or paragraph
/// separators, or bidirectional overrides, so what is shown is what was written.
pub(crate) fn sanitize_im_setup_guide(raw: &str) -> Result<String, String> {
    if raw.len() > MAX_IM_SETUP_GUIDE_BYTES {
        return Err(format!(
            "setup guide exceeds {MAX_IM_SETUP_GUIDE_BYTES} bytes"
        ));
    }
    // Check the raw text first: a trailing newline or bidi override that trimming
    // would remove must still reject the guide rather than be silently dropped.
    if raw
        .chars()
        .any(|ch| ch.is_control() || is_disallowed_guide_char(ch))
    {
        return Err("setup guide must be one line of printable text".to_owned());
    }
    let text = raw.trim();
    if text.is_empty() {
        return Err("setup guide is empty".to_owned());
    }
    Ok(text.to_owned())
}

/// Format and separator characters can hide, split, or reorder text even though
/// `char::is_control` is false for them.
fn is_disallowed_guide_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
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
    use ring::signature::Ed25519KeyPair;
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

    fn write_guide_plugin(
        user: &Path,
        id: &str,
        guides: serde_json::Value,
        adapter: Option<serde_json::Value>,
    ) -> PathBuf {
        let root = user.join("plugins").join(id);
        fs::create_dir_all(&root).unwrap();
        let mut resources = json!({ "imSetupGuides": guides });
        if let Some(adapter) = adapter {
            resources["imAdapter"] = adapter;
        }
        fs::write(
            root.join("plugin.json"),
            json!({
                "apiVersion": 2,
                "id": id,
                "version": "0.1.0",
                "description": "guide fixture",
                "resources": resources,
                "permissions": { "seams": ["im_channel"] },
            })
            .to_string(),
        )
        .unwrap();
        root
    }

    fn disable(user: &Path, id: &str) {
        let mut lock = read_plugins_lock(user).unwrap();
        lock.plugins.get_mut(id).unwrap().enabled = false;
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
            assert!(
                read_installed_im_setup_guide(user.path(), id, "telegram").is_err(),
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
        disable(user.path(), "disabled");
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

    #[test]
    fn an_adapter_still_launches_when_the_optional_guide_is_malformed() {
        let user = tempdir().unwrap();
        let id = "adapter-with-bad-guide";
        let root = write_guide_plugin(
            user.path(),
            id,
            // A null entry and a non-string entry for platforms nobody asked about.
            json!({ "telegram": null, "discord": 7 }),
            Some(json!("bin/adapter.exe")),
        );
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/adapter.exe"), b"#!/bin/sh\n").unwrap();
        lock_plugin(user.path(), id, &root, true);

        // The package's shared manifest still decodes, so the adapter resolves.
        let resolved = resolve_installed_im_adapter(user.path(), id).unwrap();
        assert_eq!(
            fs::read(&resolved.program).unwrap(),
            fs::read(root.join("bin/adapter.exe")).unwrap()
        );

        // Only the requested guide is validated.
        let error = read_installed_im_setup_guide(user.path(), id, "telegram").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);
        assert!(error.message.contains("must be a string"), "{error}");
        let error = read_installed_im_setup_guide(user.path(), id, "discord").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);
        let error = read_installed_im_setup_guide(user.path(), id, "lark").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);

        let bad_table = write_guide_plugin(
            user.path(),
            "adapter-with-bad-table",
            json!("not a table"),
            Some(json!("bin/adapter.exe")),
        );
        fs::create_dir_all(bad_table.join("bin")).unwrap();
        fs::write(bad_table.join("bin/adapter.exe"), b"#!/bin/sh\n").unwrap();
        lock_plugin(user.path(), "adapter-with-bad-table", &bad_table, true);
        assert!(resolve_installed_im_adapter(user.path(), "adapter-with-bad-table").is_ok());
        assert!(
            read_installed_im_setup_guide(user.path(), "adapter-with-bad-table", "telegram")
                .is_err()
        );

        let root = write_guide_plugin(
            user.path(),
            "selected-guide",
            json!({ "telegram": "Create a bot.", "discord": ["not", "text"] }),
            Some(json!("bin/adapter.exe")),
        );
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/adapter.exe"), b"#!/bin/sh\n").unwrap();
        lock_plugin(user.path(), "selected-guide", &root, true);
        assert_eq!(
            read_installed_im_setup_guide(user.path(), "selected-guide", "telegram")
                .unwrap()
                .text,
            "Create a bot."
        );
        assert!(
            resolve_installed_im_adapter(user.path(), "selected-guide").is_ok(),
            "an invalid unselected guide must not block the adapter"
        );
    }

    #[test]
    fn a_guide_needs_a_signature_from_a_trusted_signer() {
        let user = tempdir().unwrap();
        let id = "signed-guide";
        let root = write_guide_plugin(
            user.path(),
            id,
            json!({ "telegram": "Signed Telegram steps." }),
            Some(json!("bin/adapter.exe")),
        );
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/adapter.exe"), b"#!/bin/sh\n").unwrap();
        // Sign the package in place, then pin both the signature and the lock digest.
        let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let files: Vec<(String, Vec<u8>)> = ["plugin.json", "bin/adapter.exe"]
            .into_iter()
            .map(|path| (path.to_owned(), fs::read(root.join(path)).unwrap()))
            .collect();
        let public_key =
            crate::runtime::plugins::sign_plugin_package(&root, &files, "publisher", key.as_ref())
                .unwrap();
        lock_plugin(user.path(), id, &root, true);
        let settings = user.path().join("settings.json");
        fs::write(
            &settings,
            json!({ "trustedPluginSigners": { "publisher": public_key } }).to_string(),
        )
        .unwrap();

        assert_eq!(
            read_installed_im_setup_guide(user.path(), id, "telegram")
                .unwrap()
                .text,
            "Signed Telegram steps."
        );

        // Drop the signer, leaving the signed package and its lock entry unchanged:
        // the guide must be rejected rather than shown from unverified bytes.
        fs::write(&settings, json!({ "trustedPluginSigners": {} }).to_string()).unwrap();
        let error = read_installed_im_setup_guide(user.path(), id, "telegram").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::TrustRequired);
        assert!(resolve_installed_im_adapter(user.path(), id).is_err());
    }

    #[test]
    fn a_guide_needs_only_a_verified_manifest_and_no_adapter_binary() {
        let user = tempdir().unwrap();
        let id = "guide-only";
        let root = write_guide_plugin(
            user.path(),
            id,
            json!({
                "telegram": "  Create the bot with @BotFather, then open its API token page.  ",
                "discord": "Enable the Message Content intent.",
            }),
            None,
        );
        lock_plugin(user.path(), id, &root, true);

        // No resources.imAdapter, no executable bit, no process: only the text.
        let guide = read_installed_im_setup_guide(user.path(), id, "telegram").unwrap();
        assert_eq!(guide.plugin, id);
        assert_eq!(
            guide.text,
            "Create the bot with @BotFather, then open its API token page."
        );
        assert_eq!(
            read_installed_im_setup_guide(user.path(), id, "discord")
                .unwrap()
                .text,
            "Enable the Message Content intent."
        );
        let error = read_installed_im_setup_guide(user.path(), id, "wecom").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);

        disable(user.path(), id);
        let error = read_installed_im_setup_guide(user.path(), id, "telegram").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::PermissionDenied);
    }

    #[test]
    fn a_guide_from_changed_package_bytes_is_never_read() {
        let user = tempdir().unwrap();
        let id = "changed-guide";
        let root = write_guide_plugin(
            user.path(),
            id,
            json!({ "telegram": "Original guide." }),
            None,
        );
        lock_plugin(user.path(), id, &root, true);

        fs::write(
            root.join("plugin.json"),
            json!({
                "apiVersion": 2,
                "id": id,
                "version": "0.1.0",
                "description": "guide fixture",
                "resources": { "imSetupGuides": { "telegram": "Tampered guide." } },
                "permissions": { "seams": ["im_channel"] },
            })
            .to_string(),
        )
        .unwrap();
        let error = read_installed_im_setup_guide(user.path(), id, "telegram").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::TrustRequired);
    }

    #[test]
    fn unsafe_guide_text_is_rejected_as_a_whole() {
        assert_eq!(sanitize_im_setup_guide("  one line  ").unwrap(), "one line");
        for raw in [
            "",
            "   ",
            "two\nlines",
            "escape \u{1b}[31mred",
            "bell \u{7}",
            "zero width \u{200b}",
            "reorder \u{202e}hidden",
            "bom \u{feff}",
            "line separator \u{2028}next",
            "paragraph separator \u{2029}next",
            "trailing newline\n",
            "trailing tab\t",
            &"a".repeat(MAX_IM_SETUP_GUIDE_BYTES + 1),
        ] {
            assert!(
                sanitize_im_setup_guide(raw).is_err(),
                "{raw:?} must be rejected"
            );
        }
        assert!(sanitize_im_setup_guide(&"a".repeat(MAX_IM_SETUP_GUIDE_BYTES)).is_ok());
    }

    #[test]
    fn a_manifest_with_unsafe_guide_text_fails_the_whole_guide() {
        let user = tempdir().unwrap();
        let id = "unsafe-guide";
        let root = write_guide_plugin(
            user.path(),
            id,
            json!({ "telegram": "Create a bot.\nThen paste \u{1b}]52;c;YQ==\u{7}." }),
            None,
        );
        lock_plugin(user.path(), id, &root, true);
        let error = read_installed_im_setup_guide(user.path(), id, "telegram").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);
    }
}
