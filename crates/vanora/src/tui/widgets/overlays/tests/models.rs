use super::super::block::block;
use super::super::models::model_picker;
use super::super::models::model_picker_block;
use super::super::transcript_dock;
use super::fixtures::{app_with, model_item, model_items, row_text, rows_text};
use super::fixtures::{query_row, scoped_models, test_app};
use crate::tui::LineEditor;
use crate::tui::widgets::init_test_theme;
use crate::tui::widgets::text;
use crate::tui::{ModelCatalogRefreshRequest, ModelScope, theme};
use ratatui::style::Modifier;

#[test]
fn a_current_model_change_changes_the_dock_rows() {
    let mut app = app_with(|app| {
        app.model_picker = Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
        app.current_model_value = Some("test-provider/model-0".to_owned());
    });
    let before = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);

    app.current_model_value = Some("test-provider/model-1".to_owned());
    let after = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
    assert_ne!(before, after, "the check mark follows the current model");
}

#[test]
fn model_picker_marks_the_default_model() {
    init_test_theme();
    let app = app_with(|app| {
        app.default_model_value = Some("test-provider/model-1".to_owned());
        app.model_picker = Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
    });
    let rows = model_picker(&app, 80);
    let default_row = rows
        .iter()
        .find(|row| row_text(row).contains("model-1 (test-provider)"))
        .expect("the default model row is visible");
    assert!(
        row_text(default_row).trim_end().ends_with("· default"),
        "the default marker trails the row: {:?}",
        row_text(default_row)
    );
    let other_row = rows
        .iter()
        .find(|row| row_text(row).contains("model-0 (test-provider)"))
        .expect("the other model row is visible");
    assert!(
        !row_text(other_row).contains("default"),
        "only the default model carries the marker: {:?}",
        row_text(other_row)
    );

    let app = app_with(|app| {
        app.default_model_value = Some("test-provider/model-0".to_owned());
        app.model_picker = Some(app.model_picker_with(
            vec![model_item("test-provider/model-0", "")],
            LineEditor::default(),
            0,
        ));
    });
    let rows = model_picker(&app, 80);
    assert!(
        row_text(&rows[4])
            .trim_end()
            .ends_with("model-0 (test-provider) · default"),
        "an empty name adds nothing between the provider and the default marker: {:?}",
        row_text(&rows[4])
    );
}

#[test]
fn model_picker_rows_use_model_id_name_provider_and_default_marker() {
    init_test_theme();
    let app = app_with(|app| {
        app.current_model_value = Some("test-provider/model-0".to_owned());
        app.default_model_value = Some("test-provider/model-1".to_owned());
        app.model_picker = Some(app.model_picker_with(
            vec![
                model_item("test-provider/model-0", "Model 0"),
                model_item("test-provider/model-1", "Fancy Model"),
                model_item("test-provider/org/model-2", "Org Model 2"),
            ],
            LineEditor::default(),
            1,
        ));
    });
    let rows = model_picker(&app, 80);

    assert_eq!(
        row_text(&rows[4]),
        "  ✓ model-0 (test-provider)",
        "the current model leads with its provider in parentheses, and a name that only \
         restates its id is left out"
    );
    assert_eq!(
        row_text(&rows[5]).trim_end(),
        "→   model-1 (test-provider) · Fancy Model · default",
        "a distinct name follows the provider and the default marker trails the row"
    );
    assert_eq!(
        row_text(&rows[6]),
        "    org/model-2 (test-provider)",
        "the model id is everything after the first slash, whose name restates it"
    );
}

#[test]
fn model_picker_tail_rows_show_the_selected_model_name() {
    init_test_theme();
    let app = app_with(|app| {
        app.model_picker = Some(app.model_picker_with(model_items(3), LineEditor::default(), 1));
    });
    let rows = model_picker(&app, 80);
    let body = rows.iter().map(row_text).collect::<Vec<_>>();
    let name_row = body
        .iter()
        .position(|row| row.starts_with("  Model Name: "))
        .expect("the tail carries the selected model name");
    assert_eq!(body[name_row], "  Model Name: Model 1 (test-provider)");
    assert_eq!(
        rows[name_row].spans[0].style,
        theme::fg("muted"),
        "the model name row is muted"
    );
    assert!(
        body[name_row + 1].starts_with("  type filter") && body[name_row + 1].ends_with("cancel"),
        "the model name row sits above the footer: {:?}",
        body[name_row + 1]
    );

    let app = app_with(|app| {
        app.model_picker = Some(app.model_picker_with(Vec::new(), LineEditor::default(), 0));
    });
    let rows = model_picker(&app, 80);
    let body = rows.iter().map(row_text).collect::<Vec<_>>();
    assert!(
        !body.iter().any(|row| row.contains("Model Name:")),
        "an empty list has no model name row: {body:?}"
    );
    assert!(
        body.iter().any(|row| row == "  No matching models"),
        "the empty list keeps its own row: {body:?}"
    );
}

