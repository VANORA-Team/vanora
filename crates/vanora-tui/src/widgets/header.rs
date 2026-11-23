//! The welcome block that opens the transcript document: the Vanora mark and wordmark, the
//! version, the onboarding line, the global key hints, and the resources the session loaded.

use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use crate::{App, display_width, keymap, theme, widgets::text};

/// The Vanora mark: a "V" drawn in half blocks, three rows tall.
const MARK: [&str; 3] = ["██     ██", " ▀█▄ ▄█▀ ", "   ▀█▀   "];
/// The columns the mark takes, gap included, in front of the text beside it.
const MARK_WIDTH: usize = 9 + 3;
/// The narrowest document the mark is drawn in; a narrower one gets the text alone.
const MARK_MIN_WIDTH: usize = 48;
/// The theme ramp the mark is tinted with, from its top-left to its bottom-right corner.
const MARK_RAMP: [&str; 4] = [
    "thinkingLow",
    "thinkingMedium",
    "thinkingHigh",
    "thinkingXhigh",
];
/// The column the resource names start in, so the group labels line up.
const RESOURCE_LABEL_WIDTH: usize = 10;

/// One row of the mark, each cell tinted by its distance along the diagonal.
fn mark_row(row: usize) -> Vec<Span<'static>> {
    let cells = MARK[row].chars().collect::<Vec<_>>();
    let span_count = cells.len() + MARK.len();
    cells
        .into_iter()
        .enumerate()
        .map(|(column, cell)| {
            let step = (column + row * 2) * MARK_RAMP.len() / span_count;
            let token = MARK_RAMP[step.min(MARK_RAMP.len() - 1)];
            text::span(
                theme::fg(token).add_modifier(Modifier::BOLD),
                cell.to_string(),
            )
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
/// A blank row, then the mark with the wordmark and version, the onboarding line and the key hints
/// beside it, a blank row, one row per non-empty startup resource group (its label, then its
/// names), and a closing blank row. `quietStartup` returns no rows at all, the blank rows
/// included, so the transcript follows the tab strip directly.
pub(crate) fn header(app: &App, width: usize) -> Vec<Line<'static>> {
    if app.quiet_startup {
        return Vec::new();
    }
    let version = env!("CARGO_PKG_VERSION");
    let with_mark = width >= MARK_MIN_WIDTH;
    let text_rows: [Vec<Span<'static>>; 3] = [
        vec![
            text::span(theme::fg("text").add_modifier(Modifier::BOLD), "Vanora"),
            text::span(theme::fg("dim"), format!("  v{version}")),
        ],
        vec![text::span(
            theme::fg("muted").add_modifier(Modifier::ITALIC),
            "Ask it how to use or extend Vanora; it can read its own docs.",
        )],
        key_hints(app),
    ];
    let mut lines = vec![text::line(Vec::new())];
    for (row, spans) in text_rows.into_iter().enumerate() {
        let mut line = vec![text::plain(" ")];
        if with_mark {
            line.extend(mark_row(row));
            line.push(text::plain(" ".repeat(MARK_WIDTH - 9)));
        }
        line.extend(spans);
        lines.push(text::line(line));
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

/// What a fullscreen exit leaves in the terminal: the mark with the wordmark and version beside
/// it, and the command that resumes the session (or why there is none to resume).
///
/// A terminal narrower than the mark gets the two text rows alone.
pub(crate) fn exit_banner(session_id: Option<&str>, width: usize) -> Vec<Line<'static>> {
    let version = env!("CARGO_PKG_VERSION");
    let resume = match session_id {
        Some(session_id) => vec![
            text::span(theme::fg("muted"), "Resume with "),
            text::span(
                theme::fg("accent").add_modifier(Modifier::BOLD),
                format!("vanora --resume {session_id}"),
            ),
        ],
        None => vec![text::span(
            theme::fg("muted"),
            "This session was not saved, so there is nothing to resume.",
        )],
    };
    let text_rows: [Vec<Span<'static>>; 3] = [
        vec![
            text::span(theme::fg("text").add_modifier(Modifier::BOLD), "Vanora"),
            text::span(theme::fg("dim"), format!("  v{version}")),
        ],
        resume,
        Vec::new(),
    ];
    let with_mark = width >= MARK_MIN_WIDTH;
    text_rows
        .into_iter()
        .enumerate()
        .filter(|(row, spans)| with_mark || !spans.is_empty() || *row == 0)
        .map(|(row, spans)| {
            let mut line = vec![text::plain(" ")];
            if with_mark {
                line.extend(mark_row(row));
                line.push(text::plain(" ".repeat(MARK_WIDTH - 9)));
            }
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
            5,
            "a blank row above and below the three mark rows"
        );
        assert!(is_blank(&lines[0]));
        assert!(is_blank(&lines[4]));
        assert!(row_text(&lines[1]).contains("Vanora"));
        assert!(row_text(&lines[1]).contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(row_text(&lines[3]).contains("commands"));
        assert!(
            row_text(&lines[1]).starts_with(" ██"),
            "the mark leads the wordmark: {:?}",
            row_text(&lines[1])
        );
    }

    #[test]
    fn a_narrow_document_drops_the_mark_but_keeps_the_text() {
        init_test_theme();
        let lines = header(&test_app(), 40);
        assert_eq!(
            row_text(&lines[1]).trim_start(),
            format!("Vanora  v{}", env!("CARGO_PKG_VERSION"))
        );
        assert!(!lines.iter().any(|line| row_text(line).contains('█')));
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
    fn each_resource_group_takes_one_aligned_row() {
        init_test_theme();
        let app = app_with_resources(vec![
            ("Context", vec!["AGENTS.md".to_owned()]),
            ("Skills", vec!["alpha".to_owned(), "beta".to_owned()]),
            ("Prompts", Vec::new()),
            ("Themes", vec!["dark".to_owned()]),
        ]);
        let lines = header(&app, 100);
        assert_eq!(lines.len(), 5 + 1 + 3, "a separator and one row per group");
        let rows = lines[5..8].iter().map(row_text).collect::<Vec<_>>();
        assert_eq!(rows[0].trim(), "context   AGENTS.md");
        assert_eq!(rows[1].trim(), "skills    alpha, beta");
        assert_eq!(rows[2].trim(), "themes    dark");
        let label = lines[5]
            .spans
            .iter()
            .find(|span| span.content == "context")
            .expect("the group label");
        assert_eq!(label.style.fg, theme::fg("mdHeading").fg);
        assert!(is_blank(&lines[8]), "the transcript follows a blank row");
    }

    #[test]
    fn a_long_resource_list_stays_one_row_and_is_clipped_to_the_width() {
        init_test_theme();
        let app = app_with_resources(vec![("Skills", names(40))]);
        let lines = header(&app, 100);
        let list = &lines[5];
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
    fn startup_resource_text_lists_every_name() {
        let catalog = names(10);
        assert_eq!(startup_resource_text(&catalog), catalog.join(", "));
        assert_eq!(startup_resource_text(&[]), "");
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
            3,
            "the mark's three rows and nothing else: {rows:?}"
        );
        assert!(rows[0].starts_with(" ██"), "{rows:?}");
        assert!(rows[0].contains(&format!("Vanora  v{}", env!("CARGO_PKG_VERSION"))));
        assert!(
            rows[1].contains("Resume with vanora --resume 0198-abcd"),
            "{rows:?}"
        );

        let unsaved = exit_banner(None, 100)
            .iter()
            .map(row_text)
            .collect::<Vec<_>>();
        assert!(unsaved[1].contains("not saved"), "{unsaved:?}");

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
