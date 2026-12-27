//! Mouse selection, clicks, scrollbar grabs, hover, wheel scrolling and prompt selection.

use super::*;

fn left_drag(row: u16, column: u16) -> MouseEvent {
    mouse_event(MouseEventKind::Drag(MouseButton::Left), row, column)
}

#[test]
fn a_drag_past_the_window_clamps_to_the_edge_rows_and_columns() {
    let mut app = test_app();
    app.transcript_selection = Some(drag_selection((4, 1), (4, 1)));
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 5,
        rows: vec![" abc ".to_owned(), " def ".to_owned()],
        ..Default::default()
    };

    assert!(apply_transcript_mouse_drag(
        &mut app,
        &rows,
        left_drag(99, 99)
    ));
    let selection = app
        .transcript_selection
        .expect("the drag past the window keeps its selection");
    assert_eq!(
        selection.cursor,
        TranscriptCell {
            document_row: 5,
            column: 5
        },
        "a drag past the window reaches the last painted row and column"
    );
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

    let (_, blocked) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert!(
        blocked.hyperlinks.is_empty(),
        "a window that blocks selection reports no clickable links"
    );
}

#[test]
fn a_drag_selection_keeps_its_highlight_across_frames() {
    init_test_theme();
    let mut app = test_app();
    app.quiet_startup = true;
    app.copy_on_select = true;
    app.frame_margins_draft = Some(preferences::FrameMargins { size: 2 });
    app.transcript.push_str("one\ntwo\nthree\n");
    let tabs = [test_tab(1)];
    let (rows, hits) = draw_rows(&app, &tabs, 80, 24);
    let row = rows.iter().position(|line| line.contains("one")).unwrap() as u16;
    let column = rows[usize::from(row)].find("one").unwrap() as u16;
    let now = Instant::now();
    conversation::press(
        &mut app,
        &hits,
        mouse_event(MouseEventKind::Down(MouseButton::Left), row, column + 1),
        now,
    );
    conversation::drag(&mut app, &hits, left_drag(row + 1, column + 1), now);
    let first = draw_frame_buffer(&app, &tabs, 80, 24);
    let (_, hits) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(
        conversation::release(&mut app, &hits, now)
            .map(|(text, _)| text)
            .as_deref(),
        Some("ne\ntw")
    );
    let second = draw_frame_buffer(&app, &tabs, 80, 24);
    let selected = theme::bg("selectedBg")
        .bg
        .expect("the selectedBg token has a background");
    assert_ne!(first[(column, row)].bg, selected);
    assert_eq!(first[(column + 1, row)].bg, selected);
    assert_eq!(first[(column + 1, row + 1)].bg, selected);
    assert_ne!(first[(column + 2, row + 1)].bg, selected);
    assert_eq!(first, second, "the highlight survives the next frame");
}

