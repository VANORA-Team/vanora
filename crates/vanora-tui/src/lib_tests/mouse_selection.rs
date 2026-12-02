//! Mouse selection, clicks, scrollbar grabs, hover, wheel scrolling and prompt selection.

use super::*;

fn left_drag(row: u16, column: u16) -> MouseEvent {
    mouse_event(MouseEventKind::Drag(MouseButton::Left), row, column)
}

#[test]
fn a_drag_across_rows_copies_them_with_trailing_spaces_stripped() {
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 6,
        rows: vec![" one   ".to_owned(), " two   ".to_owned()],
        ..Default::default()
    };

    let forward = rows.selected_text(&drag_selection((4, 1), (5, 3)));
    let backward = rows.selected_text(&drag_selection((5, 3), (4, 1)));

    assert_eq!(forward.as_deref(), Some("one\ntwo"));
    assert_eq!(backward, forward, "the drag direction does not matter");
}

#[test]
fn a_drag_past_the_window_clamps_to_the_edge_rows_and_columns() {
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 5,
        rows: vec![" abc ".to_owned(), " def ".to_owned()],
        ..Default::default()
    };

    assert_eq!(
        rows.clamped_cell(0, 0),
        Some(TranscriptCell {
            document_row: 4,
            column: 1
        })
    );
    assert_eq!(
        rows.clamped_cell(99, 99),
        Some(TranscriptCell {
            document_row: 5,
            column: 5
        })
    );
    assert_eq!(
        rows.cell(6, 2),
        None,
        "a press below the painted rows does not start a selection"
    );
}

#[test]
fn the_selection_highlight_uses_the_selected_background_only_on_covered_cells() {
    init_test_theme();
    let line = text::line(vec![
        text::plain("ab"),
        text::span(theme::fg("text"), "cde"),
    ]);

    let highlighted = highlight_selection_columns(line, 2, 3);
    let selected = theme::bg("selectedBg").bg;
    let visible: Vec<&str> = highlighted
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();

    assert_eq!(visible, ["ab", "cd", "e"]);
    assert_ne!(highlighted.spans[0].style.bg, selected);
    assert_eq!(highlighted.spans[1].style.bg, selected);
    assert_ne!(highlighted.spans[2].style.bg, selected);
}

#[test]
fn selection_row_text_drops_embedded_terminal_sequences() {
    init_test_theme();
    let linked = text::line(vec![text::span(
        theme::fg("mdLink"),
        "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\!",
    )]);

    assert_eq!(line_text(&linked), "link!");
}

#[test]
fn a_drawn_link_reports_the_screen_columns_of_its_label() {
    init_test_theme();
    let app = test_app();
    let body = [text::line(vec![
        text::plain("go "),
        text::plain("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"),
    ])];

    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert_eq!(
        hits.hyperlinks,
        [HyperlinkHit {
            row: 0,
            start_col: 4,
            end_col: 7,
            url: "https://example.com".to_owned(),
        }]
    );
}

#[test]
fn a_window_that_blocks_selection_reports_no_clickable_links() {
    init_test_theme();
    let app = test_app();
    let body = [text::line(vec![text::plain(
        "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\",
    )])];

    let (_, hits) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);

    assert!(hits.hyperlinks.is_empty());
}

#[test]
fn a_drag_selection_keeps_its_highlight_across_frames() {
    init_test_theme();
    let mut app = test_app();
    let selection = drag_selection((0, 1), (1, 4));
    app.transcript_selection = Some(selection);

    let (first, hits) = draw_transcript_window_with(
        &app,
        &text::raw_rows("one\ntwo\nthree\n"),
        20,
        6,
        6,
        1,
        true,
        ImageProtocol::Off,
    );
    let (second, _) = draw_transcript_window_with(
        &app,
        &text::raw_rows("one\ntwo\nthree\n"),
        20,
        6,
        6,
        1,
        true,
        ImageProtocol::Off,
    );

    assert!(!hits.selection_expired);
    assert_eq!(
        hits.transcript.rows.len(),
        4,
        "three rows plus the phantom tail"
    );
    assert_eq!(
        hits.transcript.selected_text(&selection).as_deref(),
        Some("one\ntwo")
    );
    let selected = theme::bg("selectedBg")
        .bg
        .expect("the selectedBg token has a background");
    assert_eq!(first[(1, 0)].bg, selected);
    assert_ne!(first[(0, 0)].bg, selected);
    assert_eq!(first, second, "the highlight survives the next frame");
}

#[test]
fn a_non_selectable_window_expires_the_selection() {
    init_test_theme();
    let mut app = test_app();
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    let (_, panel) = draw_transcript_window_with(
        &app,
        &text::raw_rows("one\ntwo\nthree\n"),
        20,
        6,
        6,
        1,
        false,
        ImageProtocol::Off,
    );

    assert!(panel.selection_expired);
    assert!(panel.transcript.rows.is_empty());
}

#[test]
fn scrolling_the_window_keeps_the_selection_after_a_cached_frame() {
    init_test_theme();
    let rows: String = (0..20).map(|row| format!("row {row}\n")).collect();
    let body = text::raw_rows(&rows);
    let mut app = test_app();
    let (_, first) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let selection = TranscriptSelection {
        anchor: TranscriptCell {
            document_row: first.transcript.first_line + 1,
            column: 1,
        },
        cursor: TranscriptCell {
            document_row: first.transcript.first_line + 2,
            column: 2,
        },
        dragged: true,
    };
    app.transcript_selection = Some(selection);
    let (_, selected) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let copied = selected.transcript.selected_text(&selection);
    assert!(copied.as_deref().is_some_and(|text| !text.is_empty()));

    app.scroll_from_bottom = 4;
    let (_, scrolled) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert!(!scrolled.selection_expired, "a scroll keeps the selection");
    assert_ne!(scrolled.transcript.first_line, first.transcript.first_line);
    assert_ne!(
        scrolled.transcript.rows, first.transcript.rows,
        "the rows are still cut from the window the frame paints"
    );
    assert_eq!(
        scrolled.transcript.selected_text(&selection),
        copied,
        "the same document cells still copy the same text"
    );
}

