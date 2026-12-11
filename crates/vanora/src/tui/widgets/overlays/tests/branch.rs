use super::super::branch::branch_picker;
use super::fixtures::{
    row_text, session_tree, tree_first_item_index, tree_item, tree_items, tree_picker_app,
};
use crate::tui::widgets::init_test_theme;
use crate::tui::{SessionTreeFilter, display_width};

#[test]
fn tree_help_wraps_instead_of_clipping_a_narrow_terminal() {
    init_test_theme();
    let app = tree_picker_app(
        tree_items(3),
        0,
        session_tree(SessionTreeFilter::Default, "", false),
    );
    let rows = branch_picker(&app, 60);
    let help = rows
        .iter()
        .map(row_text)
        .filter(|row| row.contains("move") || row.contains("branch") || row.contains("cycle"))
        .collect::<Vec<_>>();
    assert!(
        help.len() > 1,
        "the help wraps instead of clipping: {help:?}"
    );
    for row in &help {
        assert!(
            display_width(row) <= 60,
            "a wrapped help row stays inside the width: {row:?}"
        );
        assert!(row.starts_with("  "), "every help row keeps the indent");
    }
    let joined = rows.iter().map(row_text).collect::<Vec<_>>().join(" ");
    for expected in [
        "↑/↓ move",
        "ctrl+←/→ branch",
        "shift+t label time",
        "cycle ctrl+o/shift+ctrl+o",
    ] {
        assert!(joined.contains(expected), "the help carries {expected:?}");
    }
}

#[test]
fn tree_rows_pan_horizontally_instead_of_clipping_the_entry_text() {
    init_test_theme();
    let prefix = format!("{}├─ ", "│   ".repeat(12));
    let deep = tree_item(&prefix, "deep entry", None);
    let shallow = tree_item("", "shallow entry", None);
    let app = tree_picker_app(
        vec![shallow, deep],
        1,
        session_tree(SessionTreeFilter::Default, "", false),
    );

    let rows = branch_picker(&app, 40);
    let deep_row = &rows[tree_first_item_index(&rows)];
    assert!(
        row_text(deep_row).starts_with("› "),
        "the fixed gutter stays visible while the body pans"
    );
    assert!(
        row_text(deep_row).contains("deep entry"),
        "the panned row keeps the entry text: {:?}",
        row_text(deep_row)
    );
    assert!(
        !row_text(deep_row).contains(&prefix),
        "the body panned left instead of clipping the entry text"
    );
    assert!(
        display_width(&row_text(deep_row)) <= 40,
        "the panned row stays inside the width"
    );

    let app = tree_picker_app(
        vec![tree_item("", "shallow entry", None)],
        0,
        session_tree(SessionTreeFilter::Default, "", false),
    );
    let rows = branch_picker(&app, 40);
    let first = tree_first_item_index(&rows);
    assert_eq!(
        row_text(&rows[first]),
        "› shallow entry",
        "a selected row whose body fits keeps the whole body"
    );
}
