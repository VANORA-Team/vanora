//! The rows that open the transcript document: the Vanora wordmark, version, the global key hints,
//! and the onboarding lines.

use ratatui::text::Line;

use crate::{App, keymap, theme, widgets::text};

/// The most names one startup resource row shows before it ends with `+N more`.
const MAX_STARTUP_RESOURCE_NAMES: usize = 8;

/// The five rows that open the transcript: the Vanora wordmark with the version, the compact key
/// hints, the startup-help hint, a blank row, and the onboarding line, followed by one dim row per
/// non-empty startup resource group. `quietStartup` returns no rows so the progress summary follows
/// the tab strip directly.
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
    let mut lines = vec![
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
    ];
    for (label, names) in &app.startup_resources {
        if names.is_empty() {
            continue;
        }
        lines.push(text::line(vec![
            text::plain(" "),
            text::span(
                theme::fg("dim"),
                format!("[{label}] {}", startup_resource_text(names)),
            ),
        ]));
    }
    lines
}

/// One resource row's names, capped so a large catalog stays one row.
pub(crate) fn startup_resource_text(names: &[String]) -> String {
    let shown = names
        .iter()
        .take(MAX_STARTUP_RESOURCE_NAMES)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let remaining = names.len().saturating_sub(MAX_STARTUP_RESOURCE_NAMES);
    if remaining == 0 {
        shown
    } else {
        format!("{shown}, +{remaining} more")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_resource_text_caps_a_group_at_eight_names() {
        let names = (0..10)
            .map(|index| format!("name-{index}"))
            .collect::<Vec<_>>();
        assert_eq!(
            startup_resource_text(&names),
            "name-0, name-1, name-2, name-3, name-4, name-5, name-6, name-7, +2 more"
        );
        assert_eq!(startup_resource_text(&names[..8]), names[..8].join(", "));
        assert_eq!(startup_resource_text(&[]), "");
    }
}