#[test]
fn dragging_across_a_user_message_highlights_against_its_band() {
    init_test_theme();
    let mut app = test_app();
    app.quiet_startup = true;
    app.copy_on_select = true;
    append_user_transcript_message(
        &mut app.transcript,
        "Check [docs](https://example.com) now",
        "",
    );
    let tabs = [test_tab(1)];
    let (rows, hits) = draw_rows(&app, &tabs, 80, 24);
    let plain_rows: Vec<String> = rows.iter().map(|line| strip_ansi(line)).collect();
    let row = plain_rows
        .iter()
        .position(|line| line.contains("Check") && line.contains("docs"))
        .expect("the user message is visible") as u16;
    let line = &plain_rows[usize::from(row)];
    let byte_check = line.find("Check").expect("Check is present");
    let check_col = text_util::display_width(&line[..byte_check]) as u16;
    let byte_docs = line.find("docs").expect("docs is present");
    let docs_col = text_util::display_width(&line[..byte_docs]) as u16;
    let bar_col = line
        .find(USER_MESSAGE_BAR)
        .map(|byte| text_util::display_width(&line[..byte]) as u16)
        .expect("user message bar is present");

    let now = Instant::now();
    // Press on 'k' in "Check" and drag through "docs".
    conversation::press(
        &mut app,
        &hits,
        mouse_event(MouseEventKind::Down(MouseButton::Left), row, check_col + 4),
        now,
    );
    conversation::drag(&mut app, &hits, left_drag(row, docs_col + 3), now);
    let buffer = draw_frame_buffer(&app, &tabs, 80, 24);
    let (_, hits) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(
        conversation::release(&mut app, &hits, now)
            .map(|(text, _)| text)
            .as_deref(),
        Some("k docs")
    );

    let user_bg = theme::bg("userMessageBg")
        .bg
        .expect("the userMessageBg token has a background");
    // Unselected band cells keep `userMessageBg` and the left accent bar is never selected.
    let byte_now = line.find("now").expect("now is present");
    let now_col = text_util::display_width(&line[..byte_now]) as u16;
    assert_eq!(buffer[(check_col, row)].bg, user_bg);
    assert_eq!(buffer[(now_col, row)].bg, user_bg);
    assert_ne!(buffer[(bar_col, row)].bg, buffer[(check_col + 4, row)].bg);

    // Selected cells on both plain user text and the OSC 8 link clearly contrast with the band.
    for col in [check_col + 4, docs_col] {
        let cell_bg = buffer[(col, row)].bg;
        assert_ne!(cell_bg, user_bg, "column {col} must change color");
        let contrast =
            theme::color_wcag_contrast(cell_bg, user_bg).expect("RGB selection contrast");
        assert!(
            contrast >= 1.65,
            "column {col}: expected >= 1.65 contrast against userMessageBg, got {contrast:.2}"
        );
    }
}

#[test]
fn clicking_markdown_links_opens_web_file_and_workspace_targets_without_blocking_drag() {
    init_test_theme();
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let manifest_path = manifest_dir.join("Cargo.toml");
    let manifest_url = url::Url::from_file_path(&manifest_path)
        .expect("manifest file URL")
        .to_string();

    let mut app = test_app();
    app.quiet_startup = true;
    app.copy_on_select = true;
    app.workspace_root = Some(manifest_dir);
    app.transcript.begin_markdown();
    app.transcript.push_str(&format!(
        "Open [web](https://example.com/docs) and [cargo](Cargo.toml#L1) and [manifest]({manifest_url}#L1-L5)\n"
    ));
    let tabs = [test_tab(1)];
    let (rows, mut hits) = draw_rows(&app, &tabs, 100, 24);
    let mut painted = conversation::PaintedScroll::default();
    conversation::after_frame(&mut app, &mut hits, &mut painted);

    let plain_rows: Vec<String> = rows.iter().map(|line| strip_ansi(line)).collect();
    let row = plain_rows
        .iter()
        .position(|line| {
            line.contains("web") && line.contains("cargo") && line.contains("manifest")
        })
        .expect("the markdown link row is visible") as u16;
    let line = &plain_rows[usize::from(row)];
    let col_of = |needle: &str| {
        let byte = line.find(needle).expect("label is visible");
        text_util::display_width(&line[..byte]) as u16
    };
    let web_col = col_of("web");
    let cargo_col = col_of("cargo");
    let manifest_col = col_of("manifest");
    let now = Instant::now();

    let click_at = |app: &mut App, column: u16| -> Option<String> {
        crate::hyperlinks::with_local_open_override(true, || {
            let mut opened = None;
            conversation::clear_gestures(app);
            conversation::press(
                app,
                &hits,
                mouse_event(MouseEventKind::Down(MouseButton::Left), row, column),
                now,
            );
            let copied = conversation::release_with_opener(app, &hits, now, |url| {
                opened = Some(url.to_owned());
                Ok(())
            });
            assert_eq!(copied, None, "a single click on a link does not copy text");
            opened
        })
    };

    assert_eq!(
        click_at(&mut app, web_col).as_deref(),
        Some("https://example.com/docs")
    );
    let cargo_target = click_at(&mut app, cargo_col).expect("workspace-relative file link opens");
    assert_eq!(
        crate::hyperlinks::classify_open_target(&cargo_target),
        Some(crate::hyperlinks::OpenTarget::LocalFile(
            manifest_path.clone()
        ))
    );
    let manifest_target = click_at(&mut app, manifest_col).expect("explicit file:// link opens");
    assert_eq!(
        crate::hyperlinks::classify_open_target(&manifest_target),
        Some(crate::hyperlinks::OpenTarget::LocalFile(manifest_path))
    );

    // Dragging across a link selects and copies text instead of opening the link.
    let mut opened = false;
    conversation::clear_gestures(&mut app);
    conversation::press(
        &mut app,
        &hits,
        mouse_event(MouseEventKind::Down(MouseButton::Left), row, web_col),
        now,
    );
    conversation::drag(&mut app, &hits, left_drag(row, cargo_col + 4), now);
    let copied = conversation::release_with_opener(&mut app, &hits, now, |_| {
        opened = true;
        Ok(())
    });
    assert!(!opened, "dragging from a link must not activate it");
    assert!(
        copied
            .as_ref()
            .is_some_and(|(text, _)| text.contains("web") && text.contains("cargo")),
        "dragging from a link still copies its text: {copied:?}"
    );
}

