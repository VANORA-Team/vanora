//! Editor for the session model list.

#[cfg(test)]
use super::block::block;
use super::picker::{PickerBlock, PickerHint, SELECT_CURSOR, hint_content, muted_row};
use super::rows::{RowRun, clip_runs, query_row_runs, row_run, runs_row};
use crate::tui::{
    App, SCOPED_MODELS_VISIBLE, ScopedModelsEditor, ScopedModelsEditorItem, distinct_model_name,
    filtered_scoped_models_indices, keymap, model_with_provider, sanitize_single_line,
    scoped_selection_is_enabled,
};
#[cfg(test)]
use ratatui::text::Line;

/// The scoped-models editor's subtitle: what the list edits, without repeating the footer keys.
fn scoped_models_subtitle(app: &App) -> String {
    if !app.can_save_model_scope() {
        return "  Applies to this session.".to_owned();
    }
    format!(
        "  Session-only. {} to save to settings.",
        app.keymap.current().display_keys(keymap::MODELS_SAVE)
    )
}

/// pi's title over the scope editor: the accent colour and bold.
fn scoped_models_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "Model Configuration");
    title.bold = true;
    vec![title]
}

/// One scoped-models row: the cursor, the check, the id with its provider, and the distinct name.
///
/// The id, the cursor and the check take the accent colour on the selected row; the name and the
/// provider stay muted, the way pi paints the row.
fn scoped_models_row_runs(
    item: &ScopedModelsEditorItem,
    enabled: bool,
    selected: bool,
    width: u16,
) -> Vec<RowRun> {
    let mut runs = Vec::new();
    runs.push(if selected {
        row_run(Some("accent"), SELECT_CURSOR)
    } else {
        row_run(None, "  ")
    });
    runs.push(if enabled {
        row_run(Some("accent"), "✓ ")
    } else {
        row_run(None, "  ")
    });
    let id = sanitize_single_line(&item.model_id);
    runs.push(if selected {
        row_run(Some("accent"), id)
    } else {
        row_run(None, id)
    });
    let provider = sanitize_single_line(&item.provider);
    if !provider.is_empty() {
        runs.push(row_run(Some("muted"), format!(" ({provider})")));
    }
    if let Some(name) = distinct_model_name(&item.key, &item.name) {
        runs.push(row_run(
            Some("muted"),
            format!(" · {}", sanitize_single_line(name)),
        ));
    }
    clip_runs(runs, usize::from(width.max(1)))
}

/// The name the editor's tail row shows: the catalog name, or the model id when it has none, with
/// the provider it comes from.
fn scoped_models_model_name(item: &ScopedModelsEditorItem) -> String {
    let name = if item.name.trim().is_empty() {
        &item.model_id
    } else {
        &item.name
    };
    model_with_provider(&item.provider, name)
}

/// The enabled count the footer ends with; `None` is the implicit all-models scope.
fn scoped_models_enabled_count(editor: &ScopedModelsEditor) -> String {
    let total = editor.items.len();
    let enabled = match editor.enabled_ids.as_deref() {
        None => total,
        Some(ids) => editor
            .items
            .iter()
            .filter(|item| ids.contains(&item.key))
            .count(),
    };
    format!("{enabled}/{total} enabled")
}

/// pi's combined footer row: every scope action, the enabled count, and the unsaved mark.
fn scoped_models_footer_runs(app: &App, editor: &ScopedModelsEditor, width: u16) -> Vec<RowRun> {
    let content = format!(
        "{} · {}",
        hint_content(app, &scoped_models_hints(app.can_save_model_scope())),
        scoped_models_enabled_count(editor)
    );
    let mut runs = vec![row_run(Some("dim"), content)];
    if editor.dirty && app.can_save_model_scope() {
        runs.push(row_run(Some("warning"), " (unsaved)"));
    }
    clip_runs(runs, usize::from(width.max(1)))
}

/// The scoped-models editor footer: toggle rows, bulk-select, reorder, save, and close.
fn scoped_models_hints(can_save: bool) -> Vec<PickerHint> {
    let mut hints: Vec<PickerHint> = vec![
        (&[keymap::SELECT_CONFIRM], "toggle"),
        (&[keymap::MODELS_ENABLE_ALL], "all"),
        (&[keymap::MODELS_CLEAR_ALL], "clear"),
        (&[keymap::MODELS_TOGGLE_PROVIDER], "provider"),
        (
            &[keymap::MODELS_REORDER_UP, keymap::MODELS_REORDER_DOWN],
            "reorder",
        ),
    ];
    if can_save {
        hints.push((&[keymap::MODELS_SAVE], "save"));
    }
    hints.push((&[keymap::SELECT_CANCEL], "close"));
    hints
}

#[cfg(test)]
pub(super) fn scoped_models_editor(app: &App, width: u16) -> Vec<Line<'static>> {
    block(scoped_models_editor_block(app, width).rows)
}

pub(super) fn scoped_models_editor_block(app: &App, width: u16) -> PickerBlock {
    let Some(editor) = &app.scoped_models_editor else {
        return PickerBlock::default();
    };
    let filtered = filtered_scoped_models_indices(&editor.items, &app.scoped_models_query);
    let selected = editor.selected.min(filtered.len().saturating_sub(1));
    let mut rows = PickerBlock::new([
        runs_row(scoped_models_title_runs()),
        muted_row(scoped_models_subtitle(app)),
        runs_row(query_row_runs(&app.scoped_models_query, width, true)),
    ]);
    if filtered.is_empty() {
        rows.push(muted_row("  No matching models"));
    } else {
        let start = selected
            .saturating_sub(SCOPED_MODELS_VISIBLE / 2)
            .min(filtered.len().saturating_sub(SCOPED_MODELS_VISIBLE));
        for (position, item_index) in filtered
            .iter()
            .copied()
            .enumerate()
            .skip(start)
            .take(SCOPED_MODELS_VISIBLE)
        {
            let item = &editor.items[item_index];
            let enabled = scoped_selection_is_enabled(editor.enabled_ids.as_deref(), &item.key);
            rows.push_item(
                [runs_row(scoped_models_row_runs(
                    item,
                    enabled,
                    position == selected,
                    width,
                ))],
                position,
                position == selected,
            );
        }
        if filtered.len() > SCOPED_MODELS_VISIBLE {
            rows.push(muted_row(format!(
                "  ({}/{})",
                selected + 1,
                filtered.len()
            )));
        }
        rows.push(muted_row(format!(
            "  Model Name: {}",
            scoped_models_model_name(&editor.items[filtered[selected]])
        )));
    }
    rows.push(runs_row(scoped_models_footer_runs(app, editor, width)));
    rows
}
