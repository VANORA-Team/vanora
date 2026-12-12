//! Frame layout: the document opening, jump-to-latest, flashes, picker docking, footer and
//! input rows, scrollbar drawing, and scroll following.

use super::*;

#[test]
fn draft_images_have_previews_and_labels_above_the_editor() {
    init_test_theme();
    let mut app = test_app();
    app.show_images = true;
    app.block_images = false;
    let image =
        RawImageContent::from_image_bytes(include_bytes!("../../../tests/fixtures/preview.png"))
            .expect("valid fixture");
    app.pending_images.push(image.clone());
    let (rows, drawn) = draw_rows(&app, &[], 80, 20);
    let input_row = usize::from(drawn.editor_input.unwrap().first_row);
    assert!(rows[input_row].contains("[Image #1]"), "{rows:?}");
    assert!(drawn.images.is_empty());
    assert!(rows.iter().all(|row| !row.contains("│▀")), "{rows:?}");
    assert!(!rows[input_row].contains(widgets::composer::PLACEHOLDER));
    assert!(app.expanded_prompt().is_empty());

    app.pending_images.push(image);
    app.set_prompt("Compare the two images.".to_owned());
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
    let mut frame = terminal.get_frame();
    let drawn = draw(&app, &[], 0, &mut frame, ImageProtocol::Kitty);
    let input_row = usize::from(drawn.editor_input.unwrap().first_row);
    let rows = frame_rows(frame.buffer_mut(), 80, 20);
    assert!(
        rows[input_row - 1].contains("[Image #1] [Image #2]"),
        "{rows:?}"
    );
    assert!(
        rows[input_row].contains("Compare the two images."),
        "{rows:?}"
    );
    assert_eq!(drawn.images.len(), 2);
    assert!(
        drawn
            .images
            .iter()
            .all(|image| usize::from(image.area.bottom()) < input_row)
    );
    let native_preview = image::load_from_memory(&drawn.images[0].raster.png).unwrap();
    assert!(native_preview.width() >= 40 && native_preview.height() >= 10);
    assert_eq!(app.expanded_prompt(), "Compare the two images.");

    assert!(app.clear_prompt_draft());
    let (rows, _) = draw_rows(&app, &[], 80, 20);
    assert!(rows.iter().all(|row| !row.contains("[Image #")), "{rows:?}");
}

#[test]
fn pasted_local_image_addresses_use_composer_attachments() {
    init_test_theme();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pasted image.png");
    let png = include_bytes!("../../../tests/fixtures/preview.png");
    std::fs::write(&path, png).unwrap();
    let uri = url::Url::from_file_path(&path).unwrap();
    let mut app = test_app();
    app.show_images = true;
    app.block_images = false;
    app.set_prompt("Compare these images.".to_owned());

    assert!(!route_bracketed_paste(&mut app, uri.as_str()));
    assert!(apply_clipboard_paste(
        &mut app,
        ClipboardPasteTarget::Prompt,
        ClipboardPayload::Text(format!("'{}'", path.display())),
    ));
    assert_eq!(app.pending_images.len(), 2);
    assert_eq!(app.pending_image_source_bytes, png.len() * 2);
    assert_eq!(app.expanded_prompt(), "Compare these images.");
    let (rows, drawn) = draw_rows(&app, &[], 80, 20);
    let input_row = usize::from(drawn.editor_input.unwrap().first_row);
    assert!(rows[input_row - 1].contains("[Image #1] [Image #2]"));
    assert!(!rows.iter().any(|row| row.contains("pasted image.png")));

    let web_address = "https://example.test/image.png";
    assert!(route_bracketed_paste(&mut app, web_address));
    assert!(app.expanded_prompt().contains(web_address));
    assert_eq!(app.pending_images.len(), 2);
}

#[test]
fn the_session_page_leaves_the_welcome_block_to_the_transcript() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    let (rows, _) = draw_rows(&app, &tabs, 100, 30);
    assert!(
        rows.iter().any(|row| row.contains("Ask it how to use")),
        "the transcript opens on the welcome block: {rows:?}"
    );

    app.open_session_page();
    let (rows, drawn) = draw_rows(&app, &tabs, 100, 30);
    assert!(
        !rows.iter().any(|row| row.contains("Ask it how to use")),
        "{rows:?}"
    );
    let page_top = usize::from(drawn.tab_strip_row) + 1;
    assert!(rows[page_top].trim().is_empty(), "{rows:?}");
    assert!(
        rows[page_top + 1].trim_start().starts_with("• Session"),
        "{rows:?}"
    );
}

#[test]
fn quiet_startup_hides_the_header_rows() {
    init_test_theme();
    let mut app = test_app();
    assert_eq!(widgets::header::header(&app, 80).len(), 6);
    app.quiet_startup = true;
    assert!(widgets::header::header(&app, 80).is_empty());
}

#[test]
fn local_history_button_opens_a_separate_page_and_preserves_the_draft() {
    init_test_theme();
    let directory = tempfile::tempdir().unwrap();
    let mut tab = test_tab(1);
    tab.app.workspace_root = Some(directory.path().to_path_buf());
    tab.session_store = Some(SessionStore::project(directory.path()));
    tab.app.prompt = "Keep this draft".to_owned();
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
    let mut frame = terminal.get_frame();
    let drawn = draw(
        &tab.app,
        std::slice::from_ref(&tab),
        0,
        &mut frame,
        ImageProtocol::Off,
    );
    let (_, new_tab_end) = drawn.new_tab.unwrap();
    let (history_start, history_end) = drawn.history_search.unwrap();
    assert!(
        history_start > new_tab_end + 1,
        "the button stands apart from the tabs"
    );
    let viewport = frame_viewport(Rect::new(0, 0, 80, 12));
    let strip = row_symbols(frame.buffer_mut(), drawn.tab_strip_row);
    assert!(
        strip.trim_end().ends_with("⌕ Search history"),
        "the button sits at the right end of the strip: {strip:?}"
    );
    assert_eq!(
        usize::from(history_end) + 2,
        usize::from(viewport.right()),
        "the click target covers the label and leaves the last viewport column"
    );

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    history_search::open(&mut tab, None, &event_tx, "");
    let mut frame = terminal.get_frame();
    let drawn = draw(
        &tab.app,
        std::slice::from_ref(&tab),
        0,
        &mut frame,
        ImageProtocol::Off,
    );
    // The page is the tab's: the tab strip stays above it, the tab is titled after the search,
    // and the strip has no button to open the search the tab already shows.
    assert!(drawn.history_search.is_none());
    assert_eq!(drawn.tabs.len(), 1, "the strip's tabs still take presses");
    assert!(row_symbols(frame.buffer_mut(), drawn.tab_strip_row).contains("⌕ Search history"));
    assert!(
        row_symbols(frame.buffer_mut(), drawn.tab_strip_row + 1).starts_with(&format!(
            "{} ⌕ Search history · ",
            " ".repeat(usize::from(viewport.x))
        ))
    );
    assert_eq!(tab.app.prompt, "Keep this draft");
}

#[test]
fn remote_history_button_requires_host_access() {
    init_test_theme();
    let mut tab = test_tab(1);
    tab.remote_session_id = Some("search-scope".to_owned());
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
    for (access, available) in [
        (RemoteAccess::Owner, true),
        (
            RemoteAccess::Paired {
                device_id: "pair".to_owned(),
            },
            true,
        ),
        (
            RemoteAccess::Grant {
                grant_id: "grant".to_owned(),
                session_id: "search-scope".to_owned(),
                permission: RemoteGrantPermission::Full,
                expires_at_ms: None,
                participant_name: None,
            },
            false,
        ),
        (
            RemoteAccess::Grant {
                grant_id: "view".to_owned(),
                session_id: "search-scope".to_owned(),
                permission: RemoteGrantPermission::View,
                expires_at_ms: None,
                participant_name: None,
            },
            false,
        ),
    ] {
        tab.app.remote_access = Some(access);
        let mut frame = terminal.get_frame();
        let drawn = draw(
            &tab.app,
            std::slice::from_ref(&tab),
            0,
            &mut frame,
            ImageProtocol::Off,
        );
        assert_eq!(drawn.history_search.is_some(), available);
    }
}

/// Paints a document whose opening rows are `opening` and whose body is `body`, in a window of
/// `rows` rows that starts on screen row 1 below a pinned row 0, with the hit rows it reported.
fn draw_document_opening(
    app: &App,
    opening: Vec<Line<'static>>,
    body: &[Line<'static>],
    width: u16,
    rows: usize,
) -> (ratatui::buffer::Buffer, TranscriptHitRows) {
    let lines = TranscriptLines::from_text(opening, text::wrap_lines(body, usize::from(width)));
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, 6)).expect("test terminal");
    let mut frame = terminal.get_frame();
    let hits = draw_transcript_lines(
        &mut frame,
        app,
        &lines,
        None,
        TranscriptWindow {
            start_row: 1,
            rows,
            left_pad: 0,
            image_cell_size: None,
            selectable: true,
            outer_width: None,
            viewport_offset: (0, 0),
        },
    );
    (frame.buffer_mut().clone(), hits)
}

#[test]
fn the_document_opening_scrolls_away_with_the_transcript() {
    init_test_theme();
    let width = 20u16;
    let opening = text::wrap_lines(
        &[
            text::line(vec![text::plain(" Vanora header")]),
            text::line(vec![text::plain(" Plan 0/0")]),
        ],
        usize::from(width),
    );
    // Four body rows under two opening rows: a window of four rows bottom-anchors on the body
    // and leaves the opening above the window, so scrolling up is what shows it.
    let body = text::wrap_lines(
        &[
            text::line(vec![text::plain(" row a")]),
            text::line(vec![text::plain(" row b")]),
            text::line(vec![text::plain(" row c")]),
            text::line(vec![text::plain(" row d")]),
        ],
        usize::from(width),
    );
    let mut app = test_app();
    let (bottom, hits) = draw_document_opening(&app, opening.clone(), &body, width, 4);

    assert_eq!(row_symbols(&bottom, 1), format!("{:<20}", " row a"));
    assert_eq!(row_symbols(&bottom, 4), format!("{:<20}", " row d"));
    assert_eq!(
        hits.transcript.first_row, 1,
        "the document starts under the pinned row"
    );

    app.scroll_from_bottom = 2;
    let (scrolled, _) = draw_document_opening(&app, opening.clone(), &body, width, 4);

    assert_eq!(
        row_symbols(&scrolled, 1),
        format!("{:<20}", " Vanora header"),
        "the opening rows count as document rows, so scrolling up brings them back"
    );
    assert_eq!(row_symbols(&scrolled, 2), format!("{:<20}", " Plan 0/0"));
    assert_eq!(row_symbols(&scrolled, 3), format!("{:<20}", " row a"));

    app.scroll_from_bottom = usize::MAX;
    let (overscrolled, _) = draw_document_opening(&app, opening, &body, width, 4);
    assert_eq!(
        overscrolled, scrolled,
        "a scroll past the top keeps all four rows"
    );
}

