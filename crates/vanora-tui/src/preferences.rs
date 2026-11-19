//! TUI-only rendering preferences from `settings.json`.
//!
//! Pi keeps these keys in the global settings file. Vanora reads the same
//! document and preserves unrelated keys when a preference is changed from the
//! settings picker.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{OnceLock, RwLock},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use vanora_core::TaskCompletionNotificationMode;

use crate::theme;

const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
const EDITOR_PADDING_X: &str = "editorPaddingX";
const OUTPUT_PAD: &str = "outputPad";
const DEFAULT_MODEL: &str = "defaultModel";
const AUTOCOMPLETE_MAX_VISIBLE: &str = "autocompleteMaxVisible";
const NOTIFICATIONS: &str = "notifications";
const TASK_COMPLETION: &str = "taskCompletion";

/// Rendering preferences that apply to every TUI tab.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TuiPreferences {
    pub(crate) editor_padding_x: usize,
    pub(crate) output_pad: usize,
    pub(crate) autocomplete_max_visible: usize,
    pub(crate) task_completion_notification_mode: TaskCompletionNotificationMode,
}

impl Default for TuiPreferences {
    fn default() -> Self {
        Self {
            editor_padding_x: 0,
            output_pad: 1,
            autocomplete_max_visible: 5,
            task_completion_notification_mode: TaskCompletionNotificationMode::Background,
        }
    }
}

impl TuiPreferences {
    fn from_json(value: &Value) -> Self {
        let defaults = Self::default();
        let editor_padding_x =
            numeric_setting(value.get(EDITOR_PADDING_X), defaults.editor_padding_x).min(3);
        let output_pad = match value.get(OUTPUT_PAD).and_then(Value::as_f64) {
            Some(padding) if padding.floor() == 0.0 => 0,
            Some(padding) if padding.is_finite() => 1,
            _ => defaults.output_pad,
        };
        let autocomplete_max_visible = numeric_setting(
            value.get(AUTOCOMPLETE_MAX_VISIBLE),
            defaults.autocomplete_max_visible,
        )
        .clamp(3, 20);
        let task_completion_notification_mode = value
            .get(NOTIFICATIONS)
            .and_then(Value::as_object)
            .and_then(|notifications| notifications.get(TASK_COMPLETION))
            .and_then(Value::as_str)
            .and_then(TaskCompletionNotificationMode::parse)
            .unwrap_or(defaults.task_completion_notification_mode);
        Self {
            editor_padding_x,
            output_pad,
            autocomplete_max_visible,
            task_completion_notification_mode,
        }
    }

    fn load_from(path: &Path) -> Self {
        if !path.exists() {
            return Self::default();
        }
        let loaded = (|| -> Result<Self> {
            let metadata =
                fs::metadata(path).with_context(|| format!("read {}", path.display()))?;
            if metadata.len() > MAX_SETTINGS_BYTES {
                anyhow::bail!("{} exceeds the 1 MiB settings limit", path.display());
            }
            let content =
                fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
            let value: Value = serde_json::from_str(&content)
                .with_context(|| format!("parse {}", path.display()))?;
            Ok(Self::from_json(&value))
        })();
        match loaded {
            Ok(preferences) => preferences,
            Err(error) => {
                eprintln!("Vanora TUI settings could not be read: {error:#}; using defaults");
                Self::default()
            }
        }
    }

    pub(crate) fn next_editor_padding_x(self) -> usize {
        match self.editor_padding_x {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => 0,
        }
    }

    pub(crate) fn next_output_pad(self) -> usize {
        usize::from(self.output_pad == 0)
    }

    pub(crate) fn next_autocomplete_max_visible(self) -> usize {
        const VALUES: [usize; 6] = [3, 5, 7, 10, 15, 20];
        const FIRST: usize = 3;
        VALUES
            .into_iter()
            .find(|value| *value > self.autocomplete_max_visible)
            .unwrap_or(FIRST)
    }

    pub(crate) fn next_task_completion_notification_mode(self) -> TaskCompletionNotificationMode {
        self.task_completion_notification_mode.next()
    }
}

fn numeric_setting(value: Option<&Value>, fallback: usize) -> usize {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map_or(fallback, |value| value.floor().max(0.0) as usize)
}

static CURRENT: OnceLock<RwLock<TuiPreferences>> = OnceLock::new();
static SETTINGS_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Load the user settings file once at startup.
pub(crate) fn initialize(settings_path: PathBuf) {
    let preferences = TuiPreferences::load_from(&settings_path);
    let _ = SETTINGS_PATH.set(settings_path);
    let _ = CURRENT.set(RwLock::new(preferences));
}