#[test]
fn non_osc8_markdown_links_survive_wrapping_and_user_bands() {
    init_test_theme();
    let content = crate::transcript::BlockRows {
        rows: vec![Line::from("prefix linkword suffix")],
        mappings: Vec::new(),
        links: vec![vanora_tui_sdk::markdown::Link {
            row: 0,
            columns: 7..15,
            url: "https://example.com/wrapped".to_owned(),
        }],
        band: vec![true],
    };
    let (lines, _, _, wrapped_links) =
        crate::transcript::wrap_transcript_block_lines(&content, 12, true);
    assert!(lines.len() >= 2, "row should wrap at width 12");
    assert_eq!(wrapped_links.len(), 1);
    assert_eq!(wrapped_links[0].url, "https://example.com/wrapped");
    // In a user-message band, wrapped text is indented by 1 column after the bar gap.
    let link_row = &lines[wrapped_links[0].row];
    let text = match link_row {
        crate::transcript::CachedLine::Owned(line) => line_text(line),
        _ => String::new(),
    };
    let start = wrapped_links[0].columns.start;
    let end = wrapped_links[0].columns.end;
    assert_eq!(&text[start..end], "linkword");
}

#[test]
fn a_markdown_selection_copies_the_same_source_after_resize() {
    init_test_theme();
    let mut app = test_app();
    app.quiet_startup = true;
    app.copy_on_select = true;
    app.transcript.begin_markdown();
    app.transcript.push_str(&format!(
        "{}\n\nBefore **alpha keep me omega** after.\n",
        "Some introductory words. ".repeat(7)
    ));
    let tabs = [test_tab(1)];
    let (screen, hits) = draw_rows(&app, &tabs, 100, 30);
    let (row, column) = screen
        .iter()
        .enumerate()
        .find_map(|(row, text)| {
            text.find("keep me")
                .map(|column| (row as u16, column as u16))
        })
        .expect("the first frame shows the sentence");
    let now = Instant::now();
    conversation::press(
        &mut app,
        &hits,
        mouse_event(MouseEventKind::Down(MouseButton::Left), row, column),
        now,
    );
    conversation::drag(&mut app, &hits, left_drag(row, column + 6), now);
    let (_, mut resized) = draw_rows(&app, &tabs, 40, 30);
    conversation::after_frame(
        &mut app,
        &mut resized,
        &mut conversation::PaintedScroll::default(),
    );
    assert_eq!(
        conversation::release(&mut app, &resized, now)
            .map(|(text, _)| text)
            .as_deref(),
        Some("keep me")
    );

    app.transcript.push_str("Another paragraph.\n");
    let (_, mut appended) = draw_rows(&app, &tabs, 40, 30);
    conversation::after_frame(
        &mut app,
        &mut appended,
        &mut conversation::PaintedScroll::default(),
    );
    assert_eq!(
        appended
            .transcript
            .selected_text(app.transcript_selection.as_ref().unwrap())
            .as_deref(),
        Some("keep me")
    );

    let position = app.transcript.text.find("keep me").unwrap() + 2;
    app.transcript
        .replace_escaped_text(position..position + 1, "x");
    let (_, mut revised) = draw_rows(&app, &tabs, 40, 30);
    conversation::after_frame(
        &mut app,
        &mut revised,
        &mut conversation::PaintedScroll::default(),
    );
    assert!(
        app.transcript_selection.is_none(),
        "a correction inside the selection invalidates it"
    );
}