#[test]
fn scrolling_up_when_all_rows_fit_keeps_the_frame_at_the_latest_message() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.wheel_scroll_lines = Some(3);
    let (initial, drawn) = draw_rows(&app, &tabs, 80, 32);
    assert!(drawn.document_rows > 0 && drawn.document_rows < drawn.painted_rows);
    app.document_rows = drawn.document_rows;
    app.transcript_rows = drawn.painted_rows;

    app.scroll_with_wheel(-1, false);
    assert_eq!(app.scroll_from_bottom, 0);
    assert_eq!(app.transcript_frozen_row, None);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.scroll_from_bottom, 0);
    assert_eq!(app.transcript_frozen_row, None);

    // A resize or a shorter document can leave the previous frame's offset out of bounds.
    app.scroll_from_bottom = 3;
    let (scrolled, drawn) = draw_rows(&app, &tabs, 80, 32);
    assert_eq!(scrolled, initial);
    assert!(drawn.jump_to_latest.is_none());
}

#[test]
fn the_jump_to_latest_label_is_centered_on_the_last_transcript_row() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(drawn.jump_to_latest.is_none(), "the end needs no label");
    assert!(!rows.iter().any(|row| row.contains("Jump to latest")));

    app.scroll_from_bottom = 5;
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let hit = drawn
        .jump_to_latest
        .expect("a transcript scrolled away from the end shows the label");
    let viewport = frame_viewport(Rect::new(0, 0, 80, 24));
    let label = " ↓ Jump to latest message · Ctrl+End ";
    let label_width = display_width(label);
    let output_width = transcript_output_width(
        usize::from(viewport.width),
        app.output_pad,
        app.scrollbar_mode,
    );

    assert_eq!(
        usize::from(hit.row),
        usize::from(viewport.y) + drawn.painted_rows,
        "the label sits on the transcript's last row"
    );
    assert_eq!(usize::from(hit.width), label_width);
    assert_eq!(
        usize::from(hit.column),
        usize::from(viewport.x) + app.output_pad + (output_width - label_width) / 2,
        "the label is centered in the transcript's text width"
    );
    assert!(
        rows[usize::from(hit.row)].contains(label.trim()),
        "the row paints the label: {:?}",
        rows[usize::from(hit.row)]
    );
}

#[test]
fn the_jump_to_latest_label_hides_with_a_search_or_a_picker_open() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.scroll_from_bottom = 5;

    app.search = Some(TranscriptSearch::new());
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        drawn.jump_to_latest.is_none(),
        "an open search owns the keyboard, so the label stays off"
    );

    app.search = None;
    app.model_picker = Some(model_picker_state(3));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        drawn.jump_to_latest.is_none(),
        "a picker overlay takes the label's row"
    );
}

#[test]
fn the_jump_to_latest_label_stops_short_of_the_scrollbar_column() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.scroll_from_bottom = 5;
    app.scrollbar_mode = preferences::ScrollbarMode::Always;

    let (rows, drawn) = draw_rows(&app, &tabs, 30, 24);
    let hit = drawn
        .jump_to_latest
        .expect("the label still shows beside the track");
    let viewport = frame_viewport(Rect::new(0, 0, 30, 24));
    let bar_column = usize::from(viewport.right() - 1);
    assert!(
        usize::from(hit.column) + usize::from(hit.width) <= bar_column,
        "the label ends before the scrollbar column: {hit:?}"
    );
    let glyph = rows[usize::from(hit.row)]
        .chars()
        .nth(bar_column)
        .expect("the row keeps its scrollbar column");
    assert!(
        matches!(glyph, '│' | '┃' | '█'),
        "the scrollbar keeps its cell: {glyph:?}"
    );
}

#[test]
fn a_left_press_on_the_jump_to_latest_label_scrolls_to_the_end() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Running,
    )];
    let mut app = scrollable_app();
    app.state = RunState::Running;
    let (latest, drawn) = draw_rows(&app, &tabs, 80, 24);
    app.document_rows = drawn.document_rows;
    app.transcript_rows = drawn.painted_rows;
    app.set_transcript_scroll(5);
    assert!(app.transcript_frozen_row.is_some());

    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let hit = drawn
        .jump_to_latest
        .expect("scrolled transcript has a label");
    let beside = mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        hit.row,
        hit.column + hit.width,
    );
    assert!(!jump_to_latest_press(&mut app, Some(hit), beside));
    assert_eq!(app.scroll_from_bottom, 5);

    let on_label = mouse_event(MouseEventKind::Down(MouseButton::Left), hit.row, hit.column);
    assert!(jump_to_latest_press(&mut app, Some(hit), on_label));
    assert_eq!(app.scroll_from_bottom, 0);
    assert_eq!(app.transcript_frozen_row, None);

    let (jumped, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(jumped, latest);
    assert!(drawn.jump_to_latest.is_none());
    assert!(!jump_to_latest_press(&mut app, None, on_label));
}

#[test]
fn a_copy_confirmation_flashes_between_the_tab_strip_and_the_document() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    let plain = frame_rows(&draw_frame_buffer(&app, &tabs, 80, 24), 80, 24);

    app.handle_worker_event(UiEvent::ClipboardCopyFinished {
        text: "draft".to_owned(),
        truncated: false,
        attempt: ClipboardCopyAttempt::SystemWritten,
        source: ClipboardCopySource::TranscriptSelection,
    });
    assert_eq!(
        app.flash.as_ref().expect("the copy flashes").message,
        "Copied!"
    );

    let buffer = draw_frame_buffer(&app, &tabs, 80, 24);
    let rows = frame_rows(&buffer, 80, 24);
    let viewport = frame_viewport(Rect::new(0, 0, 80, 24));
    let flash_row = usize::from(viewport.y) + 1;
    let label = " Copied! ";
    let column = usize::from(viewport.right()) - display_width(label);
    let right_pad = " ".repeat(80 - usize::from(viewport.right()));
    assert!(
        !rows[usize::from(viewport.y)].contains("Copied!"),
        "the pinned tab strip keeps its row"
    );
    assert!(
        rows[flash_row].ends_with(&format!("{label}{right_pad}")),
        "the flash takes the first document row: {:?}",
        rows[flash_row]
    );
    assert_eq!(
        plain[flash_row].chars().take(column).collect::<String>(),
        rows[flash_row].chars().take(column).collect::<String>(),
        "the cells left of the flash keep the document they painted"
    );
    assert!(
        buffer[(column as u16, flash_row as u16)]
            .modifier
            .contains(Modifier::REVERSED),
        "the flash is reverse video"
    );
}

#[test]
fn a_failed_copy_flashes_copy_failed_and_the_flash_expires() {
    let mut app = test_app();
    app.report_clipboard_copy(
        "Could not copy the selection".to_owned(),
        ClipboardCopyDelivery::Failed,
    );
    assert_eq!(app.status, "Could not copy the selection");
    assert_eq!(
        app.flash.as_ref().expect("the failure flashes").message,
        "Copy failed"
    );

    let now = Instant::now();
    assert!(
        !app.expire_flash(now),
        "a fresh flash stays for its full second"
    );
    assert!(app.expire_flash(now + CLIPBOARD_FLASH_DURATION + Duration::from_millis(1)));
    assert!(app.flash.is_none(), "the expired flash is dropped");
}

#[test]
fn a_copy_flashes_copied() {
    let mut app = test_app();
    app.report_clipboard_copy(
        "Copied transcript selection".to_owned(),
        ClipboardCopyDelivery::Copied,
    );
    assert_eq!(
        app.flash.as_ref().expect("the copy flashes").message,
        "Copied!"
    );
}

#[test]
fn the_copy_flash_stays_on_top_of_an_open_overlay() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.show_todos = true;
    app.set_flash(CLIPBOARD_COPIED_FLASH, CLIPBOARD_FLASH_DURATION);

    let rows = frame_rows(&draw_frame_buffer(&app, &tabs, 80, 24), 80, 24);
    let viewport = frame_viewport(Rect::new(0, 0, 80, 24));
    let flash_row = usize::from(viewport.y) + 1;
    let right_pad = " ".repeat(80 - usize::from(viewport.right()));
    assert!(
        rows[flash_row].ends_with(&format!(" Copied! {right_pad}")),
        "the flash is the last layer over the TODO panel: {:?}",
        rows[flash_row]
    );
}

pub(super) fn model_picker_state(count: usize) -> ModelPicker {
    let items = (0..count)
        .map(|index| PromptAutocompleteItem {
            value: format!("test-provider/model-{index}"),
            label: format!("model {index}"),
            description: format!("Model {index}"),
            is_directory: false,
        })
        .collect::<Vec<_>>();
    // An empty query orders every model by the provider and the lowercased value.
    let mut filtered = (0..items.len()).collect::<Vec<_>>();
    filtered.sort_by_key(|index| items[*index].value.to_lowercase());
    ModelPicker {
        items,
        query: LineEditor::default(),
        filtered,
        selected: 0,
        speed: None,
    }
}

fn session_picker_state() -> SessionPicker {
    SessionPicker::new(Vec::new(), None, None)
}

fn settings_picker_state() -> SettingsPicker {
    SettingsPicker {
        items: Vec::new(),
        selected: 0,
    }
}

/// The screen row the first row containing `marker` paints on.
fn picker_row(rows: &[String], marker: &str) -> usize {
    rows.iter()
        .position(|row| row.contains(marker))
        .unwrap_or_else(|| panic!("the row {marker:?} is painted: {rows:?}"))
}

/// The rows the editor's dock opens and closes on: the working row above the top border, and the
/// composer's bottom border (or its last input row when a short terminal drops the bottom border).
fn editor_box_rows(rows: &[String]) -> (usize, usize) {
    let band = rows
        .iter()
        .rposition(|row| row.contains("test-model"))
        .expect("the dock paints the status band");
    let bottom = rows
        .iter()
        .enumerate()
        .skip(band + 1)
        .find(|(_, row)| {
            let trimmed = row.trim();
            trimmed.starts_with('╰') && trimmed.ends_with('╯')
        })
        .map(|(index, _)| index)
        .unwrap_or(band + 1);
    (band - 1, bottom)
}

#[test]
fn the_open_search_floats_in_the_top_right_without_moving_the_dock() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    let (closed_rows, closed) = draw_rows(&app, &tabs, 80, 24);

    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("alpha", 5),
        matches: vec![search_match_on_row(0)],
        current: 0,
        ..TranscriptSearch::new()
    });
    let (open_rows, open) = draw_rows(&app, &tabs, 80, 24);

    assert_eq!(
        open.painted_rows, closed.painted_rows,
        "the box floats, so it takes no dock row"
    );
    // 40% of the 76-column viewport is under the 32-column floor, and the box sits one column in
    // from the viewport's right edge.
    let viewport = frame_viewport(Rect::new(0, 0, 80, 24));
    let (local_column, box_width) = search_box_area(usize::from(viewport.width));
    let box_left = usize::from(viewport.x) + local_column;
    let box_right = box_left + box_width - 1;
    let box_top = usize::from(viewport.y) + 1;
    assert_eq!(
        open_rows[box_top].chars().nth(box_left),
        Some('┌'),
        "{:?}",
        open_rows[box_top]
    );
    assert_eq!(
        open_rows[box_top].chars().nth(box_right),
        Some('┐'),
        "{:?}",
        open_rows[box_top]
    );
    assert_eq!(
        open_rows[box_top + 1].chars().nth(box_left),
        Some('│'),
        "{:?}",
        open_rows[box_top + 1]
    );
    assert!(
        open_rows[box_top + 1].contains("alpha") && open_rows[box_top + 1].contains("1/1"),
        "the box carries the query and the counter: {:?}",
        open_rows[box_top + 1]
    );
    assert_eq!(
        open_rows[box_top + 2].chars().nth(box_left),
        Some('└'),
        "{:?}",
        open_rows[box_top + 2]
    );
    for row in box_top..=box_top + 2 {
        assert_eq!(
            open_rows[row].chars().take(box_left).collect::<String>(),
            closed_rows[row].chars().take(box_left).collect::<String>(),
            "the document beside the box keeps row {row}"
        );
    }
    assert!(
        !closed_rows.iter().any(|row| row.contains('┌')),
        "no box while the search is closed"
    );
    assert_eq!(
        open_rows[box_top + 3..],
        closed_rows[box_top + 3..],
        "neither the editor nor the footer moves for the box"
    );
}

