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

pub(crate) const APP_INTERRUPT: &str = "app.interrupt";
pub(crate) const APP_CLEAR: &str = "app.clear";
pub(crate) const APP_EXIT: &str = "app.exit";
pub(crate) const SESSION_NEW: &str = "app.session.new";
pub(crate) const SESSION_TREE: &str = "app.session.tree";
pub(crate) const SESSION_FORK: &str = "app.session.fork";
pub(crate) const SESSION_RESUME: &str = "app.session.resume";
pub(crate) const SESSION_RENAME: &str = "app.session.rename";
pub(crate) const SESSION_TOGGLE_NAMED_FILTER: &str = "app.session.toggleNamedFilter";
pub(crate) const SESSION_TOGGLE_PATH: &str = "app.session.togglePath";
pub(crate) const SESSION_TOGGLE_SORT: &str = "app.session.toggleSort";
pub(crate) const SESSION_DELETE: &str = "app.session.delete";
pub(crate) const SESSION_DELETE_NONINVASIVE: &str = "app.session.deleteNoninvasive";
pub(crate) const TREE_FOLD_OR_UP: &str = "app.tree.foldOrUp";
pub(crate) const TREE_UNFOLD_OR_DOWN: &str = "app.tree.unfoldOrDown";
pub(crate) const TREE_FILTER_DEFAULT: &str = "app.tree.filter.default";
pub(crate) const TREE_FILTER_NO_TOOLS: &str = "app.tree.filter.noTools";
pub(crate) const TREE_FILTER_USER_ONLY: &str = "app.tree.filter.userOnly";
pub(crate) const TREE_FILTER_LABELED_ONLY: &str = "app.tree.filter.labeledOnly";
pub(crate) const TREE_FILTER_ALL: &str = "app.tree.filter.all";
pub(crate) const TREE_FILTER_CYCLE_FORWARD: &str = "app.tree.filter.cycleForward";
pub(crate) const TREE_FILTER_CYCLE_BACKWARD: &str = "app.tree.filter.cycleBackward";
pub(crate) const TREE_EDIT_LABEL: &str = "app.tree.editLabel";
pub(crate) const TREE_TOGGLE_LABEL_TIMESTAMP: &str = "app.tree.toggleLabelTimestamp";
// Pi drives its alternate screen with these actions. Vanora paints one scrolling document and
// implements the same ids on top of it, so the keys stay remappable while the transcript, the
// prompt jumps, and the search step the offsets and rows of the painted document.
pub(crate) const ALT_SCREEN_PAGE_UP: &str = "tui.altScreen.pageUp";
pub(crate) const ALT_SCREEN_PAGE_DOWN: &str = "tui.altScreen.pageDown";
pub(crate) const ALT_SCREEN_HALF_PAGE_UP: &str = "tui.altScreen.halfPageUp";
pub(crate) const ALT_SCREEN_HALF_PAGE_DOWN: &str = "tui.altScreen.halfPageDown";
pub(crate) const ALT_SCREEN_LINE_UP: &str = "tui.altScreen.lineUp";
pub(crate) const ALT_SCREEN_LINE_DOWN: &str = "tui.altScreen.lineDown";
pub(crate) const ALT_SCREEN_TOP: &str = "tui.altScreen.top";
pub(crate) const ALT_SCREEN_BOTTOM: &str = "tui.altScreen.bottom";
pub(crate) const ALT_SCREEN_PREVIOUS_PROMPT: &str = "tui.altScreen.previousPrompt";
pub(crate) const ALT_SCREEN_NEXT_PROMPT: &str = "tui.altScreen.nextPrompt";
pub(crate) const ALT_SCREEN_SEARCH: &str = "tui.altScreen.search";
pub(crate) const ALT_SCREEN_SEARCH_NEXT: &str = "tui.altScreen.searchNext";
pub(crate) const ALT_SCREEN_SEARCH_PREVIOUS: &str = "tui.altScreen.searchPrevious";
pub(crate) const ALT_SCREEN_SEARCH_CLOSE: &str = "tui.altScreen.searchClose";
pub(crate) const EDITOR_CURSOR_UP: &str = "tui.editor.cursorUp";
pub(crate) const EDITOR_CURSOR_DOWN: &str = "tui.editor.cursorDown";
pub(crate) const EDITOR_HISTORY_PREVIOUS: &str = "tui.editor.historyPrevious";
pub(crate) const EDITOR_HISTORY_NEXT: &str = "tui.editor.historyNext";
pub(crate) const EDITOR_CURSOR_LEFT: &str = "tui.editor.cursorLeft";
pub(crate) const EDITOR_CURSOR_RIGHT: &str = "tui.editor.cursorRight";
pub(crate) const EDITOR_CURSOR_WORD_LEFT: &str = "tui.editor.cursorWordLeft";
pub(crate) const EDITOR_CURSOR_WORD_RIGHT: &str = "tui.editor.cursorWordRight";
pub(crate) const EDITOR_CURSOR_LINE_START: &str = "tui.editor.cursorLineStart";
pub(crate) const EDITOR_CURSOR_LINE_END: &str = "tui.editor.cursorLineEnd";
pub(crate) const EDITOR_JUMP_FORWARD: &str = "tui.editor.jumpForward";
pub(crate) const EDITOR_JUMP_BACKWARD: &str = "tui.editor.jumpBackward";
pub(crate) const EDITOR_PAGE_UP: &str = "tui.editor.pageUp";
pub(crate) const EDITOR_PAGE_DOWN: &str = "tui.editor.pageDown";
pub(crate) const EDITOR_DELETE_CHAR_BACKWARD: &str = "tui.editor.deleteCharBackward";
pub(crate) const EDITOR_DELETE_CHAR_FORWARD: &str = "tui.editor.deleteCharForward";
pub(crate) const EDITOR_DELETE_WORD_BACKWARD: &str = "tui.editor.deleteWordBackward";
pub(crate) const EDITOR_DELETE_WORD_FORWARD: &str = "tui.editor.deleteWordForward";
pub(crate) const EDITOR_DELETE_TO_LINE_START: &str = "tui.editor.deleteToLineStart";
pub(crate) const EDITOR_DELETE_TO_LINE_END: &str = "tui.editor.deleteToLineEnd";
pub(crate) const EDITOR_YANK: &str = "tui.editor.yank";
pub(crate) const EDITOR_YANK_POP: &str = "tui.editor.yankPop";
pub(crate) const EDITOR_UNDO: &str = "tui.editor.undo";
// Pi has no redo action yet; Vanora exposes its redo stack under the same
// namespace so Pi-style configs can remap it without losing the feature.
pub(crate) const EDITOR_REDO: &str = "tui.editor.redo";
pub(crate) const INPUT_NEW_LINE: &str = "tui.input.newLine";
pub(crate) const INPUT_SUBMIT: &str = "tui.input.submit";
pub(crate) const INPUT_TAB: &str = "tui.input.tab";
/// Explicitly copy the active selection or the whole prompt.
pub(crate) const INPUT_COPY: &str = "tui.input.copy";
pub(crate) const SELECT_UP: &str = "tui.select.up";
pub(crate) const SELECT_DOWN: &str = "tui.select.down";
pub(crate) const SELECT_PAGE_UP: &str = "tui.select.pageUp";
pub(crate) const SELECT_PAGE_DOWN: &str = "tui.select.pageDown";
pub(crate) const SELECT_CONFIRM: &str = "tui.select.confirm";
pub(crate) const SELECT_CANCEL: &str = "tui.select.cancel";

