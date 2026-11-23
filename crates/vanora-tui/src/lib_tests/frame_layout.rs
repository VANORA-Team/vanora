//! Frame layout: the document opening, jump-to-latest, flashes, picker docking, footer and
//! input rows, scrollbar drawing, and scroll following.

use super::*;

#[test]
fn quiet_startup_hides_the_header_rows() {
    init_test_theme();
    let mut app = test_app();
    assert_eq!(widgets::header::header(&app).len(), 7);
    app.quiet_startup = true;
    assert!(widgets::header::header(&app).is_empty());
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
            image_protocol: ImageProtocol::Off,
            selectable: true,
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    let label = " ↓ Jump to latest message · Ctrl+End ";
    let label_width = display_width(label);
    let output_width = transcript_output_width(80, app.output_pad, app.scrollbar_mode);

    assert_eq!(
        usize::from(hit.row),
        drawn.painted_rows,
        "the label sits on the transcript's last row"
    );
    assert_eq!(usize::from(hit.width), label_width);
    assert_eq!(
        usize::from(hit.column),
        app.output_pad + (output_width - label_width) / 2,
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    let bar_column = 29usize;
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    let plain = frame_rows(&draw_frame_buffer(&app, &tabs, 80, 24), 80, 24);

    app.handle_worker_event(UiEvent::ClipboardCopyFinished {
        text: "draft".to_owned(),
        truncated: false,
        system_error: None,
        source: ClipboardCopySource::TranscriptSelection,
    });
    assert_eq!(
        app.flash.as_ref().expect("the copy flashes").message,
        "Copied!"
    );

    let buffer = draw_frame_buffer(&app, &tabs, 80, 24);
    let rows = frame_rows(&buffer, 80, 24);
    let label = " Copied! ";
    let column = 80 - display_width(label);
    assert!(
        !rows[0].contains("Copied!"),
        "the pinned tab strip keeps row 0"
    );
    assert!(
        rows[1].ends_with(label),
        "the flash takes row 1: {:?}",
        rows[1]
    );
    assert_eq!(
        plain[1].chars().take(column).collect::<String>(),
        rows[1].chars().take(column).collect::<String>(),
        "the cells left of the flash keep the document they painted"
    );
    assert!(
        buffer[(column as u16, 1)]
            .modifier
            .contains(Modifier::REVERSED),
        "the flash is reverse video"
    );
}

#[test]
fn a_failed_copy_flashes_copy_failed_and_the_flash_expires() {
    let mut app = test_app();
    app.report_clipboard_copy("Could not copy the selection".to_owned(), false);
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
fn the_copy_flash_stays_on_top_of_an_open_overlay() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.show_todos = true;
    app.set_flash(CLIPBOARD_COPIED_FLASH, CLIPBOARD_FLASH_DURATION);

    let rows = frame_rows(&draw_frame_buffer(&app, &tabs, 80, 24), 80, 24);
    assert!(
        rows[1].ends_with(" Copied! "),
        "the flash is the last layer over the TODO panel: {:?}",
        rows[1]
    );
}

fn model_picker_state(count: usize) -> ModelPicker {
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

/// The rows the editor box draws, in row order: its top border, its input rows and its bottom
/// border.
fn editor_box_rows(rows: &[String]) -> (usize, usize) {
    let rule = "─".repeat(80);
    let bottom = rows
        .iter()
        .rposition(|row| row.trim_end() == rule)
        .expect("the editor draws a rule for its bottom border");
    let top = rows[..bottom]
        .iter()
        .rposition(|row| row.trim_end() == rule)
        .expect("the editor draws a rule for its top border");
    (top, bottom)
}

#[test]
fn the_open_search_floats_in_the_top_right_without_moving_the_dock() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    // 40% of 80 columns is under the 32-column floor, and the box sits one column in from the
    // right edge: columns 47..=78 of rows 1..=3.
    assert_eq!(
        open_rows[1].chars().nth(47),
        Some('┌'),
        "{:?}",
        open_rows[1]
    );
    assert_eq!(
        open_rows[1].chars().nth(78),
        Some('┐'),
        "{:?}",
        open_rows[1]
    );
    assert_eq!(
        open_rows[2].chars().nth(47),
        Some('│'),
        "{:?}",
        open_rows[2]
    );
    assert!(
        open_rows[2].contains("alpha") && open_rows[2].contains("1/1"),
        "the box carries the query and the counter: {:?}",
        open_rows[2]
    );
    assert_eq!(
        open_rows[3].chars().nth(47),
        Some('└'),
        "{:?}",
        open_rows[3]
    );
    for row in 1..=3 {
        assert_eq!(
            open_rows[row].chars().take(47).collect::<String>(),
            closed_rows[row].chars().take(47).collect::<String>(),
            "the document beside the box keeps row {row}"
        );
    }
    assert!(
        !closed_rows.iter().any(|row| row.contains('┌')),
        "no box while the search is closed"
    );
    assert_eq!(
        open_rows[4..],
        closed_rows[4..],
        "neither the editor nor the footer moves for the box"
    );
}

#[test]
fn the_composer_has_one_fixed_blank_row_above_it() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let (editor_top, _) = editor_box_rows(&rows);

    assert_eq!(
        drawn.painted_rows + 2,
        editor_top,
        "one dock row sits between the transcript and the editor's top border"
    );
    assert!(rows[editor_top - 1].trim().is_empty());
    assert!(
        !rows[1..editor_top]
            .iter()
            .any(|row| row.trim_end() == "─".repeat(80)),
        "no constant rule sits between the transcript and the editor: {rows:?}"
    );
}