#[test]
fn the_transcript_runs_down_to_the_working_row() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let (editor_top, _) = editor_box_rows(&rows);

    assert_eq!(
        usize::from(drawn.tab_strip_row) + drawn.painted_rows + 1,
        editor_top,
        "the transcript runs down to the row above the working row"
    );
    assert!(
        !rows[1..editor_top]
            .iter()
            .any(|row| row.trim_end() == "─".repeat(80)),
        "no constant rule sits between the transcript and the editor: {rows:?}"
    );
}

/// Asserts one picker case opens inside the dock and keeps its rows while the history scrolls.
fn assert_picker_is_docked(tabs: &[Tab], label: &str, marker: &str, open: fn(&mut App)) {
    let width = 84u16;
    let mut app = scrollable_app();
    let (closed_rows, closed) = draw_rows(&app, tabs, width, 24);

    open(&mut app);
    assert!(
        app.transcript_overlay_blocks_selection(),
        "{label}: the docked panel keeps the transcript unselectable"
    );
    let (rows, drawn) = draw_rows(&app, tabs, width, 24);
    let viewport = frame_viewport(Rect::new(0, 0, width, 24));
    let expected_border_width = usize::from(viewport.width) - 2;
    let transcript_first = usize::from(viewport.y) + 1;
    let dock_rows = closed.painted_rows - drawn.painted_rows;
    let dock_start = transcript_first + drawn.painted_rows;
    assert!(
        dock_rows > 1,
        "{label}: the picker rows come out of the transcript window: {dock_rows}"
    );
    let border = rows[dock_start].trim();
    assert_eq!(
        border.chars().count(),
        expected_border_width,
        "{label}: the picker opens on a content-width top border: {rows:?}"
    );
    assert!(
        border.starts_with('╭')
            && border.ends_with('╮')
            && border
                .chars()
                .skip(1)
                .take(expected_border_width - 2)
                .all(|ch| ch == '─'),
        "{label}: the first dock row is the rounded top border: {rows:?}"
    );
    assert_eq!(
        picker_row(&rows, marker),
        dock_start + 1,
        "{label}: the title follows the top border: {rows:?}"
    );
    assert_eq!(
        editor_box_rows(&rows).0,
        dock_start + dock_rows,
        "{label}: the picker ends on the row above the editor: {rows:?}"
    );
    assert!(
        drawn.transcript.rows.is_empty(),
        "{label}: the panel rows are not selectable transcript rows"
    );
    assert_eq!(
        transcript_press(
            &drawn.transcript,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                dock_start.min(usize::from(u16::MAX)) as u16,
                0
            )
        ),
        TranscriptPress::Nothing,
        "{label}: a press on the panel starts no transcript selection"
    );

    let scrolled_by = 4;
    app.scroll_from_bottom = scrolled_by;
    let (scrolled_rows, scrolled) = draw_rows(&app, tabs, width, 24);
    assert_eq!(
        scrolled.painted_rows, drawn.painted_rows,
        "{label}: the window keeps its rows while the history scrolls"
    );
    assert_eq!(
        picker_row(&scrolled_rows, marker),
        dock_start + 1,
        "{label}: the panel keeps its screen row: {scrolled_rows:?}"
    );
    for offset in 0..dock_rows {
        assert_eq!(
            scrolled_rows[dock_start + offset],
            rows[dock_start + offset],
            "{label}: docked row {offset} does not move with the history"
        );
    }
    assert_eq!(
        scrolled_rows[transcript_first + scrolled_by],
        rows[transcript_first],
        "{label}: the history scrolled under the fixed panel"
    );

    app.scroll_from_bottom = 0;
    app.model_picker = None;
    app.session_picker = None;
    app.settings_picker = None;
    let (restored_rows, restored) = draw_rows(&app, tabs, width, 24);
    assert_eq!(
        restored.painted_rows, closed.painted_rows,
        "{label}: closing the picker gives its rows back to the transcript"
    );
    assert_eq!(
        restored_rows, closed_rows,
        "{label}: closing the picker restores the layout"
    );
}

#[test]
fn an_open_picker_docks_above_the_editor_and_ignores_the_history_scroll() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    assert_picker_is_docked(&tabs, "model", "Select model", |app| {
        app.model_picker = Some(model_picker_state(0));
    });
    assert_picker_is_docked(&tabs, "session", "Resume Session (All)", |app| {
        app.session_picker = Some(session_picker_state());
    });
    assert_picker_is_docked(&tabs, "settings", "Settings", |app| {
        app.settings_picker = Some(settings_picker_state());
    });
}

#[test]
fn the_plan_is_pinned_between_the_transcript_and_the_working_row() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    let (_, plain) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(plain.plan_rule, None, "no plan, no pinned rows");

    app.todo_state
        .execute(&json!({"todos": [
            {"title": "read the loader", "status": "completed"},
            {"title": "wire the setting", "activeForm": "Wiring the setting", "status": "in_progress"},
            {"title": "update the tests", "status": "pending"},
        ]}))
        .expect("the plan steps");
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let rule = usize::from(drawn.plan_rule.expect("the plan shows without asking"));
    assert_eq!(
        rule,
        usize::from(drawn.tab_strip_row) + drawn.painted_rows + 1,
        "the plan opens on the row under the transcript: {rows:?}"
    );
    assert_eq!(
        drawn.painted_rows + 4,
        plain.painted_rows,
        "the rule and three steps come out of the transcript"
    );
    assert!(rows[rule].contains("Plan ▰▰▰▱▱▱▱▱ 1/3"), "{rows:?}");
    assert!(rows[rule + 2].contains("▸ Wiring the setting"), "{rows:?}");
    assert!(rows[rule + 3].contains("○ update the tests"), "{rows:?}");
    let (editor_top, _) = editor_box_rows(&rows);
    assert!(
        rule + 3 < editor_top,
        "the steps sit above the input: {rows:?}"
    );

    // Scrolling the history leaves the plan where it is.
    app.scroll_from_bottom = 6;
    let (scrolled, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(drawn.plan_rule, Some(rule as u16));
    assert_eq!(scrolled[rule..rule + 4], rows[rule..rule + 4]);
    app.scroll_from_bottom = 0;

    // Alt+O folds it to its rule, which names the current step.
    app.toggle_pinned_plan();
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let rule = usize::from(drawn.plan_rule.expect("a folded plan keeps its rule"));
    assert_eq!(drawn.painted_rows + 1, plain.painted_rows);
    assert!(
        rows[rule].contains("1/3 · ▸ Wiring the setting"),
        "{rows:?}"
    );
    app.toggle_pinned_plan();

    // A docked picker takes the rows while it is open.
    app.model_picker = Some(model_picker_state(0));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(drawn.plan_rule, None, "the open picker has the rows");
}

#[test]
fn a_side_question_docks_under_the_plan_above_the_editor() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Running,
    )];
    let mut app = scrollable_app();
    app.state = RunState::Running;
    app.todo_state
        .execute(&json!({"todos": [
            {"title": "read the loader", "status": "in_progress"},
            {"title": "update the tests", "status": "pending"},
        ]}))
        .expect("the plan steps");
    let (_, with_plan) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(with_plan.side_question, None, "no question, no card");

    let (id, _) = app.open_side_question("what does the loader read first?");
    app.push_side_question_text(id, "It reads `config.toml` first.");
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let (first, last) = drawn.side_question.expect("the card shows");
    let (first, last) = (usize::from(first), usize::from(last));
    assert!(
        rows[first].contains("btw · what does the loader read first?"),
        "{rows:?}"
    );
    assert!(rows[first].contains("esc close"), "{rows:?}");
    assert!(
        rows[first + 1].contains("It reads config.toml first."),
        "{rows:?}"
    );
    let rule = usize::from(drawn.plan_rule.expect("the plan stays pinned"));
    assert!(rule < first, "the plan sits above the card: {rows:?}");
    let (editor_top, _) = editor_box_rows(&rows);
    assert!(
        last < editor_top,
        "the card sits above the editor: {rows:?}"
    );
    assert_eq!(
        drawn.painted_rows + (last - first + 1),
        with_plan.painted_rows,
        "the card's rows come out of the transcript"
    );

    // A full-screen panel hides the card without closing it.
    app.show_info_page = true;
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(drawn.side_question, None);
    app.show_info_page = false;
    assert!(app.shown_side_question().is_some());

    // The `/btw` list takes the dock's rows while it is open, and the card waits under it.
    assert!(app.open_side_question_picker());
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(drawn.side_question, None);
    assert!(
        rows.iter().any(|row| row.contains("Side questions · 1")),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("→ what does the loader read first?")),
        "{rows:?}"
    );
}

#[test]
fn a_tall_picker_fits_the_rows_above_the_editor() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(10));
    let band = |rows: &[String]| rows.iter().position(|row| row.contains("test-model"));

    // 26 rows (24 viewport rows inside the vertical inset) hold the whole picker: the top border,
    // the header, the scope warning, the filter, ten items, the model name row, the hint row, the
    // bottom border and its trailing blank row.
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 26);
    let (editor_top, _) = editor_box_rows(&rows);
    let dock_start = usize::from(drawn.tab_strip_row) + 1 + drawn.painted_rows;
    assert_eq!(picker_row(&rows, "Select model"), dock_start + 1);
    assert_eq!(
        editor_top - dock_start,
        18,
        "the whole picker takes its content rows and both borders: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("type filter")),
        "the picker keeps its hint row: {rows:?}"
    );

    // 14 rows (12 viewport rows) hold six dock rows above the working row and the three-row framed
    // composer.
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 14);
    assert_eq!(drawn.painted_rows, 1, "the history keeps one row");
    assert_eq!(
        picker_row(&rows, "Select model"),
        usize::from(drawn.tab_strip_row) + 3
    );
    assert_eq!(
        editor_box_rows(&rows).0,
        usize::from(drawn.tab_strip_row) + 8,
        "the working row above the framed composer: {rows:?}"
    );
    assert!(
        band(&rows).is_some(),
        "the band stays under the clipped picker: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("type filter")),
        "the clipped rows never reach the hint or the footer: {rows:?}"
    );

    // At eight rows (below the vertical inset threshold), the selected item takes the only content
    // row under the top border.
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 8);
    let viewport = frame_viewport(Rect::new(0, 0, 80, 8));
    assert_eq!(drawn.painted_rows, 1);
    assert_eq!(
        rows[2].trim(),
        format!("╭{}╮", "─".repeat(usize::from(viewport.width) - 4)),
        "the top border opens the picker: {rows:?}"
    );
    assert_eq!(picker_row(&rows, "model-0"), 3);
    assert_eq!(picker_item_row(&drawn, 0), 3);
    assert_eq!(
        band(&rows),
        Some(5),
        "the band sits above the input and its bottom border: {rows:?}"
    );
}