#[test]
fn a_drag_that_repeats_the_selection_cell_repaints_nothing() {
    let mut app = test_app();
    let selection = drag_selection((4, 1), (5, 3));
    app.transcript_selection = Some(selection);
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 5,
        rows: vec![" abc ".to_owned(), " def ".to_owned()],
        ..Default::default()
    };

    let repeat = left_drag(5, 3);

    assert!(
        repeats_transcript_drag(&Event::Mouse(repeat), &app, &rows),
        "a drag that stays on the selection cell paints the selection already on screen"
    );
    assert!(!apply_transcript_mouse_drag(&mut app, &rows, repeat));
    assert_eq!(
        app.transcript_selection,
        Some(selection),
        "the repeated cell leaves the selection alone"
    );
}

#[test]
fn a_copy_on_select_copy_waits_for_its_selection_to_settle() {
    let mut app = test_app();
    let released = Instant::now();
    schedule_selection_copy(&mut app, "word".to_owned(), "Copying…", released);
    assert_eq!(
        take_due_selection_copy(&mut app, released + SELECTION_COPY_SETTLE / 2),
        None,
        "a selection another click could still extend is not copied yet"
    );

    // The click after it widened the selection before it settled: one copy, of the last one.
    let widened = released + SELECTION_COPY_SETTLE / 2;
    schedule_selection_copy(&mut app, "the whole row".to_owned(), "Copying…", widened);
    assert_eq!(
        take_due_selection_copy(&mut app, released + SELECTION_COPY_SETTLE),
        None,
        "the wait starts over from the last release"
    );
    let copy = take_due_selection_copy(&mut app, widened + SELECTION_COPY_SETTLE)
        .expect("the settled selection is copied");
    assert_eq!(copy.text, "the whole row");
    assert_eq!(
        take_due_selection_copy(&mut app, widened + SELECTION_COPY_SETTLE * 2),
        None,
        "a copy goes to the clipboard once"
    );
}

#[test]
fn copy_on_select_keeps_the_drag_selection_highlighted() {
    let mut app = test_app();
    app.copy_on_select = true;
    let selection = drag_selection((4, 1), (5, 3));
    app.transcript_selection = Some(selection);
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 6,
        rows: vec![" one   ".to_owned(), " two   ".to_owned()],
        ..Default::default()
    };

    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[], &[], &[]).as_deref(),
        Some("one\ntwo")
    );
    assert_eq!(
        app.transcript_selection,
        Some(selection),
        "the copy leaves the selection highlighted"
    );
    assert!(app.expanded_tool_details.is_empty());

    app.copy_on_select = false;
    assert!(
        apply_transcript_release(&mut app, &rows, &[], &[], &[]).is_none(),
        "copy-on-select off copies nothing on release"
    );
    assert_eq!(
        app.transcript_selection,
        Some(selection),
        "the selection stays for Ctrl+X to copy"
    );
}

#[test]
fn a_release_without_a_drag_toggles_its_row_and_ends_the_selection() {
    let mut app = test_app();
    app.copy_on_select = true;
    let selection = TranscriptSelection {
        dragged: false,
        ..drag_selection((4, 1), (4, 1))
    };
    app.transcript_selection = Some(selection);
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 6,
        rows: vec![" one   ".to_owned()],
        ..Default::default()
    };

    assert!(apply_transcript_release(&mut app, &rows, &[], &[(3, 4)], &[]).is_none());
    assert_eq!(app.transcript_selection, None);
    assert!(
        app.toggled_thinking_runs.contains(&3),
        "a click still toggles the thinking run it landed on"
    );
}

/// Presses `cell` `clicks` times inside the multi-click interval, replacing the selection on
/// every press the way the event loop does.
fn click_transcript(app: &mut App, rows: &TranscriptRows, cell: TranscriptCell, clicks: u8) {
    let start = Instant::now();
    for click in 0..clicks {
        let selection = transcript_press_selection(
            app,
            rows,
            cell,
            start + Duration::from_millis(u64::from(click) * 100),
        );
        app.transcript_selection = Some(selection);
    }
}

#[test]
fn a_double_click_selects_the_word_under_the_cell() {
    let rows = selection_rows(&[" foo-bar_baz qux"], 1, 30);

    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 6
        }),
        Some((1, 11)),
        "the joiner characters keep one word"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 14
        }),
        Some((13, 15)),
        "whitespace ends the word"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 20
        }),
        None,
        "a cell past the row text selects no word"
    );
}

#[test]
fn a_double_click_joins_paths_addresses_and_contractions() {
    let rows = selection_rows(
        &[
            " src/lib.rs:12 user@example.com it's ",
            " C:\\Users\\me +1 ~2",
        ],
        1,
        40,
    );

    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 5
        }),
        Some((1, 13)),
        "a path, its extension and a line number select whole"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 20
        }),
        Some((15, 30)),
        "an address selects whole"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 34
        }),
        Some((32, 35)),
        "an apostrophe joins a contraction"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 5,
            column: 6
        }),
        Some((1, 11)),
        "a Windows path selects whole"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 5,
            column: 14
        }),
        Some((13, 14)),
        "a plus joins a sign and its number"
    );
}

#[test]
fn a_double_click_needs_the_same_cell() {
    let rows = selection_rows(&[" alpha beta"], 1, 20);
    let mut app = test_app();
    let start = Instant::now();

    let first = transcript_press_selection(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 2,
        },
        start,
    );
    assert!(!first.dragged);
    let adjacent = transcript_press_selection(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 3,
        },
        start + Duration::from_millis(100),
    );
    assert!(
        !adjacent.dragged,
        "another cell in the same word starts a new click sequence"
    );
    let same = transcript_press_selection(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 3,
        },
        start + Duration::from_millis(200),
    );
    assert!(
        same.dragged,
        "the second press on that cell is a double click"
    );
    assert_eq!(
        (same.anchor, same.cursor),
        (
            TranscriptCell {
                document_row: 4,
                column: 1
            },
            TranscriptCell {
                document_row: 4,
                column: 5
            }
        )
    );
}

