//! Pi-compatible terminal themes for the local Vanora TUI.
//!
//! Themes are data-only JSON files. They do not load code or extensions.

use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{OnceLock, RwLock},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use palette::{Okhsl, OklabHue, Oklch, Srgb, convert::FromColorUnclamped};
use ratatui::style::{Color, Style};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_THEME_FILE_BYTES: u64 = 1024 * 1024;
const SYSTEM_THEME_NAME: &str = "system";
const AUTOMATIC_THEME_SETTING: &str = "light/dark";
const OPTIONAL_TOKENS: [&str; 5] = [
    "scrollbarTrack",
    "scrollbarThumb",
    "searchMatchBg",
    "searchMatchText",
    "thinkingMax",
];
const REQUIRED_TOKENS: [&str; 51] = [
    "accent",
    "border",
    "borderAccent",
    "borderMuted",
    "success",
    "error",
    "warning",
    "muted",
    "dim",
    "text",
    "thinkingText",
    "selectedBg",
    "userMessageBg",
    "userMessageText",
    "customMessageBg",
    "customMessageText",
    "customMessageLabel",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
    "toolTitle",
    "toolOutput",
    "mdHeading",
    "mdLink",
    "mdLinkUrl",
    "mdCode",
    "mdCodeBlock",
    "mdCodeBlockBorder",
    "mdQuote",
    "mdQuoteBorder",
    "mdHr",
    "mdListBullet",
    "toolDiffAdded",
    "toolDiffRemoved",
    "toolDiffContext",
    "syntaxComment",
    "syntaxKeyword",
    "syntaxFunction",
    "syntaxVariable",
    "syntaxString",
    "syntaxNumber",
    "syntaxType",
    "syntaxOperator",
    "syntaxPunctuation",
    "thinkingOff",
    "thinkingMinimal",
    "thinkingLow",
    "thinkingMedium",
    "thinkingHigh",
    "thinkingXhigh",
    "bashMode",
];