#[test]
fn a_picker_yields_the_dock_when_no_row_is_left_above_the_editor() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(10));

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 4);

    assert_eq!(
        drawn.painted_rows, 1,
        "the transcript keeps its one row above the editor"
    );
    assert!(
        !rows.iter().any(|row| row.contains("Select model")),
        "the docked picker leaves the screen rather than covering the editor: {rows:?}"
    );
}

/// The action a mouse event at `row` produces once the picker hit test and then the key path
/// have seen it, `None` when no picker took the event.
fn picker_mouse_action(
    app: &mut App,
    drawn: &DrawnRows,
    kind: MouseEventKind,
    row: u16,
) -> Option<Action> {
    match handle_picker_mouse(app, &drawn.picker, mouse_event(kind, row, 0)) {
        PickerMouseEvent::Ignored => None,
        PickerMouseEvent::Handled => Some(Action::None),
        PickerMouseEvent::Key(key) => Some(handle_key(app, key, 80)),
    }
}

/// The screen row of the picker row that selects `item`.
fn picker_item_row(drawn: &DrawnRows, item: usize) -> u16 {
    drawn
        .picker
        .items
        .iter()
        .find(|(_, row)| row.item == item)
        .map(|(row, _)| *row)
        .unwrap_or_else(|| panic!("no picker row selects item {item}"))
}

#[test]
fn a_short_dock_keeps_the_selected_model_and_setting_on_their_mouse_rows() {
    init_test_theme();
    let mut app = test_app();
    let mut models = model_picker_state(18);
    models.selected = 16;
    let label = models.items[models.filtered[16]].value.clone();
    app.model_picker = Some(models);
    let (rows, drawn) = draw_rows(&app, &[], 80, 11);
    let row = usize::from(picker_item_row(&drawn, 16));
    assert!(
        rows[row].contains(label.split_once('/').unwrap().1),
        "{rows:?}"
    );

    app.model_picker = None;
    let mut items = vec![SettingsRow::ThinkingLevel; 14];
    items.push(SettingsRow::TuiMode);
    app.settings_picker = Some(SettingsPicker {
        items,
        selected: 14,
    });
    let (rows, drawn) = draw_rows(&app, &[], 80, 11);
    let row = usize::from(picker_item_row(&drawn, 14));
    assert!(rows[row].contains(SettingsRow::TuiMode.label()), "{rows:?}");
}

#[test]
fn a_short_dock_keeps_the_selected_host_visible() {
    init_test_theme();
    let mut app = test_app();
    let mut list =
        hosts::directory::Picker::new((0..12).map(|index| format!("host-{index}")), true);
    list.selected = 10;
    app.host_picker = Some(hosts::HostPicker::List(Box::new(list)));
    let (rows, _) = draw_rows(&app, &[], 80, 10);
    assert!(rows.iter().any(|row| row.contains("› host-10")), "{rows:?}");
}

#[test]
fn the_wheel_over_a_picker_moves_its_selection_and_not_the_transcript() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(4));
    app.scroll_from_bottom = 2;
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let panel = drawn.picker.panels[0];
    assert_eq!(panel.target, PickerMouseTarget::Model);

    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, MouseEventKind::ScrollDown, panel.first),
        Some(Action::None)
    ));
    let picker = app
        .model_picker
        .as_ref()
        .expect("the wheel keeps the picker open");
    assert_eq!(
        picker.selected, 1,
        "a wheel tick moves the selection one row"
    );
    assert_eq!(
        app.scroll_from_bottom, 2,
        "the wheel over the picker leaves the transcript where it was"
    );
    assert!(
        app.transcript_selection.is_none(),
        "the picker wheel starts no transcript selection"
    );

    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, MouseEventKind::ScrollUp, panel.last),
        Some(Action::None)
    ));
    assert_eq!(
        app.model_picker.as_ref().expect("open").selected,
        0,
        "the wheel walks the selection back up"
    );
    assert_eq!(
        app.scroll_from_bottom, 2,
        "no wheel tick reached the transcript"
    );

    assert!(
        picker_mouse_action(
            &mut app,
            &drawn,
            MouseEventKind::ScrollDown,
            panel.first - 1
        )
        .is_none(),
        "a wheel off the picker panel keeps the transcript scrolling"
    );
    assert_eq!(app.model_picker.as_ref().expect("open").selected, 0);
}

#[test]
fn a_press_on_a_picker_row_selects_it() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(5));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);

    assert!(matches!(
        picker_mouse_action(
            &mut app,
            &drawn,
            MouseEventKind::Down(MouseButton::Left),
            picker_item_row(&drawn, 3)
        ),
        Some(Action::None)
    ));
    let picker = app
        .model_picker
        .as_ref()
        .expect("the press keeps the picker open");
    assert_eq!(picker.selected, 3, "the press selects the row it lands on");
    assert!(
        app.transcript_selection.is_none(),
        "a press on a picker row selects no transcript text"
    );
}

#[test]
fn a_second_press_on_the_selected_row_activates_the_picker() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let press = MouseEventKind::Down(MouseButton::Left);

    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(3));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let row = picker_item_row(&drawn, 2);
    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, press, row),
        Some(Action::None)
    ));
    assert!(
        matches!(
            picker_mouse_action(&mut app, &drawn, press, row),
            Some(Action::SelectModel { value, speed: ModelSpeed::Standard })
                if value == "test-provider/model-2"
        ),
        "the second press runs the confirm key of the selected model row"
    );

    let alpha = SessionId::new();
    let beta = SessionId::new();
    let mut app = scrollable_app();
    app.session_picker = Some(session_picker_with(
        vec![
            session_item(alpha, "alpha notes", None),
            session_item(beta, "beta notes", None),
        ],
        None,
    ));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let row = picker_item_row(&drawn, 1);
    let resumed = {
        let picker = app.session_picker.as_ref().expect("open");
        filtered_session_picker_items(
            &picker.items,
            &picker.query,
            picker.scope,
            picker.current_dir.as_deref(),
            picker.sort,
            picker.named_only,
        )[1]
        .id
    };
    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, press, row),
        Some(Action::None)
    ));
    assert!(
        matches!(
            picker_mouse_action(&mut app, &drawn, press, row),
            Some(Action::ResumeTab(session)) if session == resumed
        ),
        "the second press resumes the selected session"
    );

    let mut app = scrollable_app();
    app.settings_picker = Some(SettingsPicker {
        items: vec![SettingsRow::ThinkingLevel, SettingsRow::TuiMode],
        selected: 0,
    });
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let row = picker_item_row(&drawn, 1);
    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, press, row),
        Some(Action::None)
    ));
    assert!(
        matches!(
            picker_mouse_action(&mut app, &drawn, press, row),
            Some(Action::Settings(SettingsRow::TuiMode))
        ),
        "the second press changes the selected setting"
    );
}

#[test]
fn a_press_off_the_picker_rows_keeps_the_transcript_path() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    // A closed picker leaves no hits, so every press reaches the transcript as before.
    let app = scrollable_app();
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        drawn.picker.panels.is_empty(),
        "no panel hit without a picker"
    );
    assert!(drawn.picker.items.is_empty(), "no row hit without a picker");
    let row = drawn.transcript.first_row;
    assert!(
        matches!(
            transcript_press(
                &drawn.transcript,
                mouse_event(MouseEventKind::Down(MouseButton::Left), row, 1)
            ),
            TranscriptPress::Selection(_)
        ),
        "a transcript press still starts a selection"
    );

    // A picker only takes the presses on its item rows: the bottom border keeps the transcript
    // path, and a press there changes no selection.
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(3));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let panel = drawn.picker.panels[0];
    assert!(matches!(
        handle_picker_mouse(
            &mut app,
            &drawn.picker,
            mouse_event(MouseEventKind::Down(MouseButton::Left), panel.last, 0)
        ),
        PickerMouseEvent::Ignored
    ));
    assert_eq!(app.model_picker.as_ref().expect("open").selected, 0);
    assert!(
        !drawn.picker.items.iter().any(|(row, _)| *row == panel.last),
        "the bottom border is not an item row"
    );
}

#[test]
fn a_press_does_not_confirm_a_session_delete() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let alpha = SessionId::new();
    let mut picker = session_picker_with(vec![session_item(alpha, "alpha notes", None)], None);
    // The delete confirmation's Enter deletes the session, so the press keeps away from it.
    picker.mode = SessionPickerMode::ConfirmDelete(alpha);
    let mut app = scrollable_app();
    app.session_picker = Some(picker);
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);

    assert!(
        picker_mouse_action(
            &mut app,
            &drawn,
            MouseEventKind::Down(MouseButton::Left),
            picker_item_row(&drawn, 0)
        )
        .is_none(),
        "a press while the delete is confirmed is not the picker's"
    );
    assert_eq!(
        app.session_picker
            .as_ref()
            .expect("the picker stays open")
            .pending_delete(),
        Some(alpha)
    );
}

#[test]
fn the_picker_hits_record_what_a_second_press_does() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let activate = |app: &mut App| {
        let (_, drawn) = draw_rows(app, &tabs, 80, 24);
        drawn.picker.items[0].1.activate
    };

    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(2));
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Select,
        "the model row applies its model"
    );

    let mut app = scrollable_app();
    app.settings_picker = Some(SettingsPicker {
        items: vec![SettingsRow::ThinkingLevel],
        selected: 0,
    });
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Toggle,
        "a settings row flips its value"
    );

    let mut app = scrollable_app();
    app.scoped_models_editor = Some(ScopedModelsEditor {
        items: vec![ScopedModelsEditorItem {
            provider: "test".to_owned(),
            model_id: "model-1".to_owned(),
            key: scoped_model_key("test", "model-1"),
            name: String::new(),
            current: false,
        }],
        selected: 0,
        enabled_ids: None,
        dirty: false,
    });
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Toggle,
        "a model scope row toggles its model"
    );

    let mut app = scrollable_app();
    app.thinking_picker = Some(ThinkingPicker {
        items: vec![PromptAutocompleteItem {
            value: "off".to_owned(),
            label: "off".to_owned(),
            description: "No reasoning".to_owned(),
            is_directory: false,
        }],
        selected: 0,
    });
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Select,
        "a thinking row applies its level"
    );

    let mut app = scrollable_app();
    app.theme_picker = Some(ThemePicker::new(vec![theme::active_setting()], 0));
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Select,
        "a theme row saves its theme"
    );
}

#[test]
fn the_picker_hits_follow_the_rows_the_frame_paints() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(20));

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let panel = drawn.picker.panels[0];
    assert_eq!(
        drawn
            .picker
            .items
            .iter()
            .map(|(_, row)| row.item)
            .collect::<Vec<_>>(),
        (0..10).collect::<Vec<_>>(),
        "the frame records the ten rows its window shows"
    );
    assert_picker_rows_paint_their_items(&app, &rows, &drawn, panel);

    // A selection at the end of the list scrolls the window, and the hits move with it.
    app.model_picker.as_mut().expect("open").selected = 19;
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(
        drawn
            .picker
            .items
            .iter()
            .map(|(_, row)| row.item)
            .collect::<Vec<_>>(),
        (10..20).collect::<Vec<_>>(),
        "the hits follow the scrolled window"
    );
    assert_picker_rows_paint_their_items(&app, &rows, &drawn, panel);
}