#[test]
fn a_press_after_the_multi_click_interval_starts_a_new_click_sequence() {
    let rows = selection_rows(&[" alpha beta"], 1, 20);
    let mut app = test_app();
    let start = Instant::now();
    let cell = TranscriptCell {
        document_row: 4,
        column: 2,
    };

    assert!(!transcript_press_selection(&mut app, &rows, cell, start).dragged);
    assert!(
        transcript_press_selection(&mut app, &rows, cell, start + Duration::from_millis(100))
            .dragged
    );
    let late = transcript_press_selection(
        &mut app,
        &rows,
        cell,
        start
            + Duration::from_millis(100)
            + TRANSCRIPT_MULTI_CLICK_INTERVAL
            + Duration::from_millis(1),
    );
    assert!(
        !late.dragged,
        "a press past the double-click interval is a single click again"
    );
}

#[test]
fn a_fourth_click_on_the_same_cell_is_a_plain_click_again() {
    let rows = selection_rows(&[" alpha beta"], 1, 20);
    let mut app = test_app();

    click_transcript(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 2,
        },
        4,
    );
    let selection = app
        .transcript_selection
        .expect("the fourth press keeps a selection");
    assert!(!selection.dragged, "the count wraps back to a plain click");
    assert_eq!(
        selection.anchor,
        TranscriptCell {
            document_row: 4,
            column: 2
        }
    );
}

#[test]
fn a_triple_click_selects_the_whole_painted_row() {
    let rows = selection_rows(&[" one two ", " three "], 1, 8);
    let mut app = test_app();
    app.copy_on_select = true;

    click_transcript(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 5,
            column: 2,
        },
        3,
    );
    assert_eq!(rows.line_bounds(5), Some((1, 8)));
    let selection = app
        .transcript_selection
        .expect("the triple click keeps its selection");
    assert_eq!(
        (selection.anchor, selection.cursor, selection.dragged),
        (
            TranscriptCell {
                document_row: 5,
                column: 1
            },
            TranscriptCell {
                document_row: 5,
                column: 8
            },
            true
        )
    );
    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[], &[], &[]).as_deref(),
        Some("three")
    );
}

#[test]
fn a_double_click_release_copies_its_word_and_skips_the_row_toggle() {
    let rows = selection_rows(&[" one two"], 1, 12);
    let mut app = test_app();
    app.copy_on_select = true;

    click_transcript(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 6,
        },
        2,
    );
    let selection = app
        .transcript_selection
        .expect("the double click keeps its selection");
    assert_eq!((selection.anchor.column, selection.cursor.column), (5, 7));
    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[(9, 4)], &[(3, 4)], &[]).as_deref(),
        Some("two")
    );
    assert!(
        app.expanded_tool_details.is_empty(),
        "the double click does not toggle the tool row"
    );
    assert!(
        app.toggled_thinking_runs.is_empty(),
        "the double click does not toggle the thinking row"
    );
    assert_eq!(
        app.transcript_selection,
        Some(selection),
        "the copied word stays highlighted"
    );
}

#[test]
fn a_single_click_still_toggles_the_tool_detail_it_landed_on() {
    let rows = selection_rows(&[" one two"], 1, 12);
    let mut app = test_app();
    app.copy_on_select = true;
    push_tool_call(&mut app.transcript, "call-1", "echo one", "one");
    let id = app.transcript.tool_detail_ids_in_order()[0];

    click_transcript(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 2,
        },
        1,
    );
    assert!(
        !app.transcript_selection
            .expect("the press starts a selection")
            .dragged
    );
    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[(id, 4)], &[], &[]),
        None
    );
    assert!(
        app.expanded_tool_details.contains(&id),
        "a single click still toggles the tool detail"
    );
    assert_eq!(
        app.transcript_selection, None,
        "the click ends the empty selection"
    );
}

#[test]
fn a_drag_onto_a_new_cell_repaints_the_selection_once() {
    let mut app = test_app();
    app.transcript_selection = Some(drag_selection((4, 1), (5, 3)));
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 5,
        rows: vec![" abc ".to_owned(), " def ".to_owned()],
        ..Default::default()
    };
    let moved = left_drag(5, 4);

    assert!(!repeats_transcript_drag(&Event::Mouse(moved), &app, &rows));
    assert!(apply_transcript_mouse_drag(&mut app, &rows, moved));
    let selection = app
        .transcript_selection
        .expect("the drag keeps the selection");
    assert_eq!(
        selection.cursor,
        TranscriptCell {
            document_row: 5,
            column: 4
        }
    );
    assert!(selection.dragged);
    assert!(
        !apply_transcript_mouse_drag(&mut app, &rows, moved),
        "the cell the pointer already covers is not repainted again"
    );
}