#[test]
fn copying_wrapped_markdown_preserves_text_and_omits_quote_rails() {
    init_test_theme();
    let mut app = test_app();
    app.quiet_startup = true;
    app.copy_on_select = true;
    let content = "Here are some words to copy.  More words to keep.";
    app.transcript.begin_markdown();
    app.transcript.push_str(&format!("> {content}\n"));
    let tabs = [test_tab(1)];
    let (screen, hits) = draw_rows(&app, &tabs, 36, 24);
    let locate = |needle: &str| {
        screen
            .iter()
            .enumerate()
            .find_map(|(row, text)| {
                let byte = text.find(needle)?;
                Some((row as u16, text_util::display_width(&text[..byte]) as u16))
            })
            .expect("visible text")
    };
    let (first_row, first_column) = locate("Here");
    let (last_row, last_column) = locate("keep.");
    assert!(last_row > first_row);
    let now = Instant::now();
    conversation::press(
        &mut app,
        &hits,
        mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            last_row,
            last_column + 4,
        ),
        now,
    );
    conversation::drag(&mut app, &hits, left_drag(first_row, first_column), now);
    let (_, hits) = draw_rows(&app, &tabs, 36, 24);
    assert_eq!(
        conversation::release(&mut app, &hits, now)
            .map(|(text, _)| text)
            .as_deref(),
        Some(content)
    );

    // Narrow wrapping can produce an empty visual continuation between two
    // text rows. Its omitted whitespace still belongs to the selected source.
    for (source, width, expected) in [
        ("**aa  zzzzz**", 3, "aa  zzzzz"),
        ("a\u{3000}\u{3000}b", 2, "a\u{3000}\u{3000}b"),
    ] {
        let mut app = test_app();
        app.quiet_startup = true;
        app.transcript.begin_markdown();
        app.transcript.push_str(source);
        let draw = |app: &App| {
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(width, 10)).unwrap();
            draw_conversation(
                &mut terminal.get_frame(),
                app,
                Vec::new(),
                Vec::new(),
                usize::from(width),
                TranscriptWindow {
                    start_row: 0,
                    rows: 10,
                    left_pad: 0,
                    image_cell_size: None,
                    selectable: true,
                    outer_width: None,
                    viewport_offset: (0, 0),
                },
            )
        };
        let hits = draw(&app);
        let selection = drag_selection((0, 0), (hits.document_rows - 1, width - 1));
        app.transcript_selection = Some(selection);
        let hits = draw(&app);
        assert_eq!(
            hits.transcript.selected_text(&selection).as_deref(),
            Some(expected),
            "{source:?} at {width}"
        );
    }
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