static THEME_MANAGER: OnceLock<RwLock<ThemeManager>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalColor {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl TerminalColor {
    #[cfg_attr(not(test), allow(dead_code))] // Read by the frozen ANSI markdown oracle.
    fn foreground_parameters(self) -> Option<String> {
        self.parameters(true)
    }

    /// The ratatui cell color this theme color paints, or `None` when the theme
    /// leaves the token unset.
    fn cell_color(self) -> Option<Color> {
        match self {
            Self::Default => None,
            Self::Indexed(index) => Some(Color::Indexed(index)),
            Self::Rgb(red, green, blue) => Some(Color::Rgb(red, green, blue)),
        }
    }

    fn parameters(self, foreground: bool) -> Option<String> {
        match self {
            Self::Default => None,
            Self::Indexed(index) => Some(format!("{};5;{index}", if foreground { 38 } else { 48 })),
            Self::Rgb(red, green, blue) => Some(format!(
                "{};2;{red};{green};{blue}",
                if foreground { 38 } else { 48 }
            )),
        }
    }
}

#[derive(Clone, Debug)]
struct Theme {
    name: String,
    appearance: Appearance,
    colors: BTreeMap<String, TerminalColor>,
    source_path: Option<PathBuf>,
    source_modified: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Appearance {
    Dark,
    Light,
}

impl Appearance {
    // Crossterm 0.29 does not expose OSC replies as events, and its input parser
    // does not route OSC 11 responses. Reading stdin separately here would race
    // the event reader and could steal keystrokes, so COLORFGBG remains the
    // safe appearance signal until the terminal input layer can route replies.
    fn from_color_fgbg() -> Self {
        let background = env::var("COLORFGBG")
            .ok()
            .and_then(|value| value.split(';').next_back()?.trim().parse::<u8>().ok());
        match background {
            Some(index) if index <= 6 || index == 8 => Self::Dark,
            Some(7 | 9..=15) => Self::Light,
            _ => Self::Dark,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ThemeReload {
    pub loaded: usize,
    pub fell_back_to_system: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone)]
struct ThemeManager {
    themes: BTreeMap<String, Theme>,
    active_setting: String,
    active: Theme,
    settings_path: PathBuf,
    custom_dir: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeDocument {
    #[serde(rename = "$schema")]
    schema: Option<String>,
    name: String,
    appearance: Option<String>,
    #[serde(default)]
    vars: BTreeMap<String, Value>,
    colors: BTreeMap<String, Value>,
    #[serde(default)]
    export: Option<ThemeExport>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeExport {
    #[serde(rename = "pageBg")]
    page_bg: Option<Value>,
    #[serde(rename = "cardBg")]
    card_bg: Option<Value>,
    #[serde(rename = "infoBg")]
    info_bg: Option<Value>,
}

pub fn initialize(theme_override: Option<&str>) -> Result<()> {
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("cannot locate the home directory for Vanora themes")?;
    let config_dir = home.join(".vanora");
    let settings_path = config_dir.join("settings.json");
    let custom_dir = config_dir.join("themes");
    let persisted_setting = load_saved_setting(&settings_path).unwrap_or_else(|error| {
        eprintln!("Vanora theme settings could not be read: {error:#}; using system theme");
        SYSTEM_THEME_NAME.to_owned()
    });

    let mut themes = BTreeMap::new();
    for (document, label) in [
        (include_str!("../themes/dark.json"), "built-in dark theme"),
        (include_str!("../themes/light.json"), "built-in light theme"),
    ] {
        let theme = parse_theme(document, label, None)?;
        themes.insert(theme.name.clone(), theme);
    }
    themes.insert(
        SYSTEM_THEME_NAME.to_owned(),
        system_theme(Appearance::from_color_fgbg()),
    );
    for warning in load_custom_themes(&custom_dir, &mut themes, true) {
        eprintln!("{warning}");
    }

    let requested_setting = theme_override.unwrap_or(&persisted_setting);
    let (active, active_setting) = match resolve_setting(requested_setting, &themes) {
        Ok(theme) => (theme, requested_setting.to_owned()),
        Err(error) if theme_override.is_some() => {
            return Err(error).context("could not apply --use-theme");
        }
        Err(error) => {
            eprintln!(
                "Saved Vanora theme {requested_setting:?} could not be loaded: {error:#}; using system theme"
            );
            (
                resolve_setting(SYSTEM_THEME_NAME, &themes)?,
                SYSTEM_THEME_NAME.to_owned(),
            )
        }
    };
    let manager = ThemeManager {
        themes,
        active_setting,
        active,
        settings_path,
        custom_dir,
    };
    THEME_MANAGER
        .set(RwLock::new(manager))
        .map_err(|_| anyhow::anyhow!("Vanora theme manager was initialized more than once"))?;
    Ok(())
}

pub fn active_setting() -> String {
    manager_read().active_setting.clone()
}

/// Path to the user settings file shared by themes and TUI preferences.
pub(crate) fn settings_path() -> PathBuf {
    manager_read().settings_path.clone()
}

/// Merge one top-level settings key into the user settings file.
pub(crate) fn persist_settings_value(settings_path: &Path, key: &str, value: Value) -> Result<()> {
    let mut settings = if settings_path.exists() {
        let metadata = fs::metadata(settings_path)
            .with_context(|| format!("read {}", settings_path.display()))?;
        if metadata.len() > MAX_THEME_FILE_BYTES {
            bail!(
                "{} exceeds the 1 MiB settings limit",
                settings_path.display()
            );
        }
        let content = fs::read_to_string(settings_path)
            .with_context(|| format!("read {}", settings_path.display()))?;
        serde_json::from_str::<Value>(&content)
            .with_context(|| format!("parse {}", settings_path.display()))?
    } else {
        json!({})
    };
    let object = settings
        .as_object_mut()
        .context("Vanora settings must contain a JSON object")?;
    object.insert(key.to_owned(), value);
    let encoded = serde_json::to_vec_pretty(&settings).context("serialize Vanora settings")?;
    let parent = settings_path
        .parent()
        .context("Vanora settings path has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;

    let sequence = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staged_path = parent.join(format!(
        ".settings.json-{}-{sequence}.pending",
        std::process::id()
    ));
    let mut staged = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged_path)
        .with_context(|| format!("create staged settings file {}", staged_path.display()))?;
    let result = (|| -> Result<()> {
        staged
            .write_all(&encoded)
            .context("write staged Vanora settings")?;
        staged.sync_all().context("sync staged Vanora settings")?;
        drop(staged);
        replace_settings_file(&staged_path, settings_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged_path);
    }
    result
}

pub fn active_name() -> String {
    manager_read().active.name.clone()
}

pub fn available_settings() -> Vec<String> {
    let manager = manager_read();
    let mut settings = vec![
        SYSTEM_THEME_NAME.to_owned(),
        AUTOMATIC_THEME_SETTING.to_owned(),
        "dark".to_owned(),
        "light".to_owned(),
    ];
    settings.extend(
        manager
            .themes
            .keys()
            .filter(|name| !matches!(name.as_str(), SYSTEM_THEME_NAME | "dark" | "light"))
            .cloned(),
    );
    settings
}

pub fn describe_setting(setting: &str) -> String {
    if setting == SYSTEM_THEME_NAME {
        return "Use your terminal's ANSI palette and default text colors".to_owned();
    }
    if setting == AUTOMATIC_THEME_SETTING {
        return format!(
            "Use light on light terminals and dark on dark terminals ({})",
            Appearance::from_color_fgbg().as_str()
        );
    }
    let manager = manager_read();
    match manager.themes.get(setting) {
        Some(theme) => format!("{} appearance", theme.appearance.as_str()),
        None => "Theme file not currently available".to_owned(),
    }
}

pub fn preview_setting(setting: &str) -> Result<String> {
    let mut manager = manager_write();
    let theme = resolve_setting(setting, &manager.themes)?;
    let resolved_name = theme.name.clone();
    manager.active = theme;
    Ok(resolved_name)
}

pub fn restore_active_setting() -> Result<String> {
    let mut manager = manager_write();
    let setting = manager.active_setting.clone();
    let theme = resolve_setting(&setting, &manager.themes)?;
    let name = theme.name.clone();
    manager.active = theme;
    Ok(name)
}

pub fn save_setting(setting: &str) -> Result<String> {
    let mut manager = manager_write();
    let theme = resolve_setting(setting, &manager.themes)?;
    persist_theme_setting(&manager.settings_path, setting)?;
    let name = theme.name.clone();
    manager.active = theme;
    manager.active_setting = setting.to_owned();
    Ok(name)
}

pub fn reload_custom_themes() -> Result<ThemeReload> {
    let mut manager = manager_write();
    let old_custom_names = manager
        .themes
        .keys()
        .filter(|name| !matches!(name.as_str(), SYSTEM_THEME_NAME | "dark" | "light"))
        .cloned()
        .collect::<Vec<_>>();
    for name in old_custom_names {
        manager.themes.remove(&name);
    }
    let before = manager.themes.len();
    let custom_dir = manager.custom_dir.clone();
    let warnings = load_custom_themes(&custom_dir, &mut manager.themes, true);
    let loaded = manager.themes.len().saturating_sub(before);
    match resolve_setting(&manager.active_setting, &manager.themes) {
        Ok(active) => {
            manager.active = active;
            Ok(ThemeReload {
                loaded,
                fell_back_to_system: false,
                warnings,
            })
        }
        Err(_) => {
            let system = resolve_setting(SYSTEM_THEME_NAME, &manager.themes)?;
            manager.active_setting = SYSTEM_THEME_NAME.to_owned();
            manager.active = system;
            persist_theme_setting(&manager.settings_path, SYSTEM_THEME_NAME).context(
                "the selected theme is unavailable; switched to system theme but could not save the fallback preference",
            )?;
            Ok(ThemeReload {
                loaded,
                fell_back_to_system: true,
                warnings,
            })
        }
    }
}

/// Reload the active user's custom theme after the file changes. Invalid edits keep the last good
/// palette active and are surfaced once for the user's status line.
pub fn reload_if_changed() -> Option<String> {
    let mut manager = manager_write();
    let active_path = manager.active.source_path.clone()?;
    let Ok(metadata) = fs::metadata(&active_path) else {
        return None;
    };
    let Ok(modified) = metadata.modified() else {
        return None;
    };
    if manager.active.source_modified == Some(modified) {
        return None;
    }
    match read_theme_file(&active_path) {
        Ok(theme) if theme.name == manager.active.name => {
            let name = theme.name.clone();
            manager.themes.insert(name.clone(), theme.clone());
            manager.active = theme;
            Some(format!("Reloaded theme {name}"))
        }
        Ok(theme) => {
            manager.active.source_modified = Some(modified);
            Some(format!(
                "Theme edit ignored: file declares name {:?}, expected {:?}",
                theme.name, manager.active.name
            ))
        }
        Err(error) => {
            manager.active.source_modified = Some(modified);
            Some(format!(
                "Theme edit ignored; keeping last valid {:?}: {error:#}",
                manager.active.name
            ))
        }
    }
}

/// Every Pi theme color token understood by the TUI. Pi's schema currently
/// defines 56 tokens: 51 required plus 5 with defaults.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn color_tokens() -> impl Iterator<Item = &'static str> {
    REQUIRED_TOKENS
        .iter()
        .chain(OPTIONAL_TOKENS.iter())
        .copied()
}

#[cfg(test)] // Read by the frozen ANSI markdown oracle.
pub fn foreground_parameters(token: &str) -> Option<String> {
    active_color(token).foreground_parameters()
}

#[cfg(test)] // Only the frozen ANSI oracle copies colour text with it.
pub fn style_start(
    foreground_token: Option<&str>,
    background_token: Option<&str>,
) -> Option<String> {
    let mut parameters = Vec::with_capacity(2);
    if let Some(token) = foreground_token
        && let Some(color) = active_color(token).parameters(true)
    {
        parameters.push(color);
    }
    if let Some(token) = background_token
        && let Some(color) = active_color(token).parameters(false)
    {
        parameters.push(color);
    }
    (!parameters.is_empty()).then(|| format!("\x1b[{}m", parameters.join(";")))
}

#[cfg(test)] // Only the frozen ANSI oracle copies colour text with it.
pub fn styled(
    foreground_token: Option<&str>,
    background_token: Option<&str>,
    text: &str,
) -> String {
    match style_start(foreground_token, background_token) {
        Some(sequence) => format!("{sequence}{text}\x1b[0m"),
        None => text.to_owned(),
    }
}

#[cfg(test)] // Only the frozen ANSI oracle copies colour text with it.
pub fn foreground(token: &str, text: &str) -> String {
    styled(Some(token), None, text)
}

/// Only the frozen ANSI oracle copies use this now.
#[cfg(test)]
pub fn background(token: &str, text: &str) -> String {
    styled(None, Some(token), text)
}

/// The cell color for a theme token, or `None` when the active theme leaves the
/// token unset.
///
/// The style accessors below resolve `None` to [`Color::Reset`] so a styled cell
/// compares exactly against the ANSI path, which emits no escape sequence for an
/// unset token.
pub(crate) fn color(token: &str) -> Option<Color> {
    active_color(token).cell_color()
}

/// The style for an optional foreground and background token pair.
pub(crate) fn style(foreground: Option<&str>, background: Option<&str>) -> Style {
    Style::new()
        .fg(foreground.and_then(color).unwrap_or(Color::Reset))
        .bg(background.and_then(color).unwrap_or(Color::Reset))
}

/// The style for one foreground token.
pub(crate) fn fg(token: &str) -> Style {
    Style::new().fg(color(token).unwrap_or(Color::Reset))
}

/// The style for one background token.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn bg(token: &str) -> Style {
    Style::new().bg(color(token).unwrap_or(Color::Reset))
}

fn active_color(token: &str) -> TerminalColor {
    manager_read()
        .active
        .colors
        .get(token)
        .copied()
        .unwrap_or(TerminalColor::Default)
}

fn manager_read() -> std::sync::RwLockReadGuard<'static, ThemeManager> {
    THEME_MANAGER
        .get()
        .expect("theme manager initialized before TUI rendering")
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn manager_write() -> std::sync::RwLockWriteGuard<'static, ThemeManager> {
    THEME_MANAGER
        .get()
        .expect("theme manager initialized before TUI rendering")
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn load_saved_setting(settings_path: &Path) -> Result<String> {
    if !settings_path.exists() {
        return Ok(SYSTEM_THEME_NAME.to_owned());
    }
    let metadata =
        fs::metadata(settings_path).with_context(|| format!("read {}", settings_path.display()))?;
    if metadata.len() > MAX_THEME_FILE_BYTES {
        bail!(
            "{} exceeds the 1 MiB settings limit",
            settings_path.display()
        );
    }
    let content = fs::read_to_string(settings_path)
        .with_context(|| format!("read {}", settings_path.display()))?;
    let value: Value = serde_json::from_str(&content)
        .with_context(|| format!("parse {}", settings_path.display()))?;
    Ok(value
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or(SYSTEM_THEME_NAME)
        .to_owned())
}

fn persist_theme_setting(settings_path: &Path, setting: &str) -> Result<()> {
    persist_settings_value(settings_path, "theme", json!(setting))
}

fn replace_settings_file(source: &Path, destination: &Path) -> Result<()> {
    // Unix rename replaces atomically. Windows cannot replace an existing
    // destination with std::fs::rename, so remove the conflicting file and
    // retry there; the cfg! guard keeps the Unix path strictly atomic.
    match fs::rename(source, destination) {
        Ok(()) => return Ok(()),
        Err(error)
            if cfg!(windows)
                && matches!(
                    error.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                ) =>
        {
            fs::remove_file(destination).with_context(|| {
                format!(
                    "remove previous settings file {} before replacement",
                    destination.display()
                )
            })?;
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "replace settings file {} without removing the previous file",
                    destination.display()
                )
            });
        }
    }
    fs::rename(source, destination).with_context(|| {
        format!(
            "replace settings file {} without removing the previous file",
            destination.display()
        )
    })
}

fn load_custom_themes(
    custom_dir: &Path,
    themes: &mut BTreeMap<String, Theme>,
    report_errors: bool,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let Ok(entries) = fs::read_dir(custom_dir) else {
        return warnings;
    };
    let mut paths = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            let path = entry.path();
            (file_type.is_file() && path.extension().is_some_and(|ext| ext == "json"))
                .then_some(path)
        })
        .collect::<Vec<_>>();
    paths.sort();

    for path in paths {
        let loaded = read_theme_file(&path).and_then(|theme| {
            let file_stem = path.file_stem().and_then(|stem| stem.to_str());
            if file_stem != Some(theme.name.as_str()) {
                bail!(
                    "theme name {:?} must match file name {}",
                    theme.name,
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
            }
            if matches!(theme.name.as_str(), SYSTEM_THEME_NAME | "dark" | "light") {
                bail!("theme name {:?} is reserved", theme.name);
            }
            Ok(theme)
        });
        match loaded {
            Ok(theme) => {
                if themes.contains_key(&theme.name) {
                    if report_errors {
                        warnings.push(format!(
                            "Vanora theme collision ignored: {}",
                            path.display()
                        ));
                    }
                    continue;
                }
                themes.insert(theme.name.clone(), theme);
            }
            Err(error) if report_errors => {
                warnings.push(format!(
                    "Vanora theme ignored at {}: {error:#}",
                    path.display()
                ));
            }
            Err(_) => {}
        }
    }
    warnings
}

fn read_theme_file(path: &Path) -> Result<Theme> {
    let metadata = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if metadata.len() > MAX_THEME_FILE_BYTES {
        bail!("theme file exceeds the 1 MiB limit");
    }
    let content = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    parse_theme(&content, &path.display().to_string(), Some(path.to_owned()))
}

fn parse_theme(source: &str, label: &str, source_path: Option<PathBuf>) -> Result<Theme> {
    let document: ThemeDocument =
        serde_json::from_str(source).with_context(|| format!("parse theme {label}"))?;
    let _schema = document.schema;
    validate_theme_name(&document.name)?;
    let colors = document.colors;
    let known_tokens = REQUIRED_TOKENS
        .iter()
        .chain(OPTIONAL_TOKENS.iter())
        .copied()
        .collect::<HashSet<_>>();
    for token in colors.keys() {
        if !known_tokens.contains(token.as_str()) {
            bail!("unknown theme color token {token:?}");
        }
    }
    for token in REQUIRED_TOKENS {
        if !colors.contains_key(token) {
            bail!("theme is missing required color token {token:?}");
        }
    }

    let mut resolved = BTreeMap::new();
    let vars = document.vars;
    for (token, value) in &colors {
        let color = resolve_color(value, &vars, &mut Vec::new())
            .with_context(|| format!("resolve color token {token:?} in {label}"))?;
        resolved.insert(token.clone(), color);
    }
    for (token, fallback) in [
        ("scrollbarTrack", "muted"),
        ("scrollbarThumb", "text"),
        ("searchMatchBg", "selectedBg"),
        ("searchMatchText", "text"),
        ("thinkingMax", "thinkingXhigh"),
    ] {
        if !resolved.contains_key(token) {
            let color = *resolved
                .get(fallback)
                .with_context(|| format!("missing fallback theme token {fallback:?}"))?;
            resolved.insert(token.to_owned(), color);
        }
    }

    if let Some(export) = document.export {
        for value in [export.page_bg, export.card_bg, export.info_bg]
            .into_iter()
            .flatten()
        {
            resolve_color(&value, &vars, &mut Vec::new())
                .with_context(|| format!("resolve export color in {label}"))?;
        }
    }
    let appearance = match document.appearance.as_deref() {
        Some("dark") => Appearance::Dark,
        Some("light") => Appearance::Light,
        Some(other) => bail!("theme appearance must be dark or light, got {other:?}"),
        None => infer_appearance(resolved.get("userMessageBg").copied()),
    };
    let source_modified = source_path
        .as_deref()
        .and_then(|path| fs::metadata(path).ok())
        .and_then(|metadata| metadata.modified().ok());
    Ok(Theme {
        name: document.name,
        appearance,
        colors: resolved,
        source_path,
        source_modified,
    })
}

fn validate_theme_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("theme name cannot be empty");
    }
    if name.contains('/') {
        bail!("theme name cannot contain '/' because it separates automatic themes");
    }
    if name == SYSTEM_THEME_NAME {
        bail!("theme name 'system' is reserved");
    }
    Ok(())
}