#[test]
fn the_selection_highlight_covers_only_the_rows_it_reaches() {
    init_test_theme();
    let body = text::raw_rows("one\ntwo\nthree\nfour\n");
    let plain_app = test_app();
    let (plain, _) =
        draw_transcript_window_with(&plain_app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let mut app = test_app();
    app.transcript_selection = Some(drag_selection((1, 1), (2, 2)));
    let (selected, _) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let selected_bg = theme::bg("selectedBg")
        .bg
        .expect("the selectedBg token has a background");

    for row in 1..=2u16 {
        assert_eq!(selected[(1, row)].bg, selected_bg, "row {row} is covered");
    }
    assert_eq!(
        selected[(10, 1)],
        plain[(10, 1)],
        "the covered row keeps the cells past its last selected column"
    );
    for row in [0u16, 3] {
        for column in 0..20u16 {
            assert_eq!(
                selected[(column, row)],
                plain[(column, row)],
                "row {row} lies outside the selection"
            );
        }
    }
}

#[test]
fn a_released_drag_copies_the_same_text_after_a_cached_frame() {
    init_test_theme();
    let body = text::raw_rows("one\ntwo\nthree\n");
    let mut app = test_app();
    // The first frame fills the row cache with no selection, so the frame that paints the drag
    // reuses the rows instead of cutting them from the document again.
    draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let selection = drag_selection((0, 1), (2, 3));
    app.transcript_selection = Some(selection);
    let (_, cached) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let mut fresh_app = test_app();
    fresh_app.transcript_selection = Some(selection);
    let (_, fresh) =
        draw_transcript_window_with(&fresh_app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert_eq!(
        cached.transcript.selected_text(&selection),
        fresh.transcript.selected_text(&selection),
        "the cached rows copy the text the cold frame copied"
    );
    assert_eq!(
        cached.transcript.selected_text(&selection).as_deref(),
        Some("one\ntwo\nthr")
    );
}

#[test]
fn scrolling_the_window_keeps_the_selection() {
    init_test_theme();
    let rows: String = (0..20).map(|row| format!("row {row}\n")).collect();
    let body = text::raw_rows(&rows);
    let mut app = test_app();
    let (_, first) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let selection = TranscriptSelection {
        anchor: TranscriptCell {
            document_row: first.transcript.first_line + 1,
            column: 1,
        },
        cursor: TranscriptCell {
            document_row: first.transcript.first_line + 2,
            column: 2,
        },
        dragged: true,
    };
    app.transcript_selection = Some(selection);
    let (_, selected) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(!selected.selection_expired);
    assert_eq!(selected.transcript.rows, first.transcript.rows);

    app.scroll_from_bottom = 4;
    let (_, scrolled) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert!(!scrolled.selection_expired, "a scroll keeps the selection");
    assert_ne!(scrolled.transcript.first_line, first.transcript.first_line);
    assert_ne!(
        scrolled.transcript.rows, first.transcript.rows,
        "the rows are still cut from the window the frame paints"
    );
    assert_eq!(
        scrolled.transcript.selected_text(&selection),
        selected.transcript.selected_text(&selection)
    );
}

#[test]
fn streamed_rows_keep_the_selection_and_its_text() {
    init_test_theme();
    let mut app = test_app();
    let before: String = (0..10).map(|row| format!("row {row}\n")).collect();
    let (_, first) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&before),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );
    let selection = TranscriptSelection {
        anchor: TranscriptCell {
            document_row: first.transcript.first_line + 1,
            column: 1,
        },
        cursor: TranscriptCell {
            document_row: first.transcript.first_line + 2,
            column: 2,
        },
        dragged: true,
    };
    app.transcript_selection = Some(selection);
    let (_, selected) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&before),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );
    let copied = selected
        .transcript
        .selected_text(&selection)
        .expect("the selection copies from the document");

    let after = format!("{before}row 10\nrow 11\nrow 12\n");
    let (_, appended) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&after),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );

    assert!(
        !appended.selection_expired,
        "streamed output never clears the selection"
    );
    assert_ne!(
        appended.transcript.first_line, first.transcript.first_line,
        "the follow-bottom window moved with the appended rows"
    );
    assert_eq!(
        appended.transcript.selected_text(&selection).as_deref(),
        Some(copied.as_str()),
        "the selection still covers the rows it was dragged over"
    );
}

#[test]
fn a_selection_copies_document_rows_outside_the_window() {
    init_test_theme();
    let mut app = test_app();
    let rows: String = (0..20).map(|row| format!("row {row}\n")).collect();
    let (_, first) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&rows),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );
    assert!(
        first.transcript.first_line > 5,
        "the window sits below the rows the selection covers"
    );
    let selection = drag_selection((1, 1), (5, 2));
    app.transcript_selection = Some(selection);
    let (_, hits) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&rows),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );

    assert_eq!(
        hits.transcript.selected_text(&selection).as_deref(),
        Some("row 1\nrow 2\nrow 3\nrow 4\nro"),
        "the copy reads the full document, not only the painted window"
    );
}

#[test]
fn selection_columns_follow_each_document_rows_padding() {
    let selection = drag_selection((0, 0), (2, 3));

    assert_eq!(
        selection_columns(&selection, 0, 0, 10),
        Some((0, 9)),
        "an opening row with no left pad is covered from its first column"
    );
    assert_eq!(
        selection_columns(&selection, 1, 1, 10),
        Some((1, 10)),
        "a body row starts at its own left pad"
    );
    assert_eq!(selection_columns(&selection, 2, 1, 10), Some((1, 3)));
    assert_eq!(selection_columns(&selection, 3, 1, 10), None);
}

#[test]
fn a_selection_across_opening_and_body_rows_copies_each_rows_padding() {
    let rows = TranscriptRows {
        first_row: 0,
        first_line: 0,
        prefix_rows: 1,
        left_pad: 1,
        width: 10,
        rows: vec!["header".to_owned(), " body".to_owned(), " next".to_owned()],
        document: Some(TranscriptText::from_rows(vec![
            "header".to_owned(),
            "body".to_owned(),
            "next".to_owned(),
        ])),
        ..Default::default()
    };
    let selection = drag_selection((0, 0), (1, 2));

    assert_eq!(
        rows.selected_text(&selection).as_deref(),
        Some("header\nbo"),
        "the opening row keeps no pad while the body row starts at the window pad"
    );
}