/// Asserts one picker case opens inside the dock and keeps its rows while the history scrolls.
fn assert_picker_is_docked(tabs: &[Tab], label: &str, marker: &str, open: fn(&mut App)) {
    let mut app = scrollable_app();
    let (closed_rows, closed) = draw_rows(&app, tabs, 80, 24);

    open(&mut app);
    assert!(
        app.transcript_overlay_blocks_selection(),
        "{label}: the docked panel keeps the transcript unselectable"
    );
    let (rows, drawn) = draw_rows(&app, tabs, 80, 24);
    let dock_rows = closed.painted_rows + 1 - drawn.painted_rows;
    let dock_start = drawn.painted_rows + 1;
    assert!(
        dock_rows > 1,
        "{label}: the picker rows come out of the transcript window: {dock_rows}"
    );
    let border = rows[dock_start].trim();
    assert_eq!(
        border.chars().count(),
        78,
        "{label}: the picker opens on a content-width top border: {rows:?}"
    );
    assert!(
        border.chars().all(|ch| ch == '─'),
        "{label}: the first dock row is the top border: {rows:?}"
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
    let (scrolled_rows, scrolled) = draw_rows(&app, tabs, 80, 24);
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
        scrolled_rows[1 + scrolled_by],
        rows[1],
        "{label}: the history scrolled under the fixed panel"
    );

    app.scroll_from_bottom = 0;
    app.model_picker = None;
    app.session_picker = None;
    app.settings_picker = None;
    let (restored_rows, restored) = draw_rows(&app, tabs, 80, 24);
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
fn a_tall_picker_clips_to_the_rows_above_the_editor() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(10));
    let footer = widgets::footer::footer_lines(&app, &tabs, 0, 80);
    let (pwd, stats) = (footer[0].to_string(), footer[1].to_string());
    let rule = "─".repeat(80);

    // 24 rows hold the whole picker: the top border, the header, the scope warning, the filter,
    // ten items, the model name row, the hint row and the bottom border; the dock clips the
    // trailing blank row.
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let (editor_top, _) = editor_box_rows(&rows);
    assert_eq!(picker_row(&rows, "Select model"), drawn.painted_rows + 2);
    assert_eq!(
        editor_top - (drawn.painted_rows + 1),
        17,
        "the whole picker takes its content rows and both borders: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("type filter")),
        "the picker keeps its hint row: {rows:?}"
    );

    // 12 rows hold five dock rows: the top border, the title, the scope warning, the filter and
    // the first item, clipped from the bottom above the editor.
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 12);
    assert_eq!(drawn.painted_rows, 1, "the history keeps one row");
    assert_eq!(picker_row(&rows, "Select model"), 3);
    assert_eq!(
        editor_box_rows(&rows).0,
        7,
        "the editor's top border: {rows:?}"
    );
    assert_eq!(rows[7].trim_end(), rule);
    assert!(
        !rows.iter().any(|row| row.contains("type filter")),
        "the clipped rows never reach the hint or the footer: {rows:?}"
    );
    assert_eq!(rows[10].trim_end(), pwd.trim_end());
    assert_eq!(rows[11].trim_end(), stats.trim_end());

    // 8 rows hold the top border alone.
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 8);
    assert_eq!(drawn.painted_rows, 1);
    assert_eq!(
        rows[2].trim(),
        "─".repeat(78),
        "the top border is the only picker row: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("Select model")),
        "only the top border fits: {rows:?}"
    );
    assert_eq!(rows[6].trim_end(), pwd.trim_end());
    assert_eq!(rows[7].trim_end(), stats.trim_end());
}