/// Asserts every model picker hit row paints the model its item index stands for.
fn assert_picker_rows_paint_their_items(
    app: &App,
    rows: &[String],
    drawn: &DrawnRows,
    panel: PickerMousePanel,
) {
    let picker = app.model_picker.as_ref().expect("the model picker is open");
    let filtered = filtered_model_picker_items(
        &picker.items,
        &picker.query,
        app.model_picker_scope,
        &app.scoped_models,
        app.current_model_value.as_deref(),
        app.default_model_value.as_deref(),
    );
    for (row, picker_row) in &drawn.picker.items {
        assert!(
            (panel.first..=panel.last).contains(row),
            "row {row} is inside the panel"
        );
        let (_, model_id) = model_picker_identity(&filtered[picker_row.item].value);
        assert!(
            rows[usize::from(*row)].contains(&format!("{model_id} ")),
            "row {row} paints {model_id}: {:?}",
            rows[usize::from(*row)]
        );
    }
}

#[test]
fn the_input_keeps_five_rows_and_grows_to_thirty_percent_of_the_terminal() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.prompt = (0..30)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.cursor = app.prompt.len();

    for (height, expected) in [(26u16, 7usize), (24, 6), (12, 5)] {
        let (rows, _) = draw_rows(&app, &tabs, 80, height);
        let visible = rows.iter().filter(|row| row.contains("line ")).count();
        assert_eq!(
            visible, expected,
            "a {height}-row terminal shows {expected} input rows: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("line 29")),
            "the cursor row stays visible in a {height}-row terminal"
        );
    }
}

#[test]
fn the_autocomplete_menu_paints_below_the_editor_box() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.autocomplete_max_visible = 3;
    let (closed_rows, _) = draw_rows(&app, &tabs, 80, 24);
    let (_, closed_bottom) = editor_box_rows(&closed_rows);

    app.prompt_autocomplete_menu = Some(crate::tui::PromptAutocompleteMenu {
        items: (0..4)
            .map(|index| crate::tui::PromptAutocompleteItem {
                value: format!("value-{index}"),
                label: format!("label-{index}"),
                description: format!("description {index}"),
                is_directory: false,
            })
            .collect(),
        selected: 0,
    });
    let (overflow, _) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(editor_box_rows(&overflow).1 + 4, closed_bottom);
    assert!(overflow.iter().any(|row| row.contains("(1/4)")));

    let truncate_menu = |app: &mut App, count| {
        app.prompt_autocomplete_menu
            .as_mut()
            .unwrap()
            .items
            .truncate(count);
    };
    truncate_menu(&mut app, 3);
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let (top, bottom) = editor_box_rows(&rows);
    assert_eq!(bottom + 3, closed_bottom);
    assert!(!rows.iter().any(|row| row.contains("(1/3)")));
    assert_eq!(
        usize::from(drawn.tab_strip_row) + drawn.painted_rows + 1,
        top,
        "the transcript still ends on the row above the box"
    );
    truncate_menu(&mut app, 1);
    let (one_row, _) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(editor_box_rows(&one_row).1 + 1, closed_bottom);

    for index in 0..3 {
        assert!(
            rows[bottom + 1 + index].contains(&format!("label-{index}")),
            "menu item {index} paints under the bottom border: {:?}",
            rows[bottom + 1 + index]
        );
    }
    assert!(
        !rows[top + 1..bottom]
            .iter()
            .any(|row| row.contains("label-")),
        "the menu never paints inside the box: {rows:?}"
    );
}

#[test]
fn slash_completion_paints_the_updated_list_on_the_keystroke_frame() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    let (event_tx, _) = mpsc::unbounded_channel();

    for character in "/model".chars() {
        let key = KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE);
        assert!(matches!(handle_key(&mut app, key, 80), Action::None));
        schedule_prompt_autocomplete(&mut app, 1, None, &event_tx, false);

        let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
        assert!(!drawn.autocomplete.is_empty(), "{}", app.prompt);
        assert!(app.prompt_autocomplete_task.is_none());
        if app.prompt == "/model" {
            let (first_row, _) = drawn.autocomplete[0];
            assert!(rows[usize::from(first_row)].contains("/model"));
        }
    }
}

#[test]
fn an_overflowing_transcript_draws_the_scrollbar_in_the_right_margin_after_a_scroll() {
    init_test_theme();
    let mut app = test_app();
    app.transcript_scroll_activity = Some(Instant::now());

    let bottom = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 1);
    assert_eq!(column_symbols(&bottom, 19), "││││┃┃");
    assert_eq!(bottom[(0, 0)].symbol(), " ", "the left output padding");
    assert_eq!(bottom[(1, 0)].symbol(), "l");
    assert_eq!(bottom[(18, 0)].symbol(), " ", "the right output padding");

    app.scroll_from_bottom = 14;
    let top = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 1);
    assert_eq!(column_symbols(&top, 19), "┃┃││││");
    assert_eq!(top[(1, 0)].symbol(), "l");
}

#[test]
fn a_dragged_scrollbar_thumb_uses_the_active_glyph() {
    init_test_theme();
    let mut app = test_app();
    app.transcript_scroll_activity = Some(Instant::now());
    app.transcript_scrollbar_drag = true;

    let buffer = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 1);

    assert_eq!(column_symbols(&buffer, 19), "││││██");
}

#[test]
fn a_transcript_that_fits_leaves_the_right_margin_blank() {
    init_test_theme();
    let app = test_app();

    let buffer = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(3)), 20, 6, 6, 1);

    assert_eq!(column_symbols(&buffer, 19), "      ");
    assert_eq!(buffer[(1, 0)].symbol(), "l");
}

#[test]
fn always_draws_the_scrollbar_at_the_right_edge_without_output_padding() {
    init_test_theme();
    let mut app = test_app();
    app.scrollbar_mode = preferences::ScrollbarMode::Always;

    let buffer = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 0);

    assert_eq!(
        column_symbols(&buffer, 19),
        "││││┃┃",
        "always keeps its column even when the output padding leaves no margin"
    );
}

#[test]
fn auto_covers_the_last_content_column_without_output_padding() {
    init_test_theme();
    let body = text::raw_rows(&"x".repeat(200));
    let mut app = test_app();

    let hidden = draw_transcript_window(&app, &body, 20, 6, 6, 0);
    assert_eq!(
        column_symbols(&hidden, 19),
        "xxxxxx",
        "without recent activity the rows own the last column"
    );

    app.transcript_scroll_activity = Some(Instant::now());
    let shown = draw_transcript_window(&app, &body, 20, 6, 6, 0);
    assert_eq!(
        column_symbols(&shown, 19),
        "│││┃┃┃",
        "the auto track paints over the last content column instead of reserving one"
    );
    assert_eq!(
        shown[(18, 0)].symbol(),
        "x",
        "the text keeps the column beside it"
    );
}

#[test]
fn always_reserves_one_wrap_column_and_auto_does_not() {
    assert_eq!(
        transcript_output_width(80, 1, preferences::ScrollbarMode::Auto),
        78
    );
    assert_eq!(
        transcript_output_width(80, 1, preferences::ScrollbarMode::Always),
        77,
        "always takes its column out of the wrap width"
    );
    assert_eq!(
        transcript_output_width(80, 0, preferences::ScrollbarMode::Always),
        79
    );
    assert_eq!(
        transcript_output_width(80, 0, preferences::ScrollbarMode::Auto),
        80
    );
    assert_eq!(
        transcript_output_width(1, 0, preferences::ScrollbarMode::Always),
        1,
        "a one-column area keeps a usable wrap width"
    );
}

#[test]
fn the_auto_scrollbar_activity_expires_after_the_hide_delay() {
    let mut app = test_app();
    let now = Instant::now();
    app.mark_transcript_scroll(now);

    assert!(!app.expire_transcript_scroll_activity(now + Duration::from_millis(999)));
    assert!(app.transcript_scroll_activity.is_some());
    assert!(app.expire_transcript_scroll_activity(now + widgets::scrollbar::AUTO_HIDE_DELAY));
    assert!(app.transcript_scroll_activity.is_none());
    assert!(!app.expire_transcript_scroll_activity(now + Duration::from_secs(2)));
}

#[test]
fn streamed_output_holds_a_reader_scrolled_away_from_the_end_still() {
    let mut app = test_app();
    app.wheel_scroll_lines = Some(3);
    app.transcript_rows = 10;
    app.document_rows = 40;

    app.scroll_with_wheel(-1, false);
    assert_eq!(app.scroll_from_bottom, 3);
    assert_eq!(
        app.transcript_frozen_row,
        Some(27),
        "the window starts 27 rows into a 40-row document"
    );

    // Every delta grows the document below the window. The row the window starts on is what is
    // frozen, so it must not move frame after frame: only the offset derived from it changes.
    for painted in [41, 42, 44, 51, 80] {
        app.record_transcript_geometry(painted, 10);
        assert_eq!(
            app.transcript_frozen_row,
            Some(27),
            "a {painted}-row document leaves the frozen window on row 27"
        );
        assert_eq!(
            app.scroll_from_bottom,
            painted - 10 - 27,
            "the offset follows the frozen row, so the reader sees the same rows"
        );
    }

    app.follow_stream_output();
    assert_eq!(
        app.scroll_from_bottom, 43,
        "a delta never pulls a frozen reader back to the end"
    );

    // A document that shrinks below the frozen row clamps the window to the new end instead of
    // scrolling past it.
    app.record_transcript_geometry(20, 10);
    assert_eq!(app.transcript_frozen_row, Some(10));
    assert_eq!(app.scroll_from_bottom, 0);
}

#[test]
fn a_reader_back_at_the_end_follows_the_output_again() {
    let mut app = test_app();
    app.wheel_scroll_lines = Some(3);
    app.transcript_rows = 10;
    app.document_rows = 40;

    app.scroll_with_wheel(-1, false);
    assert_eq!(app.transcript_frozen_row, Some(27));

    app.scroll_with_wheel(1, false);
    assert_eq!(app.scroll_from_bottom, 0);
    assert_eq!(
        app.transcript_frozen_row, None,
        "a wheel back to the end releases the frozen window"
    );

    app.document_rows = 40;
    app.record_transcript_geometry(44, 10);
    assert_eq!(app.scroll_from_bottom, 0, "a follower stays at the end");

    // New rows keep a follower at the end: the next delta follows at once.
    app.follow_stream_output();
    assert_eq!(app.scroll_from_bottom, 0);
}

#[test]
fn a_frozen_window_stays_put_across_model_and_tool_output() {
    let mut app = test_app();
    app.transcript_rows = 10;
    app.document_rows = 30;
    app.scroll_from_bottom = 6;
    app.freeze_transcript_scroll();

    // Tool output reaches the same helper as text deltas.
    app.handle_agent_event(AgentEvent::ToolCallOutput {
        id: "call-1".to_owned(),
        delta: "line\n".to_owned(),
        truncated: false,
    });
    assert_eq!(app.scroll_from_bottom, 6, "tool output keeps the window");

    app.handle_agent_event(AgentEvent::Warning {
        message: "a provider warning".to_owned(),
    });
    assert_eq!(
        app.scroll_from_bottom, 6,
        "a warning is output below the window, so it does not pull the reader down"
    );

    app.record_transcript_geometry(34, 10);
    assert_eq!(
        app.scroll_from_bottom, 10,
        "the four rows the document grew below the window move the offset, not the text"
    );
    assert_eq!(
        app.transcript_frozen_row,
        Some(14),
        "the window still starts on row 14 of the document"
    );

    let _ = &mut app;
}