#[test]
fn a_drag_past_the_window_edge_scrolls_one_row_per_interval() {
    init_test_theme();
    let mut app = test_app();
    app.scroll_from_bottom = 5;
    let body = text::raw_rows(&"row\n".repeat(20));
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    app.record_transcript_geometry(hits.document_rows, 6);
    let start = Instant::now();
    let selection = drag_selection(
        (hits.transcript.first_line + 1, 1),
        (hits.transcript.first_line + 2, 2),
    );
    app.transcript_selection = Some(selection);

    let below = mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        hits.transcript
            .last_screen_row()
            .expect("the window paints rows")
            .saturating_add(1),
        3,
    );
    update_transcript_autoscroll(&mut app, &hits.transcript, below, start);
    assert!(app.transcript_autoscroll.is_some());

    assert!(
        !advance_transcript_autoscroll(
            &mut app,
            &hits.transcript,
            hits.document_rows,
            start + TRANSCRIPT_AUTOSCROLL_INTERVAL - Duration::from_millis(1),
        ),
        "the edge scroll waits for the interval"
    );
    assert_eq!(app.scroll_from_bottom, 5);

    assert!(advance_transcript_autoscroll(
        &mut app,
        &hits.transcript,
        hits.document_rows,
        start + TRANSCRIPT_AUTOSCROLL_INTERVAL,
    ));
    assert_eq!(app.scroll_from_bottom, 4, "one row scrolled down");
    assert_eq!(
        app.transcript_selection
            .expect("the drag keeps its selection")
            .cursor
            .document_row,
        hits.document_rows - app.scroll_from_bottom - 1,
        "the selection edge follows the new bottom row"
    );

    let inside = mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        hits.transcript.first_row + 1,
        3,
    );
    update_transcript_autoscroll(&mut app, &hits.transcript, inside, start);
    assert!(
        app.transcript_autoscroll.is_none(),
        "the pointer back inside the window stops the edge scroll"
    );
}

#[test]
fn a_release_stops_the_edge_scroll() {
    let mut app = test_app();
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    app.transcript_autoscroll = Some(TranscriptAutoScroll {
        direction: -1,
        column: 1,
        at: Instant::now(),
    });
    let rows = selection_rows(&[" one ", " two "], 1, 6);

    apply_transcript_release(&mut app, &rows, &[], &[], &[]);

    assert!(app.transcript_autoscroll.is_none());
}

#[test]
fn a_repaint_without_a_search_does_not_report_the_document_text() {
    init_test_theme();
    let mut app = test_app();
    let body = text::raw_rows("one\ntwo\nthree\n");
    let (_, first) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert!(
        first.transcript_text.is_none(),
        "no search reads the document text"
    );
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    let (_, repaint) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert!(repaint.transcript_text.is_none());
    assert_eq!(repaint.transcript.rows, first.transcript.rows);
}

#[test]
fn an_open_search_reports_the_text_of_every_painted_row() {
    init_test_theme();
    let mut app = test_app();
    app.search = Some(TranscriptSearch::new());
    let body = text::raw_rows("one\ntwo\nthree\n");
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    let text = hits
        .transcript_text
        .expect("an open search reports the document text");
    assert_eq!(text.rows(), ["one", "two", "three", ""]);

    let (_, changed) = draw_transcript_window_with(
        &app,
        &text::raw_rows("one\ntwo\nfour\n"),
        20,
        6,
        6,
        1,
        true,
        ImageProtocol::Off,
    );
    assert_eq!(
        changed
            .transcript_text
            .expect("the changed document is reported again")
            .rows(),
        ["one", "two", "four", ""]
    );
}

#[test]
fn a_press_on_the_scrollbar_column_grabs_the_track_instead_of_selecting_text() {
    init_test_theme();
    let mut app = test_app();
    app.transcript_scroll_activity = Some(Instant::now());
    let body = text::raw_rows(&"row\n".repeat(20));
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let scrollbar = hits
        .transcript
        .scrollbar
        .expect("a document that overflows draws a track");

    assert_eq!(scrollbar.column, 19, "the track takes the right margin");
    assert_eq!(scrollbar.first_row, 0);
    assert_eq!(scrollbar.rows, 6);
    assert_eq!(
        transcript_press(
            &hits.transcript,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 19)
        ),
        TranscriptPress::Scrollbar,
        "the track column grabs the bar instead of starting a selection"
    );
    assert_eq!(
        transcript_press(
            &hits.transcript,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 5)
        ),
        TranscriptPress::Selection(TranscriptCell {
            document_row: 18,
            column: 5
        })
    );
    assert_eq!(
        transcript_press(
            &hits.transcript,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 9, 19)
        ),
        TranscriptPress::Nothing,
        "a press below the track reaches no row"
    );
}

#[test]
fn dragging_the_scrollbar_scrolls_the_window_to_its_ends() {
    init_test_theme();
    let body = text::raw_rows(&"row\n".repeat(40));
    let mut app = test_app();
    app.scroll_from_bottom = 10;
    app.transcript_scroll_activity = Some(Instant::now());
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    app.record_transcript_geometry(hits.document_rows, 6);
    let scrollbar = hits
        .transcript
        .scrollbar
        .expect("the overflow draws a track");
    app.transcript_scrollbar_drag = true;

    assert!(apply_transcript_mouse_drag(
        &mut app,
        &hits.transcript,
        left_drag(scrollbar.first_row, 19)
    ));
    assert_eq!(
        app.scroll_from_bottom, scrollbar.max_offset,
        "the track's first row scrolls to the top of the document"
    );
    assert_eq!(app.transcript_frozen_row, Some(0));
    assert!(
        app.transcript_selection.is_none(),
        "a scrollbar drag never starts a text selection"
    );
    assert!(
        !apply_transcript_mouse_drag(
            &mut app,
            &hits.transcript,
            left_drag(scrollbar.first_row, 19)
        ),
        "the track row the window is already dragged to repaints nothing"
    );
    assert!(apply_transcript_mouse_drag(
        &mut app,
        &hits.transcript,
        left_drag(scrollbar.first_row + scrollbar.rows - 1, 19)
    ));
    assert_eq!(
        app.scroll_from_bottom, 0,
        "the track's last row scrolls to the bottom of the document"
    );
    assert_eq!(app.transcript_frozen_row, None);
}

