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

/// Panics on the first cell where the frame row `row` and `ansi` disagree.
#[track_caller]
pub(crate) fn assert_same_frame_row(
    label: &str,
    buffer: &Buffer,
    row: u16,
    ansi: &str,
    width: u16,
) {
    let legacy = buffer_from_ansi(ansi, width);
    assert_same_cells(
        label,
        &row_cells(buffer, row, width),
        &row_cells(&legacy, 0, width),
    );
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
        session_store: None,
        session_id: None,
        bash_control: crate::BashControlHandle::default(),
        queue_control: None,
        remote_session_id: None,
        prompt_tx,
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
    use std::path::PathBuf;

    use super::*;
    use crate::{
        App, BranchPicker, BranchPickerKind, InteractionKind, ModelPicker, PromptAutocompleteMenu,
        RunState, ScopedModel, ScopedModelsEditor, SessionId, SessionPicker, SessionScope,
        SessionSort, SessionUsageTotals, Tab, TabHit, ThinkingLevel, ThinkingSelection, TodoStatus,
        TranscriptSearch, UiInteractionRequest, display_width, format_token_count,
        goal_panel_lines,
        image_protocol::ImageProtocol,
        keymap, plan_step_line, sanitize_single_line, theme, thinking_selection_label,
        truncate_to_width,
        widgets::{footer, header, init_test_theme, progress, status, tab_strip},
    };

    #[test]
    fn header_paints_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut app = test_app();

        let mut cases = 0;
        for width in [20u16, 40, 120] {
            assert_same_rows(
                &format!("header width {width}"),
                &header::header(&app),
                &legacy_header(&app),
                width,
            );
            cases += 1;
        }
        app.startup_resources = vec![
            ("Context".to_owned(), vec!["AGENTS.md".to_owned()]),
            (
                "Skills".to_owned(),
                (0..10).map(|index| format!("skill-{index}")).collect(),
            ),
            ("Prompts".to_owned(), Vec::new()),
            (
                "Themes".to_owned(),
                vec!["dark".to_owned(), "light".to_owned()],
            ),
        ];
        for width in [20u16, 40, 120] {
            assert_same_rows(
                &format!("header with resources width {width}"),
                &header::header(&app),
                &legacy_header(&app),
                width,
            );
            cases += 1;
        }
        assert_eq!(cases, 6);
    }

    #[test]
    fn tab_strip_paints_the_same_cells_and_hit_columns_as_the_ansi_row() {
        init_test_theme();
        let mut cases = 0;
        for (label, tabs, active) in tab_fixtures() {
            for width in [40u16, 80, 120] {
                for tick in [0usize, 6, 12, 24] {
                    let (line, hits) =
                        tab_strip::tab_strip(&tabs, active, usize::from(width), tick);
                    let (ansi, legacy_hits) =
                        legacy_tab_strip(&tabs, active, usize::from(width), tick);
                    assert_same_row(
                        &format!("{label} width {width} tick {tick}"),
                        &line,
                        &ansi,
                        width,
                    );
                    assert_eq!(
                        hits, legacy_hits,
                        "{label} width {width} tick {tick}: mouse hit columns changed"
                    );
                    cases += 1;
                }
            }
        }
        assert_eq!(cases, 60);
    }

    #[test]
    fn progress_summary_paints_the_same_cells_as_the_ansi_row() {
        init_test_theme();
        let mut cases = 0;
        for (label, app) in progress_summary_fixtures() {
            for width in [40u16, 80, 120] {
                assert_same_row(
                    &format!("progress summary {label} width {width}"),
                    &progress::progress_summary(&app),
                    &legacy_progress_summary(&app),
                    width,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 18);
    }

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
        assert_eq!(cases, 87);
    }

    #[test]
    fn footer_paints_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, app, tabs) in footer_fixtures() {
            for width in [40u16, 80, 120] {
                let lines = footer::footer_lines(&app, &tabs, 0, usize::from(width));
                let legacy = legacy_footer_lines(&app, &tabs, 0, usize::from(width));
                assert_eq!(lines.len(), legacy.len(), "{label}: row count changed");
                for (index, (line, ansi)) in lines.iter().zip(&legacy).enumerate() {
                    assert_same_row(
                        &format!("footer {label} row {index} width {width}"),
                        line,
                        ansi,
                        width,
                    );
                    cases += 1;
                }
            }
        }
        assert_eq!(cases, 54);
    }

    #[test]
    fn status_paints_the_same_cells_as_the_ansi_row() {
        init_test_theme();
        let mut cases = 0;
        for (label, app, tabs, active) in status_fixtures() {
            for width in [40u16, 80, 120] {
                assert_same_row(
                    &format!("status {label} width {width}"),
                    &status::status_line(&app, &tabs, active, usize::from(width)),
                    &legacy_status_line(&app, &tabs, active, usize::from(width)),
                    width,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 60);
    }

    #[test]
    fn status_row_counts_the_rows_scrolled_away_from_the_latest_message() {
        init_test_theme();
        let tabs = vec![idle_tab(1)];
        let row = |app: &App| status::status_line(app, &tabs, 0, 200).to_string();

        let mut scrolled = test_app();
        scrolled.status = "Press Enter".to_owned();
        scrolled.scroll_from_bottom = 7;
        let scrolled_row = row(&scrolled);
        assert!(
            scrolled_row.contains(" · ↓ 7 more · Ctrl+End latest"),
            "a scrolled transcript points back at the latest row: {scrolled_row:?}"
        );

        // The tool-detail hint already says "latest tool", so the count is what identifies the
        // jump back to the newest message.
        let mut latest = test_app();
        latest.status = "Press Enter".to_owned();
        assert!(
            !row(&latest).contains("Ctrl+End"),
            "the hint stays out of the row at the latest message"
        );

        let mut empty_status = test_app();
        empty_status.scroll_from_bottom = 3;
        assert!(
            row(&empty_status)
                .trim_end()
                .ends_with(" · ↓ 3 more · Ctrl+End latest"),
            "the hint trails a row whose status is empty: {:?}",
            row(&empty_status)
        );

        let mut todos = test_app();
        todos.status = "Press Enter".to_owned();
        todos.scroll_from_bottom = 7;
        todos.show_todos = true;
        assert!(
            !row(&todos).contains("Ctrl+End"),
            "a panel that took the scroll keys hides the hint"
        );
    }

    #[test]
    fn idle_and_running_status_rows_carry_no_resident_key_hints() {
        init_test_theme();
        let tabs = vec![idle_tab(1)];
        let row = |app: &App| status::status_line(app, &tabs, 0, 200).to_string();

        let mut editing = test_app();
        editing.status = "Press Enter".to_owned();
        let editing_row = row(&editing);

        let mut running = test_app();
        running.state = RunState::Running;
        running.status = "Working…".to_owned();
        let running_row = row(&running);

        for hint in [
            "Ctrl+C clear",
            "Ctrl+D exit",
            " thinking",
            " models",
            " paste",
            "history",
            "Shift+Enter newline",
            "/steer",
            "/follow-up",
            "Esc interrupt",
        ] {
            assert!(
                !editing_row.contains(hint),
                "the idle row still carries {hint:?}: {editing_row:?}"
            );
            assert!(
                !running_row.contains(hint),
                "the running row still carries {hint:?}: {running_row:?}"
            );
        }
        assert!(
            editing_row.starts_with(" Press Enter"),
            "the status text leads the idle row: {editing_row:?}"
        );
        assert!(
            running_row.starts_with(" Working…"),
            "the status text leads the running row: {running_row:?}"
        );
    }

    #[test]
    fn panel_and_picker_hints_stay_in_the_status_row() {
        init_test_theme();
        let tabs = vec![idle_tab(1)];
        let row = |app: &App| status::status_line(app, &tabs, 0, 200).to_string();

        let mut compacting = test_app();
        compacting.manual_compaction_pending = true;
        let compacting_row = row(&compacting);
        assert!(
            compacting_row.contains("Esc/Ctrl+C interrupt compaction"),
            "manual compaction keeps its hint: {compacting_row:?}"
        );

        let mut tool_focus = test_app();
        tool_focus.tool_detail_focus = Some(0);
        let tool_focus_row = row(&tool_focus);
        assert!(
            tool_focus_row.contains("Enter show/hide"),
            "the tool detail focus keeps its hint: {tool_focus_row:?}"
        );
    }

    #[test]
    fn picker_hints_match_the_open_picker() {
        init_test_theme();
        let tabs = vec![idle_tab(1)];
        let row = |app: &App| status::status_line(app, &tabs, 0, 400).to_string();

        let tree_row = row(&branch_picker_app(BranchPickerKind::Tree));
        for hint in [
            "↑/↓ move",
            "PgUp/PgDn page",
            "Ctrl/Alt+←/→ branch",
            "Shift+L label",
            "Shift+T label time",
            "s summarize",
            "type to search",
            "Ctrl+T/U/A filter",
        ] {
            assert!(
                tree_row.contains(hint),
                "the tree row carries {hint:?}: {tree_row:?}"
            );
        }

        let fork_row = row(&branch_picker_app(BranchPickerKind::Fork));
        for hint in ["↑/↓ select", "Enter open", "Esc cancel"] {
            assert!(
                fork_row.contains(hint),
                "the fork row carries {hint:?}: {fork_row:?}"
            );
        }
        for hint in [
            "PgUp/PgDn page",
            "Ctrl/Alt+←/→ branch",
            "Shift+L label",
            "type to search",
            "Ctrl+T/U/A filter",
        ] {
            assert!(
                !fork_row.contains(hint),
                "the fork row carries the tree-only hint {hint:?}: {fork_row:?}"
            );
        }

        let mut resume = test_app();
        resume.session_picker = Some(SessionPicker {
            items: Vec::new(),
            selected: 0,
            rename: None,
            query: String::new(),
            scope: SessionScope::All,
            pending_delete: None,
            sort: SessionSort::Recent,
            current_dir: None,
            current_session: None,
            show_path: false,
            named_only: false,
        });
        let resume_row = row(&resume);
        for hint in [
            "type to search",
            "Tab scope",
            "Ctrl+N named",
            "Ctrl+P path",
            "Ctrl+R rename",
            "Ctrl+S sort",
            "Ctrl+D delete",
        ] {
            assert!(
                resume_row.contains(hint),
                "the resume row carries {hint:?}: {resume_row:?}"
            );
        }

        let mut pending_delete = test_app();
        pending_delete.session_picker = Some(SessionPicker {
            items: Vec::new(),
            selected: 0,
            rename: None,
            query: String::new(),
            scope: SessionScope::All,
            pending_delete: Some(SessionId::new()),
            sort: SessionSort::Recent,
            current_dir: None,
            current_session: None,
            show_path: false,
            named_only: false,
        });
        let pending_row = row(&pending_delete);
        assert!(
            pending_row.contains("Delete session? Enter confirm · Esc/n cancel"),
            "the pending delete row asks for confirmation: {pending_row:?}"
        );

        let mut model_picker = test_app();
        model_picker.model_picker = Some(ModelPicker {
            items: Vec::new(),
            query: String::new(),
            selected: 0,
        });
        let model_row = row(&model_picker);
        assert!(
            model_row.contains("type to filter") && !model_row.contains("Tab scope"),
            "an unscoped model picker keeps the filter hint without the scope hint: {model_row:?}"
        );

        let mut scoped_model_picker = test_app();
        scoped_model_picker.scoped_models = vec![ScopedModel {
            provider: "test-provider".to_owned(),
            model_id: "test-model".to_owned(),
            thinking_level: None,
        }];
        scoped_model_picker.model_picker = Some(ModelPicker {
            items: Vec::new(),
            query: String::new(),
            selected: 0,
        });
        let scoped_model_row = row(&scoped_model_picker);
        assert!(
            scoped_model_row.contains("Tab scope (all/scoped)"),
            "a scoped model picker advertises the Tab scope toggle: {scoped_model_row:?}"
        );

        let mut scoped_editor = test_app();
        scoped_editor.status = "Model scope · 2/3 enabled".to_owned();
        scoped_editor.scoped_models_editor = Some(scoped_editor_state());
        let scoped_editor_row = row(&scoped_editor);
        for hint in [
            "Ctrl+S save",
            "Ctrl+A all",
            "Ctrl+X clear",
            "Ctrl+P provider",
            "Alt+↑/↓ reorder",
            "Space toggle",
            "Esc close",
        ] {
            assert!(
                scoped_editor_row.contains(hint),
                "the scope editor row carries {hint:?}: {scoped_editor_row:?}"
            );
        }
        for stale in ["a all", "c clear", "s save", "Space/Enter toggle"] {
            assert!(
                !scoped_editor_row.contains(stale),
                "the scope editor row still carries the plain-key hint {stale:?}: {scoped_editor_row:?}"
            );
        }

        let mut autocomplete = test_app();
        autocomplete.prompt_autocomplete_menu = Some(PromptAutocompleteMenu {
            items: Vec::new(),
            selected: 0,
        });
        let autocomplete_row = row(&autocomplete);
        assert!(
            autocomplete_row.contains("Tab/Enter complete"),
            "the autocomplete row keeps its hint: {autocomplete_row:?}"
        );
        assert!(
            autocomplete_row.starts_with(" ↑/↓ select"),
            "a hint without status text drops the separator and keeps its leading space: {autocomplete_row:?}"
        );

        let mut statused = test_app();
        statused.status = "Session tree".to_owned();
        statused.branch_picker = Some(branch_picker(BranchPickerKind::Tree));
        let statused_row = row(&statused);
        assert!(
            statused_row.starts_with(" Session tree · ↑/↓ move"),
            "status text still leads the row and keeps the separator: {statused_row:?}"
        );
    }

    #[test]
    fn plan_prefix_and_editor_hint_share_one_separator() {
        init_test_theme();
        let tabs = vec![idle_tab(1)];
        let row = |app: &App| status::status_line(app, &tabs, 0, 200).to_string();

        let mut plan = test_app();
        plan.plan_active = true;
        plan.prompt_autocomplete_menu = Some(PromptAutocompleteMenu {
            items: Vec::new(),
            selected: 0,
        });
        let plan_row = row(&plan);
        assert!(
            plan_row.starts_with(" PLAN · ↑/↓ select"),
            "the plan prefix leads the hint with one separator: {plan_row:?}"
        );
        assert!(
            !plan_row.contains(" ·  · "),
            "the plan prefix does not double the hint separator: {plan_row:?}"
        );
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
        let tabs = vec![idle_tab(1)];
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
        text_row("one liner").expect("the second message is painted");
        let zone_start = "\u{1b}]133;A\u{7}";
        let zone_end = "\u{1b}]133;B\u{7}\u{1b}]133;C\u{7}";
        let symbol = |row: u16| buffer[(0u16, row)].symbol().to_owned();
        assert!(
            symbol(question).starts_with(zone_start),
            "the first row opens the zone: {:?}",
            symbol(question)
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

    #[test]
    fn the_chrome_rows_reach_the_frame_through_paint_line() {
        use ratatui::{Terminal, backend::TestBackend};

        init_test_theme();
        let app = test_app();
        let tabs = vec![idle_tab(1)];
        let width = 80u16;
        let height = 24u16;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| {
                // The chrome rows this test compares are the ones an off terminal paints.
                crate::draw(&app, &tabs, 0, frame, ImageProtocol::Off);
            })
            .expect("draw the frame");
        let buffer = terminal.backend().buffer().clone();
        let (ansi_tabs, _) = legacy_tab_strip(&tabs, 0, usize::from(width), 0);
        let footer = legacy_footer_lines(&app, &tabs, 0, usize::from(width));
        // The tab strip is the pinned row; the header rows and the progress summary open the
        // scrolling document below it.
        let header_rows = legacy_header(&app);
        let mut rows = vec![(0u16, "tab strip".to_owned(), ansi_tabs)];
        rows.extend(header_rows.iter().enumerate().map(|(index, ansi)| {
            (
                (index + 1) as u16,
                format!("header row {index}"),
                ansi.clone(),
            )
        }));
        rows.push((
            (header_rows.len() + 1) as u16,
            "progress summary".to_owned(),
            legacy_progress_summary(&app),
        ));
        rows.push((height - 2, "footer pwd".to_owned(), footer[0].clone()));
        rows.push((height - 1, "footer stats".to_owned(), footer[1].clone()));
        for (row, label, ansi) in rows {
            assert_same_frame_row(&label, &buffer, row, &ansi, width);
        }
    }

    fn idle_tab(id: usize) -> Tab {
        test_tab(id, &format!("Session {id}"), RunState::Editing)
    }

    fn waiting_tab(id: usize, kind: InteractionKind) -> Tab {
        let mut tab = test_tab(id, &format!("Session {id}"), RunState::AwaitingInteraction);
        tab.app
            .pending_interactions
            .push_back(UiInteractionRequest::Remote {
                id: id as u64,
                kind,
            });
        tab
    }

    fn question() -> InteractionKind {
        InteractionKind::Question {
            question: "Ship it?".to_owned(),
            choices: vec!["yes".to_owned(), "no".to_owned()],
        }
    }

    fn tab_fixtures() -> Vec<(String, Vec<Tab>, usize)> {
        vec![
            ("single tab".to_owned(), vec![idle_tab(1)], 0),
            (
                "three tabs".to_owned(),
                vec![
                    idle_tab(1),
                    test_tab(2, "Session 2", RunState::Running),
                    test_tab(3, "Session 3", RunState::Uncertain),
                ],
                1,
            ),
            (
                "long active title".to_owned(),
                vec![
                    test_tab(1, "a very long session title", RunState::Unavailable),
                    test_tab(2, "another long session title", RunState::Running),
                ],
                0,
            ),
            (
                "question wait".to_owned(),
                vec![idle_tab(1), waiting_tab(2, question())],
                0,
            ),
            (
                "permission wait on the active tab".to_owned(),
                vec![
                    waiting_tab(
                        3,
                        InteractionKind::Permission {
                            tool_name: "bash".to_owned(),
                            input: serde_json::json!({ "command": "ls" }),
                        },
                    ),
                    idle_tab(1),
                ],
                0,
            ),
        ]
    }

    fn plan_app() -> App {
        let mut app = test_app();
        app.todo_state
            .execute(&serde_json::json!({
                "action": "add",
                "title": "Wire the footer",
                "details": "Two rows"
            }))
            .expect("first TODO");
        app.todo_state
            .execute(&serde_json::json!({ "action": "add", "title": "Render the status row" }))
            .expect("second TODO");
        app.todo_state
            .execute(&serde_json::json!({ "action": "update", "id": 1, "status": "completed" }))
            .expect("completed TODO");
        app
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

    fn progress_summary_fixtures() -> Vec<(String, App)> {
        let mut idle = test_app();
        idle.state = RunState::Running;

        let mut goal = goal_app();
        goal.todo_state = plan_app().todo_state;

        let mut details = plan_app();
        details.show_progress_details = true;

        let mut running = plan_app();
        running.streaming_tool_calls.insert(
            1,
            crate::StreamingToolCall {
                id: "call-1".to_owned(),
                name: "bash".to_owned(),
                arguments: "{\"command\":\"cargo test\"}".to_owned(),
            },
        );

        let mut queued = plan_app();
        queued.pending_queue_input = Some(crate::QueuedInputRequest {
            mode: crate::QueueInputMode::Steer,
            command: "proceed".to_owned(),
            message: "proceed".to_owned(),
            images: Vec::new(),
            image_source_bytes: 0,
        });

        vec![
            ("idle".to_owned(), idle),
            ("goal set".to_owned(), goal),
            ("plan count".to_owned(), plan_app()),
            ("details hint".to_owned(), details),
            ("running".to_owned(), running),
            ("queued input".to_owned(), queued),
        ]
    }

    fn progress_panel_fixtures() -> Vec<(String, App)> {
        let mut plan = goal_app();
        for index in 1..=8u64 {
            let details = if index == 1 { "first detail" } else { "" };
            plan.todo_state
                .execute(&serde_json::json!({
                    "action": "add",
                    "title": format!("Step {index}"),
                    "details": details
                }))
                .expect("TODO");
            let status = match index % 3 {
                0 => "completed",
                1 => "in_progress",
                2 => "blocked",
                _ => "pending",
            };
            plan.todo_state
                .execute(&serde_json::json!({
                    "action": "update",
                    "id": index,
                    "status": status,
                }))
                .expect("TODO status");
        }
        vec![
            ("no goal".to_owned(), test_app()),
            ("goal".to_owned(), goal_app()),
            ("plan overflow".to_owned(), plan),
        ]
    }

    fn footer_fixtures() -> Vec<(String, App, Vec<Tab>)> {
        let plain_tab = || vec![idle_tab(1)];
        let used_app = || {
            let mut app = test_app();
            app.session_usage = Some(SessionUsageTotals {
                input: 1_234,
                output: 567,
                cache_read: 8_000,
                cache_write: 900,
                cost: 0.1234,
            });
            app.last_cache_hit_rate = Some(87.5);
            app.context_window = Some(200_000);
            app.context_percent = Some(12.5);
            app
        };
        let mut warning = used_app();
        warning.context_percent = Some(75.0);
        let mut error = used_app();
        error.context_percent = Some(95.0);
        let mut thinking = used_app();
        thinking.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        let mut qualified = used_app();
        qualified.model_autocomplete_items = vec![
            crate::prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
            crate::prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
        ];
        qualified.current_model_value = Some("anthropic/claude".to_owned());
        qualified.model_label = "claude".to_owned();
        let mut routed = used_app();
        routed.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        routed.model_label = "openrouter/auto".to_owned();
        routed.last_routed_model = Some("anthropic/claude-sonnet-4-5".to_owned());

        let mut long_pwd = idle_tab(1);
        long_pwd.autocomplete_root = Some(PathBuf::from("/workspace/a-very-long-project-name/x"));

        let mut branch_tab = idle_tab(1);
        branch_tab.git_branch = Some("feature/chrome-rows".to_owned());
        let mut named = test_app();
        named.session_name = Some("Chrome rows".to_owned());

        vec![
            ("no usage".to_owned(), test_app(), plain_tab()),
            (
                "usage with cache and cost".to_owned(),
                used_app(),
                plain_tab(),
            ),
            ("context warning".to_owned(), warning, plain_tab()),
            ("context error".to_owned(), error, plain_tab()),
            ("thinking level".to_owned(), thinking, plain_tab()),
            ("qualified model".to_owned(), qualified, plain_tab()),
            ("routed model".to_owned(), routed, plain_tab()),
            ("long pwd".to_owned(), test_app(), vec![long_pwd]),
            (
                "branch and session name".to_owned(),
                named,
                vec![branch_tab],
            ),
        ]
    }

    fn status_fixtures() -> Vec<(String, App, Vec<Tab>, usize)> {
        let mut success = test_app();
        success.status = "Session saved".to_owned();
        let mut warning = test_app();
        warning.status = "Waiting for the provider".to_owned();
        let mut error = test_app();
        error.status = "Could not connect".to_owned();
        let mut plain = test_app();
        plain.status = "Press Enter".to_owned();
        let mut remote = test_app();
        remote.provider_label = "Remote server".to_owned();
        remote.status = "Attached".to_owned();
        let mut running = test_app();
        running.state = RunState::Running;
        running.status = "Starting agent…".to_owned();
        let mut compacting = test_app();
        compacting.manual_compaction_pending = true;
        compacting.status = "Compacting context…".to_owned();
        let mut fork_picker = test_app();
        fork_picker.branch_picker = Some(branch_picker(BranchPickerKind::Fork));
        fork_picker.status = "Fork session · ↑/↓ select · Enter open · Esc cancel".to_owned();
        let mut tree_picker = test_app();
        tree_picker.branch_picker = Some(branch_picker(BranchPickerKind::Tree));
        let mut resume_picker = test_app();
        resume_picker.session_picker = Some(SessionPicker {
            items: Vec::new(),
            selected: 0,
            rename: None,
            query: String::new(),
            scope: SessionScope::All,
            pending_delete: None,
            sort: SessionSort::Recent,
            current_dir: None,
            current_session: None,
            show_path: false,
            named_only: false,
        });
        resume_picker.status = "Resume session".to_owned();
        let mut model_picker = test_app();
        model_picker.status = "Select a model".to_owned();
        model_picker.model_picker = Some(ModelPicker {
            items: Vec::new(),
            query: String::new(),
            selected: 0,
        });
        let mut scoped_model_picker = test_app();
        scoped_model_picker.status = "Select a model".to_owned();
        scoped_model_picker.scoped_models = vec![ScopedModel {
            provider: "test-provider".to_owned(),
            model_id: "test-model".to_owned(),
            thinking_level: None,
        }];
        scoped_model_picker.model_picker = Some(ModelPicker {
            items: Vec::new(),
            query: String::new(),
            selected: 0,
        });
        let mut scoped_editor = test_app();
        scoped_editor.status = "Model scope · 2/3 enabled".to_owned();
        scoped_editor.scoped_models_editor = Some(scoped_editor_state());
        let mut autocomplete = test_app();
        autocomplete.prompt_autocomplete_menu = Some(PromptAutocompleteMenu {
            items: Vec::new(),
            selected: 0,
        });
        let mut scrolled = test_app();
        scrolled.status = "Press Enter".to_owned();
        scrolled.scroll_from_bottom = 7;
        let mut searching = test_app();
        searching.status = "Press Enter".to_owned();
        searching.scroll_from_bottom = 7;
        searching.search = Some(TranscriptSearch {
            query: "alpha".to_owned(),
            matches: vec![0, 2],
            current: 1,
        });
        let mut searching_none = test_app();
        searching_none.search = Some(TranscriptSearch {
            query: "zzz".to_owned(),
            matches: Vec::new(),
            current: 0,
        });

        vec![
            ("success".to_owned(), success, vec![idle_tab(1)], 0),
            ("warning".to_owned(), warning, vec![idle_tab(1)], 0),
            ("error".to_owned(), error, vec![idle_tab(1)], 0),
            ("text".to_owned(), plain, vec![idle_tab(1)], 0),
            ("remote".to_owned(), remote, vec![idle_tab(1)], 0),
            ("running".to_owned(), running, vec![idle_tab(1)], 0),
            (
                "manual compaction".to_owned(),
                compacting,
                vec![idle_tab(1)],
                0,
            ),
            (
                "reply needed".to_owned(),
                test_app(),
                vec![idle_tab(1), waiting_tab(2, question())],
                0,
            ),
            (
                "reply needed by a plan".to_owned(),
                test_app(),
                vec![
                    idle_tab(1),
                    waiting_tab(
                        2,
                        InteractionKind::PlanApproval {
                            plan: "1. Wire the plan prompt".to_owned(),
                        },
                    ),
                ],
                0,
            ),
            ("fork picker".to_owned(), fork_picker, vec![idle_tab(1)], 0),
            ("tree picker".to_owned(), tree_picker, vec![idle_tab(1)], 0),
            (
                "resume picker".to_owned(),
                resume_picker,
                vec![idle_tab(1)],
                0,
            ),
            (
                "model picker".to_owned(),
                model_picker,
                vec![idle_tab(1)],
                0,
            ),
            (
                "scoped model picker".to_owned(),
                scoped_model_picker,
                vec![idle_tab(1)],
                0,
            ),
            (
                "scoped models editor".to_owned(),
                scoped_editor,
                vec![idle_tab(1)],
                0,
            ),
            (
                "autocomplete".to_owned(),
                autocomplete,
                vec![idle_tab(1)],
                0,
            ),
            (
                "tree picker with a reply needed".to_owned(),
                branch_picker_app(BranchPickerKind::Tree),
                vec![idle_tab(1), waiting_tab(2, question())],
                0,
            ),
            ("scrolled".to_owned(), scrolled, vec![idle_tab(1)], 0),
            ("search".to_owned(), searching, vec![idle_tab(1)], 0),
            (
                "search without matches".to_owned(),
                searching_none,
                vec![idle_tab(1)],
                0,
            ),
        ]
    }

    /// An open `/scoped-models` editor with no rows: the status row only reads its key hints.
    fn scoped_editor_state() -> ScopedModelsEditor {
        ScopedModelsEditor {
            items: Vec::new(),
            selected: 0,
            enabled_ids: None,
            dirty: false,
        }
    }

    fn branch_picker(kind: BranchPickerKind) -> BranchPicker {
        BranchPicker {
            session_id: SessionId::new(),
            kind,
            items: Vec::new(),
            selected: 0,
            tree: None,
        }
    }

    fn branch_picker_app(kind: BranchPickerKind) -> App {
        let mut app = test_app();
        app.branch_picker = Some(branch_picker(kind));
        app
    }

    fn legacy_header(app: &App) -> Vec<String> {
        let version = env!("CARGO_PKG_VERSION");
        let keymap = app.keymap.current();
        let header_hint = format!(
            "{} interrupt · {}/{} clear/exit · / commands · ! bash · {} more",
            keymap.display_keys(keymap::APP_INTERRUPT),
            keymap.display_keys(keymap::APP_CLEAR),
            keymap.display_keys(keymap::APP_EXIT),
            keymap.display_keys(keymap::TOOLS_EXPAND),
        );
        let help = format!(
            "Press {} to show full startup help.",
            keymap.display_keys(keymap::TOOLS_EXPAND)
        );
        let mut rows = vec![
            format!(
                " {}  {}",
                theme::foreground("accent", "Vanora"),
                theme::foreground("dim", &format!("v{version}"))
            ),
            format!(" {}", theme::foreground("muted", &header_hint)),
            format!(" {}", theme::foreground("dim", &help)),
            " ".to_owned(),
            format!(
                " {}",
                theme::foreground(
                    "dim",
                    "Vanora can explain its own features and look up its docs. Ask it how to use or extend Vanora."
                )
            ),
        ];
        for (label, names) in &app.startup_resources {
            if names.is_empty() {
                continue;
            }
            rows.push(format!(
                " {}",
                theme::foreground(
                    "dim",
                    &format!("[{label}] {}", header::startup_resource_text(names))
                )
            ));
        }
        rows
    }

    fn legacy_render_tab_label(
        title: &str,
        glyph: &str,
        glyph_token: &str,
        active: bool,
        tab_width: usize,
    ) -> String {
        let tab_width = tab_width.max(1);
        let title_width = tab_width.saturating_sub(6);
        let title = tab_strip::tab_title_for_width(title, title_width);
        let padded_title = format!(
            "{title}{}",
            " ".repeat(title_width.saturating_sub(display_width(&title)))
        );
        let border_token = if active { "accent" } else { "borderMuted" };
        let title_token = if active { "text" } else { "muted" };
        format!(
            "{}{}{}{} {}╮",
            theme::foreground(border_token, "╭"),
            theme::foreground(glyph_token, glyph),
            theme::foreground(border_token, " "),
            theme::foreground(title_token, &padded_title),
            theme::foreground(border_token, "×")
        )
    }

    fn legacy_compose_tab_window(
        labels: &[String],
        first: usize,
        last: usize,
        left_overflow: usize,
        right_overflow: usize,
    ) -> String {
        let mut parts = Vec::with_capacity(last - first + 3);
        if left_overflow > 0 {
            parts.push(theme::foreground("muted", &format!("‹{left_overflow}")));
        }
        for label in &labels[first..=last] {
            parts.push(label.clone());
        }
        if right_overflow > 0 {
            parts.push(theme::foreground("muted", &format!("{right_overflow}›")));
        }
        parts.join(" ")
    }

    fn legacy_tab_strip(
        tabs: &[Tab],
        active_tab: usize,
        width: usize,
        tick: usize,
    ) -> (String, Vec<TabHit>) {
        if tabs.is_empty() {
            return (String::new(), Vec::new());
        }
        let width = width.max(1);
        let selected = active_tab.min(tabs.len() - 1);
        let mut widths = tab_strip::tab_widths(tabs, width);
        if widths[selected] > width {
            widths[selected] = width.max(1);
        }
        let labels = tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let (glyph, glyph_token) = tab_strip::tab_status_glyph(tab, tick);
                legacy_render_tab_label(
                    &tab.title,
                    &glyph,
                    glyph_token,
                    index == selected,
                    widths[index],
                )
            })
            .collect::<Vec<_>>();

        let mut first = selected;
        let mut last = selected;
        loop {
            let left_count = selected - first;
            let right_count = last - selected;
            let prefer_left = left_count <= right_count;
            let candidates = if prefer_left {
                [
                    first.checked_sub(1).map(|index| (index, last)),
                    (last + 1 < tabs.len()).then_some((first, last + 1)),
                ]
            } else {
                [
                    (last + 1 < tabs.len()).then_some((first, last + 1)),
                    first.checked_sub(1).map(|index| (index, last)),
                ]
            };
            let mut added = false;
            for candidate in candidates.into_iter().flatten() {
                if tab_strip::tab_window_width(&widths, candidate.0, candidate.1) <= width {
                    first = candidate.0;
                    last = candidate.1;
                    added = true;
                    break;
                }
            }
            if !added {
                break;
            }
        }

        let rendered =
            legacy_compose_tab_window(&labels, first, last, first, tabs.len() - last - 1);
        let mut hits = Vec::new();
        let mut column = 0usize;
        if first > 0 {
            column = column.saturating_add(1 + first.to_string().len() + 1);
        }
        for (offset, label_width) in widths[first..=last].iter().enumerate() {
            let index = first + offset;
            let label_width = *label_width;
            let close_column = column.saturating_add(label_width.saturating_sub(2));
            hits.push(TabHit {
                index,
                start: column.min(usize::from(u16::MAX)) as u16,
                end: column
                    .saturating_add(label_width)
                    .saturating_sub(1)
                    .min(usize::from(u16::MAX)) as u16,
                close_start: close_column.min(usize::from(u16::MAX)) as u16,
                close_end: close_column.min(usize::from(u16::MAX)) as u16,
            });
            column = column.saturating_add(label_width + 1);
        }
        (truncate_to_width(&rendered, width, "", false), hits)
    }

    fn legacy_progress_summary(app: &App) -> String {
        let completed = app
            .todo_state
            .items()
            .iter()
            .filter(|item| item.status == TodoStatus::Completed)
            .count();
        let goal = app.goal_state.current().map_or_else(
            || "Goal: none".to_owned(),
            |goal| {
                let status = match goal.status {
                    crate::GoalStatus::Active => "active",
                    crate::GoalStatus::Paused => "paused",
                    crate::GoalStatus::Completed => "completed",
                };
                format!(
                    "Goal #{} [{status}]: {}",
                    goal.id,
                    sanitize_single_line(&goal.title)
                )
            },
        );
        let details_key = app.keymap.current().display_keys(keymap::PROGRESS_TOGGLE);
        let details = if app.show_progress_details {
            format!("{details_key} hide")
        } else {
            format!("{details_key} details")
        };
        theme::foreground(
            "muted",
            &format!(
                " {goal} · Plan {completed}/{} · {details} ",
                app.todo_state.items().len()
            ),
        )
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

    fn legacy_footer_lines(
        app: &App,
        tabs: &[Tab],
        active_tab: usize,
        width: usize,
    ) -> Vec<String> {
        let safe_width = width;
        let mut pwd = tabs[active_tab]
            .autocomplete_root
            .as_deref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "remote session".to_owned());
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
            && let Some(root) = tabs[active_tab].autocomplete_root.as_deref()
            && let Ok(relative) = root.strip_prefix(&home)
        {
            pwd = if relative.as_os_str().is_empty() {
                "~".to_owned()
            } else {
                format!("~/{}", relative.display())
            };
        }
        if let Some(branch) = &tabs[active_tab].git_branch {
            pwd = format!("{pwd} ({branch})");
        }
        if let Some(name) = &app.session_name {
            pwd = format!("{pwd} • {}", sanitize_single_line(name));
        }
        let usage = app.session_usage.unwrap_or_default();
        let mut stats_parts = Vec::new();
        if usage.input > 0 {
            stats_parts.push(format!("↑{}", format_token_count(usage.input)));
        }
        if usage.output > 0 {
            stats_parts.push(format!("↓{}", format_token_count(usage.output)));
        }
        if usage.cache_read > 0 {
            stats_parts.push(format!("R{}", format_token_count(usage.cache_read)));
        }
        if usage.cache_write > 0 {
            stats_parts.push(format!("W{}", format_token_count(usage.cache_write)));
        }
        if (usage.cache_read > 0 || usage.cache_write > 0)
            && let Some(rate) = app.last_cache_hit_rate
        {
            stats_parts.push(format!("CH{rate:.1}%"));
        }
        if usage.cost > 0.0 {
            stats_parts.push(format!("${:.3}", usage.cost));
        }
        let window = app.context_window.unwrap_or(0);
        let auto = if app.auto_compaction_enabled {
            " (auto)"
        } else {
            ""
        };
        let context_display = match (app.context_percent, window) {
            (Some(percent), window) if window > 0 => {
                format!("{percent:.1}%/{}{auto}", format_token_count(window))
            }
            (None, window) if window > 0 => format!("?/{}{auto}", format_token_count(window)),
            _ => format!("?/?{auto}"),
        };
        let context_color = match app.context_percent {
            Some(percent) if percent > 90.0 => "error",
            Some(percent) if percent > 70.0 => "warning",
            _ => "muted",
        };
        stats_parts.push(theme::foreground(context_color, &context_display));
        let mut stats_left = stats_parts.join(" ");
        let mut stats_left_width = display_width(&stats_left);
        if stats_left_width > safe_width {
            stats_left = truncate_to_width(&stats_left, safe_width, "...", false);
            stats_left_width = display_width(&stats_left);
        }
        let model_right = legacy_footer_model_right(app, stats_left_width, safe_width);
        let model_width = display_width(&model_right);
        let min_padding = 2;
        let remainder = if stats_left_width + min_padding + model_width <= safe_width {
            let padding = " ".repeat(safe_width - stats_left_width - model_width);
            format!("{padding}{model_right}")
        } else {
            let available = safe_width.saturating_sub(stats_left_width + min_padding);
            if available > 0 {
                let truncated = truncate_to_width(&model_right, available, "", false);
                let truncated_width = display_width(&truncated);
                let padding =
                    " ".repeat(safe_width.saturating_sub(stats_left_width + truncated_width));
                format!("{padding}{truncated}")
            } else {
                String::new()
            }
        };
        let stats_line = format!(
            "{}{}",
            theme::foreground("dim", &stats_left),
            theme::foreground("dim", &remainder)
        );
        vec![
            theme::foreground("dim", &truncate_to_width(&pwd, safe_width, "...", false)),
            stats_line,
        ]
    }

    fn legacy_footer_model_right(app: &App, stats_left_width: usize, width: usize) -> String {
        let thinking = match app.thinking_selection {
            ThinkingSelection::Unspecified => String::new(),
            ThinkingSelection::Off => " • thinking off".to_owned(),
            selection => format!(" • {}", thinking_selection_label(selection)),
        };
        let routed = app
            .last_routed_model
            .as_deref()
            .map(|model| format!(" → {model}"))
            .unwrap_or_default();
        let right_side_without_provider = format!(
            "{}{thinking}{routed}",
            sanitize_single_line(&app.model_label)
        );
        let providers = app
            .model_autocomplete_items
            .iter()
            .filter_map(|item| item.value.split_once('/').map(|(provider, _)| provider))
            .collect::<std::collections::HashSet<_>>();
        let provider = app
            .current_model_value
            .as_deref()
            .and_then(|value| value.split_once('/'))
            .map(|(provider, _)| provider)
            .or_else(|| {
                (!app.provider_label.is_empty() && app.provider_label != "Remote server")
                    .then_some(app.provider_label.as_str())
            });
        if providers.len() > 1
            && let Some(provider) = provider
        {
            let qualified = format!("({provider}) {right_side_without_provider}");
            if stats_left_width + 2 + display_width(&qualified) <= width {
                return qualified;
            }
        }
        right_side_without_provider
    }

    fn legacy_status_line(app: &App, tabs: &[Tab], active_tab: usize, width: usize) -> String {
        let safe_width = width;
        if let Some(search) = &app.search {
            let row = if search.matches.is_empty() {
                format!(" Search: {} · no matches", search.query)
            } else {
                format!(
                    " Search: {} · {}/{} · Enter next · Shift+Enter prev · Esc close",
                    search.query,
                    search.current + 1,
                    search.matches.len()
                )
            };
            let padding = safe_width.saturating_sub(display_width(&row));
            return theme::foreground("text", &format!("{row}{}", " ".repeat(padding)));
        }
        let keymap = app.keymap.current();
        let pending_other_tabs = tabs
            .iter()
            .enumerate()
            .filter(|(index, tab)| *index != active_tab && tab.app.current_interaction().is_some())
            .map(|(_, tab)| {
                let kind = match tab
                    .app
                    .current_interaction()
                    .map(UiInteractionRequest::kind)
                {
                    Some(InteractionKind::Question { .. }) => "ask",
                    Some(InteractionKind::Permission { .. }) => "permission",
                    Some(InteractionKind::PlanApproval { .. }) => "plan",
                    None => "reply",
                };
                format!("Tab {} ({kind})", tab.id)
            })
            .collect::<Vec<_>>();
        let editor_hint = if app.login.is_some() {
            crate::login::editor_hint(app)
                .unwrap_or(" · Esc cancel")
                .to_owned()
        } else if app.scoped_models_editor.is_some() {
            " · Ctrl+S save · Ctrl+A all · Ctrl+X clear · Ctrl+P provider · Alt+↑/↓ reorder · Space toggle · Esc close".to_owned()
        } else if app
            .durable_panel
            .as_ref()
            .is_some_and(|panel| panel.detail.is_some())
        {
            " · ↑/↓/PgUp/PgDn scroll · n next page · r reload · Esc back · read-only".to_owned()
        } else if app.durable_panel.is_some() {
            " · ↑/↓ select · Enter details · r refresh · Esc close · read-only".to_owned()
        } else if app.model_picker.is_some() {
            if app.scoped_models.is_empty() {
                " · type to filter · ↑/↓ select · Enter switch · Ctrl+S default · Esc cancel"
                    .to_owned()
            } else {
                " · type to filter · Tab scope (all/scoped) · ↑/↓ select · Enter switch · Ctrl+S default · Esc cancel".to_owned()
            }
        } else if app.theme_picker.is_some() {
            " · ↑/↓ preview · Enter save · Esc cancel".to_owned()
        } else if app.thinking_picker.is_some() {
            " · ↑/↓ select · Enter apply · Esc cancel".to_owned()
        } else if app.settings_picker.is_some() {
            " · ↑/↓ select · Enter/Space change · Esc close".to_owned()
        } else if let Some(picker) = &app.branch_picker {
            match picker.kind {
                BranchPickerKind::Tree => {
                    " · ↑/↓ move · PgUp/PgDn page · Ctrl/Alt+←/→ branch · Shift+L label · Shift+T label time · s summarize · type to search · Ctrl+T/U/A filter · Enter open · Esc cancel"
                        .to_owned()
                }
                BranchPickerKind::Fork => " · ↑/↓ select · Enter open · Esc cancel".to_owned(),
            }
        } else if let Some(picker) = &app.session_picker {
            if picker.pending_delete.is_some() {
                " · Delete session? Enter confirm · Esc/n cancel".to_owned()
            } else {
                " · type to search · Tab scope · Ctrl+N named · Ctrl+P path · ↑/↓ select · Enter open · Ctrl+R rename · Ctrl+S sort · Ctrl+D delete · Esc cancel"
                    .to_owned()
            }
        } else if app.prompt_autocomplete_menu.is_some() {
            " · ↑/↓ select · Tab/Enter complete · Esc dismiss".to_owned()
        } else if app.tool_detail_focus.is_some() {
            " · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return"
                .to_owned()
        } else if app.manual_compaction_pending {
            " · Esc/Ctrl+C interrupt compaction".to_owned()
        } else {
            String::new()
        };
        let editor_hint = if app.status.is_empty() && pending_other_tabs.is_empty() {
            editor_hint.replacen(" · ", " ", 1)
        } else {
            editor_hint
        };
        let tool_detail_hint = if app.login.is_some()
            || app.model_picker.is_some()
            || app.theme_picker.is_some()
            || app.thinking_picker.is_some()
            || app.settings_picker.is_some()
            || app.session_picker.is_some()
            || app.branch_picker.is_some()
            || app.scoped_models_editor.is_some()
            || app.durable_panel.is_some()
            || app.tool_detail_focus.is_some()
        {
            String::new()
        } else {
            format!(
                " · click tool details · {} latest tool · F4 browse tools",
                keymap.display_keys(keymap::TOOLS_EXPAND)
            )
        };
        let access_key = keymap.display_keys(keymap::ACCESS_TOGGLE);
        let app_status = if let Some(panel) = &app.access_panel {
            panel.status.clone()
        } else if app.is_view_only() {
            let view_only_separator = if app.status.is_empty() { "" } else { " · " };
            format!(
                "{}{view_only_separator}view-only · {access_key} access{tool_detail_hint}",
                app.status
            )
        } else if app.provider_label == "Remote server" {
            format!(
                "{}{editor_hint}{tool_detail_hint} · {access_key} access",
                app.status
            )
        } else {
            format!("{}{editor_hint}{tool_detail_hint}", app.status)
        };
        let app_status = if app.plan_active {
            let body = app_status
                .strip_prefix(" · ")
                .or_else(|| app_status.strip_prefix(' '))
                .unwrap_or(&app_status);
            if body.is_empty() {
                "PLAN".to_owned()
            } else {
                format!("PLAN · {body}")
            }
        } else {
            app_status
        };
        let app_status = if app.scroll_from_bottom > 0 && crate::transcript_scroll_active(app) {
            format!(
                "{app_status} · ↓ {} more · {} latest",
                app.scroll_from_bottom,
                keymap.display_keys(keymap::ALT_SCREEN_BOTTOM)
            )
        } else {
            app_status
        };
        let status_lower = app_status.to_ascii_lowercase();
        let status = if pending_other_tabs.is_empty() {
            if app_status.starts_with(' ') {
                app_status
            } else {
                format!(" {app_status}")
            }
        } else {
            let pending = pending_other_tabs.join(", ");
            let switch = keymap.display_keys(keymap::TAB_NEXT);
            if app_status.is_empty() {
                format!(" Reply needed: {pending} · {switch} to switch")
            } else if app_status.starts_with(" · ") {
                format!(" Reply needed: {pending} · {switch} to switch{app_status}")
            } else {
                format!(" Reply needed: {pending} · {switch} to switch · {app_status}")
            }
        };
        let status_token = if status_lower.contains("error")
            || status_lower.contains("failed")
            || status_lower.contains("denied")
            || status_lower.contains("unavailable")
            || status_lower.contains("could not")
            || status_lower.contains("cannot")
        {
            "error"
        } else if status_lower.contains("uncertain")
            || status_lower.contains("waiting")
            || status_lower.contains("interrupt")
        {
            "warning"
        } else if status_lower.contains("complete")
            || status_lower.contains("reloaded")
            || status_lower.contains("set to")
            || status_lower.contains("attached")
            || status_lower.contains("cleared")
            || status_lower.contains("saved")
            || status_lower.contains("created")
            || status_lower.contains("revoked")
        {
            "success"
        } else {
            "text"
        };
        let status_padding = safe_width.saturating_sub(display_width(&status));
        let status = format!("{status}{}", " ".repeat(status_padding));
        theme::foreground(status_token, &status)
    }
}
