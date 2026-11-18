//! The row that opens the transcript document: app name, version, and the global key hints.

use ratatui::text::Line;

use crate::{App, keymap, theme, widgets::text};

pub(crate) fn header(app: &App) -> Line<'static> {
    let version = env!("CARGO_PKG_VERSION");
    let keymap = app.keymap.current();
    let hint = format!(
        "Ctrl+C clear · Ctrl+D exit · {} new · {} switch · {} model · {} details · {} thinking · {} goal/TODO",
        keymap.display_keys(keymap::TAB_NEW),
        keymap.display_keys(keymap::TAB_NEXT),
        keymap.display_keys(keymap::MODEL_CYCLE_FORWARD),
        keymap.display_keys(keymap::TOOLS_EXPAND),
        keymap.display_keys(keymap::THINKING_TOGGLE),
        keymap.display_keys(keymap::PROGRESS_TOGGLE),
    );
    text::line(vec![
        text::plain(" "),
        text::span(theme::fg("accent"), "Vanora"),
        text::plain(" "),
        text::span(theme::fg("dim"), format!("v{version}")),
        text::plain("  "),
        text::span(theme::fg("muted"), hint),
        text::plain(" "),
    ])
}