#[test]
fn the_first_frame_after_each_streamed_delta_keeps_the_frozen_rows() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Running,
    )];
    let mut app = scrollable_app();
    app.state = RunState::Running;
    app.wheel_scroll_lines = Some(3);

    let (_, bottom) = draw_rows(&app, &tabs, 80, 24);
    app.record_transcript_geometry(bottom.document_rows, bottom.painted_rows);
    app.scroll_with_wheel(-1, false);
    let (_, frozen) = draw_rows(&app, &tabs, 80, 24);
    assert!(frozen.transcript.first_line < bottom.transcript.first_line);
    app.record_transcript_geometry(frozen.document_rows, frozen.painted_rows);

    for delta in ["First paragraph.\n\n", "Another paragraph.\n\n"] {
        app.handle_agent_event(AgentEvent::TextDelta {
            text: delta.to_owned(),
        });
        let (_, frame) = draw_rows(&app, &tabs, 80, 24);
        assert!(frame.document_rows > app.document_rows);
        assert_eq!(frame.transcript.first_line, frozen.transcript.first_line);
        assert_eq!(frame.transcript.rows, frozen.transcript.rows);
        app.record_transcript_geometry(frame.document_rows, frame.painted_rows);
    }
}

#[test]
fn the_status_band_stays_while_the_terminal_has_three_rows() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.session_name = Some("named session".to_owned());

    for height in [24u16, 12, 7] {
        let (rows, drawn) = draw_rows(&app, &tabs, 80, height);
        let viewport = frame_viewport(Rect::new(0, 0, 80, height));
        let input = usize::from(drawn.editor_input.expect("the editor paints").first_row);
        assert_eq!(
            input,
            usize::from(viewport.bottom()) - 2,
            "the input sits inside the closed rounded frame above the bottom border"
        );
        assert!(
            rows[input - 1].trim().starts_with("╭─ ")
                && rows[input - 1].trim().ends_with('╮')
                && rows[input - 1].contains("test-model"),
            "a {height}-row terminal frames the band as the top border: {rows:?}"
        );
        assert!(
            rows[input].trim().starts_with("│ ") && rows[input].trim().ends_with(" │"),
            "the input sits between the side rails: {rows:?}"
        );
        assert!(
            rows[input + 1].trim().starts_with('╰') && rows[input + 1].trim().ends_with('╯'),
            "the bottom border closes the rounded frame: {rows:?}"
        );
        assert!(
            rows[input - 2].trim_end().ends_with("named session"),
            "the working row above the band names the session: {rows:?}"
        );
    }

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 5);
    let input = usize::from(drawn.editor_input.expect("the editor paints").first_row);
    assert!(rows[input - 1].contains("test-model"), "{rows:?}");
    assert!(
        rows[input + 1].trim().starts_with('╰') && rows[input + 1].trim().ends_with('╯'),
        "a 5-row terminal keeps the closed rounded frame: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("named session")),
        "a short terminal drops the working row first: {rows:?}"
    );

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 3);
    let input = usize::from(drawn.editor_input.expect("the editor paints").first_row);
    assert_eq!(
        input, 2,
        "a 3-row terminal drops the bottom border: {rows:?}"
    );
    assert!(rows[input - 1].contains("test-model"), "{rows:?}");
}

#[test]
fn a_scroll_past_the_top_paints_the_top_window_whole() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    for line in 0..80 {
        app.transcript.push_str(&format!("line {line}\n"));
    }
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let top = drawn.document_rows - drawn.painted_rows;
    assert!(top > 0, "the document outgrows the window");

    app.scroll_from_bottom = top;
    let (at_top, _) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        at_top.iter().any(|row| row.contains("line 5")),
        "{at_top:?}"
    );
    // A wheel notch past the top, before the frame loop clamps the offset, and the top key's
    // request for every row above.
    for past in [top + 3, usize::MAX] {
        app.scroll_from_bottom = past;
        let (rows, _) = draw_rows(&app, &tabs, 80, 24);
        assert_eq!(
            rows, at_top,
            "a scroll past the top paints the top window, not a short one"
        );
    }
}

/// An app whose transcript ends on a bash card hiding most of its 30 output rows.
fn app_with_long_bash_card() -> App {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.transcript.push_str("intro\n");
    let output = (1..=30)
        .map(|line| format!("out {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    push_tool_call(&mut app.transcript, "call-1", "make all", &output);
    app
}

#[test]
fn a_reveal_reports_the_offset_it_settled_on_once() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = app_with_long_bash_card();
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(drawn.revealed_scroll, None, "no reveal, no offset to adopt");

    // F4 browses the cards from the keyboard and reveals the one it lands on.
    app.focus_tool_details();
    assert!(app.reveal_focused_tool_detail);
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        drawn.revealed_scroll.is_some(),
        "the frame reports where the reveal put the window, for the loop to adopt"
    );
}

#[test]
fn clicking_a_card_title_toggles_it_and_leaves_the_prompt_typeable() {
    init_test_theme();
    let mut app = app_with_long_bash_card();
    app.toggle_tool_detail_by_id(1);
    assert!(
        app.expanded_tool_details.contains(&1),
        "the click expands the card"
    );
    assert_eq!(
        app.tool_detail_focus, None,
        "a click does not enter the keyboard browsing mode"
    );
    assert!(
        !app.reveal_focused_tool_detail,
        "the card is under the pointer already"
    );
    assert!(
        crate::tui::input::prompt_editor_active(&app),
        "the prompt still takes the keys the reader types"
    );
}

#[test]
fn a_collapsed_card_reports_its_rows_and_that_it_scrolls() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let app = app_with_long_bash_card();
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 30);
    let hit = drawn
        .tool_cards
        .iter()
        .find(|hit| hit.id == 1)
        .expect("the card is on screen");
    assert!(hit.scrollable, "the card hides most of its output");
    let title = usize::from(hit.title_row.expect("its top border is on screen"));
    assert!(rows[title].contains("$ make all"), "{rows:?}");
    assert!(
        rows[usize::from(hit.last_row)]
            .trim_start()
            .starts_with('╰'),
        "{rows:?}"
    );
}

#[test]
fn a_focused_card_scrolls_its_body_in_a_framed_viewport() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = app_with_long_bash_card();
    assert!(app.focus_card_viewport(1));
    let (rows, drawn) = draw_card_frame(&mut app, &tabs);
    let hit = *drawn
        .tool_cards
        .iter()
        .find(|hit| hit.id == 1)
        .expect("the focused card is on screen");
    let card = &rows[usize::from(hit.first_row)..=usize::from(hit.last_row)];
    assert!(
        card[0].contains("╭❯ "),
        "the focused card is framed as focused: {card:?}"
    );
    assert!(
        card.iter().any(|row| row.contains("out 30")),
        "it opens at the end: {card:?}"
    );
    assert!(
        card.iter().any(|row| row.contains('┃')),
        "the right rail is a scrollbar: {card:?}"
    );
    assert!(
        card.last().is_some_and(|row| row.contains("of 30")),
        "the bottom border names the range: {card:?}"
    );

    // The wheel walks the viewport up to the top and stops there.
    for _ in 0..20 {
        app.scroll_card_viewport(-1);
    }
    assert!(!app.scroll_card_viewport(-1), "the top stops the wheel");
    let (rows, _) = draw_card_frame(&mut app, &tabs);
    assert!(rows.iter().any(|row| row.contains("│ out 1 ")), "{rows:?}");
    assert!(rows.iter().any(|row| row.contains("1–")), "{rows:?}");

    // Losing the focus keeps the card open at the row it was scrolled to, in its own frame.
    assert!(app.blur_card());
    assert!(!app.blur_card(), "no card holds the focus any more");
    let (rows, drawn) = draw_card_frame(&mut app, &tabs);
    assert!(
        !rows.iter().any(|row| row.contains("╭❯ ")),
        "the card is no longer framed as focused: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("│ out 1 ")),
        "it keeps its scroll position: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("click to scroll")),
        "{rows:?}"
    );
    assert!(
        drawn
            .tool_cards
            .iter()
            .any(|hit| hit.id == 1 && hit.viewport.is_some()),
        "the viewport stays open"
    );
    assert!(
        !app.scroll_card_viewport(1),
        "the wheel leaves a card without the focus alone"
    );
}

#[test]
fn a_collapsed_read_card_opens_from_the_top_in_a_scrollable_viewport() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.quiet_startup = true;
    app.transcript.record_tool_start(
        "read-1".to_owned(),
        "read".to_owned(),
        json!({"path": "src/session.rs", "offset": 10, "limit": 20}),
    );
    let body = (10..=29)
        .map(|line| format!("let line_{line} = {line};"))
        .collect::<Vec<_>>()
        .join("\n");
    app.transcript.record_tool_end(
        "read-1",
        format!("{body}\n\n[50 more lines in file. Use offset=30 to continue.]"),
        false,
        None,
        None,
    );

    let (rows, drawn) = draw_card_frame(&mut app, &tabs);
    let hit = *drawn
        .tool_cards
        .iter()
        .find(|hit| hit.id == 1)
        .expect("the read card is on screen");
    assert!(
        hit.scrollable,
        "the collapsed read card opens into a viewport"
    );
    assert!(
        rows.iter().any(|row| row.contains("20 lines ·")),
        "the collapsed read card summarises its lines and size: {rows:?}"
    );

    // Clicking the body row opens the viewport starting at the top of the file slice.
    let body_row = hit.first_row + 1;
    let press = mouse_event(MouseEventKind::Down(MouseButton::Left), body_row, 4);
    assert!(matches!(
        crate::tui::conversation::press(&mut app, &drawn, press, Instant::now()),
        crate::tui::conversation::PressOutcome::Redraw
    ));

    let (rows, drawn) = draw_card_frame(&mut app, &tabs);
    let hit = *drawn
        .tool_cards
        .iter()
        .find(|hit| hit.id == 1)
        .expect("the opened read card is on screen");
    let card = &rows[usize::from(hit.first_row)..=usize::from(hit.last_row)];
    assert!(
        card[0].contains("╭❯ ✓ read src/session.rs:10-29"),
        "{card:?}"
    );
    assert!(
        card.iter().any(|row| row.contains("let line_10 = 10;")),
        "the viewport opens at the top of the read slice: {card:?}"
    );
    assert!(
        card.last().is_some_and(|row| row.contains("1–8 of 22")),
        "the bottom border names the range: {card:?}"
    );

    assert!(
        app.scroll_card_viewport(1),
        "the wheel scrolls down the file"
    );
    let (rows, _) = draw_card_frame(&mut app, &tabs);
    assert!(
        rows.iter().any(|row| row.contains("let line_18 = 18;")),
        "scrolling down reveals later lines: {rows:?}"
    );
}