#[test]
fn a_press_inside_the_thumb_keeps_the_grab_offset_while_dragging() {
    init_test_theme();
    let body = text::raw_rows(&"row\n".repeat(40));
    let mut app = test_app();
    app.scroll_from_bottom = 20;
    app.transcript_scroll_activity = Some(Instant::now());
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    app.record_transcript_geometry(hits.document_rows, 6);
    let scrollbar = hits
        .transcript
        .scrollbar
        .expect("the overflow draws a track");
    assert_eq!((scrollbar.thumb_start, scrollbar.thumb_rows), (2, 2));
    let press_row = scrollbar.first_row + scrollbar.thumb_start + 1;

    assert!(
        !begin_transcript_scrollbar_drag(
            &mut app,
            &hits.transcript,
            mouse_event(MouseEventKind::Down(MouseButton::Left), press_row, 19)
        ),
        "grabbing the thumb does not move it"
    );
    assert_eq!(app.scroll_from_bottom, 20);
    assert_eq!(
        app.transcript_scrollbar_grab, 1,
        "the press held the second thumb row"
    );

    assert!(apply_transcript_mouse_drag(
        &mut app,
        &hits.transcript,
        left_drag(press_row + 1, 19)
    ));
    assert_eq!(
        app.scroll_from_bottom, 9,
        "the thumb keeps its grip while the pointer moves one track row"
    );
    let (_, moved) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let moved_bar = moved
        .transcript
        .scrollbar
        .expect("the drag keeps the track");
    assert_eq!((moved_bar.thumb_start, moved_bar.thumb_rows), (3, 2));
}

#[test]
fn a_track_click_centres_the_thumb_under_the_pointer() {
    init_test_theme();
    let body = text::raw_rows(&"row\n".repeat(40));
    let mut app = test_app();
    app.scroll_from_bottom = 20;
    app.transcript_scroll_activity = Some(Instant::now());
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    app.record_transcript_geometry(hits.document_rows, 6);
    let scrollbar = hits
        .transcript
        .scrollbar
        .expect("the overflow draws a track");
    let click_row = scrollbar.first_row + scrollbar.rows - 1;

    assert!(begin_transcript_scrollbar_drag(
        &mut app,
        &hits.transcript,
        mouse_event(MouseEventKind::Down(MouseButton::Left), click_row, 19)
    ));
    assert_eq!(
        app.transcript_scrollbar_grab, 1,
        "bare track grabs the middle of the thumb"
    );

    let (_, after) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let after = after
        .transcript
        .scrollbar
        .expect("the click keeps the track");
    assert_eq!(
        after.thumb_start + after.thumb_rows / 2,
        click_row - after.first_row,
        "the thumb centre lands on the clicked track row"
    );
}

#[test]
fn only_the_scrollbar_modes_that_draw_a_track_grab_the_margin() {
    init_test_theme();
    let overflow = text::raw_rows(&"row\n".repeat(20));
    let fitting = text::raw_rows("one\ntwo\nthree\n");
    let press = mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 19);
    let mut app = test_app();
    app.transcript_scroll_activity = Some(Instant::now());

    let (_, auto) =
        draw_transcript_window_with(&app, &overflow, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(auto.transcript.scrollbar.is_some());
    let (_, auto_fitting) =
        draw_transcript_window_with(&app, &fitting, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(
        auto_fitting.transcript.scrollbar.is_none(),
        "auto hides a track with nothing to scroll"
    );
    assert_ne!(
        transcript_press(&auto_fitting.transcript, press),
        TranscriptPress::Scrollbar
    );

    app.scrollbar_mode = preferences::ScrollbarMode::Always;
    let (_, always) =
        draw_transcript_window_with(&app, &fitting, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(
        always.transcript.scrollbar.is_some(),
        "always keeps the track when the rows fit"
    );
    assert_eq!(
        transcript_press(&always.transcript, press),
        TranscriptPress::Scrollbar
    );

    app.scrollbar_mode = preferences::ScrollbarMode::Hidden;
    let (_, hidden) =
        draw_transcript_window_with(&app, &overflow, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(
        hidden.transcript.scrollbar.is_none(),
        "hidden draws no track to grab"
    );
    assert_eq!(
        transcript_press(&hidden.transcript, press),
        TranscriptPress::Selection(TranscriptCell {
            document_row: 18,
            column: 18
        }),
        "without a track the margin stays part of the transcript"
    );
}

#[test]
fn a_click_on_the_prompt_places_the_cursor_at_its_cell() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("one\ntwo".to_owned());
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let editor = drawn
        .editor_input
        .expect("the editing frame reports its input rows");
    assert!(
        !editor.contains(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            editor.first_row.saturating_sub(1),
            u16::try_from(editor.padding + 2).expect("a narrow padding"),
        )),
        "a press on the row above the input is not an input cell"
    );

    let first_line = mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        editor.first_row,
        u16::try_from(editor.padding + 2).expect("a narrow padding"),
    );
    app.place_prompt_cursor(editor, first_line);
    assert_eq!(app.cursor, 2, "the click maps to the first line's column");

    let second_line = mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        editor.first_row + 1,
        u16::try_from(editor.padding + 2).expect("a narrow padding"),
    );
    app.place_prompt_cursor(editor, second_line);
    assert_eq!(
        app.cursor, 6,
        "the click maps through the newline to the second line"
    );
}

