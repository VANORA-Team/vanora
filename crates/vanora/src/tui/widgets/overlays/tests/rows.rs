use super::super::picker::select_row;
use super::fixtures::row_text;
use crate::tui::widgets::{init_test_theme, text};

#[test]
fn select_rows_use_pis_two_column_item_format() {
    init_test_theme();
    assert_eq!(
        row_text(&select_row("dark", "Dark theme", true, 80)),
        format!("→ dark{}Dark theme{}", " ".repeat(30), " ".repeat(34)),
        "the selected row is marked, starts the description column and is padded"
    );
    assert_eq!(
        row_text(&select_row("dark", "Dark theme", false, 80)),
        format!("  dark{}Dark theme", " ".repeat(30)),
        "an unselected row keeps the same label column"
    );
    assert_eq!(
        row_text(&select_row("dark", "Dark theme", false, 40)),
        format!("  dark{}", " ".repeat(28)),
        "a 40-column terminal leaves out the description column"
    );
    let selected = select_row("dark", "Dark theme", true, 40);
    assert_eq!(
        text::line_width(&selected),
        40,
        "the selected row is padded to the full width"
    );
    assert_eq!(
        row_text(&select_row(
            "a-long-label-that-overflows-the-column",
            "detail",
            false,
            20,
        )),
        "  a-long-label-that-",
        "a narrow terminal clips the label column and drops the description"
    );
    let narrow = select_row("dark", "Dark theme", true, 10);
    assert_eq!(text::line_width(&narrow), 10);
    assert_eq!(row_text(&narrow), "→ dark    ");
}