#[test]
fn a_picker_yields_the_dock_when_no_row_is_left_above_the_editor() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(10));

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 6);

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
fn the_wheel_over_a_picker_moves_its_selection_and_not_the_transcript() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
            Some(Action::SelectModel(value)) if value == "test-provider/model-2"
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let alpha = SessionId::new();
    let mut picker = session_picker_with(vec![session_item(alpha, "alpha notes", None)], None);
    // The delete confirmation's Enter deletes the session, so the press keeps away from it.
    picker.pending_delete = Some(alpha);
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
            .pending_delete,
        Some(alpha)
    );
}

#[test]
fn the_picker_hits_record_what_a_second_press_does() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
    app.theme_picker = Some(ThemePicker {
        items: vec![theme::active_setting()],
        selected: 0,
    });
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Select,
        "a theme row saves its theme"
    );
}

#[test]
fn the_picker_hits_follow_the_rows_the_frame_paints() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
fn the_footer_keeps_two_rows_until_the_terminal_has_room_for_one() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    let footer = widgets::footer::footer_lines(&app, &tabs, 0, 80);
    let pwd = footer[0].to_string();
    let stats = footer[1].to_string();

    for height in [24u16, 12, 8, 6] {
        let (rows, _) = draw_rows(&app, &tabs, 80, height);
        let last = usize::from(height) - 1;
        assert_eq!(
            rows[last - 1].trim_end(),
            pwd.trim_end(),
            "a {height}-row terminal keeps the pwd row above the last row"
        );
        assert_eq!(
            rows[last].trim_end(),
            stats.trim_end(),
            "a {height}-row terminal keeps the stats row on the last row"
        );
    }

    let (rows, _) = draw_rows(&app, &tabs, 80, 5);
    assert_eq!(
        rows[4].trim_end(),
        pwd.trim_end(),
        "a five-row terminal keeps the pwd row and drops the stats row: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains(&stats)),
        "the stats row is the one the footer shrinks away: {rows:?}"
    );

    let (rows, _) = draw_rows(&app, &tabs, 80, 4);
    assert!(
        !rows.iter().any(|row| row.contains(&pwd)),
        "under five rows the footer is gone: {rows:?}"
    );
}

#[test]
fn the_input_keeps_five_rows_and_grows_to_thirty_percent_of_the_terminal() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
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

    for (height, expected) in [(24u16, 7usize), (12, 5)] {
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
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    let (closed_rows, _) = draw_rows(&app, &tabs, 80, 24);
    let (_, closed_bottom) = editor_box_rows(&closed_rows);

    let mut menu = crate::PromptAutocompleteMenu {
        items: Vec::new(),
        selected: 0,
    };
    for index in 0..3 {
        menu.items.push(crate::PromptAutocompleteItem {
            value: format!("value-{index}"),
            label: format!("label-{index}"),
            description: format!("description {index}"),
            is_directory: false,
        });
    }
    app.prompt_autocomplete_menu = Some(menu);
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let (top, bottom) = editor_box_rows(&rows);

    // The menu reserves its tallest size while open, so the box offset follows the
    // reservation rather than the number of candidates.
    let reserved = app.autocomplete_max_visible.max(1) + 1;
    assert_eq!(
        bottom + reserved,
        closed_bottom,
        "the box moves up by the rows the menu reserves"
    );
    assert_eq!(
        drawn.painted_rows + 2,
        top,
        "the blank dock row stays above the box"
    );
    // Shrinking the list must not move the box: that resize is what made the dock flicker.
    app.prompt_autocomplete_menu
        .as_mut()
        .expect("menu open")
        .items
        .truncate(1);
    let (one_row, _) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(
        editor_box_rows(&one_row).1,
        bottom,
        "one candidate reserves the same rows as three"
    );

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
    let tabs = vec![crate::widgets::equivalence::test_tab(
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
