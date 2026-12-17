//! Read an installed package's `/im --guide` setup text.
//!
//! The guide comes from the manifest of a verified, enabled package snapshot, so
//! the text shown matches the bytes the package digest authenticated. Nothing is
//! launched and no file is made executable.

use std::{fs, path::Path};

use super::{
    PluginError, PluginErrorCode, PluginManifest, PluginResult, read_plugins_lock,
    trust::{stage_installed_package, verified_package_digest},
    validate_package_id,
};

/// The longest setup guide `/im --guide` shows, in UTF-8 bytes.
pub(crate) const MAX_IM_SETUP_GUIDE_BYTES: usize = 512;

/// A short, validated setup guide taken from a verified package manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImSetupGuide {
    /// The installed package the guide came from.
    pub plugin: String,
    /// One line of plain text: no control characters, surrounding space trimmed.
    pub text: String,
}

/// A verified, enabled user-installed package snapshot plus its manifest.
pub(crate) struct InstalledPluginSnapshot {
    id: String,
    manifest: PluginManifest,
    /// Held only so the verified snapshot tree outlives manifest reads; the
    /// directory is removed on drop.
    _snapshot: tempfile::TempDir,
}

impl InstalledPluginSnapshot {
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
        .prefix(".im-guide-")
        .tempdir_in(user_dir)
        .map_err(|cause| {
            error(
                PluginErrorCode::Io,
                format!("create private package snapshot: {cause}"),
            )
        })?;
    if stage_installed_package(&root, Some(snapshot.path()))? != entry.sha256 {
        return Err(error(
            PluginErrorCode::TrustRequired,
            "installed plugin bytes do not match plugins.lock; reinstall the package".to_owned(),
        ));
    }
    let root = snapshot.path();
    // Decode the manifest from exactly the snapshot bytes the digest covers.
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
        _snapshot: snapshot,
    })
}

