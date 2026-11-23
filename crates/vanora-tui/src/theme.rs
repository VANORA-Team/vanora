//! Pi-compatible terminal themes for the local Vanora TUI.
//!
//! Themes are data-only JSON files. They do not load code or extensions.
//!
//! The `system` theme recipe and the OKHSL/Oklab conversion math are ported from
//! pi (`packages/coding-agent/src/modes/interactive/theme/system-theme.ts` and
//! `packages/tui/src/oklab.ts`, MIT licensed).

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use palette::{Okhsl, OklabHue, Oklch, Srgb, convert::FromColorUnclamped};
use ratatui::style::{Color, Style};
use serde::{Deserialize, Serialize};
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

/// Bumped, under the manager's write lock, whenever the active palette changes.
///
/// Rendered rows hold resolved colours, so a cache of them compares this counter to tell that a
/// theme preview, save, or reload left it painted in the previous palette.
static PALETTE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// The number of colour tokens a palette snapshot holds: every required and optional token.
const PALETTE_TOKENS: usize = REQUIRED_TOKENS.len() + OPTIONAL_TOKENS.len();

thread_local! {
    /// This thread's copy of the active palette, indexed by [`token_slot`].
    ///
    /// Every rendered span asks for a colour, so the lookup reads a per-thread array instead of
    /// taking the manager's lock and searching its map; the copy is replaced when
    /// [`PALETTE_GENERATION`] moves past the one it was taken at.
    static PALETTE: RefCell<Option<PaletteSnapshot>> = const { RefCell::new(None) };
}

/// The active theme's cell colours at one palette generation.
struct PaletteSnapshot {
    generation: u64,
    colors: [Option<Color>; PALETTE_TOKENS],
}

impl PaletteSnapshot {
    fn take() -> Self {
        let manager = manager_read();
        // Writers bump the generation while they hold the write lock, so the value read under the
        // read lock is the one these colours belong to.
        let generation = PALETTE_GENERATION.load(Ordering::Acquire);
        let mut colors = [None; PALETTE_TOKENS];
        for (slot, token) in color_tokens().enumerate() {
            colors[slot] = manager
                .active
                .colors
                .get(token)
                .copied()
                .unwrap_or(TerminalColor::Default)
                .cell_color();
        }
        Self { generation, colors }
    }
}

/// The palette generation: it changes whenever a theme preview, save, or reload changes the
/// colours that [`color`], [`fg`], [`bg`], and [`style`] resolve.
#[cfg(not(test))]
pub(crate) fn generation() -> u64 {
    PALETTE_GENERATION.load(Ordering::Acquire)
}