#[test]
fn model_picker_tail_rows_show_the_catalog_refresh_state() {
    init_test_theme();
    let app = app_with(|app| {
        app.model_catalog_refresh = Some(ModelCatalogRefreshRequest {
            request_id: 1,
            provider: "test-provider".to_owned(),
        });
        app.model_picker = Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
    });
    let rows = model_picker(&app, 80);
    let body = rows.iter().map(row_text).collect::<Vec<_>>();
    let refreshing = body
        .iter()
        .position(|row| row == "  Refreshing model catalogs…")
        .expect("the refresh in flight is listed");
    assert_eq!(
        rows[refreshing].spans[0].style,
        theme::fg("muted"),
        "the refresh row is muted"
    );

    let app = app_with(|app| {
        app.status = "Model catalog refresh failed: network unavailable".to_owned();
        app.model_picker = Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
    });
    let rows = model_picker(&app, 80);
    let failed = rows
        .iter()
        .find(|row| row_text(row).starts_with("Model catalog refresh failed"))
        .expect("the failure is listed");
    assert_eq!(
        row_text(failed),
        "Model catalog refresh failed: network unavailable"
    );
    assert_eq!(
        failed.spans[0].style,
        theme::fg("error"),
        "the failure row is painted in the error color"
    );
}

#[test]
fn model_picker_warns_without_a_scoped_model_list() {
    init_test_theme();
    let app = app_with(|app| {
        app.model_picker = Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
    });
    let rows = model_picker(&app, 120);
    let body = rows.iter().map(row_text).collect::<Vec<_>>();
    assert_eq!(
        body[2], "Only showing models from configured providers. Use /login to add providers.",
        "the picker warns above the query when the session has no scoped list"
    );
    assert_eq!(
        rows[2].spans[0].style,
        theme::fg("warning"),
        "the warning is painted in the warning color"
    );
    assert!(
        !body.iter().any(|row| row.contains("Scope:")),
        "a session without a scoped list shows no scope row: {body:?}"
    );
}

#[test]
fn model_picker_scope_row_has_no_indent() {
    init_test_theme();
    let app = app_with(|app| {
        app.scoped_models = scoped_models(&["test-provider/model-0", "test-provider/model-1"]);
        app.model_picker_scope = ModelScope::All;
        app.model_picker = Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
    });
    let rows = model_picker(&app, 80);
    assert_eq!(row_text(&rows[2]), "Scope: all | scoped");
    assert!(
        !rows
            .iter()
            .any(|row| row_text(row).contains("configured providers")),
        "a session with a scoped list keeps the scope row instead of the warning"
    );
}

#[test]
fn model_picker_filter_row_renders_a_block_cursor_and_clips_to_width() {
    init_test_theme();
    let app = app_with(|app| {
        app.model_picker =
            Some(app.model_picker_with(model_items(3), LineEditor::at_end("mod"), 0));
    });
    let rows = model_picker(&app, 80);
    let row = query_row(&rows);
    assert_eq!(row_text(row), "> mod ");
    let cursor = row.spans.last().expect("the cursor space is a span");
    assert_eq!(cursor.content.as_ref(), " ");
    assert!(
        cursor.style.add_modifier.contains(Modifier::REVERSED),
        "the cursor space is reverse video: {:?}",
        cursor.style
    );

    let app = app_with(|app| {
        app.model_picker =
            Some(app.model_picker_with(model_items(3), LineEditor::at_end("x".repeat(100)), 0));
    });
    let rows = model_picker(&app, 20);
    let row = query_row(&rows);
    assert_eq!(
        text::line_width(row),
        20,
        "the input stays on one row and clips to the width"
    );
    assert!(
        row.spans
            .last()
            .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
        "the clipped input still ends with the cursor"
    );
}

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

#[test]
fn model_picker_block_falls_back_when_selected_index_is_out_of_bounds() {
    init_test_theme();
    let mut app = test_app();
    let mut picker = app.model_picker_with(model_items(2), LineEditor::default(), 0);
    picker.selected = 99;
    app.model_picker = Some(picker);
    let rendered = block(model_picker_block(&app, 60).rows)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Model Name:"), "{rendered}");
}