fn resolve_color(
    value: &Value,
    vars: &BTreeMap<String, Value>,
    visiting: &mut Vec<String>,
) -> Result<TerminalColor> {
    match value {
        Value::Number(number) => {
            let index = number
                .as_u64()
                .with_context(|| format!("color index must be an integer, got {number}"))?;
            let index =
                u8::try_from(index).context("256-color palette index must be 0 through 255")?;
            Ok(TerminalColor::Indexed(index))
        }
        Value::String(value) if value.is_empty() => Ok(TerminalColor::Default),
        Value::String(value) if value.starts_with('#') => parse_hex_color(value),
        Value::String(value) if value.starts_with("okhsl(") => parse_okhsl(value),
        Value::String(value) if value.starts_with("oklch(") => parse_oklch(value),
        Value::String(name) => {
            if visiting.iter().any(|visited| visited == name) {
                bail!("circular theme variable reference {name:?}");
            }
            let value = vars
                .get(name)
                .with_context(|| format!("theme variable {name:?} was not found"))?;
            visiting.push(name.clone());
            let result = resolve_color(value, vars, visiting);
            visiting.pop();
            result
        }
        _ => bail!("theme color values must be a hex/color-space string, variable, or 0–255 index"),
    }
}

fn parse_hex_color(value: &str) -> Result<TerminalColor> {
    let hex = value.strip_prefix('#').unwrap_or_default();
    if !hex.is_ascii() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("hex color must contain only ASCII hexadecimal digits");
    }
    // Validation above guarantees every byte is ASCII, so byte slicing cannot
    // land inside a multi-byte character. Keep the length check afterward so
    // non-hex six-byte strings report the format error instead of panicking.
    let expanded = match hex.len() {
        3 => hex
            .chars()
            .flat_map(|digit| [digit, digit])
            .collect::<String>(),
        6 => hex.to_owned(),
        _ => bail!("hex color must use #RGB or #RRGGBB form"),
    };
    let red = u8::from_str_radix(&expanded[0..2], 16).context("invalid red hex channel")?;
    let green = u8::from_str_radix(&expanded[2..4], 16).context("invalid green hex channel")?;
    let blue = u8::from_str_radix(&expanded[4..6], 16).context("invalid blue hex channel")?;
    Ok(TerminalColor::Rgb(red, green, blue))
}

