use super::super::branch::branch_picker;
use super::super::models::model_picker;
use super::super::session::session_picker;
use super::fixtures::{
    app_with, model_items, query_row, row_text, session_items, session_picker_state, session_tree,
    tree_items, tree_picker_app, tree_query_row,
};
use crate::tui::widgets::{init_test_theme, text};
use crate::tui::{LineEditor, SessionTreeFilter};
use ratatui::style::Modifier;

#[test]
fn picker_query_rows_paint_the_cursor_at_the_cursor() {
    init_test_theme();

    let model = app_with(|app| {
        app.model_picker = Some(app.model_picker_with(model_items(2), LineEditor::at("abc", 1), 0));
    });
    let rows = model_picker(&model, 40);
    let row = query_row(&rows);
    assert_eq!(row_text(row), "> abc");
    assert_eq!(row.spans[2].content.as_ref(), "b");
    assert!(
        row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
        "the grapheme under the cursor is the block: {row:?}"
    );

    let session = app_with(|app| {
        let mut picker = session_picker_state(session_items(2), 0, None);
        picker.query = LineEditor::at("abc", 1);
        picker.refilter();
        app.session_picker = Some(picker);
    });
    let rows = session_picker(&session, 40);
    let row = query_row(&rows);
    assert_eq!(row_text(row), "> abc");
    assert_eq!(row.spans[2].content.as_ref(), "b");
    assert!(
        row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
        "the session query cursor splits the text at its index: {row:?}"
    );

    let mut tree_state = session_tree(SessionTreeFilter::Default, "abc", false);
    tree_state.search_query = LineEditor::at("abc", 1);
    let tree = tree_picker_app(tree_items(2), 0, tree_state);
    let rows = branch_picker(&tree, 40);
    let row = tree_query_row(&rows);
    assert_eq!(row_text(row), "  Type to search: abc");
    assert_eq!(row.spans[2].content.as_ref(), "b");
    assert!(
        row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
        "the tree query cursor splits the text at its index: {row:?}"
    );
}

#[test]
fn picker_query_rows_pan_long_queries_to_keep_the_cursor_visible() {
    init_test_theme();
    let long = "0123456789".repeat(6);

    let model = app_with(|app| {
        app.model_picker =
            Some(app.model_picker_with(model_items(2), LineEditor::at_end(long.clone()), 0));
    });
    let rows = model_picker(&model, 20);
    let row = query_row(&rows);
    assert_eq!(text::line_width(row), 20, "the query row stays on one row");
    assert!(
        !row_text(row).starts_with("> 0123"),
        "the head of the query scrolls out to keep the cursor visible: {:?}",
        row_text(row)
    );
    assert!(
        row.spans
            .last()
            .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
        "the cursor stays at the end of the scrolled row"
    );

    let model = app_with(|app| {
        app.model_picker =
            Some(app.model_picker_with(model_items(2), LineEditor::at(long.clone(), 0), 0));
    });
    let rows = model_picker(&model, 20);
    let row = query_row(&rows);
    assert_eq!(text::line_width(row), 20);
    assert!(
        row_text(row).starts_with("> 0123456789"),
        "the cursor at the start keeps the head of the query: {:?}",
        row_text(row)
    );

    let session = app_with(|app| {
        let mut picker = session_picker_state(session_items(2), 0, None);
        picker.query = LineEditor::at_end(long.clone());
        picker.refilter();
        app.session_picker = Some(picker);
    });
    let rows = session_picker(&session, 20);
    let row = query_row(&rows);
    assert_eq!(text::line_width(row), 20);
    assert!(
        !row_text(row).starts_with("> 0123"),
        "the session query pan keeps the cursor visible: {:?}",
        row_text(row)
    );

    let mut tree_state = session_tree(SessionTreeFilter::Default, "", false);
    tree_state.search_query = LineEditor::at_end(long);
    let tree = tree_picker_app(tree_items(2), 0, tree_state);
    let rows = branch_picker(&tree, 20);
    let row = tree_query_row(&rows);
    assert!(
        text::line_width(row) <= 20,
        "the tree search row stays inside the width"
    );
    assert!(
        !row_text(row).starts_with("  Type to search: 0123"),
        "the tree query pan keeps the cursor visible: {:?}",
        row_text(row)
    );
}