pub(crate) fn current() -> TuiPreferences {
    CURRENT
        .get()
        .map(|preferences| {
            *preferences
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
        .unwrap_or_default()
}

/// Persist one preference and update the process-wide value.
fn persist(key: &str, value: Value, update: impl FnOnce(&mut TuiPreferences)) -> Result<()> {
    if let Some(preferences) = CURRENT.get() {
        update(
            &mut preferences
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }
    if let Some(path) = SETTINGS_PATH.get() {
        persist_value(path, key, value)?;
    }
    Ok(())
}

fn persist_value(path: &Path, key: &str, value: Value) -> Result<()> {
    theme::persist_settings_value(path, key, value)
}

fn read_settings_value(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(json!({}));
    }
    let metadata = fs::metadata(path).with_context(|| format!("read {}", path.display()))?;
    if metadata.len() > MAX_SETTINGS_BYTES {
        anyhow::bail!("{} exceeds the 1 MiB settings limit", path.display());
    }
    let content = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&content).with_context(|| format!("parse {}", path.display()))
}

/// The top-level `defaultModel` setting, if the settings file names one.
pub(crate) fn default_model(path: &Path) -> Option<String> {
    read_settings_value(path)
        .ok()?
        .get(DEFAULT_MODEL)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
}

/// Merge one nested settings key path such as `compaction.enabled` into the
/// user settings file, preserving unrelated keys at every level.
pub(crate) fn persist_nested_value(path: &Path, keys: &[&str], value: Value) -> Result<()> {
    let (leaf, sections) = keys
        .split_last()
        .context("Vanora settings key path is empty")?;
    let mut settings = read_settings_value(path)?;
    let mut current = &mut settings;
    for section in sections {
        current = current
            .as_object_mut()
            .with_context(|| format!("Vanora settings {section} must contain a JSON object"))?
            .entry((*section).to_owned())
            .or_insert_with(|| json!({}));
    }
    current
        .as_object_mut()
        .with_context(|| format!("Vanora settings {leaf} must contain a JSON object"))?
        .insert((*leaf).to_owned(), value);
    let top = sections.first().copied().unwrap_or(*leaf);
    let section = settings
        .get(top)
        .cloned()
        .context("Vanora settings key path lost its top-level section")?;
    persist_value(path, top, section)
}

pub(crate) fn set_editor_padding_x(value: usize) -> Result<()> {
    let value = value.min(3);
    persist(EDITOR_PADDING_X, json!(value), |preferences| {
        preferences.editor_padding_x = value;
    })
}

pub(crate) fn set_output_pad(value: usize) -> Result<()> {
    let value = usize::from(value != 0);
    persist(OUTPUT_PAD, json!(value), |preferences| {
        preferences.output_pad = value;
    })
}

pub(crate) fn set_autocomplete_max_visible(value: usize) -> Result<()> {
    let value = value.clamp(3, 20);
    persist(AUTOCOMPLETE_MAX_VISIBLE, json!(value), |preferences| {
        preferences.autocomplete_max_visible = value
    })
}

pub(crate) fn set_task_completion_notification_mode(
    value: TaskCompletionNotificationMode,
) -> Result<()> {
    if let Some(preferences) = CURRENT.get() {
        let mut guard = preferences
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.task_completion_notification_mode = value;
    }
    if let Some(path) = SETTINGS_PATH.get() {
        let settings = read_settings_value(path)?;
        let mut notifications = settings
            .get(NOTIFICATIONS)
            .cloned()
            .unwrap_or_else(|| json!({}));
        let notifications_object = notifications
            .as_object_mut()
            .context("Vanora notifications settings must contain an object")?;
        notifications_object.insert(TASK_COMPLETION.to_owned(), json!(value.as_str()));
        persist_value(path, NOTIFICATIONS, notifications)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_settings_path(label: &str) -> PathBuf {
        let sequence = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "vanora-tui-preferences-{label}-{}-{sequence}.json",
            std::process::id()
        ))
    }

    #[test]
    fn settings_are_clamped_to_pi_ranges_and_defaults() {
        let defaults = TuiPreferences::from_json(&json!({}));
        assert_eq!(defaults, TuiPreferences::default());
        assert_eq!(defaults.editor_padding_x, 0);
        assert_eq!(defaults.output_pad, 1);
        assert_eq!(defaults.autocomplete_max_visible, 5);
        assert_eq!(
            defaults.task_completion_notification_mode,
            TaskCompletionNotificationMode::Background
        );

        let clamped = TuiPreferences::from_json(&json!({
            "editorPaddingX": 9,
            "outputPad": 2,
            "autocompleteMaxVisible": 100,
            "notifications": {"taskCompletion": "always"}
        }));
        assert_eq!(clamped.editor_padding_x, 3);
        assert_eq!(clamped.output_pad, 1);
        assert_eq!(clamped.autocomplete_max_visible, 20);
        assert_eq!(
            clamped.task_completion_notification_mode,
            TaskCompletionNotificationMode::Always
        );

        let low = TuiPreferences::from_json(&json!({
            "editorPaddingX": 0.0 - 4.0,
            "outputPad": 0,
            "autocompleteMaxVisible": 1
        }));
        assert_eq!(low.editor_padding_x, 0);
        assert_eq!(low.output_pad, 0);
        assert_eq!(low.autocomplete_max_visible, 3);
    }

    #[test]
    fn saving_a_preference_preserves_unrelated_settings_and_reloads() {
        let path = temp_settings_path("save");
        fs::write(&path, r#"{"theme":"light","defaultModel":"test"}"#).unwrap();

        persist_value(&path, EDITOR_PADDING_X, json!(2)).unwrap();
        persist_value(&path, OUTPUT_PAD, json!(0)).unwrap();
        persist_value(&path, AUTOCOMPLETE_MAX_VISIBLE, json!(20)).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "light");
        assert_eq!(value["defaultModel"], "test");
        assert_eq!(value["editorPaddingX"], 2);
        assert_eq!(value["outputPad"], 0);
        assert_eq!(value["autocompleteMaxVisible"], 20);

        let loaded = TuiPreferences::load_from(&path);
        assert_eq!(
            loaded,
            TuiPreferences {
                editor_padding_x: 2,
                output_pad: 0,
                autocomplete_max_visible: 20,
                task_completion_notification_mode: TaskCompletionNotificationMode::Background,
            }
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn saving_a_nested_setting_creates_the_file_and_preserves_siblings() {
        let path = temp_settings_path("nested");
        persist_nested_value(&path, &["compaction", "enabled"], json!(false)).unwrap();
        persist_nested_value(&path, &["compaction", "reserveTokens"], json!(4096)).unwrap();
        persist_nested_value(&path, &["retry", "enabled"], json!(true)).unwrap();
        persist_nested_value(&path, &["defaultThinkingLevel"], json!("high")).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["compaction"]["enabled"], false);
        assert_eq!(value["compaction"]["reserveTokens"], 4096);
        assert_eq!(value["retry"]["enabled"], true);
        assert_eq!(value["defaultThinkingLevel"], "high");

        fs::write(
            &path,
            r#"{"theme":"light","compaction":{"enabled":true,"reserveTokens":8}}"#,
        )
        .unwrap();
        persist_nested_value(&path, &["compaction", "enabled"], json!(false)).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "light");
        assert_eq!(value["compaction"]["enabled"], false);
        assert_eq!(value["compaction"]["reserveTokens"], 8);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn default_model_reads_the_top_level_setting() {
        let path = temp_settings_path("default-model");
        assert_eq!(default_model(&path), None);

        fs::write(
            &path,
            r#"{"defaultModel":"openai/gpt-6.1-sol","theme":"light"}"#,
        )
        .unwrap();
        assert_eq!(default_model(&path).as_deref(), Some("openai/gpt-6.1-sol"));

        fs::write(&path, r#"{"defaultModel":"  "}"#).unwrap();
        assert_eq!(default_model(&path), None);

        fs::write(&path, r#"{"defaultModel":42}"#).unwrap();
        assert_eq!(default_model(&path), None);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn picker_cycles_cover_the_pi_values() {
        let mut preferences = TuiPreferences::default();
        for expected in [1, 2, 3, 0] {
            preferences.editor_padding_x = preferences.next_editor_padding_x();
            assert_eq!(preferences.editor_padding_x, expected);
        }

        assert_eq!(TuiPreferences::default().next_output_pad(), 0);
        preferences.output_pad = 0;
        assert_eq!(preferences.next_output_pad(), 1);

        preferences.autocomplete_max_visible = 3;
        for expected in [5, 7, 10, 15, 20, 3] {
            preferences.autocomplete_max_visible = preferences.next_autocomplete_max_visible();
            assert_eq!(preferences.autocomplete_max_visible, expected);
        }
    }
}
