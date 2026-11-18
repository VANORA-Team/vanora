//! User and project defaults for Vanora sessions.

use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{CodeModeMode, QueueMode, SessionDefaults, ThinkingLevel, ThinkingSelection};

const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// Defaults loaded from Vanora's user and project settings files.
#[derive(Clone, Debug, Default)]
pub struct VanoraSettings {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_thinking_level: Option<ThinkingSelection>,
    pub session_defaults: SessionDefaults,
}

impl VanoraSettings {
    /// Load user settings followed by project settings, with project values
    /// overriding individual user values. Missing or invalid values inherit
    /// the previous layer.
    pub fn load(workspace: &Path, user_config_dir: &Path) -> Self {
        let mut settings = Self::default();
        settings.load_layer(&user_config_dir.join("settings.json"), None);
        settings.load_layer(&workspace.join(".vanora/settings.json"), Some(workspace));
        settings
    }

    fn load_layer(&mut self, path: &Path, workspace: Option<&Path>) {
        let fields = match read_settings(path, workspace) {
            Ok(Some(fields)) => fields,
            Ok(None) => return,
            Err(error) => {
                eprintln!(
                    "vanora: could not load settings from {}: {error:#}",
                    path.display()
                );
                return;
            }
        };
        if let Some(provider) = read_nonempty_string(path, &fields, "defaultProvider") {
            self.default_provider = Some(provider);
        }
        if let Some(model) = read_nonempty_string(path, &fields, "defaultModel") {
            self.default_model = Some(model);
        }
        if let Some(level) = read_setting(
            path,
            "defaultThinkingLevel",
            fields.get("defaultThinkingLevel"),
            "off, minimal, low, medium, high, xhigh, or max",
            read_thinking_level,
        ) {
            self.default_thinking_level = Some(level);
        }
        if let Some(mode) = read_queue_mode(path, &fields, "steeringMode") {
            self.session_defaults.steering_mode = mode;
        }
        if let Some(mode) = read_queue_mode(path, &fields, "followUpMode") {
            self.session_defaults.follow_up_mode = mode;
        }
        if let Some(enabled) = read_enabled(path, &fields, "compaction") {
            self.session_defaults.auto_compaction_enabled = enabled;
        }
        if let Some(enabled) = read_enabled(path, &fields, "retry") {
            self.session_defaults.auto_retry_enabled = enabled;
        }
        if let Some(codemode) = fields.get("codemode").and_then(Value::as_object) {
            if let Some(mode) = read_setting(
                path,
                "codemode.mode",
                codemode.get("mode"),
                "on or only",
                |value| match value.as_str() {
                    Some("on") => Some(CodeModeMode::On),
                    Some("only") => Some(CodeModeMode::Only),
                    _ => None,
                },
            ) {
                self.session_defaults.codemode_mode = mode;
            }
            if let Some(budget) = read_setting(
                path,
                "codemode.inlineBudget",
                codemode.get("inlineBudget"),
                "a non-negative integer",
                |value| value.as_u64().and_then(|value| usize::try_from(value).ok()),
            ) {
                self.session_defaults.codemode_inline_budget = Some(budget);
            }
        }
    }
}

fn read_settings(path: &Path, workspace: Option<&Path>) -> Result<Option<Map<String, Value>>> {
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if let Some(workspace) = workspace {
        let root = workspace
            .canonicalize()
            .context("resolve workspace directory")?;
        ensure!(
            target.starts_with(root),
            "project settings resolve outside the workspace"
        );
    }

    let metadata = target.metadata()?;
    ensure!(metadata.is_file(), "expected a regular file");
    ensure!(
        metadata.len() <= MAX_SETTINGS_BYTES,
        "settings file exceeds 1 MiB"
    );

    let mut text = String::new();
    File::open(target)?
        .take(MAX_SETTINGS_BYTES + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_SETTINGS_BYTES,
        "settings file exceeds 1 MiB"
    );
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value = serde_json::from_str(text).context("parse settings JSON")?;
    let Value::Object(fields) = value else {
        anyhow::bail!("expected a JSON object");
    };
    Ok(Some(fields))
}

fn read_setting<'a, T>(
    path: &Path,
    key: &str,
    value: Option<&'a Value>,
    expected: &str,
    parse: impl FnOnce(&'a Value) -> Option<T>,
) -> Option<T> {
    match parse(value?) {
        Some(value) => Some(value),
        None => {
            eprintln!(
                "vanora: invalid setting {key} in {}. Expected {expected}.",
                path.display()
            );
            None
        }
    }
}

fn read_nonempty_string(path: &Path, fields: &Map<String, Value>, key: &str) -> Option<String> {
    read_setting(path, key, fields.get(key), "a non-empty string", |value| {
        value
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    })
}

fn read_queue_mode(path: &Path, fields: &Map<String, Value>, key: &str) -> Option<QueueMode> {
    read_setting(
        path,
        key,
        fields.get(key),
        "all or one-at-a-time",
        |value| QueueMode::deserialize(value).ok(),
    )
}