pub(crate) const MODEL_CYCLE_FORWARD: &str = "app.model.cycleForward";
pub(crate) const MODEL_CYCLE_BACKWARD: &str = "app.model.cycleBackward";
pub(crate) const MODEL_SELECT: &str = "app.model.select";
// The `/scoped-models` editor owns these while it is open, so they reuse keys other
// contexts bind (Ctrl+A line start, Ctrl+X copy, Ctrl+P next model, Alt+Up dequeue).
pub(crate) const MODELS_SAVE: &str = "app.models.save";
pub(crate) const MODELS_ENABLE_ALL: &str = "app.models.enableAll";
pub(crate) const MODELS_CLEAR_ALL: &str = "app.models.clearAll";
pub(crate) const MODELS_TOGGLE_PROVIDER: &str = "app.models.toggleProvider";
pub(crate) const MODELS_REORDER_UP: &str = "app.models.reorderUp";
pub(crate) const MODELS_REORDER_DOWN: &str = "app.models.reorderDown";
pub(crate) const TOOLS_EXPAND: &str = "app.tools.expand";
pub(crate) const THINKING_TOGGLE: &str = "app.thinking.toggle";
pub(crate) const THINKING_CYCLE: &str = "app.thinking.cycle";
pub(crate) const THINKING_SAVE: &str = "app.thinking.save";
pub(crate) const MESSAGE_COPY: &str = "app.message.copy";
pub(crate) const MESSAGE_FOLLOW_UP: &str = "app.message.followUp";
pub(crate) const MESSAGE_DEQUEUE: &str = "app.message.dequeue";
pub(crate) const CLIPBOARD_PASTE_IMAGE: &str = "app.clipboard.pasteImage";
pub(crate) const FOCUS_FEEDBACK: &str = "app.clipboard.focusMessage";
pub(crate) const EDITOR_EXTERNAL: &str = "app.editor.external";
pub(crate) const SUSPEND: &str = "app.suspend";
pub(crate) const TAB_NEW: &str = "vanora.tab.new";
pub(crate) const HISTORY_SEARCH: &str = "vanora.historySearch";
pub(crate) const TAB_CLOSE: &str = "vanora.tab.close";
pub(crate) const TAB_NEXT: &str = "vanora.tab.next";
pub(crate) const TAB_PREVIOUS: &str = "vanora.tab.previous";
pub(crate) const PROGRESS_TOGGLE: &str = "vanora.progress.toggle";
pub(crate) const ACCESS_TOGGLE: &str = "vanora.access.toggle";

#[derive(Clone, Debug)]
pub(crate) struct KeyBindingDefinition {
    pub action: &'static str,
    /// One-line `/hotkeys` description for the action.
    pub description: &'static str,
    pub default_keys: Vec<&'static str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeybindingPlatform {
    Standard,
    /// Native Windows, where the terminal itself owns some of Pi's keys.
    Windows,
    /// WSL, which uses Windows Terminal keys except where Windows already owns the key.
    Wsl,
}

/// Pi uses Windows Terminal-style keybindings on Windows and inside WSL.
pub(crate) fn use_windows_keybindings() -> bool {
    keybinding_platform() != KeybindingPlatform::Standard
}

