//! Pi-compatible key bindings for the Vanora TUI.
//!
//! Action ids use Pi's names for actions shared with Pi and a `vanora.` prefix
//! for frontend-specific actions. User overrides live in
//! `~/.vanora/keybindings.json` (or the path passed with `--keybindings`) and
//! use Pi's shape: an object mapping action id to a key string or key array.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

pub(crate) const MODEL_CYCLE_FORWARD: &str = "app.model.cycleForward";
pub(crate) const MODEL_CYCLE_BACKWARD: &str = "app.model.cycleBackward";
pub(crate) const MODEL_SELECT: &str = "app.model.select";
pub(crate) const TOOLS_EXPAND: &str = "app.tools.expand";
pub(crate) const THINKING_TOGGLE: &str = "app.thinking.toggle";
pub(crate) const THINKING_CYCLE: &str = "app.thinking.cycle";
pub(crate) const THINKING_SAVE: &str = "app.thinking.save";
pub(crate) const MESSAGE_COPY: &str = "app.message.copy";
pub(crate) const MESSAGE_FOLLOW_UP: &str = "app.message.followUp";
pub(crate) const MESSAGE_DEQUEUE: &str = "app.message.dequeue";
pub(crate) const CLIPBOARD_PASTE_IMAGE: &str = "app.clipboard.pasteImage";
pub(crate) const EDITOR_EXTERNAL: &str = "app.editor.external";
pub(crate) const SUSPEND: &str = "app.suspend";
pub(crate) const TAB_NEW: &str = "vanora.tab.new";
pub(crate) const TAB_CLOSE: &str = "vanora.tab.close";
pub(crate) const TAB_NEXT: &str = "vanora.tab.next";
pub(crate) const TAB_PREVIOUS: &str = "vanora.tab.previous";
pub(crate) const PROGRESS_TOGGLE: &str = "vanora.progress.toggle";
pub(crate) const ACCESS_TOGGLE: &str = "vanora.access.toggle";

#[derive(Clone, Debug)]
pub(crate) struct KeyBindingDefinition {
    pub action: &'static str,
    pub default_keys: Vec<&'static str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeybindingPlatform {
    Standard,
    Windows,
}

/// Pi uses Windows Terminal-style keybindings on Windows and inside WSL.
pub(crate) fn use_windows_keybindings() -> bool {
    cfg!(windows) || is_wsl()
}

pub(crate) fn keybinding_platform() -> KeybindingPlatform {
    if use_windows_keybindings() {
        KeybindingPlatform::Windows
    } else {
        KeybindingPlatform::Standard
    }
}

fn is_wsl() -> bool {
    wsl_from_environment(
        env::var_os("WSL_DISTRO_NAME").as_deref(),
        env::var_os("WSL_INTEROP").as_deref(),
        fs::read_to_string("/proc/version").ok().as_deref(),
    )
}

fn wsl_from_environment(
    distro_name: Option<&OsStr>,
    interop: Option<&OsStr>,
    proc_version: Option<&str>,
) -> bool {
    distro_name.is_some()
        || interop.is_some()
        || proc_version.is_some_and(|version| version.to_ascii_lowercase().contains("microsoft"))
}

/// Ctrl+Enter is delivered as a distinct key in Windows Terminal; on other
/// terminals it is indistinguishable from Enter. Pi treats it as a newline.
pub(crate) fn ctrl_enter_inserts_newline() -> bool {
    ctrl_enter_newline(
        use_windows_keybindings(),
        env::var_os("WT_SESSION").is_some(),
    )
}

fn ctrl_enter_newline(windows_keybindings: bool, windows_terminal: bool) -> bool {
    windows_keybindings && windows_terminal
}

pub(crate) fn definitions() -> Vec<KeyBindingDefinition> {
    definitions_for(keybinding_platform())
}