/// Draws `app` in an 80×40 window the way the frame loop does: the cards the frame painted are
/// the ones the next mouse event and scroll act on.
fn draw_card_frame(app: &mut App, tabs: &[Tab]) -> (Vec<String>, DrawnRows) {
    let (rows, drawn) = draw_rows(app, tabs, 80, 40);
    app.last_tool_cards = drawn.tool_cards.clone();
    (rows, drawn)
}

#[test]
fn a_read_result_image_appears_inline_when_it_arrives() {
    init_test_theme();
    let mut app = test_app();
    app.quiet_startup = true;
    app.transcript.record_tool_start(
        "read-1".to_owned(),
        "read".to_owned(),
        json!({"path": "shot.png"}),
    );
    app.transcript.record_tool_end(
        "read-1",
        "Read image file [image/png]\n[Image resized from 12x8 to 6x4.]".to_owned(),
        false,
        None,
        None,
    );
    // The resize notice can already have an open viewport when the image arrives.
    let id = app.transcript.call_detail_ids["read-1"];
    assert!(app.focus_card_viewport(id));
    let (_, drawn) = draw_card_frame(&mut app, &[]);
    assert!(drawn.tool_cards[0].viewport.is_some());
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: json!({
            "role": "toolResult",
            "toolCallId": "read-1",
            "content": [{"type": "image", "mimeType": "image/png", "data": test_png_base64()}],
        }),
    });

    let (rows, drawn) = draw_card_frame(&mut app, &[]);
    let hit = drawn.tool_cards.first().expect("the read card is visible");
    let card = &rows[usize::from(hit.first_row)..=usize::from(hit.last_row)];
    assert!(card[0].contains("read shot.png"), "{card:?}");
    assert!(card.iter().any(|row| row.contains("▧ Image ·")), "{card:?}");
    assert!(!hit.scrollable);
    let wheel = mouse_event(MouseEventKind::ScrollDown, hit.first_row + 1, 4);
    assert!(crate::tui::conversation::card_wheel(&mut app, &drawn, wheel).is_none());
    app.toggle_tool_detail_by_id(hit.id);
    assert!(app.expanded_tool_details.is_empty());

    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 40)).unwrap();
    let mut frame = terminal.get_frame();
    let drawn = draw(&app, &[], 0, &mut frame, ImageProtocol::Kitty);
    assert_eq!(drawn.images.len(), 1);
}

#[test]
fn a_card_scrollbar_thumb_drags_the_window_with_it() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = app_with_long_bash_card();
    app.focus_card_viewport(1);
    draw_card_frame(&mut app, &tabs);
    let viewport = app.card_viewport_hit(1).expect("the viewport is on screen");
    let geometry = viewport.geometry;
    assert!(
        geometry.max > 0,
        "the body outgrows the window: {geometry:?}"
    );
    assert_eq!(geometry.start, geometry.max, "a command opens at its end");
    let (thumb_start, thumb_rows) = geometry.thumb();
    assert_eq!(
        thumb_start + thumb_rows,
        geometry.height,
        "the thumb sits at the bottom of the track"
    );

    let screen_row = |window_row: isize| (viewport.body_top + window_row) as u16;
    let drag = |row: u16| {
        mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            row,
            viewport.rail_column,
        )
    };
    // The thumb is held by its middle row, which stays under the pointer.
    let grab = thumb_rows / 2;
    app.card_scrollbar_drag = Some((1, grab));
    assert!(card_mouse_drag(
        &mut app,
        drag(screen_row(grab as isize)),
        Instant::now()
    ));
    assert_eq!(app.card_viewport_start(1), Some(0), "the top of the track");
    assert!(
        !card_mouse_drag(&mut app, drag(screen_row(-3)), Instant::now()),
        "a drag above the track stays at the top"
    );

    let track = geometry.height - thumb_rows;
    assert!(card_mouse_drag(
        &mut app,
        drag(screen_row((track / 2 + grab) as isize)),
        Instant::now()
    ));
    let middle = app.card_viewport_start(1).expect("the viewport is open");
    assert!(
        middle > 0 && middle < geometry.max,
        "half the track is the middle of the body: {middle} of {}",
        geometry.max
    );

    assert!(card_mouse_drag(
        &mut app,
        drag(screen_row(geometry.height as isize + 4)),
        Instant::now()
    ));
    assert_eq!(
        app.card_viewport_start(1),
        Some(geometry.max),
        "a drag below the track reaches the end"
    );
}

#[test]
fn a_selection_in_a_card_scrolls_it_and_copies_every_row_it_passed() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = app_with_long_bash_card();
    app.focus_card_viewport(1);
    draw_card_frame(&mut app, &tabs);
    let viewport = app.card_viewport_hit(1).expect("the viewport is on screen");
    let start = viewport.geometry.start;
    assert!(start >= 4, "there is text above the window: {viewport:?}");

    // The press lands on the end of the window's last row; the drag leaves through its top.
    let anchor = (
        start + viewport.geometry.height - 1,
        viewport.text_width - 1,
    );
    app.card_selection = Some(CardSelection {
        id: 1,
        anchor,
        cursor: anchor,
        dragged: false,
    });
    let above = mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        (viewport.body_top - 2) as u16,
        viewport.text_column,
    );
    let now = Instant::now();
    assert!(card_mouse_drag(&mut app, above, now));
    assert_eq!(
        app.card_viewport_start(1),
        Some(start - 1),
        "leaving the top scrolls the card a row at once"
    );
    assert_eq!(
        app.card_selection.map(|selection| selection.cursor),
        Some((start - 1, 0)),
        "the selection's end is the row the scroll brought in"
    );

    // Held still past the edge, the drag keeps scrolling once per interval.
    assert!(!advance_card_autoscroll(
        &mut app,
        now + TRANSCRIPT_AUTOSCROLL_INTERVAL / 2
    ));
    for step in 1..=3 {
        assert!(advance_card_autoscroll(
            &mut app,
            now + TRANSCRIPT_AUTOSCROLL_INTERVAL * step
        ));
    }
    assert_eq!(app.card_viewport_start(1), Some(start - 4));
    let selection = app.card_selection.expect("the drag keeps its selection");
    assert_eq!(selection.cursor, (start - 4, 0));
    assert!(selection.dragged);

    // Back inside the window, the scroll stops and the end follows the pointer.
    let inside = mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        viewport.body_top as u16,
        viewport.text_column,
    );
    card_mouse_drag(&mut app, inside, now);
    assert_eq!(app.card_autoscroll, None);
    assert!(!advance_card_autoscroll(
        &mut app,
        now + TRANSCRIPT_AUTOSCROLL_INTERVAL * 10
    ));
    assert_eq!(app.card_viewport_start(1), Some(start - 4));

    // The copy reads the card's own rows, including the ones the window scrolled past.
    let passed = {
        let rows = app.transcript.card_viewport_rows.borrow();
        (start - 4..start)
            .map(|row| {
                widgets::text::copy_row_text(&rows[&1][row])
                    .trim()
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    app.copy_on_select = false;
    assert_eq!(apply_card_release(&mut app), None);
    assert!(app.card_selection.is_some());
    app.copy_on_select = true;
    let copied = apply_card_release(&mut app).expect("the selection copies on release");
    assert!(app.card_selection.is_some());
    assert!(
        copied.trim_start().starts_with(passed[0].as_str()),
        "{copied:?} starts at {passed:?}"
    );
    for row in &passed {
        assert!(copied.contains(row.as_str()), "{copied:?} misses {row:?}");
    }
    assert!(copied.contains("out 30"), "{copied:?}");
    assert!(
        !copied.contains(['│', '┃', '╭', '╰']),
        "the frame stays out of the copy: {copied:?}"
    );

    // A press that never moved selected nothing, under either behavior.
    if let Some(selection) = app.card_selection.as_mut() {
        selection.dragged = false;
    }
    assert_eq!(apply_card_release(&mut app), None);
    assert_eq!(app.card_selection, None);
}

#[test]
fn the_autocomplete_rows_report_the_candidates_they_paint() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.prompt = "/m".to_owned();
    app.cursor = 2;
    app.prompt_autocomplete_menu = Some(crate::tui::PromptAutocompleteMenu {
        items: (0..3)
            .map(|index| crate::tui::PromptAutocompleteItem {
                value: format!("/item-{index}"),
                label: format!("/item-{index}"),
                description: String::new(),
                is_directory: false,
            })
            .collect(),
        selected: 0,
    });
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(drawn.autocomplete.len(), 3);
    for (row, index) in &drawn.autocomplete {
        assert!(
            rows[usize::from(*row)].contains(&format!("/item-{index}")),
            "row {row} paints candidate {index}: {rows:?}"
        );
    }
}

#[test]
fn a_user_message_carries_a_margin_bar_that_a_copy_leaves_out() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.quiet_startup = true;
    append_user_transcript_message(&mut app.transcript, "please fix it", "");
    app.transcript.push_str("Agent reply.\n");
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    // The band's first and last cells carry the OSC 133 prompt zone markers.
    let rows = rows.iter().map(|row| strip_ansi(row)).collect::<Vec<_>>();

    let viewport = frame_viewport(Rect::new(0, 0, 80, 24));
    let left_inset = " ".repeat(usize::from(viewport.x));
    let user = rows
        .iter()
        .position(|row| row.contains("please fix it"))
        .expect("the user message is painted");
    assert!(
        rows[user].starts_with(&format!("{left_inset}{USER_MESSAGE_BAR} please fix it")),
        "the bar, one clear column, then the text: {rows:?}"
    );
    assert!(
        rows[user - 1].starts_with(&format!("{left_inset}{USER_MESSAGE_BAR}")),
        "the bar covers the band's padding row too: {rows:?}"
    );
    let agent = rows
        .iter()
        .position(|row| row.contains("Agent reply."))
        .expect("the agent text is painted");
    assert!(
        !rows[agent].starts_with(&format!("{left_inset}{USER_MESSAGE_BAR}")),
        "{rows:?}"
    );

    let row = drawn.transcript.first_row;
    let selection = TranscriptSelection {
        anchor: TranscriptCell {
            document_row: usize::from(user as u16 - row) + drawn.transcript.first_line,
            column: 0,
        },
        cursor: TranscriptCell {
            document_row: usize::from(user as u16 - row) + drawn.transcript.first_line,
            column: 79,
        },
        dragged: true,
    };
    assert_eq!(
        drawn.transcript.selected_text(&selection).as_deref(),
        Some("please fix it"),
        "the bar is not part of the copied text"
    );
}

#[test]
fn a_card_expands_and_collapses_in_place() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = app_with_long_bash_card();
    // Text after the card keeps the document taller than the window, the way a session is.
    for line in 0..30 {
        app.transcript.push_str(&format!("later line {line}\n"));
    }
    let title_row = |drawn: &DrawnRows| {
        drawn
            .tool_cards
            .iter()
            .find(|hit| hit.id == 1)
            .and_then(|hit| hit.title_row)
    };
    // The frame loop's part: remember the cards, adopt the offset the frame settled on.
    let frame = |app: &mut App| {
        let (rows, drawn) = draw_rows(app, &tabs, 80, 40);
        if let Some(offset) = drawn.revealed_scroll {
            app.scroll_from_bottom = offset;
        }
        app.card_anchor = None;
        app.last_tool_cards = drawn.tool_cards.clone();
        (rows, drawn)
    };

    app.scroll_from_bottom = 12;
    let (_, before) = frame(&mut app);
    let row = title_row(&before).expect("the card's top border is on screen");

    app.toggle_tool_detail_by_id(1);
    let (rows, expanded) = frame(&mut app);
    assert_eq!(
        title_row(&expanded),
        Some(row),
        "the expanded card keeps its top border on the row it was clicked on: {rows:?}"
    );
    assert!(rows[usize::from(row)].contains("Hide details"), "{rows:?}");

    app.toggle_tool_detail_by_id(1);
    let (rows, collapsed) = frame(&mut app);
    assert_eq!(
        title_row(&collapsed),
        Some(row),
        "collapsing it again leaves it there too: {rows:?}"
    );
}