pub(crate) fn keybinding_platform() -> KeybindingPlatform {
    if cfg!(windows) {
        KeybindingPlatform::Windows
    } else if is_wsl() {
        KeybindingPlatform::Wsl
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
    // Windows Terminal keys also cover WSL, but Pi keeps a few defaults apart because a native
    // Windows terminal reserves the key earlier in its own input stack.
    let windows = platform != KeybindingPlatform::Standard;
    let native_windows = platform == KeybindingPlatform::Windows;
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
    // A native Windows terminal reserves Ctrl+Z for undo, so Pi does not bind suspend there;
    // inside WSL Ctrl+Z suspends the shell job and undo moves to Alt+Z.
    let suspend = if native_windows {
        Vec::new()
    } else {
        vec!["ctrl+z"]
    };
    let undo = if native_windows {
        vec!["ctrl+z"]
    } else if windows {
        vec!["alt+z"]
    } else {
        vec!["ctrl+-"]
    };
    // Windows Terminal hands Ctrl+F to the application, so Pi searches the transcript with it
    // there and keeps Ctrl+Shift+F elsewhere.
    let transcript_search = if windows {
        vec!["ctrl+f"]
    } else {
        vec!["ctrl+shift+f"]
    };
    let previous_prompt = if windows {
        vec!["ctrl+up"]
    } else {
        vec!["ctrl+shift+up", "ctrl+up"]
    };
    let next_prompt = if windows {
        vec!["ctrl+down"]
    } else {
        vec!["ctrl+shift+down", "ctrl+down"]
    };
    // Pi lists Ctrl+Left before Alt+Left on every platform except Darwin; Vanora has no
    // separate Darwin profile, so it keeps the order the Linux build shows.
    let tree_fold = vec!["ctrl+left", "alt+left"];
    let tree_unfold = vec!["ctrl+right", "alt+right"];
    vec![
        KeyBindingDefinition {
            action: APP_INTERRUPT,
            description: "Interrupt the run",
            default_keys: vec!["escape"],
        },
        KeyBindingDefinition {
            action: APP_CLEAR,
            description: "Clear the prompt (twice in a row exits)",
            default_keys: vec!["ctrl+c"],
        },
        KeyBindingDefinition {
            action: APP_EXIT,
            description: "Exit Vanora",
            default_keys: vec!["ctrl+d"],
        },
        KeyBindingDefinition {
            action: SESSION_NEW,
            description: "Start a new session",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: SESSION_TREE,
            description: "Open the session tree",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: SESSION_FORK,
            description: "Fork from an earlier message",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: SESSION_RESUME,
            description: "Resume a saved session",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: SESSION_RENAME,
            description: "Rename the session",
            default_keys: vec!["ctrl+r"],
        },
        KeyBindingDefinition {
            action: SESSION_TOGGLE_NAMED_FILTER,
            description: "Toggle the named session filter",
            default_keys: vec!["ctrl+n"],
        },
        KeyBindingDefinition {
            action: SESSION_TOGGLE_PATH,
            description: "Toggle the session path display",
            default_keys: vec!["ctrl+p"],
        },
        KeyBindingDefinition {
            action: SESSION_TOGGLE_SORT,
            description: "Toggle the session sort mode",
            default_keys: vec!["ctrl+s"],
        },
        KeyBindingDefinition {
            action: SESSION_DELETE,
            description: "Delete the session",
            default_keys: vec!["ctrl+d"],
        },
        KeyBindingDefinition {
            action: SESSION_DELETE_NONINVASIVE,
            description: "Delete the session when the query is empty",
            default_keys: vec!["ctrl+backspace"],
        },
        KeyBindingDefinition {
            action: TREE_FOLD_OR_UP,
            description: "Tree: fold the node or move up",
            default_keys: tree_fold,
        },
        KeyBindingDefinition {
            action: TREE_UNFOLD_OR_DOWN,
            description: "Tree: unfold the node or move down",
            default_keys: tree_unfold,
        },
        KeyBindingDefinition {
            action: TREE_FILTER_DEFAULT,
            description: "Tree: default filter",
            default_keys: vec!["ctrl+d"],
        },
        KeyBindingDefinition {
            action: TREE_FILTER_NO_TOOLS,
            description: "Tree: hide tool calls",
            default_keys: vec!["ctrl+t"],
        },
        KeyBindingDefinition {
            action: TREE_FILTER_USER_ONLY,
            description: "Tree: show user messages only",
            default_keys: vec!["ctrl+u"],
        },
        KeyBindingDefinition {
            action: TREE_FILTER_LABELED_ONLY,
            description: "Tree: show labeled entries only",
            default_keys: vec!["ctrl+l"],
        },
        KeyBindingDefinition {
            action: TREE_FILTER_ALL,
            description: "Tree: show everything",
            default_keys: vec!["ctrl+a"],
        },
        KeyBindingDefinition {
            action: TREE_FILTER_CYCLE_FORWARD,
            description: "Tree: next filter",
            default_keys: vec!["ctrl+o"],
        },
        KeyBindingDefinition {
            action: TREE_FILTER_CYCLE_BACKWARD,
            description: "Tree: previous filter",
            default_keys: vec!["shift+ctrl+o"],
        },
        KeyBindingDefinition {
            action: TREE_EDIT_LABEL,
            description: "Tree: edit the node label",
            default_keys: vec!["shift+l"],
        },
        KeyBindingDefinition {
            action: TREE_TOGGLE_LABEL_TIMESTAMP,
            description: "Tree: toggle label timestamps",
            default_keys: vec!["shift+t"],
        },
        KeyBindingDefinition {
            action: EDITOR_CURSOR_UP,
            description: "Move the cursor up",
            default_keys: vec!["up"],
        },
        KeyBindingDefinition {
            action: EDITOR_CURSOR_DOWN,
            description: "Move the cursor down",
            default_keys: vec!["down"],
        },
        KeyBindingDefinition {
            action: EDITOR_HISTORY_PREVIOUS,
            description: "Previous prompt from history",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: EDITOR_HISTORY_NEXT,
            description: "Next prompt from history",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: EDITOR_CURSOR_LEFT,
            description: "Move the cursor left",
            default_keys: vec!["left", "ctrl+b"],
        },
        KeyBindingDefinition {
            action: EDITOR_CURSOR_RIGHT,
            description: "Move the cursor right",
            default_keys: vec!["right", "ctrl+f"],
        },
        KeyBindingDefinition {
            action: EDITOR_CURSOR_WORD_LEFT,
            description: "Move the cursor one word left",
            default_keys: vec!["alt+left", "ctrl+left", "alt+b"],
        },
        KeyBindingDefinition {
            action: EDITOR_CURSOR_WORD_RIGHT,
            description: "Move the cursor one word right",
            default_keys: vec!["alt+right", "ctrl+right", "alt+f"],
        },
        KeyBindingDefinition {
            action: EDITOR_CURSOR_LINE_START,
            description: "Move the cursor to the line start",
            default_keys: vec!["home", "ctrl+a"],
        },
        KeyBindingDefinition {
            action: EDITOR_CURSOR_LINE_END,
            description: "Move the cursor to the line end",
            default_keys: vec!["end", "ctrl+e"],
        },
        KeyBindingDefinition {
            action: EDITOR_JUMP_FORWARD,
            description: "Jump the cursor forward",
            default_keys: vec!["ctrl+]"],
        },
        KeyBindingDefinition {
            action: EDITOR_JUMP_BACKWARD,
            description: "Jump the cursor backward",
            default_keys: vec!["ctrl+alt+]"],
        },
        KeyBindingDefinition {
            action: EDITOR_PAGE_UP,
            description: "Scroll the prompt up a page",
            default_keys: vec!["pageUp", "ctrl+pageUp"],
        },
        KeyBindingDefinition {
            action: EDITOR_PAGE_DOWN,
            description: "Scroll the prompt down a page",
            default_keys: vec!["pageDown", "ctrl+pageDown"],
        },
        KeyBindingDefinition {
            action: EDITOR_DELETE_CHAR_BACKWARD,
            description: "Delete the character before the cursor",
            default_keys: vec!["backspace"],
        },
        KeyBindingDefinition {
            action: EDITOR_DELETE_CHAR_FORWARD,
            description: "Delete the character after the cursor",
            default_keys: vec!["delete", "ctrl+d"],
        },
        KeyBindingDefinition {
            action: EDITOR_DELETE_WORD_BACKWARD,
            description: "Delete the word before the cursor",
            default_keys: vec!["ctrl+w", "alt+backspace"],
        },
        KeyBindingDefinition {
            action: EDITOR_DELETE_WORD_FORWARD,
            description: "Delete the word after the cursor",
            default_keys: vec!["alt+d", "alt+delete"],
        },
        KeyBindingDefinition {
            action: EDITOR_DELETE_TO_LINE_START,
            description: "Delete to the line start",
            default_keys: vec!["ctrl+u"],
        },
        KeyBindingDefinition {
            action: EDITOR_DELETE_TO_LINE_END,
            description: "Delete to the line end",
            default_keys: vec!["ctrl+k"],
        },
        KeyBindingDefinition {
            action: EDITOR_YANK,
            description: "Paste the last killed text",
            default_keys: vec!["ctrl+y"],
        },
        KeyBindingDefinition {
            action: EDITOR_YANK_POP,
            description: "Cycle through killed text",
            default_keys: vec!["alt+y"],
        },
        KeyBindingDefinition {
            action: EDITOR_UNDO,
            description: "Undo the last prompt edit",
            default_keys: undo,
        },
        KeyBindingDefinition {
            action: EDITOR_REDO,
            description: "Redo the last undone edit",
            default_keys: vec!["ctrl+shift+z"],
        },
        KeyBindingDefinition {
            action: INPUT_NEW_LINE,
            description: "Insert a newline in the prompt",
            default_keys: vec!["shift+enter", "ctrl+j"],
        },
        KeyBindingDefinition {
            action: INPUT_SUBMIT,
            description: "Send the prompt",
            default_keys: vec!["enter"],
        },
        KeyBindingDefinition {
            action: INPUT_TAB,
            description: "Tab completion",
            default_keys: vec!["tab"],
        },
        KeyBindingDefinition {
            action: INPUT_COPY,
            description: "Copy the selection or the focused text input",
            default_keys: vec!["ctrl+shift+c"],
        },
        KeyBindingDefinition {
            action: SELECT_UP,
            description: "Select the previous item",
            default_keys: vec!["up"],
        },
        KeyBindingDefinition {
            action: SELECT_DOWN,
            description: "Select the next item",
            default_keys: vec!["down"],
        },
        KeyBindingDefinition {
            action: SELECT_PAGE_UP,
            description: "Select the previous page",
            default_keys: vec!["pageUp"],
        },
        KeyBindingDefinition {
            action: SELECT_PAGE_DOWN,
            description: "Select the next page",
            default_keys: vec!["pageDown"],
        },
        KeyBindingDefinition {
            action: SELECT_CONFIRM,
            description: "Confirm the selection",
            default_keys: vec!["enter"],
        },
        KeyBindingDefinition {
            action: SELECT_CANCEL,
            description: "Cancel the selection",
            default_keys: vec!["escape", "ctrl+c"],
        },
        KeyBindingDefinition {
            action: MODEL_CYCLE_FORWARD,
            description: "Next model",
            default_keys: vec!["ctrl+p"],
        },
        KeyBindingDefinition {
            action: MODEL_CYCLE_BACKWARD,
            description: "Previous model",
            default_keys: backward_model,
        },
        KeyBindingDefinition {
            action: MODEL_SELECT,
            description: "Open the model selector",
            default_keys: vec!["ctrl+l"],
        },
        KeyBindingDefinition {
            action: MODELS_SAVE,
            description: "Save the model scope",
            default_keys: vec!["ctrl+s"],
        },
        KeyBindingDefinition {
            action: MODELS_ENABLE_ALL,
            description: "Enable every model in the scope editor",
            default_keys: vec!["ctrl+a"],
        },
        KeyBindingDefinition {
            action: MODELS_CLEAR_ALL,
            description: "Clear the model scope",
            default_keys: vec!["ctrl+x"],
        },
        KeyBindingDefinition {
            action: MODELS_TOGGLE_PROVIDER,
            description: "Toggle the selected provider's models",
            default_keys: vec!["ctrl+p"],
        },
        KeyBindingDefinition {
            action: MODELS_REORDER_UP,
            description: "Move the selected model up",
            default_keys: vec!["alt+up"],
        },
        KeyBindingDefinition {
            action: MODELS_REORDER_DOWN,
            description: "Move the selected model down",
            default_keys: vec!["alt+down"],
        },
        KeyBindingDefinition {
            action: TOOLS_EXPAND,
            description: "Toggle tool call details",
            default_keys: vec!["ctrl+o"],
        },
        KeyBindingDefinition {
            action: THINKING_TOGGLE,
            description: "Toggle thinking blocks",
            default_keys: vec!["ctrl+t"],
        },
        KeyBindingDefinition {
            action: THINKING_CYCLE,
            description: "Cycle the thinking level",
            default_keys: vec!["shift+tab"],
        },
        KeyBindingDefinition {
            action: THINKING_SAVE,
            description: "Save the default thinking level",
            default_keys: vec!["ctrl+s"],
        },
        KeyBindingDefinition {
            action: MESSAGE_COPY,
            description: "Copy the selection, focused field or last assistant message",
            default_keys: vec!["ctrl+x"],
        },
        KeyBindingDefinition {
            action: MESSAGE_FOLLOW_UP,
            description: "Queue a follow-up message",
            default_keys: follow_up,
        },
        KeyBindingDefinition {
            action: MESSAGE_DEQUEUE,
            description: "Restore queued messages",
            default_keys: dequeue,
        },
        KeyBindingDefinition {
            action: CLIPBOARD_PASTE_IMAGE,
            description: "Paste clipboard text or attach an image to the prompt",
            default_keys: paste,
        },
        KeyBindingDefinition {
            action: FOCUS_FEEDBACK,
            description: "Focus the displayed status or diagnostic for copying",
            default_keys: vec!["alt+c"],
        },
        KeyBindingDefinition {
            action: EDITOR_EXTERNAL,
            description: "Open the external editor",
            default_keys: vec!["ctrl+g"],
        },
        KeyBindingDefinition {
            action: SUSPEND,
            description: "Suspend to the shell",
            default_keys: suspend,
        },
        KeyBindingDefinition {
            action: TAB_NEW,
            description: "Open a new tab",
            default_keys: vec!["ctrl+shift+n"],
        },
        KeyBindingDefinition {
            action: HISTORY_SEARCH,
            description: "Search saved conversations",
            default_keys: vec!["ctrl+shift+h"],
        },
        KeyBindingDefinition {
            action: TAB_CLOSE,
            description: "Close the current tab",
            default_keys: vec!["ctrl+shift+w"],
        },
        KeyBindingDefinition {
            action: TAB_NEXT,
            description: "Next tab",
            // Ctrl+PageUp/PageDown stay with the editor pages, as in Pi.
            default_keys: vec!["ctrl+tab", "ctrl+shift+pageDown"],
        },
        KeyBindingDefinition {
            action: TAB_PREVIOUS,
            description: "Previous tab",
            default_keys: vec!["ctrl+shift+tab", "ctrl+shift+pageUp"],
        },
        KeyBindingDefinition {
            action: PROGRESS_TOGGLE,
            description: "Fold or show the pinned plan's steps",
            default_keys: vec!["alt+o"],
        },
        KeyBindingDefinition {
            action: ACCESS_TOGGLE,
            description: "Toggle the access mode",
            default_keys: vec!["ctrl+shift+a"],
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_PAGE_UP,
            description: "Scroll the transcript up a page",
            default_keys: vec!["pageUp"],
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_PAGE_DOWN,
            description: "Scroll the transcript down a page",
            default_keys: vec!["pageDown"],
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_HALF_PAGE_UP,
            description: "Scroll the transcript up half a page",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_HALF_PAGE_DOWN,
            description: "Scroll the transcript down half a page",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_LINE_UP,
            description: "Scroll the transcript up one line",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_LINE_DOWN,
            description: "Scroll the transcript down one line",
            default_keys: Vec::new(),
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_TOP,
            description: "Jump to the start of the transcript",
            default_keys: vec!["ctrl+home"],
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_BOTTOM,
            description: "Jump to the end of the transcript",
            default_keys: vec!["ctrl+end"],
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_PREVIOUS_PROMPT,
            description: "Jump to the previous prompt",
            default_keys: previous_prompt,
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_NEXT_PROMPT,
            description: "Jump to the next prompt",
            default_keys: next_prompt,
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_SEARCH,
            description: "Search the transcript",
            default_keys: transcript_search,
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_SEARCH_NEXT,
            description: "Next search match",
            default_keys: vec!["enter", "ctrl+g"],
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_SEARCH_PREVIOUS,
            description: "Previous search match",
            default_keys: vec!["shift+enter", "ctrl+shift+g"],
        },
        KeyBindingDefinition {
            action: ALT_SCREEN_SEARCH_CLOSE,
            description: "Close transcript search",
            default_keys: vec!["escape"],
        },
    ]
}

/// Pi migrated these short names to namespaced ids. Keep loading configs written
/// for older Pi releases, and use the same precedence when both names exist.
fn legacy_action_alias(action: &str) -> Option<&'static str> {
    Some(match action {
        "cursorUp" => EDITOR_CURSOR_UP,
        "cursorDown" => EDITOR_CURSOR_DOWN,
        "historyPrevious" => EDITOR_HISTORY_PREVIOUS,
        "historyNext" => EDITOR_HISTORY_NEXT,
        "cursorLeft" => EDITOR_CURSOR_LEFT,
        "cursorRight" => EDITOR_CURSOR_RIGHT,
        "cursorWordLeft" => EDITOR_CURSOR_WORD_LEFT,
        "cursorWordRight" => EDITOR_CURSOR_WORD_RIGHT,
        "cursorLineStart" => EDITOR_CURSOR_LINE_START,
        "cursorLineEnd" => EDITOR_CURSOR_LINE_END,
        "jumpForward" => EDITOR_JUMP_FORWARD,
        "jumpBackward" => EDITOR_JUMP_BACKWARD,
        "pageUp" => EDITOR_PAGE_UP,
        "pageDown" => EDITOR_PAGE_DOWN,
        "deleteCharBackward" => EDITOR_DELETE_CHAR_BACKWARD,
        "deleteCharForward" => EDITOR_DELETE_CHAR_FORWARD,
        "deleteWordBackward" => EDITOR_DELETE_WORD_BACKWARD,
        "deleteWordForward" => EDITOR_DELETE_WORD_FORWARD,
        "deleteToLineStart" => EDITOR_DELETE_TO_LINE_START,
        "deleteToLineEnd" => EDITOR_DELETE_TO_LINE_END,
        "yank" => EDITOR_YANK,
        "yankPop" => EDITOR_YANK_POP,
        "undo" => EDITOR_UNDO,
        "redo" => EDITOR_REDO,
        "newLine" => INPUT_NEW_LINE,
        "submit" => INPUT_SUBMIT,
        "tab" => INPUT_TAB,
        "selectUp" => SELECT_UP,
        "selectDown" => SELECT_DOWN,
        "selectPageUp" => SELECT_PAGE_UP,
        "selectPageDown" => SELECT_PAGE_DOWN,
        "selectConfirm" => SELECT_CONFIRM,
        "selectCancel" => SELECT_CANCEL,
        "interrupt" => APP_INTERRUPT,
        "clear" => APP_CLEAR,
        "exit" => APP_EXIT,
        "suspend" => SUSPEND,
        "cycleThinkingLevel" => THINKING_CYCLE,
        "cycleModelForward" => MODEL_CYCLE_FORWARD,
        "cycleModelBackward" => MODEL_CYCLE_BACKWARD,
        "selectModel" => MODEL_SELECT,
        "expandTools" => TOOLS_EXPAND,
        "toggleThinking" => THINKING_TOGGLE,
        "externalEditor" => EDITOR_EXTERNAL,
        "followUp" => MESSAGE_FOLLOW_UP,
        "dequeue" => MESSAGE_DEQUEUE,
        "pasteImage" => CLIPBOARD_PASTE_IMAGE,
        "newSession" => SESSION_NEW,
        "tree" => SESSION_TREE,
        "fork" => SESSION_FORK,
        "resume" => SESSION_RESUME,
        "renameSession" => SESSION_RENAME,
        "treeFoldOrUp" => TREE_FOLD_OR_UP,
        "treeUnfoldOrDown" => TREE_UNFOLD_OR_DOWN,
        "treeEditLabel" => TREE_EDIT_LABEL,
        "treeToggleLabelTimestamp" => TREE_TOGGLE_LABEL_TIMESTAMP,
        "copy" => INPUT_COPY,
        _ => return None,
    })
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
    /// The host's built-in keys. The app goes through [`KeymapCell`], which picks the platform.
    #[cfg(test)]
    pub(crate) fn defaults() -> Self {
        Self::platform_defaults(keybinding_platform())
    }

    /// The built-in keys `platform` starts from before any user overrides.
    fn platform_defaults(platform: KeybindingPlatform) -> Self {
        Self::from_definitions(definitions_for(platform))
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

    /// The host's built-in keys with the overrides in the file at `path` applied.
    #[cfg(test)]
    pub(crate) fn load(path: Option<&Path>) -> Self {
        Self::load_on(keybinding_platform(), path)
    }

    /// The keys `platform` binds by default with the overrides in the file at `path` applied.
    fn load_on(platform: KeybindingPlatform, path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::platform_defaults(platform);
        };
        match fs::read_to_string(path) {
            Ok(text) => Self::from_json_text(platform, &text, path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Self::platform_defaults(platform)
            }
            Err(error) => {
                let mut keymap = Self::platform_defaults(platform);
                keymap.diagnostics.push(format!(
                    "could not read keybindings from {}: {error}",
                    path.display()
                ));
                keymap
            }
        }
    }

    fn from_json_text(platform: KeybindingPlatform, text: &str, path: &Path) -> Self {
        let mut keymap = Self::platform_defaults(platform);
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
        // Canonical Pi ids are applied first so a config that contains both an
        // old alias and its replacement follows Pi's migration precedence.
        for (action, value) in entries {
            if action == "$schema" || !known_actions.contains(action) {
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
        for (action, value) in entries {
            if action == "$schema" || known_actions.contains(action) {
                continue;
            }
            let Some(canonical) = legacy_action_alias(action) else {
                keymap
                    .diagnostics
                    .push(format!("unknown keybinding action {action:?} ignored"));
                continue;
            };
            if entries.contains_key(canonical) {
                continue;
            }
            match parse_override(value) {
                Ok(keys) => {
                    user_keys.insert(canonical.to_owned(), keys);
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

        let user_overridden = user_keys.keys().cloned().collect::<BTreeSet<_>>();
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
            // Pi intentionally reuses keys in different contexts (editor vs.
            // selector vs. tree). Only surface effective conflicts when the
            // user override contributes to the collision.
            if actions.len() > 1
                && actions
                    .iter()
                    .any(|action| user_overridden.contains(action))
            {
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

/// A `/hotkeys` table. Pi splits its shortcut panel into navigation, editing,
/// and everything else; the tables keep that split and drop empty ones.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HotkeySection {
    Navigation,
    Editing,
    Other,
}

impl HotkeySection {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Navigation => "Navigation",
            Self::Editing => "Editing",
            Self::Other => "Other",
        }
    }
}

pub(crate) struct HotkeyEntry {
    pub keys: String,
    pub description: &'static str,
}

pub(crate) struct HotkeyGroup {
    pub section: HotkeySection,
    pub entries: Vec<HotkeyEntry>,
}

/// Cursor, history, transcript, session, and tree keys browse existing content;
/// editing, input, selection, and clipboard keys change it. Models, tools, and
/// the Vanora-only tab/access keys stay in the catch-all table.
fn hotkey_section(action: &str) -> HotkeySection {
    if action.starts_with("tui.altScreen.")
        || action.starts_with("tui.editor.cursor")
        || action.starts_with("tui.editor.history")
        || action.starts_with("tui.editor.jump")
        || action.starts_with("tui.editor.page")
        || action.starts_with("app.session.")
        || action.starts_with("app.tree.")
    {
        return HotkeySection::Navigation;
    }
    if action.starts_with("tui.editor.")
        || action.starts_with("tui.input.")
        || action.starts_with("tui.select.")
        || matches!(
            action,
            CLIPBOARD_PASTE_IMAGE | FOCUS_FEEDBACK | MESSAGE_COPY | EDITOR_EXTERNAL
        )
    {
        return HotkeySection::Editing;
    }
    HotkeySection::Other
}

/// Build the `/hotkeys` tables from the current keymap, so user overrides and
/// platform defaults appear without hand-maintained text. Actions without keys
/// are omitted.
pub(crate) fn hotkey_groups(keymap: &Keymap) -> Vec<HotkeyGroup> {
    let mut navigation = Vec::new();
    let mut editing = Vec::new();
    let mut other = Vec::new();
    let mut definitions = definitions();
    definitions.sort_by_key(|definition| definition.action);
    for definition in definitions {
        if keymap.action_keys(definition.action).is_empty() {
            continue;
        }
        let entry = HotkeyEntry {
            keys: keymap.display_keys(definition.action),
            description: definition.description,
        };
        match hotkey_section(definition.action) {
            HotkeySection::Navigation => navigation.push(entry),
            HotkeySection::Editing => editing.push(entry),
            HotkeySection::Other => other.push(entry),
        }
    }
    [
        (HotkeySection::Navigation, navigation),
        (HotkeySection::Editing, editing),
        (HotkeySection::Other, other),
    ]
    .into_iter()
    .filter(|(_, entries)| !entries.is_empty())
    .map(|(section, entries)| HotkeyGroup { section, entries })
    .collect()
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
    /// The platform whose built-in keys a reload starts from.
    platform: KeybindingPlatform,
    path: Option<PathBuf>,
    keymap: Arc<Keymap>,
    /// Bumped by every reload, so a cached frame can tell that the displayed keys changed.
    revision: u64,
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
        // Tests press Pi's standard keys on every host; a test that needs another platform's
        // keys asks for them with `on_platform`.
        let platform = if cfg!(test) {
            KeybindingPlatform::Standard
        } else {
            keybinding_platform()
        };
        Self::on_platform(platform, path)
    }

    /// A keymap that starts from `platform`'s built-in keys rather than the host's, so tests can
    /// press the same keys on every host.
    pub(crate) fn on_platform(platform: KeybindingPlatform, path: Option<PathBuf>) -> Self {
        let keymap = Arc::new(Keymap::load_on(platform, path.as_deref()));
        Self {
            state: Arc::new(Mutex::new(KeymapState {
                platform,
                path,
                keymap,
                revision: 0,
            })),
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

    pub(crate) fn reload(&self) -> Arc<Keymap> {
        let mut state = self.lock();
        let keymap = Arc::new(Keymap::load_on(state.platform, state.path.as_deref()));
        state.keymap = Arc::clone(&keymap);
        state.revision = state.revision.wrapping_add(1);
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
        assert_eq!(keymap.action_keys(HISTORY_SEARCH), ["Ctrl+Shift+H"]);
        assert_eq!(keymap.action_keys(PROGRESS_TOGGLE), ["Alt+O"]);
        assert_eq!(keymap.action_keys(ACCESS_TOGGLE), ["Ctrl+Shift+A"]);
        assert!(keymap.diagnostics().is_empty());
    }

    #[test]
    fn pi_namespace_defaults_cover_editor_input_select_and_tree_actions() {
        let keymap = Keymap::from_definitions(definitions_for(KeybindingPlatform::Standard));
        assert_eq!(keymap.action_keys(APP_INTERRUPT), ["Esc"]);
        assert_eq!(keymap.action_keys(APP_CLEAR), ["Ctrl+C"]);
        assert_eq!(keymap.action_keys(APP_EXIT), ["Ctrl+D"]);
        assert_eq!(keymap.action_keys(INPUT_SUBMIT), ["Enter"]);
        assert_eq!(
            keymap.action_keys(INPUT_NEW_LINE),
            ["Shift+Enter", "Ctrl+J"]
        );
        assert_eq!(keymap.action_keys(EDITOR_UNDO), ["Ctrl+-"]);
        assert_eq!(keymap.action_keys(EDITOR_REDO), ["Ctrl+Shift+Z"]);
        assert_eq!(
            keymap.action_keys(EDITOR_CURSOR_WORD_LEFT),
            ["Alt+Left", "Ctrl+Left", "Alt+B"]
        );
        assert_eq!(
            keymap.action_keys(EDITOR_DELETE_WORD_BACKWARD),
            ["Ctrl+W", "Alt+Backspace"]
        );
        assert_eq!(keymap.action_keys(SELECT_UP), ["Up"]);
        assert_eq!(keymap.action_keys(SELECT_CONFIRM), ["Enter"]);
        assert_eq!(keymap.action_keys(SELECT_CANCEL), ["Esc", "Ctrl+C"]);
        assert!(keymap.action_keys(SESSION_TREE).is_empty());
        assert!(keymap.action_keys(SESSION_FORK).is_empty());
        assert!(keymap.action_keys(SESSION_RESUME).is_empty());
        assert_eq!(
            keymap.action_keys(TREE_FOLD_OR_UP),
            ["Ctrl+Left", "Alt+Left"]
        );
        assert_eq!(
            keymap.action_keys(TREE_UNFOLD_OR_DOWN),
            ["Ctrl+Right", "Alt+Right"]
        );
        assert_eq!(keymap.action_keys(TREE_FILTER_NO_TOOLS), ["Ctrl+T"]);
        assert_eq!(keymap.action_keys(TREE_FILTER_USER_ONLY), ["Ctrl+U"]);
        assert_eq!(keymap.action_keys(TREE_FILTER_ALL), ["Ctrl+A"]);
        assert_eq!(keymap.action_keys(TREE_EDIT_LABEL), ["Shift+L"]);
        assert_eq!(keymap.action_keys(TREE_TOGGLE_LABEL_TIMESTAMP), ["Shift+T"]);
        assert_eq!(keymap.action_keys(SESSION_RENAME), ["Ctrl+R"]);
        assert_eq!(keymap.action_keys(INPUT_COPY), ["Ctrl+Shift+C"]);
        assert!(keymap.diagnostics().is_empty());
    }

    #[test]
    fn legacy_pi_action_aliases_map_to_namespaced_ids() {
        let path = temp_keybindings_path("aliases");
        let text = r#"{
            "submit": "f2",
            "cursorWordLeft": ["ctrl+alt+b"],
            "clear": "ctrl+q",
            "tree": "f6",
            "treeFoldOrUp": "f7",
            "interrupt": "f8"
        }"#;
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
        assert_eq!(keymap.action_keys(INPUT_SUBMIT), ["F2"]);
        assert_eq!(keymap.action_keys(EDITOR_CURSOR_WORD_LEFT), ["Ctrl+Alt+B"]);
        assert_eq!(keymap.action_keys(APP_CLEAR), ["Ctrl+Q"]);
        assert_eq!(keymap.action_keys(SESSION_TREE), ["F6"]);
        assert_eq!(keymap.action_keys(TREE_FOLD_OR_UP), ["F7"]);
        assert_eq!(keymap.action_keys(APP_INTERRUPT), ["F8"]);
        assert!(
            keymap.diagnostics().is_empty(),
            "{:?}",
            keymap.diagnostics()
        );
    }

    #[test]
    fn canonical_pi_ids_take_precedence_over_legacy_aliases() {
        let path = temp_keybindings_path("alias-precedence");
        let text = r#"{
            "submit": "f2",
            "tui.input.submit": "f3",
            "undo": "f4"
        }"#;
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
        assert_eq!(keymap.action_keys(INPUT_SUBMIT), ["F3"]);
        assert_eq!(keymap.action_keys(EDITOR_UNDO), ["F4"]);
    }

    #[test]
    fn pi_label_and_rename_actions_map_and_unmappable_actions_warn() {
        let path = temp_keybindings_path("label-rename");
        let text = r#"{
            "app.tree.editLabel": "f2",
            "treeEditLabel": "f3",
            "app.tree.toggleLabelTimestamp": "f4",
            "app.session.rename": "f5",
            "not.a.real.action": "f6"
        }"#;
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
        assert_eq!(keymap.action_keys(TREE_EDIT_LABEL), ["F2"]);
        assert_eq!(keymap.action_keys(TREE_TOGGLE_LABEL_TIMESTAMP), ["F4"]);
        assert_eq!(keymap.action_keys(SESSION_RENAME), ["F5"]);
        assert_eq!(
            keymap
                .diagnostics()
                .iter()
                .filter(|warning| warning.contains("unknown keybinding action"))
                .count(),
            1,
            "{:?}",
            keymap.diagnostics()
        );
        assert!(
            keymap
                .action_keys(EDITOR_UNDO)
                .contains(&"Ctrl+-".to_owned())
        );
    }

    #[test]
    fn pi_namespace_overrides_replace_defaults() {
        let path = temp_keybindings_path("pi-overrides");
        let text = r#"{
            "app.clear": "f2",
            "app.exit": ["f3"],
            "tui.editor.undo": "f4",
            "tui.select.confirm": "f5",
            "tui.input.submit": "f6"
        }"#;
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
        assert_eq!(keymap.action_keys(APP_CLEAR), ["F2"]);
        assert_eq!(keymap.action_keys(APP_EXIT), ["F3"]);
        assert_eq!(keymap.action_keys(EDITOR_UNDO), ["F4"]);
        assert_eq!(keymap.action_keys(SELECT_CONFIRM), ["F5"]);
        assert_eq!(keymap.action_keys(INPUT_SUBMIT), ["F6"]);
    }

    #[test]
    fn alt_screen_actions_use_pi_defaults() {
        let keymap = Keymap::from_definitions(definitions_for(KeybindingPlatform::Standard));
        assert_eq!(keymap.action_keys(ALT_SCREEN_PAGE_UP), ["PageUp"]);
        assert_eq!(keymap.action_keys(ALT_SCREEN_PAGE_DOWN), ["PageDown"]);
        assert_eq!(keymap.action_keys(ALT_SCREEN_TOP), ["Ctrl+Home"]);
        assert_eq!(keymap.action_keys(ALT_SCREEN_BOTTOM), ["Ctrl+End"]);
        assert_eq!(
            keymap.action_keys(ALT_SCREEN_PREVIOUS_PROMPT),
            ["Ctrl+Shift+Up", "Ctrl+Up"]
        );
        assert_eq!(
            keymap.action_keys(ALT_SCREEN_NEXT_PROMPT),
            ["Ctrl+Shift+Down", "Ctrl+Down"]
        );
        assert_eq!(keymap.action_keys(ALT_SCREEN_SEARCH), ["Ctrl+Shift+F"]);
        assert_eq!(
            keymap.action_keys(ALT_SCREEN_SEARCH_NEXT),
            ["Enter", "Ctrl+G"]
        );
        assert_eq!(
            keymap.action_keys(ALT_SCREEN_SEARCH_PREVIOUS),
            ["Shift+Enter", "Ctrl+Shift+G"]
        );
        assert_eq!(keymap.action_keys(ALT_SCREEN_SEARCH_CLOSE), ["Esc"]);
        // Pi leaves the fine-grained steps to the user.
        assert!(keymap.action_keys(ALT_SCREEN_HALF_PAGE_UP).is_empty());
        assert!(keymap.action_keys(ALT_SCREEN_HALF_PAGE_DOWN).is_empty());
        assert!(keymap.action_keys(ALT_SCREEN_LINE_UP).is_empty());
        assert!(keymap.action_keys(ALT_SCREEN_LINE_DOWN).is_empty());
        assert!(keymap.diagnostics().is_empty());
    }

    #[test]
    fn alt_screen_actions_accept_user_overrides() {
        let path = temp_keybindings_path("alt-screen");
        let text = r#"{
            "tui.altScreen.bottom": "ctrl+shift+end",
            "tui.altScreen.lineUp": "alt+k",
            "tui.altScreen.halfPageDown": []
        }"#;
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
        assert_eq!(keymap.action_keys(ALT_SCREEN_BOTTOM), ["Ctrl+Shift+End"]);
        assert_eq!(keymap.action_keys(ALT_SCREEN_LINE_UP), ["Alt+K"]);
        assert!(keymap.action_keys(ALT_SCREEN_HALF_PAGE_DOWN).is_empty());
        assert!(
            keymap.diagnostics().is_empty(),
            "{:?}",
            keymap.diagnostics()
        );
    }

    fn hotkey_entry<'a>(
        groups: &'a [HotkeyGroup],
        section: HotkeySection,
        description: &str,
    ) -> Option<&'a HotkeyEntry> {
        groups
            .iter()
            .find(|group| group.section == section)?
            .entries
            .iter()
            .find(|entry| entry.description == description)
    }

    #[test]
    fn every_binding_definition_has_a_description() {
        for definition in definitions_for(KeybindingPlatform::Standard) {
            assert!(
                !definition.description.trim().is_empty(),
                "{} has no /hotkeys description",
                definition.action
            );
        }
    }

    #[test]
    fn hotkey_groups_render_the_default_keymap_by_section() {
        let keymap = Keymap::from_definitions(definitions_for(KeybindingPlatform::Standard));
        let groups = hotkey_groups(&keymap);

        assert_eq!(
            groups.iter().map(|group| group.section).collect::<Vec<_>>(),
            [
                HotkeySection::Navigation,
                HotkeySection::Editing,
                HotkeySection::Other
            ]
        );
        assert!(groups.iter().all(|group| !group.entries.is_empty()));
        assert_eq!(
            hotkey_entry(&groups, HotkeySection::Navigation, "Move the cursor up")
                .map(|entry| entry.keys.as_str()),
            Some("Up")
        );
        assert_eq!(
            hotkey_entry(&groups, HotkeySection::Navigation, "Search the transcript")
                .map(|entry| entry.keys.as_str()),
            Some("Ctrl+Shift+F")
        );
        assert_eq!(
            hotkey_entry(&groups, HotkeySection::Editing, "Send the prompt")
                .map(|entry| entry.keys.as_str()),
            Some("Enter")
        );
        assert_eq!(
            hotkey_entry(&groups, HotkeySection::Other, "Next model")
                .map(|entry| entry.keys.as_str()),
            Some("Ctrl+P")
        );
        // Actions without keys stay out of the tables.
        assert!(hotkey_entry(&groups, HotkeySection::Navigation, "Start a new session").is_none());
        assert!(
            groups
                .iter()
                .flat_map(|group| &group.entries)
                .all(|entry| !entry.keys.is_empty() && entry.keys != "unbound")
        );
    }

    #[test]
    fn hotkey_groups_skip_sections_without_bindings() {
        let definitions = definitions_for(KeybindingPlatform::Standard)
            .into_iter()
            .filter(|definition| hotkey_section(definition.action) == HotkeySection::Editing)
            .collect();
        let keymap = Keymap::from_definitions(definitions);

        let groups = hotkey_groups(&keymap);

        assert_eq!(
            groups.iter().map(|group| group.section).collect::<Vec<_>>(),
            [HotkeySection::Editing]
        );
        assert!(
            groups[0].entries.iter().all(|entry| !entry.keys.is_empty()),
            "an empty section would render a header-only table"
        );
    }

    #[test]
    fn scoped_models_editor_actions_bind_pi_keys_and_are_listed_in_hotkeys() {
        // The defaults are the same on both platforms: the scope editor owns these keys.
        let keymap = Keymap::defaults();
        assert_eq!(keymap.action_keys(MODELS_SAVE), ["Ctrl+S"]);
        assert_eq!(keymap.action_keys(MODELS_ENABLE_ALL), ["Ctrl+A"]);
        assert_eq!(keymap.action_keys(MODELS_CLEAR_ALL), ["Ctrl+X"]);
        assert_eq!(keymap.action_keys(MODELS_TOGGLE_PROVIDER), ["Ctrl+P"]);
        assert_eq!(keymap.action_keys(MODELS_REORDER_UP), ["Alt+Up"]);
        assert_eq!(keymap.action_keys(MODELS_REORDER_DOWN), ["Alt+Down"]);

        let groups = hotkey_groups(&keymap);
        for description in [
            "Save the model scope",
            "Enable every model in the scope editor",
            "Clear the model scope",
            "Toggle the selected provider's models",
            "Move the selected model up",
            "Move the selected model down",
        ] {
            assert!(
                hotkey_entry(&groups, HotkeySection::Other, description).is_some(),
                "{description} is missing from /hotkeys"
            );
        }
        assert_eq!(
            hotkey_entry(&groups, HotkeySection::Other, "Move the selected model up")
                .map(|entry| entry.keys.as_str()),
            Some("Alt+Up")
        );
    }

    #[test]
    fn hotkey_groups_follow_user_overrides() {
        let path = temp_keybindings_path("hotkeys");
        let text = r#"{
            "tui.altScreen.search": "f2",
            "app.tools.expand": "f3",
            "vanora.tab.new": []
        }"#;
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
        let groups = hotkey_groups(&keymap);

        assert_eq!(
            hotkey_entry(&groups, HotkeySection::Navigation, "Search the transcript")
                .map(|entry| entry.keys.as_str()),
            Some("F2")
        );
        assert_eq!(
            hotkey_entry(&groups, HotkeySection::Other, "Toggle tool call details")
                .map(|entry| entry.keys.as_str()),
            Some("F3")
        );
        // An override that unbinds the last key of an action removes its row.
        assert!(hotkey_entry(&groups, HotkeySection::Other, "Open a new tab").is_none());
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
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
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
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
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
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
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
    fn wsl_keybindings_move_undo_to_alt_z_and_keep_suspend() {
        let keymap = Keymap::from_definitions(definitions_for(KeybindingPlatform::Wsl));
        // Windows Terminal owns Ctrl+Z for undo, so WSL suspends with it and undoes with Alt+Z.
        assert_eq!(keymap.action_keys(EDITOR_UNDO), ["Alt+Z"]);
        assert_eq!(keymap.action_keys(SUSPEND), ["Ctrl+Z"]);
        assert_eq!(keymap.action_keys(ALT_SCREEN_SEARCH), ["Ctrl+F"]);
        assert_eq!(keymap.action_keys(ALT_SCREEN_PREVIOUS_PROMPT), ["Ctrl+Up"]);
        assert_eq!(keymap.action_keys(ALT_SCREEN_NEXT_PROMPT), ["Ctrl+Down"]);
        // The rest of Pi's Windows Terminal set still applies inside WSL.
        assert_eq!(keymap.action_keys(MODEL_CYCLE_BACKWARD), ["Alt+P"]);
        assert_eq!(keymap.action_keys(MESSAGE_FOLLOW_UP), ["Ctrl+Q"]);
        assert!(keymap.diagnostics().is_empty());
    }

    #[test]
    fn native_windows_keeps_ctrl_z_for_undo_and_unbinds_suspend() {
        let keymap = Keymap::from_definitions(definitions_for(KeybindingPlatform::Windows));
        assert_eq!(keymap.action_keys(EDITOR_UNDO), ["Ctrl+Z"]);
        assert!(keymap.action_keys(SUSPEND).is_empty());
        assert_eq!(keymap.action_keys(ALT_SCREEN_SEARCH), ["Ctrl+F"]);
        assert_eq!(keymap.action_keys(ALT_SCREEN_PREVIOUS_PROMPT), ["Ctrl+Up"]);
        assert_eq!(keymap.action_keys(ALT_SCREEN_NEXT_PROMPT), ["Ctrl+Down"]);
    }

    #[test]
    fn ctrl_page_up_and_down_page_the_editor_instead_of_the_tabs() {
        let keymap = Keymap::from_definitions(definitions_for(KeybindingPlatform::Standard));
        assert_eq!(
            keymap.action_keys(EDITOR_PAGE_UP),
            ["PageUp", "Ctrl+PageUp"]
        );
        assert_eq!(
            keymap.action_keys(EDITOR_PAGE_DOWN),
            ["PageDown", "Ctrl+PageDown"]
        );
        assert_eq!(
            keymap.action_keys(TAB_NEXT),
            ["Ctrl+Tab", "Ctrl+Shift+PageDown"]
        );
        assert_eq!(
            keymap.action_keys(TAB_PREVIOUS),
            ["Ctrl+Shift+Tab", "Ctrl+Shift+PageUp"]
        );

        let page_up = event(KeyCode::PageUp, KeyModifiers::CONTROL);
        let page_down = event(KeyCode::PageDown, KeyModifiers::CONTROL);
        for action in [TAB_NEXT, TAB_PREVIOUS] {
            assert!(
                !keymap.matches(&page_up, action),
                "{action} claims Ctrl+PageUp"
            );
            assert!(
                !keymap.matches(&page_down, action),
                "{action} claims Ctrl+PageDown"
            );
        }
        assert!(keymap.matches(&page_up, EDITOR_PAGE_UP));
        assert!(keymap.matches(&page_down, EDITOR_PAGE_DOWN));
    }

    #[test]
    fn session_picker_actions_bind_pi_keys_and_are_listed_in_hotkeys() {
        let keymap = Keymap::from_definitions(definitions_for(KeybindingPlatform::Standard));
        assert_eq!(keymap.action_keys(SESSION_TOGGLE_NAMED_FILTER), ["Ctrl+N"]);
        assert_eq!(keymap.action_keys(SESSION_TOGGLE_PATH), ["Ctrl+P"]);
        assert_eq!(keymap.action_keys(SESSION_TOGGLE_SORT), ["Ctrl+S"]);
        assert_eq!(keymap.action_keys(SESSION_DELETE), ["Ctrl+D"]);
        assert_eq!(
            keymap.action_keys(SESSION_DELETE_NONINVASIVE),
            ["Ctrl+Backspace"]
        );

        let groups = hotkey_groups(&keymap);
        for (description, keys) in [
            ("Toggle the named session filter", "Ctrl+N"),
            ("Toggle the session path display", "Ctrl+P"),
            ("Toggle the session sort mode", "Ctrl+S"),
            ("Delete the session", "Ctrl+D"),
            (
                "Delete the session when the query is empty",
                "Ctrl+Backspace",
            ),
        ] {
            assert_eq!(
                hotkey_entry(&groups, HotkeySection::Navigation, description)
                    .map(|entry| entry.keys.as_str()),
                Some(keys),
                "{description} is missing from /hotkeys"
            );
        }
    }

    #[test]
    fn session_picker_actions_accept_user_overrides() {
        let path = temp_keybindings_path("session-actions");
        let text = r#"{
            "app.session.toggleSort": "f3",
            "app.session.deleteNoninvasive": []
        }"#;
        let keymap = Keymap::from_json_text(KeybindingPlatform::Standard, text, &path);
        assert_eq!(keymap.action_keys(SESSION_TOGGLE_SORT), ["F3"]);
        assert!(keymap.action_keys(SESSION_DELETE_NONINVASIVE).is_empty());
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