fn parse_okhsl(value: &str) -> Result<TerminalColor> {
    let [hue, saturation, lightness] = parse_function_components(value, "okhsl")?;
    let hue = parse_hue(hue)?;
    let saturation = parse_unit(saturation, "OKHSL saturation")?;
    let lightness = parse_unit(lightness, "OKHSL lightness")?;
    let rgb = Srgb::from_color_unclamped(Okhsl::new(
        OklabHue::from_degrees(hue),
        saturation,
        lightness,
    ));
    Ok(TerminalColor::Rgb(
        channel_to_u8(rgb.red),
        channel_to_u8(rgb.green),
        channel_to_u8(rgb.blue),
    ))
}

fn parse_oklch(value: &str) -> Result<TerminalColor> {
    let [lightness, chroma, hue] = parse_function_components(value, "oklch")?;
    let lightness = parse_unit(lightness, "OKLCH lightness")?;
    let chroma = parse_number(chroma, "OKLCH chroma")?;
    let hue = parse_hue(hue)?;
    let rgb =
        Srgb::from_color_unclamped(Oklch::new(lightness, chroma, OklabHue::from_degrees(hue)));
    Ok(TerminalColor::Rgb(
        channel_to_u8(rgb.red),
        channel_to_u8(rgb.green),
        channel_to_u8(rgb.blue),
    ))
}