#[test]
fn typing_after_clicking_a_folded_paste_preserves_its_contents() {
    let mut app = test_app();
    let pasted = "a".repeat(1001);
    app.insert_prompt_paste(&pasted);
    let editor = EditorInputHit {
        first_row: 0,
        rows: 1,
        padding: 0,
        width: 80,
        scroll: 0,
    };
    let press = |column| mouse_event(MouseEventKind::Down(MouseButton::Left), 0, column);
    app.place_prompt_cursor(editor, press(2));
    app.insert_char('[');
    app.place_prompt_cursor(editor, press(app.prompt.len() as u16 - 2));
    app.insert_char(']');
    assert_eq!(app.expanded_prompt(), format!("[{pasted}]"));
}

#[test]
fn editor_mouse_press_and_drag_selects_prompt_text() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.copy_on_select = true;
    app.set_prompt("hello world".to_owned());
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let editor = drawn
        .editor_input
        .expect("the editing frame reports its input rows");

    let press = mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        editor.first_row,
        u16::try_from(editor.padding).expect("the padding fits a column"),
    );
    app.begin_prompt_selection(editor, press);
    assert_eq!(app.cursor, 0, "the press places the cursor at its cell");
    assert_eq!(
        app.prompt_selection,
        Some(PromptSelection {
            anchor: 0,
            cursor: 0,
            dragged: false,
        })
    );

    let drag = mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        editor.first_row,
        u16::try_from(editor.padding + 5).expect("the column fits"),
    );
    assert!(app.apply_prompt_selection_drag(editor, drag));
    assert_eq!(
        app.prompt_selection,
        Some(PromptSelection {
            anchor: 0,
            cursor: 5,
            dragged: true,
        })
    );
    assert_eq!(app.selected_prompt_text().as_deref(), Some("hello"));
    assert_eq!(
        app.apply_prompt_selection_release().as_deref(),
        Some("hello")
    );
    assert_eq!(
        app.prompt_selection,
        Some(PromptSelection {
            anchor: 0,
            cursor: 5,
            dragged: true,
        }),
        "the copy leaves the selection highlighted"
    );
}

#[test]
fn prompt_selection_highlights_the_dragged_range_with_selected_bg() {
    init_test_theme();
    let layout = layout_prompt_input("hello world", 0, 80);
    let selection = PromptSelection {
        anchor: 0,
        cursor: 5,
        dragged: true,
    };
    let rows =
        crate::widgets::composer::prompt_rows(&layout, 1, 80, Some(("hello world", &selection)));
    let selected = theme::bg("selectedBg").bg;
    let mut column = 0usize;
    for span in &rows[0].spans {
        for _ in 0..display_width(&span.content) {
            if column < 5 {
                assert_eq!(span.style.bg, selected, "column {column} is selected");
            } else {
                assert_ne!(span.style.bg, selected, "column {column} is not selected");
            }
            column += 1;
        }
    }
}

#[test]
fn prompt_selection_click_without_drag_ends_the_selection() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("hello".to_owned());
    app.prompt_selection = Some(PromptSelection {
        anchor: 2,
        cursor: 2,
        dragged: false,
    });

    assert_eq!(
        app.apply_prompt_selection_release(),
        None,
        "a press and release without motion copies nothing"
    );
    assert_eq!(
        app.prompt_selection, None,
        "the plain click that placed the cursor leaves no selection"
    );
}

#[test]
fn prompt_selection_is_cleared_by_keyboard_editing() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("hello".to_owned());
    let selection = PromptSelection {
        anchor: 0,
        cursor: 3,
        dragged: true,
    };
    app.prompt_selection = Some(selection);

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.prompt_selection, None, "an edit drops the highlight");

    app.prompt_selection = Some(selection);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.prompt_selection, None, "Esc drops the highlight");
}

#[test]
fn prompt_selection_stays_highlighted_when_copy_on_select_is_off() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.copy_on_select = false;
    app.set_prompt("hello world".to_owned());
    let selection = PromptSelection {
        anchor: 0,
        cursor: 5,
        dragged: true,
    };
    app.prompt_selection = Some(selection);

    assert_eq!(
        app.apply_prompt_selection_release(),
        None,
        "copy-on-select off copies nothing on release"
    );
    assert_eq!(
        app.prompt_selection,
        Some(selection),
        "the selection stays for Ctrl+X to copy"
    );
}

#[test]
fn copy_keys_keep_the_prompt_selection_in_both_copy_modes() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("hello world".to_owned());
    let selection = PromptSelection {
        anchor: 0,
        cursor: 5,
        dragged: true,
    };
    for copy_on_select in [false, true] {
        app.copy_on_select = copy_on_select;
        for key in [
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            app.prompt_selection = Some(selection);
            assert!(matches!(
                handle_key(&mut app, key, 80),
                Action::CopyPromptSelection
            ));
            assert_eq!(app.selected_prompt_text().as_deref(), Some("hello"));
            assert_eq!(app.prompt, "hello world");
            assert_eq!(app.last_ctrl_c, None);
        }
    }
}

// Mouse tracking sequences are written on Unix only; Windows reads the console's mouse input.
#[cfg(unix)]
#[test]
fn mouse_tracking_reports_every_pointer_move_outside_a_multiplexer() {
    assert_eq!(
        mouse_tracking_sequence(false, false, false, "xterm-256color"),
        "\x1b[?1003h\x1b[?1002h",
        "all-motion tracking turns on so the hover sees every cell"
    );
}

#[cfg(unix)]
#[test]
fn mouse_tracking_turns_all_motion_off_on_exit() {
    assert_eq!(MOUSE_TRACKING_OFF, "\x1b[?1003l");
}

#[cfg(unix)]
#[test]
fn a_terminal_multiplexer_keeps_button_mouse_tracking() {
    for (tmux, zellij, sty, term) in [
        (true, false, false, "xterm-256color"),
        (false, true, false, "xterm-256color"),
        (false, false, true, "xterm-256color"),
        (false, false, false, "tmux-256color"),
        (false, false, false, "screen-256color"),
    ] {
        assert_eq!(
            mouse_tracking_sequence(tmux, zellij, sty, term),
            "\x1b[?1003l\x1b[?1002h",
            "{term} forwards every motion report to its own panes, so 1003 stays off"
        );
    }
}