#[test]
fn a_working_tab_shows_one_spinner_above_the_editor() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Running,
    )];
    let mut app = scrollable_app();
    app.state = RunState::Running;
    // The tab strip row spins for the session; the rows below it belong to the tab's body.
    let spinners = |rows: &[String], tab_row: u16| {
        rows[usize::from(tab_row) + 1..]
            .iter()
            .map(|row| {
                widgets::status_line::SPINNER
                    .iter()
                    .map(|glyph| row.matches(glyph).count())
                    .sum::<usize>()
            })
            .sum::<usize>()
    };
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(
        spinners(&rows, drawn.tab_strip_row),
        1,
        "the working row spins and the band's mark holds still: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("Working…") && row.trim_start().starts_with('⠋')),
        "{rows:?}"
    );

    // A terminal too short for the working row leaves the spinning to the band.
    let (short, short_drawn) = draw_rows(&app, &tabs, 80, 6);
    assert!(
        !short.iter().any(|row| row.contains("Working…")),
        "{short:?}"
    );
    assert_eq!(spinners(&short, short_drawn.tab_strip_row), 1, "{short:?}");
}

#[test]
fn the_frame_reports_the_editor_caret_on_the_cell_its_block_cursor_covers() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let caret_of = |app: &App| {
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("test terminal");
        let mut frame = terminal.get_frame();
        let drawn = draw(app, &tabs, 0, &mut frame, ImageProtocol::Off);
        (frame.buffer_mut().clone(), drawn.caret)
    };

    // The cursor in the middle of a line, and at its end.
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("hello world".to_owned());
    for (cursor, under) in [(5, " "), (11, " "), (0, "h")] {
        app.cursor = cursor;
        let (buffer, caret) = caret_of(&app);
        let (column, row) = caret.expect("the editor takes typing");
        let cell = &buffer[(column, row)];
        assert!(
            cell.modifier.contains(Modifier::REVERSED),
            "the caret is the block cursor's cell at {cursor}"
        );
        assert_eq!(cell.symbol(), under, "cursor {cursor}");
        assert_eq!(
            crate::tui::run::park_cursor(caret),
            format!("\x1b[{};{}H", row + 1, column + 1).into_bytes(),
            "the frame loop parks the hidden cursor there, one-based"
        );
    }

    // A wrapped prompt puts the caret on the row of the cursor's line: the last of three, after
    // the end of the text that wrapped onto it.
    app.set_prompt(format!("{} tail", "word ".repeat(30)));
    app.cursor = app.prompt.len();
    let (buffer, caret) = caret_of(&app);
    let (column, row) = caret.expect("the editor takes typing");
    assert!(buffer[(column, row)].modifier.contains(Modifier::REVERSED));
    let rows = frame_rows(&buffer, 80, 24);
    let viewport = frame_viewport(Rect::new(0, 0, 80, 24));
    assert_eq!(
        usize::from(row),
        usize::from(viewport.bottom()) - 2,
        "{rows:#?}"
    );
    assert_eq!(buffer[(column - 1, row)].symbol(), "l", "{rows:#?}");
    assert!(
        rows[usize::from(row) - 2]
            .trim_start()
            .starts_with("│ word"),
        "{rows:#?}"
    );

    // An empty editor's caret is the cursor in front of the placeholder.
    app.set_prompt(String::new());
    app.cursor = 0;
    let (buffer, caret) = caret_of(&app);
    let (column, row) = caret.expect("the empty editor takes typing");
    assert!(buffer[(column, row)].modifier.contains(Modifier::REVERSED));
    assert!(row_symbols(&buffer, row).contains(widgets::composer::PLACEHOLDER));

    // A tab with nothing to type into has no caret, and the cursor is left alone.
    app.state = RunState::Connecting;
    assert_eq!(caret_of(&app).1, None);
    assert!(crate::tui::run::park_cursor(None).is_empty());
}

#[test]
fn pending_session_operations_keep_the_prompt_draft_and_caret_on_screen() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("draft kept across model switch".to_owned());
    app.model_switch_pending = true;
    app.thinking_switch_pending = true;
    assert!(app.has_pending_session_operation());

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        rows.iter()
            .any(|row| row.contains("draft kept across model switch")),
        "pending post-run switches must not blank the prompt input: {rows:#?}"
    );
    assert!(
        drawn.caret.is_some(),
        "the editor caret stays parked on the draft"
    );
}

#[test]
fn a_working_tab_shows_a_tip_between_the_working_row_and_the_status_band() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Running,
    )];
    let mut app = scrollable_app();
    app.state = RunState::Running;
    app.show_tips = true;

    let (rows, with_tip) = draw_rows(&app, &tabs, 80, 24);
    let band = rows
        .iter()
        .rposition(|row| row.contains("test-model"))
        .expect("the status band is painted");
    assert!(
        rows[band - 2].contains("Working…"),
        "the working row sits above the tip row: {rows:#?}"
    );
    let viewport = frame_viewport(Rect::new(0, 0, 80, 24));
    let left_inset = " ".repeat(usize::from(viewport.x));
    assert!(
        rows[band - 1].starts_with(&format!("{left_inset}   ↳ Tip: ")),
        "the tip row sits directly between Working… and the status band: {rows:#?}"
    );
    assert!(
        display_width(rows[band - 1].trim_end()) <= 78,
        "the tip fits within an 80-column terminal: {:?}",
        rows[band - 1]
    );

    // Turning Show tips off gives the row back to the transcript while the turn runs.
    app.show_tips = false;
    let (no_tip_rows, no_tip) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        !no_tip_rows.iter().any(|row| row.contains("↳ Tip: ")),
        "{no_tip_rows:#?}"
    );
    assert_eq!(no_tip.painted_rows, with_tip.painted_rows + 1);

    // Idle tabs collapse the tip row even when Show tips is enabled.
    app.show_tips = true;
    app.state = RunState::Editing;
    let (idle_rows, idle) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        !idle_rows.iter().any(|row| row.contains("↳ Tip: ")),
        "{idle_rows:#?}"
    );
    assert_eq!(idle.painted_rows, no_tip.painted_rows);

    // Short viewports (< 14 rows) omit the tip row so compact frames keep their transcript room.
    app.state = RunState::Running;
    let (compact_rows, _) = draw_rows(&app, &tabs, 80, 12);
    assert!(
        compact_rows.iter().any(|row| row.contains("Working…")),
        "{compact_rows:#?}"
    );
    assert!(
        !compact_rows.iter().any(|row| row.contains("↳ Tip: ")),
        "{compact_rows:#?}"
    );
}

#[test]
fn modal_overlays_unfocus_composer_and_suppress_hardware_caret() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];

    let mut search_app = test_app();
    search_app.set_prompt("draft".to_owned());
    input::open_transcript_search(&mut search_app, "needle");
    let (_, drawn) = draw_rows(&search_app, &tabs, 80, 24);
    assert_eq!(
        drawn.caret, None,
        "search overlay must suppress editor caret"
    );

    let mut compact_app = test_app();
    compact_app.set_prompt("draft".to_owned());
    compact_app.compact_confirm = Some(0);
    assert!(widgets::composer::composer_unfocused(&compact_app));
    let (_, drawn) = draw_rows(&compact_app, &tabs, 80, 24);
    assert_eq!(
        drawn.caret, None,
        "compact confirmation overlay must suppress editor caret"
    );

    let mut trust_app = test_app();
    trust_app.set_prompt("draft".to_owned());
    trust_app.local_workspace_trust = Some(trust_prompt::WorkspaceTrustPrompt {
        workspace: std::path::PathBuf::from("/tmp/example"),
        answer: None,
        mode: trust_prompt::WorkspaceTrustMode::Open,
        selected: false,
    });
    assert!(widgets::composer::composer_unfocused(&trust_app));
    let (_, drawn) = draw_rows(&trust_app, &tabs, 80, 24);
    assert_eq!(
        drawn.caret, None,
        "local workspace trust prompt must suppress editor caret"
    );

    let mut mcp_tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    mcp_tabs[0].app.set_prompt("draft".to_owned());
    assert!(mcp_picker::open(&mut mcp_tabs[0], "/mcp", "user"));
    assert!(widgets::composer::composer_unfocused(&mcp_tabs[0].app));
    let (_, drawn) = draw_rows(&mcp_tabs[0].app, &mcp_tabs, 80, 24);
    assert_eq!(drawn.caret, None, "MCP picker must suppress editor caret");
}

#[test]
fn frame_viewport_insets_all_four_edges_and_degrades_on_tiny_terminals() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.state = RunState::Editing;
    app.output_pad = 1;

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(drawn.tab_strip_row, 1);
    assert!(
        rows[0].chars().all(|ch| ch == ' '),
        "top margin row is blank: {rows:?}"
    );
    assert!(
        rows[23].chars().all(|ch| ch == ' '),
        "bottom margin row is blank: {rows:?}"
    );
    for (index, row) in rows.iter().enumerate() {
        assert!(
            row.starts_with(' ') && row.ends_with(' '),
            "row {index} keeps a blank column on both left and right edges: {row:?}"
        );
    }
    assert!(
        rows[22].starts_with(" ╰") && rows[22].ends_with("╯ "),
        "the composer has exactly one cell of margin on each side: {:?}",
        rows[22]
    );

    // Tiny terminals degrade to zero outer inset so every row and column stays available.
    assert_eq!(
        frame_viewport(Rect::new(0, 0, 20, 8)),
        Rect::new(0, 0, 20, 8)
    );
    let (tiny_rows, tiny_drawn) = draw_rows(&app, &tabs, 20, 8);
    assert_eq!(tiny_drawn.tab_strip_row, 0);
    assert!(
        tiny_rows[0].contains("Session 1"),
        "tiny terminal paints the tab strip on row 0: {tiny_rows:?}"
    );
    assert!(tiny_rows[7].starts_with('╰') && tiny_rows[7].ends_with('╯'));
}

#[test]
fn frame_margins_fit_symmetrically_and_zero_uses_the_full_frame() {
    let margins = preferences::FrameMargins { size: 3 };
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(
        viewport_with_margins(area, margins),
        Rect::new(3, 3, 74, 18)
    );
    assert_eq!(
        viewport_with_margins(Rect::new(0, 0, 80, 13), margins),
        Rect::new(1, 1, 78, 11)
    );
    assert_eq!(
        viewport_with_margins(area, preferences::FrameMargins { size: 0 }),
        area
    );
}

#[test]
fn zero_tui_margins_remove_the_output_padding_too() {
    let mut app = test_app();
    app.output_pad = 1;
    assert_eq!(
        output_padding_with(&app, preferences::FrameMargins { size: 0 }),
        0
    );
    assert_eq!(
        output_padding_with(&app, preferences::FrameMargins { size: 1 }),
        1
    );
}