/// The selection a double click on `cell` leaves when both presses land inside the multi-click
/// interval.
fn double_click_selection(
    app: &mut App,
    rows: &TranscriptRows,
    cell: TranscriptCell,
) -> TranscriptSelection {
    let start = Instant::now();
    transcript_press_selection(app, rows, cell, start);
    transcript_press_selection(app, rows, cell, start + Duration::from_millis(100))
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
    let mut app = test_app();
    let cases = [
        (
            TranscriptCell {
                document_row: 4,
                column: 5,
            },
            (1, 13),
            "a path, its extension and a line number select whole",
        ),
        (
            TranscriptCell {
                document_row: 4,
                column: 20,
            },
            (15, 30),
            "an address selects whole",
        ),
        (
            TranscriptCell {
                document_row: 4,
                column: 34,
            },
            (32, 35),
            "an apostrophe joins a contraction",
        ),
        (
            TranscriptCell {
                document_row: 5,
                column: 6,
            },
            (1, 11),
            "a Windows path selects whole",
        ),
        (
            TranscriptCell {
                document_row: 5,
                column: 14,
            },
            (13, 14),
            "a plus joins a sign and its number",
        ),
    ];

    for (cell, (start, end), message) in cases {
        let selection = double_click_selection(&mut app, &rows, cell);
        assert_eq!(
            (selection.anchor.column, selection.cursor.column),
            (start, end),
            "{message}"
        );
    }
}