fn parse_function_components<'a>(value: &'a str, name: &str) -> Result<[&'a str; 3]> {
    let inner = value
        .strip_prefix(&format!("{name}("))
        .and_then(|inner| inner.strip_suffix(')'))
        .with_context(|| format!("invalid {name} color syntax"))?;
    let mut components = inner.split_whitespace();
    let values = [
        components
            .next()
            .context("color requires three components")?,
        components
            .next()
            .context("color requires three components")?,
        components
            .next()
            .context("color requires three components")?,
    ];
    if components.next().is_some() {
        bail!("color accepts exactly three components");
    }
    Ok(values)
}

fn parse_hue(value: &str) -> Result<f32> {
    let value = value.strip_suffix("deg").unwrap_or(value);
    parse_number(value, "hue")
}

fn parse_unit(value: &str, label: &str) -> Result<f32> {
    if let Some(percent) = value.strip_suffix('%') {
        return Ok((parse_number(percent, label)? / 100.0).clamp(0.0, 1.0));
    }
    Ok(parse_number(value, label)?.clamp(0.0, 1.0))
}

fn parse_number(value: &str, label: &str) -> Result<f32> {
    let number = value
        .parse::<f32>()
        .with_context(|| format!("invalid {label} component {value:?}"))?;
    if !number.is_finite() {
        bail!("{label} component must be finite");
    }
    Ok(number)
}

