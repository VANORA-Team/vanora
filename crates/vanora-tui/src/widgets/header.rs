//! The welcome block that opens the transcript document: Vix, the Vanora mascot, beside the
//! wordmark, the version, the onboarding line and the global key hints, then the resources the
//! session loaded.

use std::time::Instant;

use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use crate::{
    App, display_width, keymap, theme,
    widgets::{mascot, text},
};

/// The columns the mascot takes, gap included, in front of the text beside it.
const MARK_WIDTH: usize = mascot::COLUMNS + 3;
/// The narrowest document the mascot is drawn in; a narrower one gets the text alone.
pub(crate) const MARK_MIN_WIDTH: usize = 48;
/// The column the resource names start in, so the group labels line up.
const RESOURCE_LABEL_WIDTH: usize = 10;

/// The mascot beside `text_rows`: its ears rise above the text and its face runs beside it, so
/// the first text row sits next to the top of the head.
fn beside_mascot(
    pose: mascot::Pose,
    text_rows: Vec<Vec<Span<'static>>>,
) -> Vec<Vec<Span<'static>>> {
    let mut text_rows = text_rows.into_iter();
    mascot::rows(pose)
        .into_iter()
        .enumerate()
        .map(|(row, art)| {
            let mut line = vec![text::plain(" ")];
            line.extend(art);
            if row > 0
                && let Some(spans) = text_rows.next()
            {
                line.push(text::plain(" ".repeat(MARK_WIDTH - mascot::COLUMNS)));
                line.extend(spans);
            }
            line
        })
        .collect()
}

/// The global keys, each named in the accent color with what it does in dim text.
fn key_hints(app: &App) -> Vec<Span<'static>> {
    let keymap = app.keymap.current();
    let hints = [
        ("/".to_owned(), "commands"),
        ("!".to_owned(), "shell"),
        (keymap.display_keys(keymap::APP_INTERRUPT), "interrupt"),
        (keymap.display_keys(keymap::APP_EXIT), "exit"),
        (keymap.display_keys(keymap::TOOLS_EXPAND), "more"),
    ];
    let mut spans = Vec::new();
    for (index, (key, label)) in hints.into_iter().enumerate() {
        if index > 0 {
            spans.push(text::span(theme::fg("dim"), "  "));
        }
        spans.push(text::span(theme::fg("accent"), key.to_lowercase()));
        spans.push(text::span(theme::fg("dim"), format!(" {label}")));
    }
    spans
}

/// The rows that open the transcript.
///
/// A blank row, then Vix with the wordmark and version, the onboarding line and the key hints
/// beside it, a blank row, one row per non-empty startup resource group (its label, then its
/// names), and a closing blank row. Vix strikes the pose the tab's state calls for at this moment.
/// `quietStartup` returns no rows at all, the blank rows included, so the transcript follows the
/// tab strip directly.
pub(crate) fn header(app: &App, width: usize) -> Vec<Line<'static>> {
    if app.quiet_startup {
        return Vec::new();
    }
    let version = env!("CARGO_PKG_VERSION");
    let with_mark = width >= MARK_MIN_WIDTH;
    let mut title_row = vec![
        text::span(theme::fg("text").add_modifier(Modifier::BOLD), "Vanora"),
        text::span(theme::fg("dim"), format!("  v{version}")),
    ];
    if let Some(update) = &app.available_update {
        title_row.push(text::span(theme::fg("dim"), "  ·  "));
        title_row.push(text::span(
            theme::fg("accent"),
            format!("v{} available", update.latest_version),
        ));
        title_row.push(text::span(theme::fg("dim"), " (/update)"));
    }
    let text_rows = vec![
        title_row,
        vec![text::span(
            theme::fg("muted").add_modifier(Modifier::ITALIC),
            "Ask it how to use or extend Vanora; it can read its own docs.",
        )],
        key_hints(app),
    ];
    let mut lines = vec![text::line(Vec::new())];
    if with_mark {
        let pose = mascot::current_pose(app, Instant::now());
        lines.extend(beside_mascot(pose, text_rows).into_iter().map(text::line));
    } else {
        lines.extend(text_rows.into_iter().map(|spans| {
            let mut line = vec![text::plain(" ")];
            line.extend(spans);
            text::line(line)
        }));
    }
    let groups = app
        .startup_resources
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .collect::<Vec<_>>();
    if !groups.is_empty() {
        lines.push(text::line(Vec::new()));
    }
    let indent = if with_mark { MARK_WIDTH + 1 } else { 1 };
    for (label, names) in groups {
        let label = label.to_lowercase();
        let padding = RESOURCE_LABEL_WIDTH
            .saturating_sub(display_width(&label))
            .max(1);
        lines.push(text::line(vec![
            text::plain(" ".repeat(indent)),
            text::span(theme::fg("mdHeading"), label),
            text::plain(" ".repeat(padding)),
            text::span(theme::fg("dim"), startup_resource_text(names)),
        ]));
    }
    lines.push(text::line(Vec::new()));
    lines
}

