//! Equivalence oracle for the ANSI → ratatui row migration.
//!
//! A migrated row has to paint the same cells the ANSI string used to paint.
//! [`assert_same_row`] is the gate every migration slice runs its rows through;
//! the `legacy_*` builders in the tests are frozen copies of the ANSI
//! implementations those rows replaced.

use ratatui::{buffer::Buffer, layout::Rect, text::Line};

use crate::paint;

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
pub(crate) fn test_app() -> crate::App {
    crate::App::new("test-provider", None, "test-model", String::new(), None)
}

/// A tab that carries only what the chrome rows read.
pub(crate) fn test_tab(id: usize, title: &str, state: crate::RunState) -> crate::Tab {
    let (prompt_tx, _prompt_rx) = tokio::sync::mpsc::unbounded_channel();
    let (queue_tx, _queue_rx) = tokio::sync::mpsc::unbounded_channel();
    let (dequeue_tx, _dequeue_rx) = tokio::sync::mpsc::unbounded_channel();
    let (setting_tx, _setting_rx) = tokio::sync::mpsc::unbounded_channel();
    let (cancel_tx, _cancel_rx) = tokio::sync::watch::channel(crate::CancelCommand::Idle);
    let mut app = test_app();
    app.state = state;
    crate::Tab {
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
        bash_control: crate::BashControlHandle::default(),
        queue_control: None,
        host: None,
        remote_session_id: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        App, RunState, TodoStatus, goal_panel_lines,
        image_protocol::ImageProtocol,
        plan_step_line, theme,
        widgets::{init_test_theme, progress},
    };

    #[test]
    fn progress_panel_paints_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, app) in progress_panel_fixtures() {
            let lines = progress::progress_panel(&app);
            let legacy = legacy_progress_panel(&app);
            assert_eq!(lines.len(), legacy.len(), "{label}: row count changed");
            for width in [40u16, 80, 120] {
                for (index, (line, ansi)) in lines.iter().zip(&legacy).enumerate() {
                    assert_same_row(
                        &format!("progress panel {label} row {index} width {width}"),
                        line,
                        ansi,
                        width,
                    );
                    cases += 1;
                }
            }
        }
        assert_eq!(cases, 93);
    }

    #[test]
    fn wrap_ansi_paints_the_same_cells_as_wrap_text() {
        init_test_theme();
        let link = "\x1b]8;;https://example.com\x1b\\click here\x1b]8;;\x1b\\";
        let fixtures: Vec<(&str, String)> = vec![
            ("plain", "hello world".to_owned()),
            ("word boundaries", "alpha beta gamma".to_owned()),
            ("dropped wrap spaces", "one two three four five".to_owned()),
            ("cjk", "日本語の文章です".to_owned()),
            ("styled word wrap", "\x1b[31mhello world\x1b[0m".to_owned()),
            (
                "styled and bold",
                "\x1b[1;4mmixed \x1b[31mstyled text that wraps\x1b[0m".to_owned(),
            ),
            ("hyperlink", format!("a {link} b")),
            ("hyperlink wrap", link.to_owned()),
            (
                "tab in a styled code block",
                "\x1b[48;5;236mfn main() {\n\tprintln!(\"tabs\");\n}\x1b[0m".to_owned(),
            ),
            ("wide graphemes", "日本語のテキストです".to_owned()),
            ("emoji", "smile 😀 emoji 😀 wrap".to_owned()),
            (
                "embedded newlines",
                "first line\nsecond line that wraps\n\nfourth".to_owned(),
            ),
            (
                "transcript shaped",
                format!(
                    "\x1b[38;5;6m╭─ Session 1 ─╮\x1b[0m\n\n\x1b[2mthinking about\x1b[0m the next step\n\n{link}\n\n\x1b[48;5;236mcode\tblock\x1b[0m"
                ),
            ),
            ("empty", String::new()),
        ];

        let mut cases = 0;
        for (label, text) in &fixtures {
            for width in [6usize, 10, 24, 40, 80] {
                assert_same_rows(
                    &format!("wrap_ansi {label} width {width}"),
                    &crate::widgets::text::wrap_ansi(text, width),
                    &crate::wrap_text(text, width),
                    width as u16,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 70);
    }

    #[test]
    fn from_ansi_splits_rows_the_way_the_ansi_string_does() {
        init_test_theme();
        let text =
            "\x1b[31mred\x1b[0m\n\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\n\tafter";
        let lines = crate::widgets::text::from_ansi(text);
        let rows = text.split('\n').map(str::to_owned).collect::<Vec<_>>();

        assert_same_rows("from_ansi", &lines, &rows, 24);
    }

    #[test]
    fn user_message_rows_carry_the_osc133_zones() {
        use ratatui::{Terminal, backend::TestBackend};

        init_test_theme();
        let mut app = test_app();
        app.transcript = crate::Transcript::default();
        crate::append_user_transcript_message(&mut app.transcript, "first question", "");
        app.transcript.push_str("assistant answer\n");
        crate::append_user_transcript_message(&mut app.transcript, "one liner", "");
        let tabs = vec![test_tab(1, "Session 1", RunState::Editing)];
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).expect("test terminal");
        terminal
            .draw(|frame| {
                crate::draw(&app, &tabs, 0, frame, ImageProtocol::Off);
            })
            .expect("draw frame");
        let buffer = terminal.backend().buffer();
        let text_row = |needle: &str| {
            (0..20u16).find(|row| {
                let text: String = (0..60u16)
                    .map(|column| buffer[(column, *row)].symbol().to_owned())
                    .collect();
                text.contains(needle)
            })
        };
        let question = text_row("first question").expect("the first message is painted");
        let answer = text_row("assistant answer").expect("the answer is painted");
        // The user block opens with its top padding row; that row carries the zone start.
        let band_start = question.saturating_sub(1);
        text_row("one liner").expect("the second message is painted");
        let zone_start = "\u{1b}]133;A\u{7}";
        let zone_end = "\u{1b}]133;B\u{7}\u{1b}]133;C\u{7}";
        let symbol = |row: u16| buffer[(0u16, row)].symbol().to_owned();
        assert!(
            symbol(band_start).starts_with(zone_start),
            "the first block row opens the zone: {:?}",
            symbol(band_start)
        );
        let mut starts = 0usize;
        let mut ends = 0usize;
        for row in 0..20u16 {
            let cell = symbol(row);
            starts += usize::from(cell.contains(zone_start));
            ends += usize::from(cell.contains(zone_end));
        }
        assert_eq!(starts, 2, "one zone start per user message");
        assert_eq!(ends, 2, "one zone end+final per user message");
        assert!(
            !symbol(answer).contains("]133;"),
            "assistant rows carry no zones: {:?}",
            symbol(answer)
        );
    }

    fn goal_app() -> App {
        let mut app = test_app();
        app.goal_state
            .execute(&serde_json::json!({
                "action": "set",
                "title": "Ship /goal",
                "description": "Add a TUI slash command for the session goal",
                "success_criteria": "cargo test --package vanora-tui passes",
                "verification": "Open /goal and read the panel",
                "constraints": "No new dependencies"
            }))
            .expect("goal set");
        app.goal_state
            .execute(&serde_json::json!({ "action": "update", "progress": "Panel wired" }))
            .expect("goal update");
        app
    }

    fn progress_panel_fixtures() -> Vec<(String, App)> {
        let mut plan = goal_app();
        let todos = (1..=8u64)
            .map(|index| {
                // One step at a time may be in progress.
                let status = if index == 1 {
                    "in_progress"
                } else if index % 3 == 0 {
                    "completed"
                } else if index % 3 == 2 {
                    "blocked"
                } else {
                    "pending"
                };
                let details = (index == 1).then_some("first detail");
                serde_json::json!({
                    "title": format!("Step {index}"),
                    "details": details,
                    "status": status,
                })
            })
            .collect::<Vec<_>>();
        plan.todo_state
            .execute(&serde_json::json!({ "todos": todos }))
            .expect("TODO list");
        vec![
            ("no goal".to_owned(), test_app()),
            ("goal".to_owned(), goal_app()),
            ("plan overflow".to_owned(), plan),
        ]
    }

    fn legacy_progress_panel(app: &App) -> Vec<String> {
        let mut lines = goal_panel_lines(app);
        let items = app.todo_state.items();
        let completed = items
            .iter()
            .filter(|item| item.status == TodoStatus::Completed)
            .count();
        lines.push(format!(
            "{} {}  {completed}/{} completed",
            theme::foreground("dim", "•"),
            theme::foreground("text", "Plan"),
            items.len()
        ));
        const MAX_VISIBLE_TODO_ITEMS: usize = 6;
        for (index, item) in items.iter().take(MAX_VISIBLE_TODO_ITEMS).enumerate() {
            lines.push(plan_step_line(index == 0, item));
        }
        if items.len() > MAX_VISIBLE_TODO_ITEMS {
            lines.push(format!(
                "    {}",
                theme::foreground(
                    "dim",
                    &format!(
                        "… {} more plan step(s)",
                        items.len() - MAX_VISIBLE_TODO_ITEMS
                    )
                )
            ));
        }
        lines
    }
}