fn channel_to_u8(channel: f32) -> u8 {
    (channel.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn infer_appearance(background: Option<TerminalColor>) -> Appearance {
    match background.unwrap_or(TerminalColor::Default) {
        TerminalColor::Default => Appearance::Dark,
        TerminalColor::Indexed(index) if index <= 6 || index == 8 => Appearance::Dark,
        TerminalColor::Indexed(_) => Appearance::Light,
        TerminalColor::Rgb(red, green, blue) => {
            let luminance =
                (0.2126 * f64::from(red) + 0.7152 * f64::from(green) + 0.0722 * f64::from(blue))
                    / 255.0;
            if luminance > 0.5 {
                Appearance::Light
            } else {
                Appearance::Dark
            }
        }
    }
}

fn system_theme(appearance: Appearance) -> Theme {
    let mut colors = BTreeMap::new();
    for token in REQUIRED_TOKENS.iter().chain(OPTIONAL_TOKENS.iter()) {
        colors.insert((*token).to_owned(), TerminalColor::Default);
    }
    for (token, index) in [
        ("accent", 6),
        ("border", 8),
        ("borderAccent", 6),
        ("borderMuted", 8),
        ("success", 2),
        ("error", 1),
        ("warning", 3),
        ("muted", 8),
        ("dim", 8),
        ("thinkingText", 8),
        ("selectedBg", 4),
        ("searchMatchBg", 3),
        ("userMessageBg", 4),
        ("customMessageBg", 5),
        ("customMessageLabel", 5),
        ("toolPendingBg", 8),
        ("toolSuccessBg", 2),
        ("toolErrorBg", 1),
        ("toolTitle", 7),
        ("toolOutput", 8),
        ("mdHeading", 3),
        ("mdLink", 6),
        ("mdLinkUrl", 8),
        ("mdCode", 5),
        ("mdCodeBlock", 2),
        ("mdCodeBlockBorder", 8),
        ("mdQuote", 8),
        ("mdQuoteBorder", 8),
        ("mdHr", 8),
        ("mdListBullet", 5),
        ("toolDiffAdded", 2),
        ("toolDiffRemoved", 1),
        ("toolDiffContext", 8),
        ("syntaxComment", 8),
        ("syntaxKeyword", 6),
        ("syntaxFunction", 3),
        ("syntaxVariable", 6),
        ("syntaxString", 3),
        ("syntaxNumber", 2),
        ("syntaxType", 5),
        ("syntaxOperator", 8),
        ("syntaxPunctuation", 8),
        ("bashMode", 2),
    ] {
        colors.insert(token.to_owned(), TerminalColor::Indexed(index));
    }
    colors.insert("text".to_owned(), TerminalColor::Default);
    colors.insert("userMessageText".to_owned(), TerminalColor::Default);
    colors.insert("customMessageText".to_owned(), TerminalColor::Default);
    colors.insert("scrollbarTrack".to_owned(), TerminalColor::Indexed(8));
    colors.insert("scrollbarThumb".to_owned(), TerminalColor::Default);
    colors.insert("searchMatchText".to_owned(), TerminalColor::Default);
    colors.insert("thinkingMax".to_owned(), TerminalColor::Indexed(1));
    Theme {
        name: SYSTEM_THEME_NAME.to_owned(),
        appearance,
        colors,
        source_path: None,
        source_modified: None,
    }
}

fn resolve_setting(setting: &str, themes: &BTreeMap<String, Theme>) -> Result<Theme> {
    if setting == AUTOMATIC_THEME_SETTING {
        let appearance = Appearance::from_color_fgbg();
        let name = appearance.as_str();
        return themes
            .get(name)
            .cloned()
            .with_context(|| format!("automatic theme pair is missing its {name} theme"));
    }
    if let Some((light, dark)) = parse_theme_pair(setting) {
        let appearance = Appearance::from_color_fgbg();
        let name = match appearance {
            Appearance::Light => light,
            Appearance::Dark => dark,
        };
        return themes
            .get(name)
            .cloned()
            .with_context(|| format!("theme pair {setting:?} references missing theme {name:?}"));
    }
    if setting.contains('/') {
        bail!("theme setting may contain at most one slash, separating light and dark names");
    }
    themes
        .get(setting)
        .cloned()
        .with_context(|| format!("theme {setting:?} was not found"))
}

fn parse_theme_pair(setting: &str) -> Option<(&str, &str)> {
    let (light, dark) = setting.split_once('/')?;
    if light.is_empty() || dark.is_empty() || dark.contains('/') {
        return None;
    }
    Some((light.trim(), dark.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_color_accepts_rgb_and_rrggbb() {
        assert_eq!(
            parse_hex_color("#abc").unwrap(),
            TerminalColor::Rgb(0xaa, 0xbb, 0xcc)
        );
        assert_eq!(
            parse_hex_color("#102030").unwrap(),
            TerminalColor::Rgb(0x10, 0x20, 0x30)
        );
    }

    #[test]
    fn parse_hex_color_rejects_non_ascii_six_byte_colors_without_panicking() {
        let error = parse_hex_color("#ééé").expect_err("non-ASCII hex color must fail");
        assert!(
            format!("{error:#}").contains("ASCII hexadecimal"),
            "{error:#}"
        );
    }

    #[test]
    fn loading_a_non_ascii_theme_color_returns_an_error() {
        let mut document: Value =
            serde_json::from_str(include_str!("../themes/dark.json")).unwrap();
        let object = document
            .as_object_mut()
            .expect("the dark theme is an object");
        object.insert("name".to_owned(), json!("invalid-hex-test"));
        let colors = object
            .get_mut("colors")
            .and_then(Value::as_object_mut)
            .expect("the dark theme lists its colors");
        colors.insert("accent".to_owned(), json!("#ééé"));
        let error = parse_theme(&document.to_string(), "test theme", None)
            .expect_err("non-ASCII six-byte color must fail to load");
        let message = format!("{error:#}");
        assert!(message.contains("accent"), "{message}");
        assert!(message.contains("ASCII hexadecimal"), "{message}");
    }
    #[test]
    fn pi_schema_theme_with_all_56_color_tokens_loads_and_every_token_resolves() {
        let mut colors = serde_json::Map::new();
        for token in color_tokens() {
            colors.insert(token.to_owned(), json!("#123456"));
        }
        assert_eq!(colors.len(), 56);
        let document = json!({
            "$schema": "https://pi.dev/schemas/theme.schema.json",
            "name": "all-tokens",
            "appearance": "dark",
            "colors": colors,
        });
        let theme = parse_theme(&document.to_string(), "all-tokens test", None)
            .expect("Pi-schema theme with every color token should load");
        assert_eq!(theme.colors.len(), 56);
        for token in color_tokens() {
            assert_eq!(
                theme.colors.get(token),
                Some(&TerminalColor::Rgb(0x12, 0x34, 0x56)),
                "token {token:?} should resolve from the theme file"
            );
        }
    }

    #[test]
    fn replacing_settings_file_overwrites_an_existing_destination() {
        // On Windows this exercises the remove-then-rename fallback because
        // std::fs::rename cannot replace an existing file there.
        let sequence = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "vanora-theme-replace-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let source = directory.join("settings.pending");
        let destination = directory.join("settings.json");
        fs::write(&source, br#"{"theme":"dark"}"#).unwrap();
        fs::write(&destination, br#"{"theme":"light"}"#).unwrap();

        replace_settings_file(&source, &destination).unwrap();

        assert_eq!(
            fs::read_to_string(&destination).unwrap(),
            r#"{"theme":"dark"}"#
        );
        assert!(!source.exists(), "staged settings file should be moved");
        let _ = fs::remove_dir_all(directory);
    }
}