/// What a fullscreen exit leaves in the terminal: Vix at rest with the wordmark and version beside
/// it, and the command that resumes the session (or why there is none to resume). The banner
/// stays in the scrollback, so Vix holds still there.
///
/// A terminal narrower than the mascot gets the two text rows alone.
pub(crate) fn exit_banner(session_id: Option<&str>, width: usize) -> Vec<Line<'static>> {
    let version = env!("CARGO_PKG_VERSION");
    let resume = match session_id {
        Some(session_id) => vec![
            text::span(theme::fg("muted"), "Resume with "),
            text::span(
                theme::fg("accent").add_modifier(Modifier::BOLD),
                crate::terminal_io::format_resume_command(session_id),
            ),
        ],
        None => vec![text::span(
            theme::fg("muted"),
            "This session was not saved, so there is nothing to resume.",
        )],
    };
    let text_rows = vec![
        vec![
            text::span(theme::fg("text").add_modifier(Modifier::BOLD), "Vanora"),
            text::span(theme::fg("dim"), format!("  v{version}")),
        ],
        resume,
    ];
    if width >= MARK_MIN_WIDTH {
        return beside_mascot(mascot::Pose::STILL, text_rows)
            .into_iter()
            .map(text::line)
            .collect();
    }
    text_rows
        .into_iter()
        .map(|spans| {
            let mut line = vec![text::plain(" ")];
            line.extend(spans);
            text::line(line)
        })
        .collect()
}