fn read_thinking_level(value: &Value) -> Option<ThinkingSelection> {
    if value.as_str() == Some("off") {
        return Some(ThinkingSelection::Off);
    }
    ThinkingLevel::deserialize(value)
        .ok()
        .map(ThinkingSelection::Level)
}

fn read_enabled(path: &Path, fields: &Map<String, Value>, key: &str) -> Option<bool> {
    let section = read_setting(path, key, fields.get(key), "an object", Value::as_object)?;
    read_setting(
        path,
        &format!("{key}.enabled"),
        section.get("enabled"),
        "a boolean",
        Value::as_bool,
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    fn write_settings(path: PathBuf, text: &str) -> Result<()> {
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, text)?;
        Ok(())
    }

    #[test]
    fn missing_files_use_defaults() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let settings = VanoraSettings::load(directory.path(), &directory.path().join("user"));

        assert_eq!(settings.default_provider, None);
        assert_eq!(settings.default_model, None);
        assert_eq!(settings.default_thinking_level, None);
        assert_eq!(
            settings.session_defaults.steering_mode,
            QueueMode::OneAtATime
        );
        assert_eq!(
            settings.session_defaults.follow_up_mode,
            QueueMode::OneAtATime
        );
        assert!(settings.session_defaults.auto_compaction_enabled);
        assert!(settings.session_defaults.auto_retry_enabled);
        Ok(())
    }

    #[test]
    fn project_values_override_only_the_fields_they_set() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{
                "defaultProvider": "user-provider",
                "defaultModel": "user-model",
                "defaultThinkingLevel": "high",
                "steeringMode": "all",
                "followUpMode": "one-at-a-time",
                "compaction": {"enabled": false},
                "retry": {"enabled": false}
            }"#,
        )?;
        write_settings(
            workspace.join(".vanora/settings.json"),
            concat!(
                "\u{feff}",
                r#"{
                    "defaultProvider": "project-provider",
                    "defaultThinkingLevel": "off",
                    "steeringMode": "one-at-a-time",
                    "followUpMode": "all",
                    "compaction": {"reserveTokens": 16384},
                    "retry": {"enabled": true}
                }"#
            ),
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(
            settings.default_provider.as_deref(),
            Some("project-provider")
        );
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));
        assert_eq!(
            settings.default_thinking_level,
            Some(ThinkingSelection::Off)
        );
        assert_eq!(
            settings.session_defaults.steering_mode,
            QueueMode::OneAtATime
        );
        assert_eq!(settings.session_defaults.follow_up_mode, QueueMode::All);
        assert!(!settings.session_defaults.auto_compaction_enabled);
        assert!(settings.session_defaults.auto_retry_enabled);
        Ok(())
    }

    #[test]
    fn malformed_project_settings_preserve_the_user_layer_and_valid_siblings() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{
                "defaultProvider": "user-provider",
                "defaultModel": "user-model",
                "defaultThinkingLevel": "max",
                "steeringMode": "all",
                "compaction": {"enabled": false},
                "retry": {"enabled": false}
            }"#,
        )?;
        let project = workspace.join(".vanora/settings.json");
        write_settings(project.clone(), r#"{"steeringMode":"one-at-a-time""#)?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));
        assert_eq!(settings.session_defaults.steering_mode, QueueMode::All);
        assert!(!settings.session_defaults.auto_compaction_enabled);

        write_settings(
            project,
            r#"{
                "defaultProvider": " ",
                "defaultModel": false,
                "defaultThinkingLevel": "unsupported-level",
                "steeringMode": "first",
                "followUpMode": "all",
                "compaction": true,
                "retry": {"enabled": "true"}
            }"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_provider.as_deref(), Some("user-provider"));
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));
        assert_eq!(
            settings.default_thinking_level,
            Some(ThinkingSelection::Level(ThinkingLevel::Max))
        );
        assert_eq!(settings.session_defaults.steering_mode, QueueMode::All);
        assert_eq!(settings.session_defaults.follow_up_mode, QueueMode::All);
        assert!(!settings.session_defaults.auto_compaction_enabled);
        assert!(!settings.session_defaults.auto_retry_enabled);
        Ok(())
    }

    #[test]
    fn oversized_settings_file_preserves_the_user_layer() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{"defaultModel":"user-model"}"#,
        )?;
        let project = workspace.join(".vanora/settings.json");
        write_settings(project.clone(), r#"{"defaultModel":"project-model"}"#)?;
        File::options()
            .write(true)
            .open(project)?
            .set_len(MAX_SETTINGS_BYTES + 1)?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn project_settings_symlink_target_is_checked() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{"defaultModel":"user-model"}"#,
        )?;
        let outside = directory.path().join("project-other/settings.json");
        write_settings(outside.clone(), r#"{"defaultModel":"outside-model"}"#)?;
        let project = workspace.join(".vanora/settings.json");
        fs::create_dir_all(project.parent().unwrap())?;
        symlink(outside, &project)?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));

        fs::remove_file(&project)?;
        let inside = workspace.join("shared-settings.json");
        write_settings(inside.clone(), r#"{"defaultModel":"project-model"}"#)?;
        symlink(inside, project)?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_model.as_deref(), Some("project-model"));
        Ok(())
    }
}
