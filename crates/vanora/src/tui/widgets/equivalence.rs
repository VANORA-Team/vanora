//! Equivalence oracle for the ANSI → ratatui row migration.
//!
//! A migrated row has to paint the same cells the ANSI string used to paint.
//! [`assert_same_row`] is the gate every migration slice runs its rows through;
//! the `legacy_*` builders in the tests are frozen copies of the ANSI
//! implementations those rows replaced.

use ratatui::{buffer::Buffer, layout::Rect, text::Line};

use crate::tui::paint;

/// The cells the production line painter paints for `line` in a one-row area of `width`.
pub(crate) fn buffer_from_line(line: &Line<'static>, width: u16) -> Buffer {
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, 1));
    paint::paint_text_line(&mut buffer, 0, line);
    buffer
}

/// The cells the frozen ANSI painter paints for a row string in a `width` row.
pub(crate) fn buffer_from_ansi(row: &str, width: u16) -> Buffer {
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, 1));
    paint::paint_row(&mut buffer, 0, row);
    buffer
}

/// Panics on the first cell where `line` and `ansi` disagree.
#[track_caller]
pub(crate) fn assert_same_row(label: &str, line: &Line<'static>, ansi: &str, width: u16) {
    let rendered = buffer_from_line(line, width);
    let legacy = buffer_from_ansi(ansi, width);
    assert_same_cells(
        label,
        &row_cells(&rendered, 0, width),
        &row_cells(&legacy, 0, width),
    );
}

/// Panics on the first cell where `lines` and the legacy ANSI `rows` disagree.
///
/// Extra rows on either side are a failure: the migrated pipeline has to produce the same rows the
/// ANSI string wrapped into.
#[track_caller]
pub(crate) fn assert_same_rows(label: &str, lines: &[Line<'static>], rows: &[String], width: u16) {
    assert_eq!(
        lines.len(),
        rows.len(),
        "{label}: row count changed ({} lines vs {} ANSI rows)",
        lines.len(),
        rows.len()
    );
    for (index, (line, ansi)) in lines.iter().zip(rows).enumerate() {
        assert_same_row(&format!("{label} row {index}"), line, ansi, width);
    }
}

/// Panics on the first cell where two line lists disagree, row by row.
#[track_caller]
pub(crate) fn assert_same_lines(
    label: &str,
    left: &[Line<'static>],
    right: &[Line<'static>],
    width: u16,
) {
    assert_eq!(left.len(), right.len(), "{label}: row count");
    for (index, (left, right)) in left.iter().zip(right).enumerate() {
        let left = buffer_from_line(left, width);
        let right = buffer_from_line(right, width);
        assert_same_cells(
            &format!("{label}[{index}]"),
            &row_cells(&left, 0, width),
            &row_cells(&right, 0, width),
        );
    }
}

#[track_caller]
fn assert_same_cells(
    label: &str,
    rendered: &[ratatui::buffer::Cell],
    legacy: &[ratatui::buffer::Cell],
) {
    for (column, (cell, legacy_cell)) in rendered.iter().zip(legacy).enumerate() {
        if cell.symbol() == legacy_cell.symbol()
            && cell.fg == legacy_cell.fg
            && cell.bg == legacy_cell.bg
            && cell.modifier == legacy_cell.modifier
        {
            continue;
        }
        panic!(
            "{label}: column {column} differs\n  line: {:?} fg {:?} bg {:?} modifiers {:?}\n  ansi: {:?} fg {:?} bg {:?} modifiers {:?}\n  line row: {:?}\n  ansi row: {:?}",
            cell.symbol(),
            cell.fg,
            cell.bg,
            cell.modifier,
            legacy_cell.symbol(),
            legacy_cell.fg,
            legacy_cell.bg,
            legacy_cell.modifier,
            cells_text(rendered),
            cells_text(legacy),
        );
    }
}

fn row_cells(buffer: &Buffer, row: u16, width: u16) -> Vec<ratatui::buffer::Cell> {
    (0..width)
        .map(|column| buffer[(column, row)].clone())
        .collect()
}

fn cells_text(cells: &[ratatui::buffer::Cell]) -> String {
    cells.iter().map(|cell| cell.symbol()).collect()
}

/// An app that carries only what the chrome rows read.
pub(crate) fn test_app() -> crate::tui::App {
    crate::tui::App::new("test-provider", None, "test-model", String::new(), None)
}

/// A tab that carries only what the chrome rows read.
pub(crate) fn test_tab(id: usize, title: &str, state: crate::tui::RunState) -> crate::tui::Tab {
    let (prompt_tx, _prompt_rx) = tokio::sync::mpsc::unbounded_channel();
    let (queue_tx, _queue_rx) = tokio::sync::mpsc::unbounded_channel();
    let (dequeue_tx, _dequeue_rx) = tokio::sync::mpsc::unbounded_channel();
    let (setting_tx, _setting_rx) = tokio::sync::mpsc::unbounded_channel();
    let (cancel_tx, _cancel_rx) = tokio::sync::watch::channel(crate::tui::CancelCommand::Idle);
    let mut app = test_app();
    app.state = state;
    crate::tui::Tab {
        id,
        title: title.to_owned(),
        app,
        autocomplete_root: None,
        git_branch: None,
        session_reader: None,
        session_name_control: None,
        local_resources: None,
        session_store: None,
        session_id: None,
        bash_control: crate::tui::BashControlHandle::default(),
        queue_control: None,
        host: None,
        remote_session_id: None,
        remote_workspace: None,
        prompt_tx: Some(prompt_tx),
        queue_tx,
        dequeue_tx,
        setting_tx,
        remote_interaction_tx: None,
        cancel_tx,
        worker: None,
        interaction_worker: None,
    }
}
