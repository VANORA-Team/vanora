//! The rows that open the transcript document: the Vanora wordmark, version, the global key hints,
//! and the onboarding lines.

use ratatui::text::Line;

use crate::{App, keymap, theme, widgets::text};

/// The rows that open the transcript: a blank row, the Vanora wordmark with the version, the
/// compact key hints, the startup-help hint, a blank row, and the onboarding line, then two rows per
/// non-empty startup resource group (the `[Name]` title and its dim list), a blank row between the
/// groups, and a closing blank row. Pi spaces the startup block off the rows around it the same way.
/// `quietStartup` returns no rows at all, the blank rows included, so the progress summary follows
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
        "Press {} to show full startup help and loaded resources.",
        keymap.display_keys(keymap::TOOLS_EXPAND)
    );
    let mut lines = vec![
        text::line(Vec::new()),
        text::line(vec![
            text::plain(" "),
            text::span(theme::fg("accent"), "Vanora"),
            text::plain("  "),
            text::span(theme::fg("dim"), format!("v{version}")),
        ]),
        text::line(vec![text::plain(" "), text::span(theme::fg("muted"), hint)]),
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
    for (index, (label, names)) in app
        .startup_resources
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .enumerate()
    {
        if index > 0 {
            lines.push(text::line(Vec::new()));
        }
        lines.push(text::line(vec![text::span(
            theme::fg("mdHeading"),
            format!("[{label}]"),
        )]));
        lines.push(text::line(vec![text::span(
            theme::fg("dim"),
            format!("  {}", startup_resource_text(names)),
        )]));
    }
    lines.push(text::line(Vec::new()));
    lines
}

/// One resource group's dim list row content: every name joined with `, `.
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
    fn startup_block_is_spaced_off_the_rows_around_it() {
        init_test_theme();
        let lines = header(&test_app());
        assert_eq!(
            lines.len(),
            7,
            "a blank row above and below the five text rows"
        );
        assert!(
            is_blank(&lines[0]),
            "the tab strip is followed by a blank row"
        );
        assert!(
            is_blank(&lines[6]),
            "the progress summary follows a blank row"
        );
        assert!(
            [1, 2, 3, 5].iter().all(|index| !is_blank(&lines[*index])),
            "the wordmark, key hints, help hint, and onboarding stay in between"
        );
        assert!(
            is_blank(&lines[4]),
            "the onboarding line keeps its blank row above"
        );
    }

    #[test]
    fn quiet_startup_takes_no_rows_at_all() {
        init_test_theme();
        let mut app = test_app();
        app.quiet_startup = true;
        assert!(header(&app).is_empty(), "no rows, so the blank rows go too");
    }

    #[test]
    fn each_resource_group_takes_a_title_row_and_an_indented_dim_list_row() {
        init_test_theme();
        let app = app_with_resources(vec![
            ("Context", vec!["AGENTS.md".to_owned()]),
            ("Skills", vec!["alpha".to_owned(), "beta".to_owned()]),
            ("Prompts", Vec::new()),
            ("Themes", vec!["dark".to_owned()]),
        ]);
        let lines = header(&app);
        assert_eq!(
            lines.len(),
            7 + 3 * 2 + 2,
            "two rows and a separator per group"
        );
        assert_eq!(row_text(&lines[6]), "[Context]");
        assert_eq!(lines[6].spans[0].style.fg, theme::fg("mdHeading").fg);
        assert_eq!(row_text(&lines[7]), "  AGENTS.md");
        assert_eq!(lines[7].spans[0].style.fg, theme::fg("dim").fg);
        assert!(is_blank(&lines[8]), "a blank row separates the groups");
        assert_eq!(row_text(&lines[9]), "[Skills]");
        assert_eq!(row_text(&lines[10]), "  alpha, beta");
        assert!(is_blank(&lines[11]));
        assert_eq!(row_text(&lines[12]), "[Themes]");
        assert_eq!(row_text(&lines[13]), "  dark");
        assert!(
            is_blank(&lines[14]),
            "the progress summary follows a blank row"
        );
    }

    #[test]
    fn a_long_resource_list_stays_one_row_and_is_clipped_to_the_width() {
        init_test_theme();
        let app = app_with_resources(vec![("Skills", names(40))]);
        let lines = header(&app);
        assert_eq!(lines.len(), 7 + 2, "no name cap adds no row");
        let list = &lines[7];
        let full = row_text(list);
        assert!(full.starts_with("  name-0, name-1"));
        assert!(full.ends_with("name-39"));
        assert!(
            crate::display_width(&full) > 20,
            "the row is wider than the terminal it is painted into"
        );
        assert_eq!(
            painted_row(list, 20),
            full.chars().take(20).collect::<String>(),
            "the row is clipped at the right edge, not wrapped or shortened"
        );
    }

    #[test]
    fn startup_resource_text_lists_every_name() {
        let catalog = names(10);
        assert_eq!(startup_resource_text(&catalog), catalog.join(", "));
        assert_eq!(startup_resource_text(&[]), "");
    }
}
