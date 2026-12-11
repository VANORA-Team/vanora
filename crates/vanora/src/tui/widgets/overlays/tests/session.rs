use super::super::session::session_picker;
use super::fixtures::{app_with, row_text, session_items, session_picker_state};
use crate::tui::widgets::init_test_theme;
use crate::tui::{LineEditor, SessionScope};
use std::path::PathBuf;

#[test]
fn session_picker_query_and_scope_filter_the_rows() {
    init_test_theme();
    let mut items = session_items(3);
    items[0].cwd = Some(PathBuf::from("/work/other"));
    for item in items.iter_mut().skip(1) {
        item.cwd = Some(PathBuf::from("/work/project"));
    }
    let mut picker = session_picker_state(items, 0, None);
    picker.query = LineEditor::at_end("SESSION 2");
    picker.refilter();
    picker.scope = SessionScope::Current;
    picker.refilter();
    picker.current_dir = Some(PathBuf::from("/work/project"));
    picker.refilter();
    let app = app_with(|app| app.session_picker = Some(picker));

    let rows = session_picker(&app, 80);
    let body = rows.iter().map(row_text).collect::<Vec<_>>();
    assert!(
        body[5].starts_with("› session 2"),
        "the filtered match is the selected row: {:?}",
        body[5]
    );
    assert!(
        !body
            .iter()
            .any(|row| row.contains("session 0") || row.contains("session 1")),
        "the scope and query hide the other sessions: {body:?}"
    );
}
