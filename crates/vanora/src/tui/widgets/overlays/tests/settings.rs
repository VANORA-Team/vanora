use super::super::theme::theme_picker;
use super::fixtures::{app_with, row_text};
use crate::tui::widgets::{init_test_theme, text};
use crate::tui::{ThemePicker, theme};
use ratatui::text::Line;

/// The theme picker over the settings the initialized theme manager reports, with `selected`
/// on the row that lists `setting`. Row 0 is the leading blank row and row 1 the title, so the
/// first item lands on row 2.
fn theme_picker_rows(selected: usize, width: u16) -> Vec<Line<'static>> {
    let app = app_with(|app| {
        app.theme_picker = Some(ThemePicker::new(theme::available_settings(), selected));
    });
    theme_picker(&app, width)
}

#[test]
fn theme_picker_clips_its_rows_to_the_terminal_width() {
    init_test_theme();
    let rows = theme_picker_rows(2, 20);
    assert_eq!(
        row_text(&rows[2]),
        "    system          ",
        "a 20-column terminal keeps only the label column"
    );
    assert_eq!(
        row_text(&rows[4]),
        format!("→ ✓ dark{}", " ".repeat(12)),
        "the current row clips its check label to the label column"
    );
    for row in &rows {
        assert!(
            text::line_width(row) <= 20,
            "a narrow terminal clips every theme picker row: {:?}",
            row_text(row)
        );
    }

    let rows = theme_picker_rows(2, 10);
    assert_eq!(row_text(&rows[2]), "    system");
    assert_eq!(row_text(&rows[4]), "→ ✓ dark  ");
}