pub(crate) fn definitions_for(platform: KeybindingPlatform) -> Vec<KeyBindingDefinition> {
    let windows = platform == KeybindingPlatform::Windows;
    let backward_model = if windows {
        vec!["alt+p"]
    } else {
        vec!["shift+ctrl+p"]
    };
    let follow_up = if windows {
        vec!["ctrl+q"]
    } else {
        vec!["alt+enter"]
    };
    let dequeue = if windows {
        vec!["alt+q"]
    } else {
        vec!["alt+up"]
    };
    let paste = if windows {
        vec!["alt+v", "ctrl+v"]
    } else {
        vec!["ctrl+v"]
    };
    // Windows terminals reserve Ctrl+Z for undo, so Pi does not bind suspend.
    let suspend = if windows { Vec::new() } else { vec!["ctrl+z"] };
    vec![
        KeyBindingDefinition {
            action: MODEL_CYCLE_FORWARD,
            default_keys: vec!["ctrl+p"],
        },
        KeyBindingDefinition {
            action: MODEL_CYCLE_BACKWARD,
            default_keys: backward_model,
        },
        KeyBindingDefinition {
            action: MODEL_SELECT,
            default_keys: vec!["ctrl+l"],
        },
        KeyBindingDefinition {
            action: TOOLS_EXPAND,
            default_keys: vec!["ctrl+o"],
        },
        KeyBindingDefinition {
            action: THINKING_TOGGLE,
            default_keys: vec!["ctrl+t"],
        },
        KeyBindingDefinition {
            action: THINKING_CYCLE,
            default_keys: vec!["shift+tab"],
        },
        KeyBindingDefinition {
            action: THINKING_SAVE,
            default_keys: vec!["ctrl+s"],
        },
        KeyBindingDefinition {
            action: MESSAGE_COPY,
            default_keys: vec!["ctrl+x"],
        },
        KeyBindingDefinition {
            action: MESSAGE_FOLLOW_UP,
            default_keys: follow_up,
        },
        KeyBindingDefinition {
            action: MESSAGE_DEQUEUE,
            default_keys: dequeue,
        },
        KeyBindingDefinition {
            action: CLIPBOARD_PASTE_IMAGE,
            default_keys: paste,
        },
        KeyBindingDefinition {
            action: EDITOR_EXTERNAL,
            default_keys: vec!["ctrl+g"],
        },
        KeyBindingDefinition {
            action: SUSPEND,
            default_keys: suspend,
        },
        KeyBindingDefinition {
            action: TAB_NEW,
            default_keys: vec!["ctrl+shift+n"],
        },
        KeyBindingDefinition {
            action: TAB_CLOSE,
            default_keys: vec!["ctrl+shift+w"],
        },
        KeyBindingDefinition {
            action: TAB_NEXT,
            default_keys: vec!["ctrl+tab", "ctrl+pageDown"],
        },
        KeyBindingDefinition {
            action: TAB_PREVIOUS,
            default_keys: vec!["ctrl+shift+tab", "ctrl+pageUp"],
        },
        KeyBindingDefinition {
            action: PROGRESS_TOGGLE,
            default_keys: vec!["alt+o"],
        },
        KeyBindingDefinition {
            action: ACCESS_TOGGLE,
            default_keys: vec!["ctrl+shift+a"],
        },
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum KeyToken {
    Char(char),
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    Function(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct KeyChord {
    ctrl: bool,
    alt: bool,
    shift: bool,
    super_modifier: bool,
    key: KeyToken,
}

impl KeyChord {
    fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err("empty key".to_owned());
        }

        let (modifier_text, base_text) = if spec == "+" {
            ("", "+")
        } else if let Some(prefix) = spec.strip_suffix("++") {
            // The base key is a literal plus: `ctrl++`, `ctrl+shift++`.
            (prefix.strip_suffix('+').unwrap_or(prefix), "+")
        } else {
            match spec.rsplit_once('+') {
                Some((prefix, base)) => (prefix, base),
                None => ("", spec),
            }
        };

        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut super_modifier = false;
        if !modifier_text.is_empty() {
            for modifier in modifier_text.split('+') {
                let modifier = modifier.trim().to_ascii_lowercase();
                let target = match modifier.as_str() {
                    "ctrl" | "control" => &mut ctrl,
                    "alt" | "option" => &mut alt,
                    "shift" => &mut shift,
                    "super" | "cmd" | "meta" => &mut super_modifier,
                    "" => return Err(format!("invalid key {spec:?}: empty modifier")),
                    other => {
                        return Err(format!("invalid key {spec:?}: unknown modifier {other:?}"));
                    }
                };
                if *target {
                    return Err(format!("invalid key {spec:?}: duplicate modifier"));
                }
                *target = true;
            }
        }

        let (key, implicit_shift) = parse_base_key(base_text)
            .ok_or_else(|| format!("invalid key {spec:?}: unknown key {base_text:?}"))?;
        Ok(Self {
            ctrl,
            alt,
            shift: shift || implicit_shift,
            super_modifier,
            key,
        })
    }

    fn matches(self, event: &KeyEvent) -> bool {
        let Some((key, mut shift)) = token_from_event(event) else {
            return false;
        };
        if let KeyCode::Char(character) = event.code
            && character.is_ascii_uppercase()
        {
            shift = true;
        }
        if event.code == KeyCode::BackTab {
            shift = true;
        }
        let modifiers = event.modifiers;
        self.ctrl == modifiers.contains(KeyModifiers::CONTROL)
            && self.alt == modifiers.contains(KeyModifiers::ALT)
            && self.shift == shift
            && self.super_modifier == modifiers.contains(KeyModifiers::SUPER)
            && self.key == key
    }

    fn format(self) -> String {
        let mut result = String::new();
        if self.ctrl {
            result.push_str("Ctrl+");
        }
        if self.alt {
            result.push_str("Alt+");
        }
        if self.shift {
            result.push_str("Shift+");
        }
        if self.super_modifier {
            result.push_str("Super+");
        }
        result.push_str(&format_token(self.key));
        result
    }
}

fn parse_base_key(text: &str) -> Option<(KeyToken, bool)> {
    let lower = text.to_ascii_lowercase();
    let named = match lower.as_str() {
        "escape" | "esc" => Some(KeyToken::Escape),
        "enter" | "return" => Some(KeyToken::Enter),
        "tab" => Some(KeyToken::Tab),
        "space" => Some(KeyToken::Char(' ')),
        "backspace" => Some(KeyToken::Backspace),
        "delete" | "del" => Some(KeyToken::Delete),
        "insert" | "ins" => Some(KeyToken::Insert),
        "home" => Some(KeyToken::Home),
        "end" => Some(KeyToken::End),
        "pageup" | "page-up" => Some(KeyToken::PageUp),
        "pagedown" | "page-down" => Some(KeyToken::PageDown),
        "up" => Some(KeyToken::Up),
        "down" => Some(KeyToken::Down),
        "left" => Some(KeyToken::Left),
        "right" => Some(KeyToken::Right),
        _ => None,
    };
    if let Some(token) = named {
        return Some((token, false));
    }
    if let Some(number) = lower.strip_prefix('f')
        && let Ok(number) = number.parse::<u8>()
        && (1..=12).contains(&number)
    {
        return Some((KeyToken::Function(number), false));
    }
    let mut characters = text.chars();
    let character = characters.next()?;
    if characters.next().is_some() {
        return None;
    }
    let implicit_shift = character.is_ascii_uppercase();
    Some((
        KeyToken::Char(character.to_ascii_lowercase()),
        implicit_shift,
    ))
}

fn token_from_event(event: &KeyEvent) -> Option<(KeyToken, bool)> {
    let key = match event.code {
        KeyCode::Char(character) => KeyToken::Char(character.to_ascii_lowercase()),
        KeyCode::Enter => KeyToken::Enter,
        KeyCode::Esc => KeyToken::Escape,
        KeyCode::Tab | KeyCode::BackTab => KeyToken::Tab,
        KeyCode::Backspace => KeyToken::Backspace,
        KeyCode::Delete => KeyToken::Delete,
        KeyCode::Insert => KeyToken::Insert,
        KeyCode::Home => KeyToken::Home,
        KeyCode::End => KeyToken::End,
        KeyCode::PageUp => KeyToken::PageUp,
        KeyCode::PageDown => KeyToken::PageDown,
        KeyCode::Up => KeyToken::Up,
        KeyCode::Down => KeyToken::Down,
        KeyCode::Left => KeyToken::Left,
        KeyCode::Right => KeyToken::Right,
        KeyCode::F(number) => KeyToken::Function(number),
        _ => return None,
    };
    Some((key, event.modifiers.contains(KeyModifiers::SHIFT)))
}

fn format_token(token: KeyToken) -> String {
    match token {
        KeyToken::Char(' ') => "Space".to_owned(),
        KeyToken::Char(character) if character.is_ascii_alphabetic() => {
            character.to_ascii_uppercase().to_string()
        }
        KeyToken::Char(character) => character.to_string(),
        KeyToken::Enter => "Enter".to_owned(),
        KeyToken::Escape => "Esc".to_owned(),
        KeyToken::Tab => "Tab".to_owned(),
        KeyToken::Backspace => "Backspace".to_owned(),
        KeyToken::Delete => "Delete".to_owned(),
        KeyToken::Insert => "Insert".to_owned(),
        KeyToken::Home => "Home".to_owned(),
        KeyToken::End => "End".to_owned(),
        KeyToken::PageUp => "PageUp".to_owned(),
        KeyToken::PageDown => "PageDown".to_owned(),
        KeyToken::Up => "Up".to_owned(),
        KeyToken::Down => "Down".to_owned(),
        KeyToken::Left => "Left".to_owned(),
        KeyToken::Right => "Right".to_owned(),
        KeyToken::Function(number) => format!("F{number}"),
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Keymap {
    bindings: BTreeMap<String, Vec<KeyChord>>,
    diagnostics: Vec<String>,
}

impl Keymap {
    pub(crate) fn defaults() -> Self {
        Self::from_definitions(definitions())
    }

    fn from_definitions(definitions: Vec<KeyBindingDefinition>) -> Self {
        let mut bindings = BTreeMap::new();
        for definition in definitions {
            let keys = definition
                .default_keys
                .iter()
                .filter_map(|spec| match KeyChord::parse(spec) {
                    Ok(key) => Some(key),
                    Err(error) => {
                        debug_assert!(false, "invalid built-in key binding: {error}");
                        None
                    }
                })
                .collect();
            bindings.insert(definition.action.to_owned(), keys);
        }
        Self {
            bindings,
            diagnostics: Vec::new(),
        }
    }

    pub(crate) fn load(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::defaults();
        };
        match fs::read_to_string(path) {
            Ok(text) => Self::from_json_text(&text, path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::defaults(),
            Err(error) => {
                let mut keymap = Self::defaults();
                keymap.diagnostics.push(format!(
                    "could not read keybindings from {}: {error}",
                    path.display()
                ));
                keymap
            }
        }
    }

    fn from_json_text(text: &str, path: &Path) -> Self {
        let mut keymap = Self::defaults();
        let parsed = match serde_json::from_str::<Value>(text) {
            Ok(parsed) => parsed,
            Err(error) => {
                keymap.diagnostics.push(format!(
                    "could not parse keybindings from {}: {error}",
                    path.display()
                ));
                return keymap;
            }
        };
        let Some(entries) = parsed.as_object() else {
            keymap.diagnostics.push(format!(
                "keybindings in {} must be a JSON object",
                path.display()
            ));
            return keymap;
        };

        let known_actions = keymap.bindings.keys().cloned().collect::<BTreeSet<_>>();
        let mut user_keys = BTreeMap::<String, Vec<KeyChord>>::new();
        for (action, value) in entries {
            if action == "$schema" {
                continue;
            }
            if !known_actions.contains(action) {
                keymap
                    .diagnostics
                    .push(format!("unknown keybinding action {action:?} ignored"));
                continue;
            }
            match parse_override(value) {
                Ok(keys) => {
                    user_keys.insert(action.clone(), keys);
                }
                Err(error) => {
                    keymap
                        .diagnostics
                        .push(format!("keybinding {action:?} ignored: {error}"));
                }
            }
        }

        let mut user_claims = BTreeMap::new();
        for (action, keys) in &user_keys {
            for key in keys {
                user_claims
                    .entry(*key)
                    .or_insert_with(Vec::new)
                    .push(action.clone());
            }
        }
        for (key, actions) in &user_claims {
            if actions.len() > 1 {
                keymap.diagnostics.push(format!(
                    "conflicting user keybindings for {}: {}",
                    key.format(),
                    actions.join(", ")
                ));
            }
        }

        for (action, keys) in user_keys {
            keymap.bindings.insert(action, keys);
        }

        let mut effective_claims = BTreeMap::<KeyChord, Vec<String>>::new();
        for (action, keys) in &keymap.bindings {
            for key in keys {
                effective_claims
                    .entry(*key)
                    .or_default()
                    .push(action.clone());
            }
        }
        for (key, actions) in effective_claims {
            if actions.len() > 1 {
                let description = format!(
                    "conflicting effective keybindings for {}: {}",
                    key.format(),
                    actions.join(", ")
                );
                if !keymap.diagnostics.contains(&description) {
                    keymap.diagnostics.push(description);
                }
            }
        }

        keymap
    }

    pub(crate) fn matches(&self, key: &KeyEvent, action: &str) -> bool {
        self.bindings
            .get(action)
            .is_some_and(|keys| keys.iter().any(|binding| binding.matches(key)))
    }

    pub(crate) fn action_keys(&self, action: &str) -> Vec<String> {
        self.bindings
            .get(action)
            .map(|keys| keys.iter().map(|key| key.format()).collect())
            .unwrap_or_default()
    }

    pub(crate) fn display_keys(&self, action: &str) -> String {
        let keys = self.action_keys(action);
        if keys.is_empty() {
            "unbound".to_owned()
        } else {
            keys.join(" / ")
        }
    }

    pub(crate) fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    #[cfg(test)]
    pub(crate) fn conflicts(&self) -> Vec<String> {
        self.diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.contains("conflicting"))
            .cloned()
            .collect()
    }
}

fn parse_override(value: &Value) -> Result<Vec<KeyChord>, String> {
    let specs = match value {
        Value::String(spec) => vec![spec.as_str()],
        Value::Array(values) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| "key arrays must contain strings".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err("expected a key string or an array of key strings".to_owned()),
    };
    specs.iter().map(|spec| KeyChord::parse(spec)).collect()
}

struct KeymapState {
    path: Option<PathBuf>,
    keymap: Arc<Keymap>,
}

/// Shared, lazily reloadable keymap used by every tab in this TUI process.
#[derive(Clone)]
pub(crate) struct KeymapCell {
    state: Arc<Mutex<KeymapState>>,
}

impl Default for KeymapCell {
    fn default() -> Self {
        Self::new(None)
    }
}

impl KeymapCell {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        let keymap = Arc::new(Keymap::load(path.as_deref()));
        Self {
            state: Arc::new(Mutex::new(KeymapState { path, keymap })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, KeymapState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn current(&self) -> Arc<Keymap> {
        Arc::clone(&self.lock().keymap)
    }

    pub(crate) fn path(&self) -> Option<PathBuf> {
        self.lock().path.clone()
    }

    pub(crate) fn reload(&self) -> Arc<Keymap> {
        let mut state = self.lock();
        let keymap = Arc::new(Keymap::load(state.path.as_deref()));
        state.keymap = Arc::clone(&keymap);
        keymap
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_keybindings_path(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "vanora-keymap-{name}-{}-{unique}.json",
            std::process::id()
        ))
    }

    fn event(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn parses_modifiers_named_keys_and_characters() {
        assert_eq!(
            KeyChord::parse("ctrl+p").unwrap(),
            KeyChord {
                ctrl: true,
                alt: false,
                shift: false,
                super_modifier: false,
                key: KeyToken::Char('p'),
            }
        );
        assert_eq!(
            KeyChord::parse("shift+ctrl+pageUp").unwrap(),
            KeyChord {
                ctrl: true,
                alt: false,
                shift: true,
                super_modifier: false,
                key: KeyToken::PageUp,
            }
        );
        assert_eq!(
            KeyChord::parse("alt+enter").unwrap(),
            KeyChord {
                ctrl: false,
                alt: true,
                shift: false,
                super_modifier: false,
                key: KeyToken::Enter,
            }
        );
        assert_eq!(KeyChord::parse("ctrl++").unwrap().key, KeyToken::Char('+'));
        assert_eq!(
            KeyChord::parse("ctrl+shift+P").unwrap().key,
            KeyToken::Char('p')
        );
        assert!(KeyChord::parse("ctrl+shift+P").unwrap().shift);
        assert!(KeyChord::parse("ctrl+ctrl+p").is_err());
        assert!(KeyChord::parse("hyper+p").is_err());
        assert!(KeyChord::parse("ctrl+not-a-key").is_err());
        assert!(KeyChord::parse("").is_err());
    }

    #[test]
    fn matches_events_with_shifted_letters_and_backtab() {
        let backward = KeyChord::parse("shift+ctrl+p").unwrap();
        assert!(backward.matches(&event(
            KeyCode::Char('P'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )));
        assert!(backward.matches(&event(KeyCode::Char('P'), KeyModifiers::CONTROL)));
        assert!(!backward.matches(&event(KeyCode::Char('p'), KeyModifiers::CONTROL)));

        let previous = KeyChord::parse("ctrl+shift+tab").unwrap();
        assert!(previous.matches(&event(
            KeyCode::BackTab,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )));

        let follow_up = KeyChord::parse("alt+enter").unwrap();
        assert!(follow_up.matches(&event(KeyCode::Enter, KeyModifiers::ALT)));
        assert!(!follow_up.matches(&event(KeyCode::Enter, KeyModifiers::NONE)));
    }

    #[test]
    fn default_map_uses_pi_keys_and_moved_vanora_keys() {
        let keymap = Keymap::defaults();
        assert_eq!(keymap.action_keys(MODEL_CYCLE_FORWARD), ["Ctrl+P"]);
        assert_eq!(keymap.action_keys(TOOLS_EXPAND), ["Ctrl+O"]);
        assert_eq!(keymap.action_keys(THINKING_TOGGLE), ["Ctrl+T"]);
        assert_eq!(keymap.action_keys(MESSAGE_COPY), ["Ctrl+X"]);
        assert_eq!(keymap.action_keys(EDITOR_EXTERNAL), ["Ctrl+G"]);
        assert_eq!(keymap.action_keys(TAB_NEW), ["Ctrl+Shift+N"]);
        assert_eq!(keymap.action_keys(PROGRESS_TOGGLE), ["Alt+O"]);
        assert_eq!(keymap.action_keys(ACCESS_TOGGLE), ["Ctrl+Shift+A"]);
        assert!(keymap.diagnostics().is_empty());
    }

    #[test]
    fn user_overrides_replace_defaults_and_unknown_actions_warn() {
        let path = temp_keybindings_path("overrides");
        let text = r#"{
            "app.tools.expand": "ctrl+n",
            "app.thinking.toggle": ["f2", "ctrl+shift+t"],
            "vanora.tab.new": [],
            "not.an.action": "ctrl+y"
        }"#;
        let keymap = Keymap::from_json_text(text, &path);
        assert_eq!(keymap.action_keys(TOOLS_EXPAND), ["Ctrl+N"]);
        assert_eq!(keymap.action_keys(THINKING_TOGGLE), ["F2", "Ctrl+Shift+T"]);
        assert!(keymap.action_keys(TAB_NEW).is_empty());
        assert!(
            keymap
                .diagnostics()
                .iter()
                .any(|warning| warning.contains("unknown keybinding action \"not.an.action\""))
        );
    }

    #[test]
    fn invalid_bindings_warn_and_leave_the_default_in_place() {
        let path = temp_keybindings_path("invalid");
        let text = r#"{
            "app.tools.expand": "ctrl+not-a-key",
            "app.message.copy": ["ctrl+x", 42],
            "app.model.select": 7
        }"#;
        let keymap = Keymap::from_json_text(text, &path);
        assert_eq!(keymap.action_keys(TOOLS_EXPAND), ["Ctrl+O"]);
        assert_eq!(keymap.action_keys(MESSAGE_COPY), ["Ctrl+X"]);
        assert_eq!(keymap.action_keys(MODEL_SELECT), ["Ctrl+L"]);
        assert_eq!(
            keymap
                .diagnostics()
                .iter()
                .filter(|warning| warning.contains("ignored"))
                .count(),
            3
        );
    }

    #[test]
    fn malformed_or_non_object_files_warn_and_use_defaults() {
        let path = temp_keybindings_path("malformed");
        fs::write(&path, "{not json").unwrap();
        let keymap = Keymap::load(Some(&path));
        assert_eq!(keymap.action_keys(TOOLS_EXPAND), ["Ctrl+O"]);
        assert!(
            keymap
                .diagnostics()
                .iter()
                .any(|warning| warning.contains("could not parse keybindings"))
        );

        fs::write(&path, "[]").unwrap();
        let keymap = Keymap::load(Some(&path));
        assert_eq!(keymap.action_keys(TOOLS_EXPAND), ["Ctrl+O"]);
        assert!(
            keymap
                .diagnostics()
                .iter()
                .any(|warning| warning.contains("must be a JSON object"))
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn conflicting_user_and_effective_bindings_are_reported() {
        let path = temp_keybindings_path("conflicts");
        let text = r#"{
            "app.tools.expand": "ctrl+x",
            "app.thinking.toggle": "ctrl+x"
        }"#;
        let keymap = Keymap::from_json_text(text, &path);
        let conflicts = keymap.conflicts();
        assert!(
            conflicts.iter().any(|warning| {
                warning.contains("conflicting user keybindings for Ctrl+X")
                    && warning.contains(TOOLS_EXPAND)
                    && warning.contains(THINKING_TOGGLE)
            }),
            "{conflicts:?}"
        );
        assert!(
            conflicts
                .iter()
                .any(|warning| warning.contains("conflicting effective keybindings for Ctrl+X")),
            "{conflicts:?}"
        );
    }

    #[test]
    fn keymap_cell_reloads_the_file() {
        let path = temp_keybindings_path("reload");
        fs::write(&path, r#"{"app.tools.expand":"ctrl+n"}"#).unwrap();
        let cell = KeymapCell::new(Some(path.clone()));
        assert_eq!(cell.current().action_keys(TOOLS_EXPAND), ["Ctrl+N"]);

        fs::write(&path, r#"{"app.tools.expand":"f3"}"#).unwrap();
        let reloaded = cell.reload();
        assert_eq!(reloaded.action_keys(TOOLS_EXPAND), ["F3"]);
        assert_eq!(cell.current().action_keys(TOOLS_EXPAND), ["F3"]);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn tab_close_only_uses_ctrl_shift_w_so_ctrl_w_stays_delete_word() {
        let keymap = Keymap::defaults();
        assert_eq!(keymap.action_keys(TAB_CLOSE), ["Ctrl+Shift+W"]);
        assert!(!keymap.matches(&event(KeyCode::Char('w'), KeyModifiers::CONTROL), TAB_CLOSE));
        assert!(keymap.matches(
            &event(
                KeyCode::Char('W'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            TAB_CLOSE
        ));
    }

    #[test]
    fn windows_keybindings_match_pi() {
        let keymap = Keymap::from_definitions(definitions_for(KeybindingPlatform::Windows));
        assert_eq!(keymap.action_keys(MODEL_CYCLE_BACKWARD), ["Alt+P"]);
        assert_eq!(keymap.action_keys(MESSAGE_FOLLOW_UP), ["Ctrl+Q"]);
        assert_eq!(keymap.action_keys(MESSAGE_DEQUEUE), ["Alt+Q"]);
        assert_eq!(
            keymap.action_keys(CLIPBOARD_PASTE_IMAGE),
            ["Alt+V", "Ctrl+V"]
        );
        assert!(keymap.action_keys(SUSPEND).is_empty());
        assert!(keymap.diagnostics().is_empty());
    }

    #[test]
    fn standard_keybindings_keep_pi_defaults() {
        let keymap = Keymap::from_definitions(definitions_for(KeybindingPlatform::Standard));
        assert_eq!(keymap.action_keys(MODEL_CYCLE_BACKWARD), ["Ctrl+Shift+P"]);
        assert_eq!(keymap.action_keys(MESSAGE_FOLLOW_UP), ["Alt+Enter"]);
        assert_eq!(keymap.action_keys(MESSAGE_DEQUEUE), ["Alt+Up"]);
        assert_eq!(keymap.action_keys(CLIPBOARD_PASTE_IMAGE), ["Ctrl+V"]);
        assert_eq!(keymap.action_keys(SUSPEND), ["Ctrl+Z"]);
    }

    #[test]
    fn detects_wsl_and_windows_terminal_ctrl_enter() {
        assert!(wsl_from_environment(Some(OsStr::new("Ubuntu")), None, None));
        assert!(wsl_from_environment(
            None,
            None,
            Some("5.15.0-microsoft-standard-WSL2")
        ));
        assert!(!wsl_from_environment(None, None, Some("6.8.0-generic")));
        assert!(ctrl_enter_newline(true, true));
        assert!(!ctrl_enter_newline(true, false));
        assert!(!ctrl_enter_newline(false, true));
    }
}