/// Read one platform's setup guide from a verified, enabled package manifest.
///
/// Only the manifest's inline `resources.imSetupGuides` text is used: the guide
/// path executes nothing and starts no process. Text that is unsafe to show is
/// rejected rather than partially rendered.
pub fn read_installed_im_setup_guide(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::plugins::{LockedPluginEntry, PluginsLockFile, write_plugins_lock};
    use ring::signature::Ed25519KeyPair;
    use serde_json::json;
    use std::{collections::BTreeMap, path::PathBuf};
    use tempfile::tempdir;

    fn write_guide_plugin(user: &Path, id: &str, guides: serde_json::Value) -> PathBuf {
        let root = user.join("plugins").join(id);
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("plugin.json"),
            json!({
                "apiVersion": 2,
                "id": id,
                "version": "0.1.0",
                "description": "guide fixture",
                "resources": { "imSetupGuides": guides },
            })
            .to_string(),
        )
        .unwrap();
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

    fn disable(user: &Path, id: &str) {
        let mut lock = read_plugins_lock(user).unwrap();
        lock.plugins.get_mut(id).unwrap().enabled = false;
        write_plugins_lock(user, &lock).unwrap();
    }

    #[test]
    fn a_guide_needs_only_a_verified_manifest() {
        let user = tempdir().unwrap();
        let id = "guide-only";
        let root = write_guide_plugin(
            user.path(),
            id,
            json!({
                "telegram": "  Create the bot with @BotFather, then open its API token page.  ",
                "discord": "Enable the Message Content intent.",
            }),
        );
        lock_plugin(user.path(), id, &root, true);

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
    fn rejects_unsafe_ids_and_packages_that_failed_verification() {
        let user = tempdir().unwrap();
        for id in ["", "..", ".", "../telegram", "a/b", "a\\b"] {
            assert!(
                read_installed_im_setup_guide(user.path(), id, "telegram").is_err(),
                "{id:?} must be rejected"
            );
        }

        // An installed, locked package whose bytes changed after approval.
        let root = write_guide_plugin(user.path(), "tampered", json!({ "telegram": "steps" }));
        lock_plugin(user.path(), "tampered", &root, true);
        fs::write(root.join("plugin.json"), b"{}").unwrap();
        let error = read_installed_im_setup_guide(user.path(), "tampered", "telegram").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::TrustRequired);

        assert!(read_installed_im_setup_guide(user.path(), "unlocked", "telegram").is_err());
    }

    #[test]
    fn a_guide_needs_a_signature_from_a_trusted_signer() {
        let user = tempdir().unwrap();
        let id = "signed-guide";
        let root = write_guide_plugin(user.path(), id, json!({ "telegram": "Signed steps." }));
        // Sign the package in place, then pin both the signature and the lock digest.
        let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let files = vec![(
            "plugin.json".to_owned(),
            fs::read(root.join("plugin.json")).unwrap(),
        )];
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
            "Signed steps."
        );

        // Drop the signer, leaving the signed package and its lock entry unchanged:
        // the guide must be rejected rather than shown from unverified bytes.
        fs::write(&settings, json!({ "trustedPluginSigners": {} }).to_string()).unwrap();
        let error = read_installed_im_setup_guide(user.path(), id, "telegram").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::TrustRequired);
    }

    #[test]
    fn an_invalid_guide_entry_does_not_block_the_selected_one() {
        let user = tempdir().unwrap();
        let id = "mixed-guides";
        let root = write_guide_plugin(
            user.path(),
            id,
            // A null entry and a non-string entry for platforms nobody asked about,
            // plus a malformed table shape.
            json!({ "telegram": "Create a bot.", "discord": null, "lark": 7 }),
        );
        lock_plugin(user.path(), id, &root, true);

        assert_eq!(
            read_installed_im_setup_guide(user.path(), id, "telegram")
                .unwrap()
                .text,
            "Create a bot."
        );
        let error = read_installed_im_setup_guide(user.path(), id, "discord").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);
        assert!(error.message.contains("must be a string"), "{error}");

        let user = tempdir().unwrap();
        let root = write_guide_plugin(user.path(), "bad-table", json!("not a table"));
        lock_plugin(user.path(), "bad-table", &root, true);
        assert!(read_installed_im_setup_guide(user.path(), "bad-table", "telegram").is_err());
    }

    #[test]
    fn a_manifest_with_unsafe_guide_text_fails_the_whole_guide() {
        let invalid = [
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
        ];
        for (index, raw) in invalid.iter().enumerate() {
            let user = tempdir().unwrap();
            let id = format!("unsafe-guide-{index}");
            let root = write_guide_plugin(user.path(), &id, json!({ "telegram": raw }));
            lock_plugin(user.path(), &id, &root, true);
            let error = read_installed_im_setup_guide(user.path(), &id, "telegram").unwrap_err();
            assert_eq!(error.code, PluginErrorCode::InvalidManifest, "{raw:?}");
        }

        let user = tempdir().unwrap();
        let root = write_guide_plugin(
            user.path(),
            "oversized-guide",
            json!({ "telegram": "a".repeat(MAX_IM_SETUP_GUIDE_BYTES + 1) }),
        );
        lock_plugin(user.path(), "oversized-guide", &root, true);
        let error =
            read_installed_im_setup_guide(user.path(), "oversized-guide", "telegram").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);

        let user = tempdir().unwrap();
        let root = write_guide_plugin(
            user.path(),
            "trimmed-guide",
            json!({ "telegram": "  one line  " }),
        );
        lock_plugin(user.path(), "trimmed-guide", &root, true);
        assert_eq!(
            read_installed_im_setup_guide(user.path(), "trimmed-guide", "telegram")
                .unwrap()
                .text,
            "one line"
        );

        let user = tempdir().unwrap();
        let root = write_guide_plugin(
            user.path(),
            "max-guide",
            json!({ "telegram": "a".repeat(MAX_IM_SETUP_GUIDE_BYTES) }),
        );
        lock_plugin(user.path(), "max-guide", &root, true);
        assert!(read_installed_im_setup_guide(user.path(), "max-guide", "telegram").is_ok());
    }

    #[test]
    fn a_package_declaring_the_retired_im_adapter_is_rejected_not_ignored() {
        let user = tempdir().unwrap();
        let id = "legacy-adapter";
        let root = user.path().join("plugins").join(id);
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/adapter.exe"), b"#!/bin/sh\n").unwrap();
        fs::write(
            root.join("plugin.json"),
            json!({
                "apiVersion": 2,
                "id": id,
                "version": "0.1.0",
                "resources": {
                    "imAdapter": "bin/adapter.exe",
                    "imSetupGuides": { "telegram": "Create a bot." },
                },
                "permissions": { "seams": ["im_channel"] },
            })
            .to_string(),
        )
        .unwrap();
        lock_plugin(user.path(), id, &root, true);

        // The manifest must not decode as an inert resource package that quietly
        // drops the executable entry the package author expected to be launched.
        let error = read_installed_im_setup_guide(user.path(), id, "telegram").unwrap_err();
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);
        assert!(error.message.contains("resources.imAdapter"), "{error}");
    }
}