#[test]
fn a_double_click_needs_the_same_cell() {
    let drawn = DrawnRows {
        transcript: selection_rows(&[" alpha beta"], 1, 20),
        ..Default::default()
    };
    let mut app = test_app();
    let start = Instant::now();
    let press = |app: &mut App, column: u16, at: Instant| {
        conversation::press(
            app,
            &drawn,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 4, column),
            at,
        );
        app.transcript_selection
            .expect("the press starts a selection")
    };
    let selects_a_word = |selection: TranscriptSelection| selection.anchor != selection.cursor;

    let first = press(&mut app, 2, start);
    assert!(!selects_a_word(first));
    let adjacent = press(&mut app, 3, start + Duration::from_millis(100));
    assert!(
        !selects_a_word(adjacent),
        "another cell in the same word starts a new click sequence"
    );
    let same = press(&mut app, 3, start + Duration::from_millis(200));
    assert!(
        selects_a_word(same),
        "the second press on that cell is a double click"
    );

    let late_at = start
        + Duration::from_millis(200)
        + TRANSCRIPT_MULTI_CLICK_INTERVAL
        + Duration::from_millis(1);
    let late = press(&mut app, 3, late_at);
    assert!(
        !selects_a_word(late),
        "a press past the double-click interval is a single click again"
    );

    let second_click = press(&mut app, 3, late_at + Duration::from_millis(100));
    assert!(selects_a_word(second_click));
    let third_click = press(&mut app, 3, late_at + Duration::from_millis(200));
    assert!(
        selects_a_word(third_click),
        "the third click selects the whole row"
    );
    let fourth_click = press(&mut app, 3, late_at + Duration::from_millis(300));
    assert!(
        !selects_a_word(fourth_click),
        "the fourth click wraps back to a plain click"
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
    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[], &[], &[]).as_deref(),
        Some("three"),
        "a triple click copies the whole painted row"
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

    let selection = TranscriptSelection {
        source: [None, None],
        dragged: false,
        ..drag_selection((4, 1), (4, 1))
    };
    app.transcript_selection = Some(selection);
    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[], &[(3, 4)], &[]),
        None
    );
    assert_eq!(
        app.transcript_selection, None,
        "the click ends the empty selection"
    );
    assert!(
        app.toggled_thinking_runs.contains(&3),
        "a click still toggles the thinking run it landed on"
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
        repeats_transcript_drag(&Event::Mouse(moved), &app, &rows),
        "a drag that stays on the selection cell paints the selection already on screen"
    );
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
        selected[(0, 1)],
        plain[(0, 1)],
        "a covered row leaves the cells before its first selected column unstyled"
    );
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
        source: [None, None],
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

    let appended = format!("{rows}row 20\nrow 21\nrow 22\n");
    let (_, streamed) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&appended),
        20,
        6,
        6,
        1,
        true,
        ImageProtocol::Off,
    );
    assert!(
        !streamed.selection_expired,
        "streamed output never clears the selection"
    );
    assert_ne!(
        streamed.transcript.first_line, scrolled.transcript.first_line,
        "the follow-bottom window moved with the appended rows"
    );
    assert_eq!(
        streamed.transcript.selected_text(&selection),
        scrolled.transcript.selected_text(&selection),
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
fn a_selection_across_opening_and_body_rows_copies_each_rows_padding() {
    let rows = TranscriptRows {
        first_row: 0,
        first_line: 0,
        prefix_rows: 1,
        left_pad: 1,
        width: 10,
        rows: vec!["header".to_owned(), " body".to_owned(), " next".to_owned()],
        selected_rows: Some(SelectedDocumentRows::Span {
            first_row: 0,
            rows: vec![
                ("header".to_owned(), None),
                ("body".to_owned(), None),
                ("next".to_owned(), None),
            ],
        }),
        ..Default::default()
    };
    let selection = drag_selection((0, 0), (1, 2));
    let mut app = test_app();
    app.copy_on_select = true;
    app.transcript_selection = Some(selection);

    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[], &[], &[]).as_deref(),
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
fn a_press_on_the_scrollbar_column_grabs_the_track_instead_of_selecting_text() {
    init_test_theme();
    let mut app = test_app();
    app.transcript_scroll_activity = Some(Instant::now());
    let body = text::raw_rows(&"row\n".repeat(20));
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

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
    app.set_prompt("0123456789\n甲乙丙丁".to_owned());
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let editor = drawn
        .editor_input
        .expect("the editing frame has input rows");
    let left = u16::try_from(editor.padding).unwrap();
    let selected = theme::bg("selectedBg").bg.unwrap();

    for (line, from, to, expected) in [
        (0, 2, 6, "23456"),
        // Drag backwards from the second cell of 丙 to the first cell of 乙.
        (1, 5, 2, "乙丙"),
        (0, 8, 12, "89"),
    ] {
        let row = editor.first_row + line;
        let press = mouse_event(MouseEventKind::Down(MouseButton::Left), row, left + from);
        app.begin_prompt_selection(editor, press);
        assert!(app.apply_prompt_selection_drag(editor, left_drag(row, left + to)));
        assert_eq!(
            app.apply_prompt_selection_release().as_deref(),
            Some(expected)
        );
        let frame = draw_frame_buffer(&app, &tabs, 80, 24);
        let highlighted: String = (0..80)
            .map(|column| &frame[(column, row)])
            .filter(|cell| cell.bg == selected && !cell.modifier.contains(Modifier::REVERSED))
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(highlighted, expected);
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
        cursor: 4,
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
fn ctrl_x_copies_the_prompt_selection_only_when_copy_on_select_is_off() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("hello world".to_owned());
    let selection = PromptSelection {
        anchor: 0,
        cursor: 4,
        dragged: true,
    };
    let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);

    app.copy_on_select = false;
    app.prompt_selection = Some(selection);
    assert!(matches!(
        handle_key(&mut app, ctrl_x, 80),
        Action::CopyPromptSelection
    ));
    assert_eq!(app.selected_prompt_text().as_deref(), Some("hello"));
    assert_eq!(app.prompt, "hello world");
    assert_eq!(app.last_ctrl_c, None);

    app.copy_on_select = true;
    app.prompt_selection = Some(selection);
    assert!(matches!(
        handle_key(&mut app, ctrl_x, 80),
        Action::CopyLastMessage
    ));
    assert_eq!(app.selected_prompt_text().as_deref(), Some("hello"));
    assert_eq!(app.prompt, "hello world");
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
