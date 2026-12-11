use super::super::models::model_picker;
use super::fixtures::scoped_models;
use super::fixtures::{app_with, model_items, row_text};
use crate::tui::LineEditor;
use crate::tui::ModelScope;
use crate::tui::widgets::init_test_theme;

#[test]
fn model_picker_scope_lists_only_scoped_models() {
    init_test_theme();
    let app = app_with(|app| {
        app.scoped_models = scoped_models(&["test-provider/model-0", "test-provider/model-2"]);
        app.model_picker_scope = ModelScope::Scoped;
        app.model_picker = Some(app.model_picker_with(model_items(4), LineEditor::default(), 0));
    });
    let rows = model_picker(&app, 80);
    assert_eq!(row_text(&rows[2]), "Scope: all | scoped");
    assert_eq!(row_text(&rows[3]), ">  ");
    let body = rows.iter().map(row_text).collect::<Vec<_>>();
    assert!(
        body.iter()
            .any(|row| row.contains("model-0 (test-provider)"))
            && body
                .iter()
                .any(|row| row.contains("model-2 (test-provider)")),
        "the scoped models stay listed: {body:?}"
    );
    assert!(
        !body
            .iter()
            .any(|row| row.contains("model-1") || row.contains("model-3")),
        "models outside the scope are hidden: {body:?}"
    );
}
