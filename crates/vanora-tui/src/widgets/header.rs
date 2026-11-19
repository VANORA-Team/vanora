//! The rows that open the transcript document: the Vanora wordmark, version, the global key hints,
//! and the onboarding lines.

use ratatui::text::Line;

use crate::{App, keymap, theme, widgets::text};

/// The five rows that open the transcript: the Vanora wordmark with the version, the compact key
/// hints, the startup-help hint, a blank row, and the onboarding line. `quietStartup` returns no
/// rows so the progress summary follows the tab strip directly.
pub(crate) fn header(app: &App) -> Vec<Line<'static>> {
    if app.quiet_startup {
        return Vec::new();
    }
    let version = env!("CARGO_PKG_VERSION");
    let keymap = app.keymap.current();
    let hint = format!(
        "{} interrupt · {}/{} clear/exit · / commands · ! bash · {} more",
        keymap.display_keys(keymap::APP_INTERRUPT),
        keymap.display_keys(keymap::APP_CLEAR),
        keymap.display_keys(keymap::APP_EXIT),
        keymap.display_keys(keymap::TOOLS_EXPAND),
    );
    let help = format!(
        "Press {} to show full startup help.",
        keymap.display_keys(keymap::TOOLS_EXPAND)
    );
    vec![
        text::line(vec![
            text::plain(" "),
            text::span(theme::fg("accent"), "Vanora"),
            text::plain("  "),
            text::span(theme::fg("dim"), format!("v{version}")),
        ]),
        text::line(vec![
            text::plain(" "),
            text::span(theme::fg("muted"), hint),
        ]),
        text::line(vec![text::plain(" "), text::span(theme::fg("dim"), help)]),
        text::line(vec![text::plain(" ")]),
        text::line(vec![
            text::plain(" "),
            text::span(
                theme::fg("dim"),
                "Vanora can explain its own features and look up its docs. Ask it how to use or extend Vanora.",
            ),
        ]),
    ]
}