/// One resource group's names joined with `, `.
///
/// The row is not capped, so a large catalog stays one row that the row painter clips to the
/// terminal width instead of wrapping or hiding names behind a `+N more` counter.
pub(crate) fn startup_resource_text(names: &[String]) -> String {
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use ratatui::{buffer::Buffer, layout::Rect};

    use super::*;
    use crate::widgets::{equivalence::test_app, init_test_theme};

    fn app_with_resources(resources: Vec<(&str, Vec<String>)>) -> App {
        let mut app = test_app();
        app.startup_resources = resources
            .into_iter()
            .map(|(label, names)| (label.to_owned(), names))
            .collect();
        app
    }

    fn names(count: usize) -> Vec<String> {
        (0..count).map(|index| format!("name-{index}")).collect()
    }

    /// The cells the row painter puts in a one-row area of `width`, read back as a string.
    fn painted_row(line: &Line<'static>, width: u16) -> String {
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, 1));
        crate::paint::paint_text_line(&mut buffer, 0, line);
        (0..width)
            .map(|column| buffer[(column, 0)].symbol())
            .collect()
    }

    fn row_text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn is_blank(line: &Line<'static>) -> bool {
        row_text(line).trim().is_empty()
    }

    #[test]
    fn the_welcome_block_is_spaced_off_the_rows_around_it() {
        init_test_theme();
        let lines = header(&test_app(), 100);
        assert_eq!(
            lines.len(),
            6,
            "a blank row above and below the mascot's four rows"
        );
        assert!(is_blank(&lines[0]));
        assert!(is_blank(&lines[5]));
        assert_eq!(
            row_text(&lines[1]),
            " █▄         ▄█",
            "the ears rise above the text"
        );
        assert!(row_text(&lines[2]).contains("Vanora"));
        assert!(row_text(&lines[2]).contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(row_text(&lines[4]).contains("commands"));
        assert!(
            row_text(&lines[2]).starts_with(" ███▄▄▄▄▄▄▄███   Vanora"),
            "the head leads the wordmark: {:?}",
            row_text(&lines[2])
        );
    }

    #[test]
    fn a_narrow_document_drops_the_mascot_but_keeps_the_text() {
        init_test_theme();
        let lines = header(&test_app(), 40);
        assert_eq!(lines.len(), 5);
        assert_eq!(
            row_text(&lines[1]).trim_start(),
            format!("Vanora  v{}", env!("CARGO_PKG_VERSION"))
        );
        assert!(!lines.iter().any(|line| row_text(line).contains('█')));
    }

    #[test]
    fn available_update_renders_inline_without_shifting_header_rows() {
        init_test_theme();
        let mut app = test_app();
        app.available_update = Some(vanora_core::runtime::self_update::UpdateNotice {
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            latest_version: "9.9.9".to_owned(),
            latest_tag: "v9.9.9".to_owned(),
            release_url: "https://github.com/VANORA-Team/vanora/releases/tag/v9.9.9".to_owned(),
            prerelease: false,
        });
        let lines = header(&app, 100);
        assert_eq!(
            lines.len(),
            6,
            "inline notice keeps the exact 6 header rows"
        );
        let title_line = row_text(&lines[2]);
        assert!(title_line.contains("v9.9.9 available"), "{title_line:?}");
        assert!(title_line.contains("(/update)"), "{title_line:?}");
    }

    #[test]
    fn quiet_startup_takes_no_rows_at_all() {
        init_test_theme();
        let mut app = test_app();
        app.quiet_startup = true;
        assert!(
            header(&app, 100).is_empty(),
            "no rows, so the blank rows go too"
        );
    }

    #[test]
    fn a_long_resource_list_stays_one_row_and_is_clipped_to_the_width() {
        init_test_theme();
        let app = app_with_resources(vec![("Skills", names(40))]);
        let lines = header(&app, 100);
        let list = &lines[6];
        let full = row_text(list);
        assert!(full.ends_with("name-39"));
        assert!(crate::display_width(&full) > 100);
        assert_eq!(
            crate::display_width(painted_row(list, 30).trim_end()),
            30,
            "the row is clipped at the right edge, not wrapped"
        );
    }

    #[test]
    fn the_exit_banner_is_the_mark_with_the_resume_command() {
        init_test_theme();
        let rows = exit_banner(Some("0198-abcd"), 100)
            .iter()
            .map(row_text)
            .collect::<Vec<_>>();
        assert_eq!(
            rows.len(),
            4,
            "the mascot's four rows and nothing else: {rows:?}"
        );
        assert_eq!(rows[0], " █▄         ▄█", "{rows:?}");
        assert!(rows[1].contains(&format!("Vanora  v{}", env!("CARGO_PKG_VERSION"))));
        assert!(
            rows[2].contains("Resume with vanora --resume 0198-abcd"),
            "{rows:?}"
        );
        assert!(
            rows[2].starts_with(" ▀█▀▀▀▀▀▀▀▀▀█▀"),
            "the scrollback keeps Vix still, eyes open: {rows:?}"
        );
        assert_eq!(rows[3], "   ▀▀██▀██▀▀  ");

        let unsaved = exit_banner(None, 100)
            .iter()
            .map(row_text)
            .collect::<Vec<_>>();
        assert!(unsaved[2].contains("not saved"), "{unsaved:?}");

        let narrow = exit_banner(Some("0198-abcd"), 30)
            .iter()
            .map(row_text)
            .collect::<Vec<_>>();
        assert_eq!(
            narrow.len(),
            2,
            "a narrow terminal gets the text alone: {narrow:?}"
        );
        assert!(!narrow.iter().any(|row| row.contains('█')));
    }
}