/// The palette changes this thread made.
///
/// Tests share the one process-wide theme but each runs on a thread of its own, so a test only
/// sees the changes it made itself: another test's theme change cannot lay its transcript out
/// again halfway through. The colours themselves still follow [`PALETTE_GENERATION`].
#[cfg(test)]
pub(crate) fn generation() -> u64 {
    TEST_PALETTE_GENERATION.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    static TEST_PALETTE_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Records that the active palette changed; the caller still holds the manager's write lock.
fn note_palette_change() {
    PALETTE_GENERATION.fetch_add(1, Ordering::AcqRel);
    #[cfg(test)]
    TEST_PALETTE_GENERATION.with(|generation| generation.set(generation.get().wrapping_add(1)));
}

/// The slot of `token` in a palette snapshot: its position in [`color_tokens`].
fn token_slot(token: &str) -> Option<usize> {
    let slot = match token {
        "accent" => 0,
        "border" => 1,
        "borderAccent" => 2,
        "borderMuted" => 3,
        "success" => 4,
        "error" => 5,
        "warning" => 6,
        "muted" => 7,
        "dim" => 8,
        "text" => 9,
        "thinkingText" => 10,
        "selectedBg" => 11,
        "userMessageBg" => 12,
        "userMessageText" => 13,
        "customMessageBg" => 14,
        "customMessageText" => 15,
        "customMessageLabel" => 16,
        "toolPendingBg" => 17,
        "toolSuccessBg" => 18,
        "toolErrorBg" => 19,
        "toolTitle" => 20,
        "toolOutput" => 21,
        "mdHeading" => 22,
        "mdLink" => 23,
        "mdLinkUrl" => 24,
        "mdCode" => 25,
        "mdCodeBlock" => 26,
        "mdCodeBlockBorder" => 27,
        "mdQuote" => 28,
        "mdQuoteBorder" => 29,
        "mdHr" => 30,
        "mdListBullet" => 31,
        "toolDiffAdded" => 32,
        "toolDiffRemoved" => 33,
        "toolDiffContext" => 34,
        "syntaxComment" => 35,
        "syntaxKeyword" => 36,
        "syntaxFunction" => 37,
        "syntaxVariable" => 38,
        "syntaxString" => 39,
        "syntaxNumber" => 40,
        "syntaxType" => 41,
        "syntaxOperator" => 42,
        "syntaxPunctuation" => 43,
        "thinkingOff" => 44,
        "thinkingMinimal" => 45,
        "thinkingLow" => 46,
        "thinkingMedium" => 47,
        "thinkingHigh" => 48,
        "thinkingXhigh" => 49,
        "bashMode" => 50,
        "scrollbarTrack" => 51,
        "scrollbarThumb" => 52,
        "searchMatchBg" => 53,
        "searchMatchText" => 54,
        "thinkingMax" => 55,
        _ => return None,
    };
    Some(slot)
}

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
    // does not route OSC 11 responses. The terminal palette query runs before
    // the event reader and supplies the background; COLORFGBG remains the
    // fallback for terminals that do not answer.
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

    /// Pi's `terminalAppearance` fallback when the terminal reports no
    /// foreground: use whichever of white or black text has more WCAG contrast
    /// against the reported background.
    fn from_background(background: (u8, u8, u8)) -> Self {
        let white_contrast = wcag_contrast((255, 255, 255), background);
        let black_contrast = wcag_contrast((0, 0, 0), background);
        if white_contrast >= black_contrast {
            Self::Dark
        } else {
            Self::Light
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
    appearance: Appearance,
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
    initialize_with_palette(theme_override, None)
}

/// Initialize themes with the colors the terminal reported at startup.
///
/// The palette decides the `system` theme's generated colors and the derived
/// appearance selects `auto` and `light/dark` pairs. Without a palette this is
/// the same as [`initialize`].
pub(crate) fn initialize_with_palette(
    theme_override: Option<&str>,
    palette: Option<TerminalPalette>,
) -> Result<()> {
    let appearance = palette.map_or_else(Appearance::from_color_fgbg, |palette| {
        Appearance::from_background(palette.background)
    });
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("cannot locate the home directory for Vanora themes")?;
    let config_dir = home.join(".vanora");
    let settings_path: PathBuf = config_dir.join("settings.json");
    let custom_dir: PathBuf = config_dir.join("themes");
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
        system_theme_with_palette(appearance, palette.as_ref()),
    );
    for warning in load_custom_themes(&custom_dir, &mut themes, true) {
        eprintln!("{warning}");
    }

    let requested_setting = theme_override.unwrap_or(&persisted_setting);
    let (active, active_setting) = match resolve_setting(requested_setting, &themes, appearance) {
        Ok(theme) => (theme, requested_setting.to_owned()),
        Err(error) if theme_override.is_some() => {
            return Err(error).context("could not apply --use-theme");
        }
        Err(error) => {
            eprintln!(
                "Saved Vanora theme {requested_setting:?} could not be loaded: {error:#}; using system theme"
            );
            (
                resolve_setting(SYSTEM_THEME_NAME, &themes, appearance)?,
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
        appearance,
    };
    THEME_MANAGER
        .set(RwLock::new(manager))
        .map_err(|_| anyhow::anyhow!("Vanora theme manager was initialized more than once"))?;
    note_palette_change();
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

/// The label the theme picker shows for one setting: the automatic pair reads `automatic`, the
/// way pi names its automatic entry, while its value stays the persisted `light/dark` setting.
pub fn setting_label(setting: &str) -> &str {
    if setting == AUTOMATIC_THEME_SETTING {
        "automatic"
    } else {
        setting
    }
}

pub fn describe_setting(setting: &str) -> String {
    if setting == SYSTEM_THEME_NAME {
        return "Theme created from your terminal's colors".to_owned();
    }
    let manager = manager_read();
    if setting == AUTOMATIC_THEME_SETTING {
        return "Use separate themes for light and dark terminal appearance".to_owned();
    }
    match manager.themes.get(setting) {
        Some(theme) => {
            let appearance = match theme.appearance {
                Appearance::Dark => "Dark",
                Appearance::Light => "Light",
            };
            format!("{appearance} appearance")
        }
        None => "Theme file not currently available".to_owned(),
    }
}

pub fn preview_setting(setting: &str) -> Result<String> {
    let mut manager = manager_write();
    let appearance = manager.appearance;
    let theme = resolve_setting(setting, &manager.themes, appearance)?;
    let resolved_name = theme.name.clone();
    manager.active = theme;
    note_palette_change();
    Ok(resolved_name)
}

pub fn restore_active_setting() -> Result<String> {
    let mut manager = manager_write();
    let setting = manager.active_setting.clone();
    let appearance = manager.appearance;
    let theme = resolve_setting(&setting, &manager.themes, appearance)?;
    let name = theme.name.clone();
    manager.active = theme;
    note_palette_change();
    Ok(name)
}

pub fn save_setting(setting: &str) -> Result<String> {
    let mut manager = manager_write();
    let appearance = manager.appearance;
    let theme = resolve_setting(setting, &manager.themes, appearance)?;
    persist_theme_setting(&manager.settings_path, setting)?;
    let name = theme.name.clone();
    manager.active = theme;
    manager.active_setting = setting.to_owned();
    note_palette_change();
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
    let appearance = manager.appearance;
    match resolve_setting(&manager.active_setting, &manager.themes, appearance) {
        Ok(active) => {
            manager.active = active;
            note_palette_change();
            Ok(ThemeReload {
                loaded,
                fell_back_to_system: false,
                warnings,
            })
        }
        Err(_) => {
            let system = resolve_setting(SYSTEM_THEME_NAME, &manager.themes, appearance)?;
            manager.active_setting = SYSTEM_THEME_NAME.to_owned();
            manager.active = system;
            // The palette changed even when saving the fallback below fails.
            note_palette_change();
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
            note_palette_change();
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

/// The cell color for a theme token, or `None` when the active theme leaves the
/// token unset.
///
/// The style accessors below resolve `None` to [`Color::Reset`] so a styled cell
/// compares exactly against the ANSI path, which emits no escape sequence for an
/// unset token.
pub(crate) fn color(token: &str) -> Option<Color> {
    let Some(slot) = token_slot(token) else {
        // A theme only holds the known tokens, so another name resolves the slow way to the
        // same unset colour.
        return active_color(token).cell_color();
    };
    let generation = PALETTE_GENERATION.load(Ordering::Acquire);
    PALETTE
        .try_with(|palette| {
            let mut palette = palette.borrow_mut();
            if palette
                .as_ref()
                .is_none_or(|snapshot| snapshot.generation != generation)
            {
                *palette = Some(PaletteSnapshot::take());
            }
            palette.as_ref().and_then(|snapshot| snapshot.colors[slot])
        })
        // The thread is shutting down and its copy is gone; the manager still has the answer.
        .unwrap_or_else(|_| active_color(token).cell_color())
}

/// The style for an optional foreground and background token pair.
pub(crate) fn style(foreground: Option<&str>, background: Option<&str>) -> Style {
    Style::new()
        .fg(foreground.and_then(color).unwrap_or(Color::Reset))
        .bg(background.and_then(color).unwrap_or(Color::Reset))
}

/// The style a selection paints in: the `selectedBg` panel, or reverse video when the theme leaves
/// that panel to the terminal background (the generated theme of a terminal that reported no
/// colours does), so a selection is visible in every theme.
pub(crate) fn selection_style() -> Style {
    match color("selectedBg") {
        Some(color) if color != Color::Reset => Style::new().bg(color),
        _ => Style::new().add_modifier(ratatui::style::Modifier::REVERSED),
    }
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

/// Terminal colors reported by the terminal: its background and its ANSI 0-15 palette.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct TerminalPalette {
    pub(crate) background: (u8, u8, u8),
    /// The ANSI 0-15 colors, when the terminal reported all sixteen. A terminal that reports only
    /// its background still gets the generated system theme; pi does the same.
    pub(crate) colors: Option<[(u8, u8, u8); 16]>,
}

// ============================================================================
// Oklab and OKHSL conversion, ported from pi-tui's `oklab.ts` (MIT licensed)
// ============================================================================

/// Exact port of pi-tui's Oklab/OKHSL <-> sRGB conversion. The `palette` crate
/// implements the same reference, but its chroma-stop precision rounds a few
/// tokens one 8-bit step away from pi, so the system theme uses this port to stay
/// token-for-token identical to pi's generated colors.
mod oklab {
    type Vector = [f64; 3];
    type Matrix = [Vector; 3];

    const LINEAR_SRGB_TO_LMS: Matrix = [
        [0.4122214694707629, 0.5363325372617349, 0.0514459932675022],
        [0.2119034958178251, 0.6806995506452344, 0.1073969535369405],
        [0.0883024591900564, 0.2817188391361215, 0.6299787016738222],
    ];
    const LMS_TO_LAB: Matrix = [
        [0.210454268309314, 0.793617774702305, -0.0040720430116193],
        [1.9779985324311684, -2.42859224204858, 0.450593709617411],
        [0.0259040424655478, 0.7827717124575296, -0.8086757549230774],
    ];
    const LAB_TO_LMS: Matrix = [
        [1.0, 0.3963377773761749, 0.2158037573099136],
        [1.0, -0.1055613458156586, -0.0638541728258133],
        [1.0, -0.0894841775298119, -1.2914855480194092],
    ];
    const LMS_TO_LINEAR_SRGB: Matrix = [
        [
            4.076_741_636_075_958,
            -3.307_711_539_258_063,
            0.2309699031821043,
        ],
        [
            -1.2684379732850315,
            2.609_757_349_287_688,
            -0.341319376002657,
        ],
        [-0.0041960761386756, -0.7034186179359362, 1.7076146940746117],
    ];
    /// Per sRGB channel (red, green, blue): the (a, b) half-plane where that
    /// channel clips first, and the polynomial approximating the maximum
    /// saturation there.
    const SATURATION_FIT: [([f64; 2], [f64; 5]); 3] = [
        (
            [-1.8817031, -0.80936501],
            [1.19086277, 1.76576728, 0.59662641, 0.75515197, 0.56771245],
        ),
        (
            [1.8144408, -1.19445267],
            [0.73956515, -0.45954404, 0.08285427, 0.12541073, -0.14503204],
        ),
        (
            [0.13110758, 1.81333971],
            [1.35733652, -0.00915799, -1.1513021, -0.50559606, 0.00692167],
        ),
    ];
    const K1: f64 = 0.206;
    const K2: f64 = 0.03;
    const K3: f64 = (1.0 + K1) / (1.0 + K2);

    pub(super) struct OkhslChannels {
        pub(super) h: f64,
        pub(super) s: f64,
        pub(super) l: f64,
    }

    fn multiply(matrix: &Matrix, [x, y, z]: Vector) -> Vector {
        [
            matrix[0][0] * x + matrix[0][1] * y + matrix[0][2] * z,
            matrix[1][0] * x + matrix[1][1] * y + matrix[1][2] * z,
            matrix[2][0] * x + matrix[2][1] * y + matrix[2][2] * z,
        ]
    }

    fn dot(row: Vector, values: Vector) -> f64 {
        row[0] * values[0] + row[1] * values[1] + row[2] * values[2]
    }

    /// OKLab lightness to OKHSL lightness.
    pub(super) fn oklab_to_okhsl_lightness(lightness: f64) -> f64 {
        let shifted = K3 * lightness - K1;
        0.5 * (shifted + (shifted * shifted + 4.0 * K2 * K3 * lightness).sqrt())
    }

    /// OKHSL lightness to OKLab lightness.
    fn okhsl_to_oklab_lightness(lightness: f64) -> f64 {
        (lightness * lightness + K1 * lightness) / (K3 * (lightness + K2))
    }

    /// sRGB transfer function: linear to encoded channel, both 0-1.
    fn linear_to_srgb(value: f64) -> f64 {
        if value > 0.0031308 {
            1.055 * value.powf(1.0 / 2.4) - 0.055
        } else {
            12.92 * value
        }
    }

    /// Inverse sRGB transfer function: encoded to linear channel, both 0-1.
    fn srgb_to_linear(value: f64) -> f64 {
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }

    /// OKLab [L, a, b] to linear sRGB [r, g, b] (0-1, may leave the gamut).
    fn oklab_to_linear_srgb(lab: Vector) -> Vector {
        let lms = multiply(&LAB_TO_LMS, lab);
        multiply(
            &LMS_TO_LINEAR_SRGB,
            [lms[0].powi(3), lms[1].powi(3), lms[2].powi(3)],
        )
    }

    /// Linear sRGB [r, g, b] (0-1) to OKLab [L, a, b].
    fn linear_srgb_to_oklab(rgb: Vector) -> Vector {
        let lms = multiply(&LINEAR_SRGB_TO_LMS, rgb);
        multiply(&LMS_TO_LAB, [lms[0].cbrt(), lms[1].cbrt(), lms[2].cbrt()])
    }

    /// sRGB channels (0-255) to OKLab [L, a, b].
    fn rgb_to_oklab((red, green, blue): (u8, u8, u8)) -> Vector {
        linear_srgb_to_oklab([
            srgb_to_linear(f64::from(red) / 255.0),
            srgb_to_linear(f64::from(green) / 255.0),
            srgb_to_linear(f64::from(blue) / 255.0),
        ])
    }

    /// Linear sRGB [r, g, b] to sRGB channels (0-255, rounded), clipping
    /// out-of-gamut channels.
    fn linear_srgb_to_rgb(linear: Vector) -> (u8, u8, u8) {
        let channel = |value: f64| (linear_to_srgb(value).clamp(0.0, 1.0) * 255.0).round() as u8;
        (channel(linear[0]), channel(linear[1]), channel(linear[2]))
    }

    /// Rate of change of each cube-root LMS component along a chroma
    /// direction (a, b).
    fn lms_slopes(a: f64, b: f64) -> Vector {
        [
            LAB_TO_LMS[0][1] * a + LAB_TO_LMS[0][2] * b,
            LAB_TO_LMS[1][1] * a + LAB_TO_LMS[1][2] * b,
            LAB_TO_LMS[2][1] * a + LAB_TO_LMS[2][2] * b,
        ]
    }

    /// Largest saturation (C/L) inside sRGB for hue (a, b): polynomial fit plus
    /// one Halley step.
    fn max_saturation(a: f64, b: f64) -> f64 {
        let channel = SATURATION_FIT
            .iter()
            .position(|([x, y], _)| x * a + y * b > 1.0)
            .unwrap_or(2);
        let [k0, k1, k2, k3, k4] = SATURATION_FIT[channel].1;
        let weights = LMS_TO_LINEAR_SRGB[channel];
        let saturation = k0 + k1 * a + k2 * b + k3 * a * a + k4 * a * b;

        let slopes = lms_slopes(a, b);
        let base = slopes.map(|slope| 1.0 + saturation * slope);
        let f = dot(weights, base.map(|value| value.powi(3)));
        let f1 = dot(
            weights,
            [
                3.0 * slopes[0] * base[0].powi(2),
                3.0 * slopes[1] * base[1].powi(2),
                3.0 * slopes[2] * base[2].powi(2),
            ],
        );
        let f2 = dot(
            weights,
            [
                6.0 * slopes[0] * slopes[0] * base[0],
                6.0 * slopes[1] * slopes[1] * base[1],
                6.0 * slopes[2] * slopes[2] * base[2],
            ],
        );
        saturation - (f * f1) / (f1 * f1 - 0.5 * f * f2)
    }

    /// OKLab lightness and chroma of the most saturated sRGB color of hue
    /// (a, b).
    fn cusp(a: f64, b: f64) -> (f64, f64) {
        let saturation = max_saturation(a, b);
        let linear = oklab_to_linear_srgb([1.0, saturation * a, saturation * b]);
        let lightness = (1.0 / linear[0].max(linear[1]).max(linear[2])).cbrt();
        (lightness, lightness * saturation)
    }

    /// Chroma where the constant-lightness line at `lightness` leaves the sRGB
    /// gamut.
    fn max_chroma(a: f64, b: f64, lightness: f64, cusp: (f64, f64)) -> f64 {
        let (cusp_lightness, cusp_chroma) = cusp;
        if lightness <= cusp_lightness {
            return (cusp_chroma * lightness) / cusp_lightness;
        }
        // Upper half: triangle edge, then one Halley step against each channel
        // reaching 1.
        let t = (cusp_chroma * (lightness - 1.0)) / (cusp_lightness - 1.0);
        let slopes = lms_slopes(a, b);
        let lms = slopes.map(|slope| lightness + t * slope);
        let cubes = lms.map(|value| value.powi(3));
        let first = [
            3.0 * slopes[0] * lms[0].powi(2),
            3.0 * slopes[1] * lms[1].powi(2),
            3.0 * slopes[2] * lms[2].powi(2),
        ];
        let second = [
            6.0 * slopes[0] * slopes[0] * lms[0],
            6.0 * slopes[1] * slopes[1] * lms[1],
            6.0 * slopes[2] * slopes[2] * lms[2],
        ];
        let mut min_step = f64::MAX;
        for row in LMS_TO_LINEAR_SRGB {
            let f = dot(row, cubes) - 1.0;
            let f1 = dot(row, first);
            let f2_value = dot(row, second);
            let u = f1 / (f1 * f1 - 0.5 * f * f2_value);
            if u >= 0.0 {
                min_step = min_step.min(-f * u);
            }
        }
        t + min_step
    }

    /// OKHSL's chroma reference points at OKLab lightness `lightness` and hue
    /// (a, b): [c0, cMid, cMax].
    fn chroma_stops(lightness: f64, a: f64, b: f64) -> [f64; 3] {
        let peak = cusp(a, b);
        let c_max = max_chroma(a, b, lightness, peak);
        let k = c_max
            / (lightness * (peak.1 / peak.0)).min((1.0 - lightness) * (peak.1 / (1.0 - peak.0)));
        let mid_s = 0.11516993
            + 1.0
                / (7.4477897
                    + 4.1590124 * b
                    + a * (-2.19557347
                        + 1.75198401 * b
                        + a * (-2.13704948 - 10.02301043 * b
                            + a * (-4.24894561 + 5.38770819 * b + 4.69891013 * a))));
        let mid_t = 0.11239642
            + 1.0
                / (1.6132032 - 0.68124379 * b
                    + a * (0.40370612
                        + 0.90148123 * b
                        + a * (-0.27087943
                            + 0.6122399 * b
                            + a * (0.00299215 - 0.45399568 * b - 0.14661872 * a))));
        let c_mid = 0.9
            * k
            * (1.0
                / (1.0 / (lightness * mid_s).powi(4) + 1.0 / ((1.0 - lightness) * mid_t).powi(4)))
            .sqrt()
            .sqrt();
        let c0 = (1.0
            / (1.0 / (lightness * 0.4).powi(2) + 1.0 / ((1.0 - lightness) * 0.8).powi(2)))
        .sqrt();
        [c0, c_mid, c_max]
    }

    /// Convert OKHSL to sRGB channels (0-255, rounded), clipping out-of-gamut
    /// channels.
    pub(super) fn okhsl_to_rgb(hue: f64, saturation: f64, lightness: f64) -> (u8, u8, u8) {
        let oklab_lightness = okhsl_to_oklab_lightness(lightness);
        let mut lab = [oklab_lightness, 0.0, 0.0];
        if oklab_lightness > 0.0 && oklab_lightness < 1.0 && saturation > 0.0 {
            let angle = 2.0 * std::f64::consts::PI * (((hue % 360.0) + 360.0) % 360.0) / 360.0;
            let (a, b) = (angle.cos(), angle.sin());
            let [c0, c_mid, c_max] = chroma_stops(oklab_lightness, a, b);
            // Chroma rises from 0 through cMid at s = 0.8 to cMax at s = 1.
            let chroma = if saturation < 0.8 {
                let t = 1.25 * saturation;
                let k1 = 0.8 * c0;
                (t * k1) / (1.0 - (1.0 - k1 / c_mid) * t)
            } else {
                let t = 5.0 * (saturation - 0.8);
                let k1 = (0.2 * c_mid * c_mid * 1.25 * 1.25) / c0;
                c_mid + (t * k1) / (1.0 - (1.0 - k1 / (c_max - c_mid)) * t)
            };
            lab = [oklab_lightness, chroma * a, chroma * b];
        }
        linear_srgb_to_rgb(oklab_to_linear_srgb(lab))
    }

    /// Convert sRGB channels (0-255) to OKHSL. Hue is in degrees (0 for grays),
    /// saturation and lightness 0-1.
    pub(super) fn rgb_to_okhsl((red, green, blue): (u8, u8, u8)) -> OkhslChannels {
        let [oklab_lightness, lab_a, lab_b] = rgb_to_oklab((red, green, blue));
        let chroma = (lab_a * lab_a + lab_b * lab_b).sqrt();
        let lightness = oklab_to_okhsl_lightness(oklab_lightness);
        if chroma < 1e-9 || lightness <= 0.0 || lightness >= 1.0 {
            return OkhslChannels {
                h: 0.0,
                s: 0.0,
                l: lightness,
            };
        }
        let hue = (lab_b.atan2(lab_a) * 180.0 / std::f64::consts::PI + 360.0) % 360.0;
        let [c0, c_mid, c_max] = chroma_stops(oklab_lightness, lab_a / chroma, lab_b / chroma);
        let saturation = if chroma < c_mid {
            let k1 = 0.8 * c0;
            0.8 * (chroma / (k1 + (1.0 - k1 / c_mid) * chroma))
        } else {
            let k1 = (0.2 * c_mid * c_mid * 1.25 * 1.25) / c0;
            let offset = chroma - c_mid;
            0.8 + 0.2 * (offset / (k1 + (1.0 - k1 / (c_max - c_mid)) * offset))
        };
        OkhslChannels {
            h: hue,
            s: saturation.clamp(0.0, 1.0),
            l: lightness,
        }
    }

    /// OKLab lightness of an sRGB color.
    pub(super) fn rgb_to_oklab_lightness((red, green, blue): (u8, u8, u8)) -> f64 {
        rgb_to_oklab((red, green, blue))[0]
    }

    /// OKLab lightness and OKLCH chroma of an sRGB color.
    pub(super) fn rgb_to_oklch_lightness_and_chroma(
        (red, green, blue): (u8, u8, u8),
    ) -> (f64, f64) {
        let [lightness, lab_a, lab_b] = rgb_to_oklab((red, green, blue));
        (lightness, (lab_a * lab_a + lab_b * lab_b).sqrt())
    }

    fn is_in_srgb_gamut([red, green, blue]: Vector) -> bool {
        let epsilon = 1e-7;
        [red, green, blue]
            .iter()
            .all(|channel| *channel >= -epsilon && *channel <= 1.0 + epsilon)
    }

    /// OKLCH to sRGB channels, reducing chroma until the color fits the sRGB
    /// gamut while keeping the hue fixed.
    pub(super) fn oklch_to_rgb(lightness: f64, chroma: f64, hue: f64) -> (u8, u8, u8) {
        let radians = hue * std::f64::consts::PI / 180.0;
        let (cos, sin) = (radians.cos(), radians.sin());
        let at_chroma = |chroma: f64| oklab_to_linear_srgb([lightness, chroma * cos, chroma * sin]);
        let direct = at_chroma(chroma);
        if is_in_srgb_gamut(direct) {
            return linear_srgb_to_rgb(direct);
        }
        // The achromatic color is always in gamut, so it is the fallback when no
        // bisection step fits.
        let mut linear = at_chroma(0.0);
        let (mut low, mut high) = (0.0, chroma);
        for _ in 0..20 {
            let middle = (low + high) / 2.0;
            let candidate = at_chroma(middle);
            if is_in_srgb_gamut(candidate) {
                low = middle;
                linear = candidate;
            } else {
                high = middle;
            }
        }
        linear_srgb_to_rgb(linear)
    }
}

// ============================================================================
// Recipe: color families and their tokens
// ============================================================================

/// A family's OKHSL hue and saturation: `max` at mid lightness, falling toward
/// `min` at black and white.
#[derive(Clone, Copy)]
struct Family {
    hue: f64,
    saturation_min: f64,
    saturation_max: f64,
    /// ANSI palette slot the family takes its hue and saturation from.
    slot: usize,
}

const FAMILY_NEUTRAL: Family = Family {
    hue: 231.49,
    saturation_min: 0.02,
    saturation_max: 0.08,
    slot: 8,
};
const FAMILY_BLUE: Family = Family {
    hue: 231.49,
    saturation_min: 0.1,
    saturation_max: 0.68,
    slot: 4,
};
const FAMILY_GREEN: Family = Family {
    hue: 158.68,
    saturation_min: 0.1,
    saturation_max: 0.76,
    slot: 2,
};
const FAMILY_RED: Family = Family {
    hue: 20.0,
    saturation_min: 0.1,
    saturation_max: 0.92,
    slot: 1,
};
const FAMILY_YELLOW: Family = Family {
    hue: 82.36,
    saturation_min: 0.5,
    saturation_max: 1.0,
    slot: 3,
};
const FAMILY_ORANGE: Family = Family {
    hue: 52.0,
    saturation_min: 0.12,
    saturation_max: 0.85,
    slot: 3,
};
const FAMILY_VIOLET: Family = Family {
    hue: 295.0,
    saturation_min: 0.2,
    saturation_max: 0.6,
    slot: 5,
};
const FAMILY_CALAMINE: Family = Family {
    hue: 202.43,
    saturation_min: 0.1,
    saturation_max: 0.74,
    slot: 6,
};
const FAMILY_THINKING_SLATE: Family = Family {
    hue: 231.49,
    saturation_min: 0.08,
    saturation_max: 0.2,
    slot: 4,
};
const FAMILY_THINKING_BLUE: Family = Family {
    hue: 231.49,
    saturation_min: 0.2,
    saturation_max: 0.45,
    slot: 4,
};
const FAMILY_THINKING_PERIWINKLE: Family = Family {
    hue: 263.25,
    saturation_min: 0.3,
    saturation_max: 0.6,
    slot: 6,
};
const FAMILY_THINKING_VIOLET: Family = Family {
    hue: 295.0,
    saturation_min: 0.4,
    saturation_max: 0.75,
    slot: 5,
};
const FAMILY_THINKING_MAGENTA: Family = Family {
    hue: 337.5,
    saturation_min: 0.5,
    saturation_max: 0.85,
    slot: 13,
};
const FAMILY_THINKING_RED: Family = Family {
    hue: 20.0,
    saturation_min: 0.95,
    saturation_max: 1.0,
    slot: 1,
};

/// A token's color family and the palette slot it takes its hue and saturation
/// from, when that slot differs from the family's.
#[derive(Clone, Copy)]
struct TokenSpec {
    name: &'static str,
    family: Family,
    palette_slot: Option<usize>,
}

const fn spec(name: &'static str, family: Family, palette_slot: Option<usize>) -> TokenSpec {
    TokenSpec {
        name,
        family,
        palette_slot,
    }
}

/// Every token in pi's order, with the palette slot overrides pi uses for tokens
/// that would otherwise share a hue with a similar token.
const TOKEN_SPECS: [TokenSpec; 56] = [
    spec("selectedBg", FAMILY_BLUE, None),
    spec("searchMatchBg", FAMILY_ORANGE, Some(3)),
    spec("userMessageBg", FAMILY_BLUE, None),
    spec("customMessageBg", FAMILY_VIOLET, None),
    spec("toolPendingBg", FAMILY_NEUTRAL, None),
    spec("toolSuccessBg", FAMILY_GREEN, None),
    spec("toolErrorBg", FAMILY_RED, None),
    spec("text", FAMILY_NEUTRAL, None),
    spec("userMessageText", FAMILY_NEUTRAL, None),
    spec("customMessageText", FAMILY_NEUTRAL, None),
    spec("toolTitle", FAMILY_NEUTRAL, None),
    spec("syntaxOperator", FAMILY_NEUTRAL, None),
    spec("syntaxPunctuation", FAMILY_NEUTRAL, None),
    spec("muted", FAMILY_NEUTRAL, None),
    spec("dim", FAMILY_NEUTRAL, None),
    spec("thinkingText", FAMILY_NEUTRAL, None),
    spec("toolOutput", FAMILY_NEUTRAL, None),
    spec("mdLinkUrl", FAMILY_NEUTRAL, None),
    spec("mdQuote", FAMILY_NEUTRAL, None),
    spec("mdQuoteBorder", FAMILY_NEUTRAL, None),
    spec("mdHr", FAMILY_NEUTRAL, None),
    spec("mdCodeBlockBorder", FAMILY_NEUTRAL, None),
    spec("toolDiffContext", FAMILY_NEUTRAL, None),
    spec("syntaxComment", FAMILY_NEUTRAL, None),
    spec("scrollbarTrack", FAMILY_NEUTRAL, None),
    spec("scrollbarThumb", FAMILY_NEUTRAL, None),
    spec("searchMatchText", FAMILY_NEUTRAL, None),
    spec("borderMuted", FAMILY_NEUTRAL, None),
    spec("accent", FAMILY_VIOLET, None),
    spec("borderAccent", FAMILY_VIOLET, None),
    spec("customMessageLabel", FAMILY_VIOLET, None),
    spec("mdCode", FAMILY_VIOLET, None),
    spec("mdListBullet", FAMILY_VIOLET, None),
    spec("syntaxType", FAMILY_VIOLET, None),
    spec("border", FAMILY_BLUE, None),
    spec("mdLink", FAMILY_BLUE, None),
    spec("syntaxKeyword", FAMILY_BLUE, None),
    spec("syntaxVariable", FAMILY_CALAMINE, None),
    spec("success", FAMILY_GREEN, None),
    spec("mdCodeBlock", FAMILY_GREEN, None),
    spec("toolDiffAdded", FAMILY_GREEN, None),
    spec("bashMode", FAMILY_GREEN, None),
    spec("syntaxNumber", FAMILY_GREEN, Some(5)),
    spec("error", FAMILY_RED, None),
    spec("toolDiffRemoved", FAMILY_RED, None),
    spec("warning", FAMILY_YELLOW, None),
    spec("mdHeading", FAMILY_YELLOW, None),
    spec("syntaxFunction", FAMILY_YELLOW, None),
    spec("syntaxString", FAMILY_ORANGE, Some(2)),
    spec("thinkingOff", FAMILY_NEUTRAL, None),
    spec("thinkingMinimal", FAMILY_THINKING_SLATE, None),
    spec("thinkingLow", FAMILY_THINKING_BLUE, None),
    spec("thinkingMedium", FAMILY_THINKING_PERIWINKLE, None),
    spec("thinkingHigh", FAMILY_THINKING_VIOLET, None),
    spec("thinkingXhigh", FAMILY_THINKING_MAGENTA, None),
    spec("thinkingMax", FAMILY_THINKING_RED, None),
];

fn token_spec(name: &str) -> &'static TokenSpec {
    TOKEN_SPECS
        .iter()
        .find(|spec| spec.name == name)
        .expect("system theme rules only name known tokens")
}

// ============================================================================
// Contrast levels and rules
// ============================================================================

/// Target-lightness curves: a polynomial in the surface's OKLab lightness giving
/// the OKLab lightness a token needs on it. `reachable` is the range of surface
/// lightness where the level can be reached; beyond it the level is relaxed.
struct Curve {
    coefficients: [f64; 6],
    reachable: (f64, f64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Panel,
    Track,
    Thinking0,
    Thinking1,
    Thinking2,
    Thinking3,
    Thinking4,
    Thinking5,
    Thinking6,
    Subtle,
    Thumb,
    Readable,
    TextOnPanel,
    Text,
}

const LEVEL_CURVES: [(Level, Curve, Curve); 14] = [
    (
        Level::Panel,
        Curve {
            coefficients: [0.29131, -0.39746, 2.33185, -0.85524, -1.2076, 0.86276],
            reachable: (0.0, 0.979),
        },
        Curve {
            coefficients: [-3.74073, 27.94549, -78.44258, 112.6798, -79.60015, 22.11277],
            reachable: (0.348, 1.0),
        },
    ),
    (
        Level::Track,
        Curve {
            coefficients: [0.39028, -0.23015, 0.83573, 2.43829, -4.38292, 2.01582],
            reachable: (0.0, 0.946),
        },
        Curve {
            coefficients: [
                -5.24921, 38.37322, -107.28833, 152.10005, -106.17127, 29.18061,
            ],
            reachable: (0.368, 1.0),
        },
    ),
    (
        Level::Thinking0,
        Curve {
            coefficients: [0.52988, -0.05809, -0.30924, 4.63567, -6.52933, 2.89108],
            reachable: (0.0, 0.873),
        },
        Curve {
            coefficients: [
                -28.27749, 182.85284, -469.62416, 603.15916, -384.59976, 97.35147,
            ],
            reachable: (0.51, 1.0),
        },
    ),
    (
        Level::Thinking1,
        Curve {
            coefficients: [0.55278, -0.03667, -0.45659, 4.95347, -6.90265, 3.0706],
            reachable: (0.0, 0.858),
        },
        Curve {
            coefficients: [
                -37.10484, 235.86282, -596.62344, 754.3633, -474.00763, 118.3551,
            ],
            reachable: (0.535, 1.0),
        },
    ),
    (
        Level::Thinking2,
        Curve {
            coefficients: [0.57486, -0.01765, -0.58987, 5.25227, -7.27175, 3.25532],
            reachable: (0.0, 0.842),
        },
        Curve {
            coefficients: [
                -59.89653, 377.05024, -945.07843, 1182.03145, -734.96375, 181.68658,
            ],
            reachable: (0.556, 1.0),
        },
    ),
    (
        Level::Thinking3,
        Curve {
            coefficients: [0.59621, -0.00062, -0.71148, 5.53588, -7.6392, 3.44606],
            reachable: (0.0, 0.827),
        },
        Curve {
            coefficients: [
                -72.07122,
                445.84082,
                -1099.57352,
                1353.88793,
                -829.53392,
                202.26164,
            ],
            reachable: (0.58, 1.0),
        },
    ),
    (
        Level::Thinking4,
        Curve {
            coefficients: [0.61691, 0.01462, -0.82288, 5.80651, -8.00641, 3.64333],
            reachable: (0.0, 0.811),
        },
        Curve {
            coefficients: [
                -110.14338,
                674.21488,
                -1645.75941,
                2004.32367,
                -1215.15899,
                293.3183,
            ],
            reachable: (0.6, 1.0),
        },
    ),
    (
        Level::Thinking5,
        Curve {
            coefficients: [0.63702, 0.02826, -0.92498, 6.06465, -8.37246, 3.84651],
            reachable: (0.0, 0.795),
        },
        Curve {
            coefficients: [
                -175.47701,
                1063.54495,
                -2570.70594,
                3098.80776,
                -1860.15527,
                444.76392,
            ],
            reachable: (0.62, 1.0),
        },
    ),
    (
        Level::Thinking6,
        Curve {
            coefficients: [0.65658, 0.04044, -1.01835, 6.30989, -8.73529, 4.05439],
            reachable: (0.0, 0.779),
        },
        Curve {
            coefficients: [
                -183.81712,
                1094.70055,
                -2602.68539,
                3088.71276,
                -1826.91131,
                430.75931,
            ],
            reachable: (0.643, 1.0),
        },
    ),
    (
        Level::Subtle,
        Curve {
            coefficients: [0.56762, -0.02475, -0.5383, 5.12628, -7.10931, 3.17324],
            reachable: (0.0, 0.848),
        },
        Curve {
            coefficients: [
                -232.85459,
                1376.54473,
                -3249.11801,
                3827.91186,
                -2248.29472,
                526.55751,
            ],
            reachable: (0.657, 1.0),
        },
    ),
    (
        Level::Thumb,
        Curve {
            coefficients: [0.60323, 0.00278, -0.73328, 5.57157, -7.68067, 3.46933],
            reachable: (0.0, 0.823),
        },
        Curve {
            coefficients: [
                -82.89897,
                511.01355,
                -1255.98095,
                1540.76821,
                -940.68087,
                228.58523,
            ],
            reachable: (0.586, 1.0),
        },
    ),
    (
        Level::Readable,
        Curve {
            coefficients: [0.66937, 0.04704, -1.06871, 6.43941, -8.9332, 4.17229],
            reachable: (0.0, 0.77),
        },
        Curve {
            coefficients: [
                -1554.52576,
                8733.56817,
                -19604.93507,
                21977.72696,
                -12300.99599,
                2749.81288,
            ],
            reachable: (0.751, 1.0),
        },
    ),
    (
        Level::TextOnPanel,
        Curve {
            coefficients: [0.86713, 0.05232, -0.89428, 4.79014, -5.5432, 1.75023],
            reachable: (0.0, 0.542),
        },
        Curve {
            coefficients: [
                -8570.89457,
                43954.60805,
                -90084.00702,
                92220.6791,
                -47152.15802,
                9632.27113,
            ],
            reachable: (0.867, 1.0),
        },
    ),
    (
        Level::Text,
        Curve {
            coefficients: [0.89242, 0.02311, -0.44862, 2.34417, -0.06084, -2.63844],
            reachable: (0.0, 0.5),
        },
        Curve {
            coefficients: [
                -2004.67048,
                6664.47299,
                -6060.70202,
                -1792.61209,
                5133.82359,
                -1939.85583,
            ],
            reachable: (0.894, 1.0),
        },
    ),
];

/// Relaxation compresses levels stronger than this one toward it before weakening
/// all levels.
fn readable_floor(appearance: Appearance) -> Level {
    match appearance {
        Appearance::Dark => Level::Readable,
        Appearance::Light => Level::Subtle,
    }
}

/// WCAG 2 contrast ratio that body text must reach on the surfaces it is drawn on.
const TEXT_MINIMUM_WCAG_CONTRAST: f64 = 4.5;

const PANELS: [&str; 7] = [
    "userMessageBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
    "selectedBg",
    "searchMatchBg",
    "customMessageBg",
];
const THINKING_TOKENS: [&str; 7] = [
    "thinkingOff",
    "thinkingMinimal",
    "thinkingLow",
    "thinkingMedium",
    "thinkingHigh",
    "thinkingXhigh",
    "thinkingMax",
];
const THINKING_LEVELS: [Level; 7] = [
    Level::Thinking0,
    Level::Thinking1,
    Level::Thinking2,
    Level::Thinking3,
    Level::Thinking4,
    Level::Thinking5,
    Level::Thinking6,
];

const ON_BACKGROUND: &[&str] = &["background"];
const ON_SELECTED_BG: &[&str] = &["background", "selectedBg"];
const ON_TOOL_PANELS: &[&str] = &["toolPendingBg", "toolSuccessBg", "toolErrorBg"];
const ON_BACKGROUND_AND_TOOL_PANELS: &[&str] = &[
    "background",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const ON_BACKGROUND_SELECTED_AND_TOOL_PANELS: &[&str] = &[
    "background",
    "selectedBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const ON_BACKGROUND_SELECTED_CUSTOM_AND_TOOL_PANELS: &[&str] = &[
    "background",
    "selectedBg",
    "customMessageBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const ON_CUSTOM_AND_TOOL_PANELS: &[&str] = &[
    "customMessageBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const ON_BACKGROUND_CUSTOM_SELECTED_AND_TOOL_PANELS: &[&str] = &[
    "background",
    "customMessageBg",
    "selectedBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const ON_BACKGROUND_AND_MESSAGE_PANELS: &[&str] =
    &["background", "userMessageBg", "customMessageBg"];
const ON_BACKGROUND_MESSAGE_AND_TOOL_PANELS: &[&str] = &[
    "background",
    "userMessageBg",
    "customMessageBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const ON_SEARCH_MATCH_BG: &[&str] = &["searchMatchBg"];
const ON_SCROLLBAR_TRACK: &[&str] = &["scrollbarTrack"];

struct Rule {
    token: &'static str,
    surfaces: &'static [&'static str],
    level: Level,
}

fn push_rules(
    rules: &mut Vec<Rule>,
    tokens: &[&'static str],
    surfaces: &'static [&'static str],
    level: Level,
) {
    rules.extend(tokens.iter().map(|token| Rule {
        token,
        surfaces,
        level,
    }));
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let mut rules = Vec::new();
        push_rules(&mut rules, &PANELS, ON_BACKGROUND, Level::Panel);
        rules.push(Rule {
            token: "text",
            surfaces: ON_BACKGROUND,
            level: Level::Text,
        });
        rules.push(Rule {
            token: "text",
            surfaces: ON_SELECTED_BG,
            level: Level::TextOnPanel,
        });
        rules.push(Rule {
            token: "userMessageText",
            surfaces: &["userMessageBg"],
            level: Level::TextOnPanel,
        });
        rules.push(Rule {
            token: "toolTitle",
            surfaces: ON_TOOL_PANELS,
            level: Level::TextOnPanel,
        });
        push_rules(
            &mut rules,
            &["accent", "success", "error", "warning"],
            ON_BACKGROUND_SELECTED_AND_TOOL_PANELS,
            Level::Readable,
        );
        rules.push(Rule {
            token: "muted",
            surfaces: ON_BACKGROUND_SELECTED_CUSTOM_AND_TOOL_PANELS,
            level: Level::Readable,
        });
        rules.push(Rule {
            token: "dim",
            surfaces: ON_BACKGROUND_SELECTED_CUSTOM_AND_TOOL_PANELS,
            level: Level::Subtle,
        });
        rules.push(Rule {
            token: "thinkingText",
            surfaces: ON_BACKGROUND,
            level: Level::Readable,
        });
        rules.push(Rule {
            token: "customMessageText",
            surfaces: ON_CUSTOM_AND_TOOL_PANELS,
            level: Level::Readable,
        });
        rules.push(Rule {
            token: "customMessageLabel",
            surfaces: ON_BACKGROUND_CUSTOM_SELECTED_AND_TOOL_PANELS,
            level: Level::Readable,
        });
        rules.push(Rule {
            token: "toolOutput",
            surfaces: ON_BACKGROUND_AND_TOOL_PANELS,
            level: Level::Readable,
        });
        push_rules(
            &mut rules,
            &[
                "mdHeading",
                "mdLink",
                "mdLinkUrl",
                "mdCode",
                "mdQuote",
                "mdCodeBlockBorder",
                "mdListBullet",
            ],
            ON_BACKGROUND_AND_MESSAGE_PANELS,
            Level::Readable,
        );
        rules.push(Rule {
            token: "mdCodeBlock",
            surfaces: ON_BACKGROUND_MESSAGE_AND_TOOL_PANELS,
            level: Level::Readable,
        });
        push_rules(
            &mut rules,
            &["toolDiffAdded", "toolDiffRemoved", "toolDiffContext"],
            ON_BACKGROUND_AND_TOOL_PANELS,
            Level::Readable,
        );
        push_rules(
            &mut rules,
            &[
                "syntaxComment",
                "syntaxKeyword",
                "syntaxFunction",
                "syntaxVariable",
                "syntaxString",
                "syntaxNumber",
                "syntaxType",
                "syntaxOperator",
                "syntaxPunctuation",
            ],
            ON_BACKGROUND_MESSAGE_AND_TOOL_PANELS,
            Level::Readable,
        );
        rules.push(Rule {
            token: "searchMatchText",
            surfaces: ON_SEARCH_MATCH_BG,
            level: Level::Readable,
        });
        push_rules(
            &mut rules,
            &["bashMode", "border", "borderAccent"],
            ON_BACKGROUND,
            Level::Readable,
        );
        rules.push(Rule {
            token: "borderMuted",
            surfaces: ON_BACKGROUND,
            level: Level::Subtle,
        });
        push_rules(
            &mut rules,
            &["mdQuoteBorder", "mdHr"],
            ON_BACKGROUND_MESSAGE_AND_TOOL_PANELS,
            Level::Readable,
        );
        rules.push(Rule {
            token: "scrollbarTrack",
            surfaces: ON_BACKGROUND,
            level: Level::Track,
        });
        rules.push(Rule {
            token: "scrollbarThumb",
            surfaces: ON_SCROLLBAR_TRACK,
            level: Level::Thumb,
        });
        for (token, level) in THINKING_TOKENS.iter().zip(THINKING_LEVELS) {
            rules.push(Rule {
                token,
                surfaces: ON_BACKGROUND,
                level,
            });
        }
        rules
    })
}

fn level_curve(level: Level, appearance: Appearance) -> &'static Curve {
    let (_, dark, light) = LEVEL_CURVES
        .iter()
        .find(|(name, _, _)| *name == level)
        .expect("every contrast level has a curve");
    match appearance {
        Appearance::Dark => dark,
        Appearance::Light => light,
    }
}

/// Tokens in dependency order: every surface before the tokens drawn on it.
fn solve_order() -> &'static [&'static TokenSpec] {
    static ORDER: OnceLock<Vec<&'static TokenSpec>> = OnceLock::new();
    ORDER.get_or_init(|| {
        fn visit(token: &'static str, order: &mut Vec<&'static TokenSpec>) {
            if order.iter().any(|spec| spec.name == token) {
                return;
            }
            for rule in rules() {
                if rule.token != token {
                    continue;
                }
                for surface in rule.surfaces {
                    if *surface != "background" {
                        visit(surface, order);
                    }
                }
            }
            order.push(token_spec(token));
        }
        let mut order = Vec::new();
        for rule in rules() {
            visit(rule.token, &mut order);
        }
        order
    })
}

// ============================================================================
// Generation
// ============================================================================

/// OKLab lightness of an sRGB color, 0-1.
fn oklab_lightness(color: (u8, u8, u8)) -> f64 {
    oklab::rgb_to_oklab_lightness(color)
}

/// Saturation weight at a lightness: a Gaussian (center 0.5, sigma 0.25), 0 at
/// black and white, 1 in the middle.
fn bell_weight(lightness: f64) -> f64 {
    let gaussian = |value: f64| (-((value - 0.5) * (value - 0.5)) / (2.0 * 0.25 * 0.25)).exp();
    (gaussian(lightness) - gaussian(0.0)) / (1.0 - gaussian(0.0))
}

/// A family's saturation curve relative to its maximum: 1 at mid lightness,
/// `min / max` at black and white.
fn saturation_curve(family: Family, lightness: f64) -> f64 {
    let floor = if family.saturation_max > 0.0 {
        family.saturation_min / family.saturation_max
    } else {
        1.0
    };
    floor + (1.0 - floor) * bell_weight(lightness)
}

/// WCAG 2 relative luminance.
fn relative_luminance((red, green, blue): (u8, u8, u8)) -> f64 {
    let linear = |channel: u8| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue)
}

/// WCAG 2 contrast ratio, 1-21.
fn wcag_contrast(first: (u8, u8, u8), second: (u8, u8, u8)) -> f64 {
    let a = relative_luminance(first);
    let b = relative_luminance(second);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

struct SystemPalette<'a> {
    appearance: Appearance,
    background: (u8, u8, u8),
    background_lightness: f64,
    palette: Option<&'a [(u8, u8, u8); 16]>,
    lighter: bool,
}

impl SystemPalette<'_> {
    fn extreme(&self) -> f64 {
        if self.lighter { 1.0 } else { 0.0 }
    }

    /// White (or black) text on the background: the color a panel must keep
    /// enough contrast against.
    fn extreme_text(&self) -> (u8, u8, u8) {
        if self.lighter {
            (255, 255, 255)
        } else {
            (0, 0, 0)
        }
    }

    /// The target lightness for a level on a surface, or `None` where the level
    /// cannot be reached.
    fn level_target(&self, level: Level, surface_lightness: f64) -> Option<f64> {
        let curve = level_curve(level, self.appearance);
        if surface_lightness < curve.reachable.0 || surface_lightness > curve.reachable.1 {
            return None;
        }
        Some(
            curve
                .coefficients
                .iter()
                .enumerate()
                .map(|(power, coefficient)| coefficient * surface_lightness.powi(power as i32))
                .sum(),
        )
    }

    /// A token's color at an OKLab lightness. With a palette, the palette color's
    /// saturation applies at its own lightness and falls off toward black and
    /// white along the family's curve, never rising above it.
    fn paint(&self, spec: &TokenSpec, oklab_lightness: f64) -> (u8, u8, u8) {
        let lightness = oklab::oklab_to_okhsl_lightness(oklab_lightness);
        let family = spec.family;
        let Some(palette) = self.palette else {
            let saturation = family.saturation_min
                + (family.saturation_max - family.saturation_min) * bell_weight(lightness);
            return oklab::okhsl_to_rgb(family.hue, saturation, lightness);
        };
        let source = palette[spec.palette_slot.unwrap_or(family.slot)];
        self.anchored(source, family, lightness)
    }

    /// A source color's hue at another OKHSL lightness. Its saturation applies at
    /// its own lightness and falls off toward black and white along the family's
    /// saturation curve, never rising above it. Chroma is also capped at the
    /// source's, so pastel palettes stay pastel.
    fn anchored(&self, source: (u8, u8, u8), family: Family, lightness: f64) -> (u8, u8, u8) {
        let (red, green, blue) = source;
        let channels = oklab::rgb_to_okhsl((red, green, blue));
        let source_chroma = oklab::rgb_to_oklch_lightness_and_chroma((red, green, blue)).1;
        let anchor = saturation_curve(family, channels.l);
        let falloff = if anchor > 0.0 {
            (saturation_curve(family, lightness) / anchor).min(1.0)
        } else {
            1.0
        };
        let saturation = channels.s * falloff;
        let color = oklab::okhsl_to_rgb(channels.h, saturation, lightness);
        let cap = source_chroma * falloff;
        let (converted_lightness, converted_chroma) =
            oklab::rgb_to_oklch_lightness_and_chroma(color);
        if converted_chroma <= cap {
            color
        } else {
            oklab::oklch_to_rgb(converted_lightness, cap, channels.h)
        }
    }

    /// The lightness a rule needs on a surface, relaxed by `t`: from 0 to 1,
    /// levels stronger than the readable floor move toward it; from 1 to 2, all
    /// levels move toward the surface itself.
    fn target(&self, level: Level, surface_lightness: f64, t: f64) -> Option<f64> {
        let reached = self.level_target(level, surface_lightness);
        if reached.is_none() && t == 0.0 {
            return None;
        }
        let distance = reached.unwrap_or_else(|| self.extreme()) - surface_lightness;
        let floor = self
            .level_target(readable_floor(self.appearance), surface_lightness)
            .unwrap_or_else(|| self.extreme())
            - surface_lightness;
        let compressed = if distance.abs() > floor.abs() {
            distance - (distance - floor) * t.min(1.0)
        } else {
            distance
        };
        Some(surface_lightness + compressed * (1.0 - (t - 1.0).max(0.0)))
    }

    fn readable(&self, color: (u8, u8, u8)) -> bool {
        wcag_contrast(self.extreme_text(), color) >= TEXT_MINIMUM_WCAG_CONTRAST
    }

    /// Keep a panel light enough (or dark enough) that white (or black) text
    /// still reaches the body text minimum on it.
    fn limit_panel(&self, spec: &TokenSpec, lightness: f64) -> (u8, u8, u8) {
        let color = self.paint(spec, lightness);
        if self.readable(color) {
            return color;
        }
        let (mut low, mut high) = (self.background_lightness, lightness);
        for _ in 0..20 {
            let middle = (low + high) / 2.0;
            if self.readable(self.paint(spec, middle)) {
                low = middle;
            } else {
                high = middle;
            }
        }
        self.paint(spec, low)
    }

    fn solve(&self, t: f64) -> Option<BTreeMap<&'static str, (u8, u8, u8)>> {
        let mut colors = BTreeMap::new();
        colors.insert("background", self.background);
        for spec in solve_order() {
            let mut targets = Vec::new();
            for rule in rules() {
                if rule.token != spec.name {
                    continue;
                }
                for surface in rule.surfaces {
                    let surface_color = colors.get(surface).copied().unwrap_or(self.background);
                    let surface_lightness = oklab_lightness(surface_color);
                    let value = self.target(rule.level, surface_lightness, t)?;
                    if !(0.0..=1.0).contains(&value) {
                        return None;
                    }
                    targets.push(value);
                }
            }
            let lightness = if self.lighter {
                targets.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            } else {
                targets.iter().copied().fold(f64::INFINITY, f64::min)
            };
            let color = if PANELS.contains(&spec.name) {
                self.limit_panel(spec, lightness)
            } else {
                self.paint(spec, lightness)
            };
            colors.insert(spec.name, color);
        }
        Some(colors)
    }
}

/// Generate the system theme from the terminal's reported colors. Without a
/// background the token colors stay ANSI palette indices, which the terminal
/// renders with its own theme.
fn system_theme_from_colors(
    appearance: Appearance,
    background: Option<(u8, u8, u8)>,
    palette: Option<&[(u8, u8, u8); 16]>,
) -> Theme {
    let Some(background) = background else {
        return indexed_system_theme(appearance);
    };
    let system = SystemPalette {
        appearance,
        background,
        background_lightness: oklab_lightness(background),
        palette,
        lighter: appearance == Appearance::Dark,
    };
    let mut colors = system.solve(0.0);
    if colors.is_none() {
        // Mid-gray backgrounds cannot fit every level: relax as little as possible.
        // Full relaxation always fits.
        let (mut low, mut high) = (0.0, 2.0);
        let mut relaxed = system.solve(high);
        for _ in 0..20 {
            let middle = (low + high) / 2.0;
            match system.solve(middle) {
                Some(attempt) => {
                    high = middle;
                    relaxed = Some(attempt);
                }
                None => low = middle,
            }
        }
        colors = relaxed;
    }
    let colors = colors.unwrap_or_default();
    let colors = TOKEN_SPECS
        .iter()
        .map(|spec| {
            let color = colors
                .get(spec.name)
                .copied()
                .map_or(TerminalColor::Default, |(red, green, blue)| {
                    TerminalColor::Rgb(red, green, blue)
                });
            (spec.name.to_owned(), color)
        })
        .collect();
    Theme {
        name: SYSTEM_THEME_NAME.to_owned(),
        appearance,
        colors,
        source_path: None,
        source_modified: None,
    }
}

/// The system theme from the terminal's reported palette. Without a palette the
/// tokens keep their fixed ANSI palette indices.
// The seam the terminal query layer will call; `Theme` and `Appearance` stay
// module-private until that layer lands.
#[allow(private_interfaces)]
pub(crate) fn system_theme_with_palette(
    appearance: Appearance,
    palette: Option<&TerminalPalette>,
) -> Theme {
    match palette {
        Some(palette) => system_theme_from_colors(
            appearance,
            Some(palette.background),
            palette.colors.as_ref(),
        ),
        None => system_theme_from_colors(appearance, None, None),
    }
}

/// Fixed ANSI palette indices for terminals that reported no colors: the terminal
/// renders them with its own theme, so they fit any background.
fn indexed_system_theme(appearance: Appearance) -> Theme {
    let mut colors = BTreeMap::new();
    for token in REQUIRED_TOKENS.iter().chain(OPTIONAL_TOKENS.iter()) {
        colors.insert((*token).to_owned(), TerminalColor::Default);
    }
    // pi's `indexedColors`: a panel must not be pinned to an ANSI index, because the terminal
    // would paint it with a color that fights its own theme. Panels stay on the terminal
    // background; body text on its foreground; colored tokens take the family's ANSI slot.
    for spec in TOKEN_SPECS {
        if PANELS.contains(&spec.name) {
            continue;
        }
        let index = match spec.name {
            "text" | "userMessageText" | "customMessageText" | "toolTitle" | "searchMatchText"
            | "scrollbarThumb" => None,
            "muted" | "dim" | "thinkingText" | "toolOutput" | "borderMuted" | "syntaxComment"
            | "syntaxOperator" | "syntaxPunctuation" | "mdLinkUrl" | "mdQuote"
            | "mdQuoteBorder" | "mdHr" | "mdCodeBlockBorder" | "toolDiffContext"
            | "scrollbarTrack" | "thinkingOff" => Some(8),
            _ => Some(spec.palette_slot.unwrap_or(spec.family.slot)),
        };
        if let Some(index) = index {
            colors.insert(
                spec.name.to_owned(),
                TerminalColor::Indexed(u8::try_from(index).unwrap_or(8)),
            );
        }
    }
    Theme {
        name: SYSTEM_THEME_NAME.to_owned(),
        appearance,
        colors,
        source_path: None,
        source_modified: None,
    }
}

fn resolve_setting(
    setting: &str,
    themes: &BTreeMap<String, Theme>,
    appearance: Appearance,
) -> Result<Theme> {
    if setting == AUTOMATIC_THEME_SETTING {
        let name = appearance.as_str();
        return themes
            .get(name)
            .cloned()
            .with_context(|| format!("automatic theme pair is missing its {name} theme"));
    }
    if let Some((light, dark)) = parse_theme_pair(setting) {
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
    fn every_color_token_has_its_own_palette_slot() {
        for (slot, token) in color_tokens().enumerate() {
            assert_eq!(token_slot(token), Some(slot), "{token} sits at slot {slot}");
        }
        assert_eq!(color_tokens().count(), PALETTE_TOKENS);
        assert_eq!(token_slot("notAToken"), None);
    }

    #[test]
    fn the_palette_snapshot_resolves_what_the_manager_holds() {
        let _ = initialize(Some("dark"));
        for token in color_tokens().chain(["notAToken"]) {
            assert_eq!(
                color(token),
                active_color(token).cell_color(),
                "{token} resolves to the active theme's colour"
            );
        }
        // Restoring the active setting re-resolves the same theme, so the colours stay put while
        // the generation still tells a cache of rendered rows to drop them.
        let before = generation();
        restore_active_setting().expect("the active setting resolves");
        assert!(
            generation() > before,
            "a palette change moves the generation"
        );
        assert_eq!(color("accent"), active_color("accent").cell_color());
    }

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
    fn appearance_follows_the_background_contrast_direction_from_pi() {
        assert_eq!(
            Appearance::from_background((0x1e, 0x1e, 0x2e)),
            Appearance::Dark
        );
        assert_eq!(
            Appearance::from_background((0xef, 0xf1, 0xf5)),
            Appearance::Light
        );
        // The crossover is where white and black text have equal WCAG contrast.
        assert_eq!(
            Appearance::from_background((0x75, 0x75, 0x75)),
            Appearance::Dark
        );
        assert_eq!(
            Appearance::from_background((0x76, 0x76, 0x76)),
            Appearance::Light
        );
    }

    #[test]
    fn automatic_and_paired_settings_use_the_detected_appearance() {
        let mut themes = BTreeMap::new();
        for (document, label) in [
            (include_str!("../themes/dark.json"), "dark test theme"),
            (include_str!("../themes/light.json"), "light test theme"),
        ] {
            let theme = parse_theme(document, label, None).unwrap();
            themes.insert(theme.name.clone(), theme);
        }

        assert_eq!(
            resolve_setting(AUTOMATIC_THEME_SETTING, &themes, Appearance::Light)
                .unwrap()
                .name,
            "light"
        );
        assert_eq!(
            resolve_setting("light/dark", &themes, Appearance::Dark)
                .unwrap()
                .name,
            "dark"
        );
        assert_eq!(
            resolve_setting("light/dark", &themes, Appearance::Light)
                .unwrap()
                .name,
            "light"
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
    fn system_theme_generates_from_a_background_without_a_palette() {
        let theme = system_theme_from_colors(Appearance::Dark, Some((0x1e, 0x1e, 0x2e)), None);
        assert!(
            matches!(
                theme.colors.get("userMessageBg"),
                Some(TerminalColor::Rgb(..))
            ),
            "a background alone is enough to generate the panel colors"
        );
        assert_ne!(
            theme.colors.get("userMessageBg"),
            Some(&TerminalColor::Indexed(4)),
            "the panel is not pinned to ANSI blue"
        );
    }

    #[test]
    fn indexed_system_theme_keeps_panels_on_the_terminal_default() {
        let theme = indexed_system_theme(Appearance::Dark);
        for token in PANELS {
            assert_eq!(
                theme.colors.get(token),
                Some(&TerminalColor::Default),
                "{token} must use the terminal background, not a fixed ANSI index"
            );
        }
        assert_eq!(
            theme.colors.get("accent"),
            Some(&TerminalColor::Indexed(5)),
            "accent keeps pi's violet palette slot"
        );
    }

    fn catppuccin_mocha_palette() -> TerminalPalette {
        TerminalPalette {
            background: (0x1e, 0x1e, 0x2e),
            colors: Some([
                (0x45, 0x47, 0x5a),
                (0xf3, 0x8b, 0xa8),
                (0xa6, 0xe3, 0xa1),
                (0xf9, 0xe2, 0xaf),
                (0x89, 0xb4, 0xfa),
                (0xcb, 0xa6, 0xf7),
                (0x94, 0xe2, 0xd5),
                (0xba, 0xc2, 0xde),
                (0x58, 0x5b, 0x70),
                (0xf3, 0x8b, 0xa8),
                (0xa6, 0xe3, 0xa1),
                (0xf9, 0xe2, 0xaf),
                (0x89, 0xb4, 0xfa),
                (0xcb, 0xa6, 0xf7),
                (0x94, 0xe2, 0xd5),
                (0xa6, 0xad, 0xc8),
            ]),
        }
    }

    fn catppuccin_latte_palette() -> TerminalPalette {
        TerminalPalette {
            background: (0xef, 0xf1, 0xf5),
            colors: Some([
                (0x5c, 0x5f, 0x77),
                (0xd2, 0x0f, 0x39),
                (0x40, 0xa0, 0x2b),
                (0xdf, 0x8e, 0x1d),
                (0x1e, 0x66, 0xf5),
                (0x88, 0x39, 0xef),
                (0x17, 0x92, 0x99),
                (0xac, 0xb0, 0xbe),
                (0x6c, 0x6f, 0x85),
                (0xd2, 0x0f, 0x39),
                (0x40, 0xa0, 0x2b),
                (0xdf, 0x8e, 0x1d),
                (0x1e, 0x66, 0xf5),
                (0x88, 0x39, 0xef),
                (0x17, 0x92, 0x99),
                (0xbc, 0xc0, 0xcc),
            ]),
        }
    }

    fn rgb_token(theme: &Theme, token: &str) -> (u8, u8, u8) {
        match theme.colors.get(token) {
            Some(TerminalColor::Rgb(red, green, blue)) => (*red, *green, *blue),
            other => panic!("token {token:?} should be generated as RGB, got {other:?}"),
        }
    }

    fn assert_all_tokens(theme: &Theme, expected: &[(&str, (u8, u8, u8)); 56]) {
        assert_eq!(theme.colors.len(), 56);
        for (token, color) in expected {
            assert_eq!(rgb_token(theme, token), *color, "token {token:?}");
        }
    }

    // Reference colors from pi 1.5.2's generateSystemThemeColors, run with node
    // against the Catppuccin Mocha/Latte backgrounds and ANSI 0-15 palettes, with
    // no foreground report.
    const MOCHA_PALETTE_TOKENS: [(&str, (u8, u8, u8)); 56] = [
        ("selectedBg", (0x15, 0x30, 0x5d)),
        ("searchMatchBg", (0x3e, 0x30, 0x0b)),
        ("userMessageBg", (0x15, 0x30, 0x5d)),
        ("customMessageBg", (0x3f, 0x1f, 0x5e)),
        ("toolPendingBg", (0x30, 0x31, 0x3a)),
        ("toolSuccessBg", (0x20, 0x39, 0x1e)),
        ("toolErrorBg", (0x51, 0x1f, 0x2e)),
        ("text", (0xde, 0xde, 0xe3)),
        ("userMessageText", (0xdb, 0xdc, 0xe1)),
        ("customMessageText", (0x9c, 0x9f, 0xb3)),
        ("toolTitle", (0xdc, 0xdc, 0xe1)),
        ("syntaxOperator", (0x9c, 0x9f, 0xb3)),
        ("syntaxPunctuation", (0x9c, 0x9f, 0xb3)),
        ("muted", (0x9c, 0x9f, 0xb3)),
        ("dim", (0x7e, 0x81, 0x97)),
        ("thinkingText", (0x94, 0x97, 0xad)),
        ("toolOutput", (0x9c, 0x9f, 0xb3)),
        ("mdLinkUrl", (0x9b, 0x9f, 0xb3)),
        ("mdQuote", (0x9b, 0x9f, 0xb3)),
        ("mdQuoteBorder", (0x9c, 0x9f, 0xb3)),
        ("mdHr", (0x9c, 0x9f, 0xb3)),
        ("mdCodeBlockBorder", (0x9b, 0x9f, 0xb3)),
        ("toolDiffContext", (0x9c, 0x9f, 0xb3)),
        ("syntaxComment", (0x9c, 0x9f, 0xb3)),
        ("scrollbarTrack", (0x46, 0x48, 0x57)),
        ("scrollbarThumb", (0x95, 0x98, 0xae)),
        ("searchMatchText", (0x9b, 0x9f, 0xb3)),
        ("borderMuted", (0x76, 0x79, 0x8f)),
        ("accent", (0xb1, 0x8c, 0xdb)),
        ("borderAccent", (0xaa, 0x86, 0xd4)),
        ("customMessageLabel", (0xb1, 0x8c, 0xdb)),
        ("mdCode", (0xb1, 0x8c, 0xdb)),
        ("mdListBullet", (0xb1, 0x8c, 0xdb)),
        ("syntaxType", (0xb1, 0x8c, 0xdb)),
        ("border", (0x70, 0x9a, 0xde)),
        ("mdLink", (0x77, 0xa1, 0xe6)),
        ("syntaxKeyword", (0x77, 0xa1, 0xe6)),
        ("syntaxVariable", (0x64, 0xb1, 0xa5)),
        ("success", (0x77, 0xb2, 0x72)),
        ("mdCodeBlock", (0x77, 0xb2, 0x72)),
        ("toolDiffAdded", (0x77, 0xb2, 0x72)),
        ("bashMode", (0x70, 0xaa, 0x6b)),
        ("syntaxNumber", (0xb1, 0x8c, 0xdb)),
        ("error", (0xe1, 0x7b, 0x98)),
        ("toolDiffRemoved", (0xe1, 0x7b, 0x98)),
        ("warning", (0xb3, 0x9d, 0x6d)),
        ("mdHeading", (0xb3, 0x9d, 0x6d)),
        ("syntaxFunction", (0xb3, 0x9d, 0x6d)),
        ("syntaxString", (0x77, 0xb2, 0x72)),
        ("thinkingOff", (0x6b, 0x6e, 0x84)),
        ("thinkingMinimal", (0x4e, 0x76, 0xb7)),
        ("thinkingLow", (0x54, 0x7d, 0xbf)),
        ("thinkingMedium", (0x48, 0x92, 0x87)),
        ("thinkingHigh", (0x9a, 0x76, 0xc3)),
        ("thinkingXhigh", (0xa0, 0x7c, 0xc9)),
        ("thinkingMax", (0xd5, 0x70, 0x8d)),
    ];

    const LATTE_PALETTE_TOKENS: [(&str, (u8, u8, u8)); 56] = [
        ("selectedBg", (0xd9, 0xe0, 0xed)),
        ("searchMatchBg", (0xec, 0xdd, 0xce)),
        ("userMessageBg", (0xd9, 0xe0, 0xed)),
        ("customMessageBg", (0xe1, 0xdd, 0xf0)),
        ("toolPendingBg", (0xdf, 0xdf, 0xe3)),
        ("toolSuccessBg", (0xd7, 0xe5, 0xd4)),
        ("toolErrorBg", (0xec, 0xdc, 0xdb)),
        ("text", (0x32, 0x33, 0x3b)),
        ("userMessageText", (0x32, 0x33, 0x3b)),
        ("customMessageText", (0x62, 0x65, 0x7a)),
        ("toolTitle", (0x32, 0x33, 0x3b)),
        ("syntaxOperator", (0x62, 0x65, 0x7a)),
        ("syntaxPunctuation", (0x62, 0x65, 0x7a)),
        ("muted", (0x62, 0x65, 0x7a)),
        ("dim", (0x83, 0x86, 0x9c)),
        ("thinkingText", (0x78, 0x7b, 0x92)),
        ("toolOutput", (0x62, 0x65, 0x7a)),
        ("mdLinkUrl", (0x63, 0x65, 0x7a)),
        ("mdQuote", (0x63, 0x65, 0x7a)),
        ("mdQuoteBorder", (0x62, 0x65, 0x7a)),
        ("mdHr", (0x62, 0x65, 0x7a)),
        ("mdCodeBlockBorder", (0x63, 0x65, 0x7a)),
        ("toolDiffContext", (0x62, 0x65, 0x7a)),
        ("syntaxComment", (0x62, 0x65, 0x7a)),
        ("scrollbarTrack", (0xdb, 0xdc, 0xe0)),
        ("scrollbarThumb", (0x94, 0x97, 0xaa)),
        ("searchMatchText", (0x63, 0x65, 0x7a)),
        ("borderMuted", (0x97, 0x9a, 0xad)),
        ("accent", (0x7b, 0x2e, 0xda)),
        ("borderAccent", (0x90, 0x4c, 0xf4)),
        ("customMessageLabel", (0x7b, 0x2e, 0xda)),
        ("mdCode", (0x7b, 0x2f, 0xdb)),
        ("mdListBullet", (0x7b, 0x2f, 0xdb)),
        ("syntaxType", (0x7b, 0x2e, 0xda)),
        ("border", (0x2f, 0x72, 0xf8)),
        ("mdLink", (0x1b, 0x5b, 0xd9)),
        ("syntaxKeyword", (0x1b, 0x5b, 0xd9)),
        ("syntaxVariable", (0x14, 0x75, 0x7a)),
        ("success", (0x30, 0x7a, 0x20)),
        ("mdCodeBlock", (0x30, 0x7a, 0x20)),
        ("toolDiffAdded", (0x30, 0x7a, 0x20)),
        ("bashMode", (0x3b, 0x93, 0x28)),
        ("syntaxNumber", (0x7a, 0x30, 0xd9)),
        ("error", (0xbd, 0x17, 0x35)),
        ("toolDiffRemoved", (0xbd, 0x17, 0x35)),
        ("warning", (0x8f, 0x59, 0x0a)),
        ("mdHeading", (0x8f, 0x59, 0x0a)),
        ("syntaxFunction", (0x8f, 0x59, 0x0a)),
        ("syntaxString", (0x30, 0x7a, 0x20)),
        ("thinkingOff", (0xbe, 0xc0, 0xca)),
        ("thinkingMinimal", (0x9f, 0xbc, 0xf0)),
        ("thinkingLow", (0x95, 0xb6, 0xf2)),
        ("thinkingMedium", (0x6d, 0xc0, 0xc5)),
        ("thinkingHigh", (0xb4, 0x97, 0xf5)),
        ("thinkingXhigh", (0xaf, 0x8e, 0xf7)),
        ("thinkingMax", (0xfd, 0x65, 0x6e)),
    ];

    const MOCHA_BACKGROUND_ONLY_TOKENS: [(&str, (u8, u8, u8)); 56] = [
        ("selectedBg", (0x20, 0x35, 0x40)),
        ("searchMatchBg", (0x45, 0x2b, 0x1b)),
        ("userMessageBg", (0x20, 0x35, 0x40)),
        ("customMessageBg", (0x34, 0x2c, 0x4a)),
        ("toolPendingBg", (0x2f, 0x32, 0x34)),
        ("toolSuccessBg", (0x21, 0x38, 0x2b)),
        ("toolErrorBg", (0x4c, 0x25, 0x25)),
        ("text", (0xdd, 0xdf, 0xe0)),
        ("userMessageText", (0xdb, 0xdd, 0xde)),
        ("customMessageText", (0x99, 0xa2, 0xa6)),
        ("toolTitle", (0xdb, 0xdd, 0xde)),
        ("syntaxOperator", (0x99, 0xa2, 0xa6)),
        ("syntaxPunctuation", (0x99, 0xa2, 0xa6)),
        ("muted", (0x99, 0xa2, 0xa6)),
        ("dim", (0x7a, 0x84, 0x8a)),
        ("thinkingText", (0x91, 0x9b, 0xa0)),
        ("toolOutput", (0x99, 0xa2, 0xa6)),
        ("mdLinkUrl", (0x99, 0xa1, 0xa6)),
        ("mdQuote", (0x99, 0xa1, 0xa6)),
        ("mdQuoteBorder", (0x99, 0xa2, 0xa6)),
        ("mdHr", (0x99, 0xa2, 0xa6)),
        ("mdCodeBlockBorder", (0x99, 0xa1, 0xa6)),
        ("toolDiffContext", (0x99, 0xa2, 0xa6)),
        ("syntaxComment", (0x99, 0xa2, 0xa6)),
        ("scrollbarTrack", (0x44, 0x4a, 0x4d)),
        ("scrollbarThumb", (0x92, 0x9b, 0xa0)),
        ("searchMatchText", (0x99, 0xa1, 0xa6)),
        ("borderMuted", (0x72, 0x7c, 0x82)),
        ("accent", (0xa4, 0x94, 0xd6)),
        ("borderAccent", (0x9e, 0x8b, 0xd4)),
        ("customMessageLabel", (0xa4, 0x94, 0xd6)),
        ("mdCode", (0xa4, 0x94, 0xd6)),
        ("mdListBullet", (0xa4, 0x94, 0xd6)),
        ("syntaxType", (0xa4, 0x94, 0xd6)),
        ("border", (0x58, 0xa3, 0xc8)),
        ("mdLink", (0x63, 0xaa, 0xcd)),
        ("syntaxKeyword", (0x63, 0xaa, 0xcd)),
        ("syntaxVariable", (0x56, 0xb0, 0xb7)),
        ("success", (0x62, 0xb4, 0x88)),
        ("mdCodeBlock", (0x62, 0xb4, 0x88)),
        ("toolDiffAdded", (0x62, 0xb4, 0x88)),
        ("bashMode", (0x57, 0xad, 0x80)),
        ("syntaxNumber", (0x62, 0xb4, 0x88)),
        ("error", (0xeb, 0x78, 0x7b)),
        ("toolDiffRemoved", (0xeb, 0x78, 0x7b)),
        ("warning", (0xca, 0x96, 0x1d)),
        ("mdHeading", (0xca, 0x96, 0x1d)),
        ("syntaxFunction", (0xca, 0x96, 0x1d)),
        ("syntaxString", (0xdd, 0x88, 0x52)),
        ("thinkingOff", (0x68, 0x71, 0x77)),
        ("thinkingMinimal", (0x63, 0x7a, 0x87)),
        ("thinkingLow", (0x50, 0x84, 0x9f)),
        ("thinkingMedium", (0x5d, 0x81, 0xc9)),
        ("thinkingHigh", (0x92, 0x70, 0xe3)),
        ("thinkingXhigh", (0xdc, 0x4b, 0xbd)),
        ("thinkingMax", (0xfe, 0x48, 0x5b)),
    ];

    const LATTE_BACKGROUND_ONLY_TOKENS: [(&str, (u8, u8, u8)); 56] = [
        ("selectedBg", (0xd7, 0xe2, 0xe8)),
        ("searchMatchBg", (0xea, 0xdd, 0xd5)),
        ("userMessageBg", (0xd7, 0xe2, 0xe8)),
        ("customMessageBg", (0xe0, 0xde, 0xeb)),
        ("toolPendingBg", (0xde, 0xe0, 0xe1)),
        ("toolSuccessBg", (0xd6, 0xe4, 0xdb)),
        ("toolErrorBg", (0xeb, 0xdc, 0xdb)),
        ("text", (0x31, 0x35, 0x37)),
        ("userMessageText", (0x31, 0x35, 0x37)),
        ("customMessageText", (0x60, 0x69, 0x6d)),
        ("toolTitle", (0x31, 0x35, 0x36)),
        ("syntaxOperator", (0x60, 0x69, 0x6d)),
        ("syntaxPunctuation", (0x60, 0x69, 0x6d)),
        ("muted", (0x60, 0x69, 0x6d)),
        ("dim", (0x80, 0x8a, 0x8f)),
        ("thinkingText", (0x75, 0x7f, 0x84)),
        ("toolOutput", (0x60, 0x69, 0x6d)),
        ("mdLinkUrl", (0x60, 0x69, 0x6e)),
        ("mdQuote", (0x60, 0x69, 0x6e)),
        ("mdQuoteBorder", (0x60, 0x69, 0x6d)),
        ("mdHr", (0x60, 0x69, 0x6d)),
        ("mdCodeBlockBorder", (0x60, 0x69, 0x6e)),
        ("toolDiffContext", (0x60, 0x69, 0x6d)),
        ("syntaxComment", (0x60, 0x69, 0x6d)),
        ("scrollbarTrack", (0xdb, 0xdd, 0xde)),
        ("scrollbarThumb", (0x91, 0x9a, 0x9f)),
        ("searchMatchText", (0x60, 0x69, 0x6e)),
        ("borderMuted", (0x94, 0x9d, 0xa2)),
        ("accent", (0x6e, 0x54, 0xab)),
        ("borderAccent", (0x84, 0x69, 0xc5)),
        ("customMessageLabel", (0x6e, 0x54, 0xab)),
        ("mdCode", (0x6e, 0x54, 0xab)),
        ("mdListBullet", (0x6e, 0x54, 0xab)),
        ("syntaxType", (0x6e, 0x54, 0xab)),
        ("border", (0x37, 0x86, 0xab)),
        ("mdLink", (0x2d, 0x6f, 0x8e)),
        ("syntaxKeyword", (0x2d, 0x6f, 0x8e)),
        ("syntaxVariable", (0x27, 0x73, 0x79)),
        ("success", (0x31, 0x77, 0x53)),
        ("mdCodeBlock", (0x31, 0x77, 0x53)),
        ("toolDiffAdded", (0x31, 0x77, 0x53)),
        ("bashMode", (0x3b, 0x90, 0x65)),
        ("syntaxNumber", (0x31, 0x77, 0x53)),
        ("error", (0xb8, 0x25, 0x39)),
        ("toolDiffRemoved", (0xb8, 0x25, 0x39)),
        ("warning", (0x84, 0x60, 0x02)),
        ("mdHeading", (0x85, 0x60, 0x02)),
        ("syntaxFunction", (0x84, 0x60, 0x02)),
        ("syntaxString", (0x9b, 0x50, 0x17)),
        ("thinkingOff", (0xbc, 0xc1, 0xc4)),
        ("thinkingMinimal", (0xaf, 0xbe, 0xc6)),
        ("thinkingLow", (0x95, 0xbc, 0xd1)),
        ("thinkingMedium", (0x99, 0xb0, 0xde)),
        ("thinkingHigh", (0xaf, 0x9c, 0xe8)),
        ("thinkingXhigh", (0xe4, 0x78, 0xc9)),
        ("thinkingMax", (0xfe, 0x64, 0x6d)),
    ];

    #[test]
    fn system_theme_with_dark_palette_matches_pi_for_every_token() {
        let theme = system_theme_with_palette(Appearance::Dark, Some(&catppuccin_mocha_palette()));
        assert_all_tokens(&theme, &MOCHA_PALETTE_TOKENS);
    }

    #[test]
    fn system_theme_with_light_palette_matches_pi_for_every_token() {
        let theme = system_theme_with_palette(Appearance::Light, Some(&catppuccin_latte_palette()));
        assert_all_tokens(&theme, &LATTE_PALETTE_TOKENS);
    }

    #[test]
    fn system_theme_from_dark_background_only_matches_pi_for_every_token() {
        let theme = system_theme_from_colors(Appearance::Dark, Some((0x1e, 0x1e, 0x2e)), None);
        assert_all_tokens(&theme, &MOCHA_BACKGROUND_ONLY_TOKENS);
    }

    #[test]
    fn system_theme_from_light_background_only_matches_pi_for_every_token() {
        let theme = system_theme_from_colors(Appearance::Light, Some((0xef, 0xf1, 0xf5)), None);
        assert_all_tokens(&theme, &LATTE_BACKGROUND_ONLY_TOKENS);
    }

    #[test]
    fn system_theme_without_palette_keeps_panels_on_the_terminal_default() {
        let theme = system_theme_with_palette(Appearance::Dark, None);
        assert_eq!(theme.colors.len(), 56);
        assert_eq!(
            theme.colors.get("userMessageBg"),
            Some(&TerminalColor::Default),
            "pi leaves the user band on the terminal background"
        );
        assert_eq!(theme.colors.get("accent"), Some(&TerminalColor::Indexed(5)));
        assert_eq!(theme.colors.get("border"), Some(&TerminalColor::Indexed(4)));
        assert_eq!(
            theme.colors.get("success"),
            Some(&TerminalColor::Indexed(2))
        );
        assert_eq!(theme.colors.get("error"), Some(&TerminalColor::Indexed(1)));
        assert_eq!(
            theme.colors.get("thinkingMax"),
            Some(&TerminalColor::Indexed(1))
        );
        assert_eq!(theme.colors.get("text"), Some(&TerminalColor::Default));
        assert_eq!(
            theme.colors.get("scrollbarThumb"),
            Some(&TerminalColor::Default)
        );
        assert_eq!(
            system_theme_with_palette(Appearance::Dark, None).colors,
            theme.colors
        );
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