fn hover_test_rows() -> TranscriptRows {
    TranscriptRows {
        first_row: 0,
        first_line: 0,
        left_pad: 0,
        width: 10,
        rows: vec![" row ".to_owned()],
        scrollbar: Some(TranscriptScrollbar {
            column: 9,
            first_row: 0,
            rows: 6,
            thumb_start: 0,
            thumb_rows: 2,
            max_offset: 30,
            scroll: TranscriptScroll::Transcript,
        }),
        ..Default::default()
    }
}

#[test]
fn a_mouse_move_only_updates_the_hover_cell() {
    let mut app = test_app();
    app.scroll_from_bottom = 3;
    let rows = hover_test_rows();

    set_pointer(&mut app, &rows, Some((4, 2)));

    assert_eq!(app.pointer, Some((4, 2)));
    assert!(
        app.transcript_selection.is_none(),
        "a pointer move starts no selection"
    );
    assert!(
        !app.transcript_scrollbar_drag,
        "a pointer move grabs nothing"
    );
    assert_eq!(
        app.scroll_from_bottom, 3,
        "a pointer move leaves the scroll offset alone"
    );
    assert!(
        app.transcript_scroll_activity.is_none(),
        "moving over the rows starts no hide delay"
    );
}

#[test]
fn a_mouse_move_that_stays_in_its_cell_repaints_nothing() {
    let mut app = test_app();
    app.pointer = Some((4, 2));

    assert!(repeats_pointer_cell(
        &Event::Mouse(mouse_event(MouseEventKind::Moved, 2, 4)),
        &app
    ));
    assert!(!repeats_pointer_cell(
        &Event::Mouse(mouse_event(MouseEventKind::Moved, 3, 4)),
        &app
    ));
    assert!(
        !repeats_pointer_cell(&Event::Mouse(left_drag(2, 4)), &app),
        "a drag repeats through its own check"
    );
}

#[test]
fn hovering_the_scrollbar_shows_auto_without_a_scroll() {
    init_test_theme();
    let mut app = test_app();
    let body = text::raw_rows(&"line\n".repeat(20));

    let (_, hidden) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert!(
        hidden.transcript.scrollbar.is_none(),
        "without a scroll or a hover no track is drawn"
    );

    app.pointer = Some((19, 2));
    let (hovered, hits) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert_eq!(
        column_symbols(&hovered, 19),
        "││││┃┃",
        "the pointer on the track holds the auto track on screen"
    );
    assert!(
        hits.transcript.scrollbar.is_some(),
        "the hovered track reports the cells a press can grab"
    );

    app.pointer = Some((5, 2));
    let (_, left) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert!(
        left.transcript.scrollbar.is_none(),
        "off the track and past the activity window nothing is drawn"
    );
}

#[test]
fn leaving_a_hovered_scrollbar_keeps_auto_visible_for_the_hide_delay() {
    init_test_theme();
    let mut app = test_app();
    app.pointer = Some((19, 2));
    let body = text::raw_rows(&"line\n".repeat(20));
    let (_, hovered) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);

    set_pointer(&mut app, &hovered.transcript, Some((5, 2)));
    assert!(
        app.transcript_scroll_activity.is_some(),
        "leaving the track starts the hide delay a scroll gets"
    );
    let (_, lingering) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert!(
        lingering.transcript.scrollbar.is_some(),
        "the track stays for the delay after the pointer leaves"
    );

    let left = app
        .transcript_scroll_activity
        .expect("leaving the track marked activity");
    assert!(!app.expire_transcript_scroll_activity(left + Duration::from_millis(999)));
    assert!(app.expire_transcript_scroll_activity(left + widgets::scrollbar::AUTO_HIDE_DELAY));
    let (_, gone) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert!(
        gone.transcript.scrollbar.is_none(),
        "once the delay expires the auto track fades"
    );
}

#[test]
fn auto_wheel_accelerates_a_fast_spin_and_resets_on_a_new_gesture() {
    let mut wheel = WheelScrollAccelerator::default();
    let start = Instant::now();
    assert_eq!(wheel.next(-1, start), 1);
    assert_eq!(
        wheel.next(-1, start + Duration::from_millis(50)),
        2,
        "two notches 50 ms apart move two lines"
    );
    assert_eq!(
        wheel.next(-1, start + Duration::from_millis(70)),
        2,
        "the average gap stays around 50 ms"
    );
    assert_eq!(
        wheel.next(1, start + Duration::from_millis(80)),
        1,
        "the first notch of the other direction starts a new gesture"
    );
}

#[test]
fn wheel_scrolls_the_visible_panel_at_the_configured_rate_and_keeps_a_selection() {
    let mut app = test_app();
    app.wheel_scroll_lines = Some(2);
    app.transcript_rows = 10;
    app.document_rows = 28;
    app.scroll_from_bottom = 10;
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    app.scroll_with_wheel(1, false);
    assert_eq!(app.scroll_from_bottom, 8, "one notch scrolls two lines");
    assert!(
        app.transcript_selection.is_some(),
        "the wheel keeps the live selection"
    );

    app.scroll_with_wheel(-1, true);
    assert_eq!(
        app.scroll_from_bottom, 18,
        "alt+wheel multiplies the notch by five"
    );
    app.scroll_with_wheel(-1, false);
    assert_eq!(app.scroll_from_bottom, 18, "the wheel stops at the top");

    app.show_todos = true;
    app.todos_scroll_from_bottom = 5;
    app.scroll_with_wheel(-1, false);
    assert_eq!(
        app.todos_scroll_from_bottom, 7,
        "the wheel follows the visible TODO panel"
    );
    assert_eq!(
        app.scroll_from_bottom, 18,
        "the transcript offset stays put while the TODO panel is visible"
    );
}
