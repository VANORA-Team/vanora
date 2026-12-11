//! The transcript search box and its matches.

use super::*;

#[test]
fn ctrl_shift_f_opens_a_search_that_owns_every_key() {
    let mut app = test_app();
    app.set_prompt("draft".to_owned());
    app.last_transcript_text =
        TranscriptText::from_rows(vec!["alpha".to_owned(), "beta".to_owned()]);
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    let opened = handle_key(
        &mut app,
        key(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        80,
    );
    assert!(matches!(opened, Action::None));
    let search = app.search.as_ref().expect("ctrl+shift+f opens the search");
    assert!(search.query.is_empty());
    assert!(search.matches.is_empty());
    assert_eq!(search.current, 0);

    handle_key(&mut app, key(KeyCode::Char('b'), KeyModifiers::NONE), 80);
    assert_eq!(app.prompt, "draft", "the query never types into the prompt");
    assert_eq!(app.search.as_ref().unwrap().query, "b");
    assert_eq!(match_rows(app.search.as_ref().unwrap()), [1]);
    assert!(
        !prompt_editor_active(&app),
        "the search takes the editor's keys"
    );

    handle_key(&mut app, key(KeyCode::Backspace, KeyModifiers::NONE), 80);
    assert_eq!(app.search.as_ref().unwrap().query, "");
    assert!(app.search.as_ref().unwrap().matches.is_empty());

    handle_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE), 80);
    assert!(app.search.is_none(), "Esc closes the search");
    assert_eq!(app.prompt, "draft", "the draft survives the search");
    assert!(prompt_editor_active(&app));
}

#[test]
fn the_search_opens_from_the_editor_and_its_panels_but_not_from_a_picker() {
    fn show_todos(app: &mut App) {
        app.show_todos = true;
    }
    fn show_info(app: &mut App) {
        app.show_info_page = true;
    }
    fn focus_tool_detail(app: &mut App) {
        app.tool_detail_focus = Some(0);
    }
    fn open_theme_picker(app: &mut App) {
        app.theme_picker = Some(ThemePicker::new(Vec::new(), 0));
    }
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    let search_key = || {
        key(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )
    };
    for prepare in [show_todos as fn(&mut App), show_info] {
        let mut app = test_app();
        prepare(&mut app);
        handle_key(&mut app, search_key(), 80);
        assert!(
            app.search.is_some(),
            "the transcript panels hand the search key to the search"
        );
    }
    for prepare in [focus_tool_detail as fn(&mut App), open_theme_picker] {
        let mut app = test_app();
        prepare(&mut app);
        handle_key(&mut app, search_key(), 80);
        assert!(
            app.search.is_none(),
            "a panel that owns the keys keeps them"
        );
    }
}

#[test]
fn the_search_matches_rows_ignoring_case_and_wraps_through_them() {
    let mut app = test_app();
    // Four rows in a three-row window put the last row above the window, so a match scrolls
    // the transcript to its middle.
    app.last_transcript_text = TranscriptText::from_rows(vec![
        "Alpha".to_owned(),
        "beta".to_owned(),
        "alphabet".to_owned(),
        "gamma".to_owned(),
    ]);
    app.document_rows = 4;
    app.transcript_rows = 3;
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    handle_key(
        &mut app,
        key(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        80,
    );
    for character in ['A', 'L', 'P'] {
        handle_key(
            &mut app,
            key(KeyCode::Char(character), KeyModifiers::SHIFT),
            80,
        );
    }

    let search = app.search.as_ref().unwrap();
    assert_eq!(search.query, "ALP");
    assert_eq!(
        match_rows(search),
        [0, 2],
        "matches keep document row order"
    );
    assert_eq!(search.current, 0);
    assert_eq!(
        app.scroll_from_bottom, 2,
        "the first match moves to the middle"
    );

    handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE), 80);
    assert_eq!(app.search.as_ref().unwrap().current, 1);
    assert_eq!(app.scroll_from_bottom, 0);

    handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE), 80);
    assert_eq!(app.search.as_ref().unwrap().current, 0, "next wraps");
    assert_eq!(app.scroll_from_bottom, 2);

    handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::SHIFT), 80);
    assert_eq!(
        app.search.as_ref().unwrap().current,
        1,
        "previous wraps backwards"
    );
    assert_eq!(app.scroll_from_bottom, 0);
}

#[test]
fn streaming_does_not_yank_a_scrolled_reader() {
    let mut app = test_app();
    app.scroll_from_bottom = 6;
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "token".to_owned(),
    });
    assert_eq!(
        app.scroll_from_bottom, 6,
        "a delta must not pull a reader who scrolled up back to the bottom"
    );

    app.scroll_from_bottom = 0;
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "token".to_owned(),
    });
    assert_eq!(
        app.scroll_from_bottom, 0,
        "a reader already at the bottom keeps following output"
    );
}

#[test]
fn the_search_counts_occurrences_on_one_row_and_walks_them() {
    init_test_theme();
    let mut app = test_app();
    app.last_transcript_text = TranscriptText::from_rows(vec!["aba".to_owned()]);
    app.transcript_rows = 2;
    open_search(&mut app);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        80,
    );

    let opened = search(&app);
    assert_eq!(opened.matches.len(), 2, "each occurrence is its own match");
    assert_eq!(
        opened.matches[0].segments,
        [SearchSegment {
            row: 0,
            start: 0,
            end: 1
        }]
    );
    assert_eq!(
        opened.matches[1].segments,
        [SearchSegment {
            row: 0,
            start: 2,
            end: 3
        }]
    );
    assert!(
        search_rows(opened, 80)[1].ends_with(" 1/2 │"),
        "the counter counts occurrences, not rows: {:?}",
        search_rows(opened, 80)
    );

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    let current = search(&app);
    assert_eq!(current.current, 1, "Enter walks to the second occurrence");
    assert!(
        search_rows(current, 80)[1].ends_with(" 2/2 │"),
        "the counter follows the current occurrence: {:?}",
        search_rows(current, 80)
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
        80,
    );
    assert_eq!(
        search(&app).current,
        0,
        "Shift+Enter walks back to the first occurrence"
    );
}

#[test]
fn the_search_matches_across_rows_with_collapsed_whitespace() {
    let lines = TranscriptText::from_rows(vec!["foo   bar".to_owned(), "baz qux".to_owned()]);

    let same_row = transcript_search_matches("foo bar", &lines);
    assert_eq!(same_row.len(), 1, "the collapsed space still matches");
    assert_eq!(
        same_row[0].segments,
        [
            SearchSegment {
                row: 0,
                start: 0,
                end: 3
            },
            SearchSegment {
                row: 0,
                start: 6,
                end: 9
            }
        ],
        "the run of spaces is skipped and the original columns are kept"
    );

    let across_rows = transcript_search_matches(" bar\nbaz ", &lines);
    assert_eq!(across_rows.len(), 1, "a query with a line break matches");
    assert_eq!(
        across_rows[0].segments,
        [
            SearchSegment {
                row: 0,
                start: 6,
                end: 9
            },
            SearchSegment {
                row: 1,
                start: 0,
                end: 3
            }
        ],
        "a match across the line break covers a segment on each row"
    );

    assert!(
        transcript_search_matches("", &lines).is_empty(),
        "an empty query matches nothing"
    );
    assert!(
        transcript_search_matches("   ", &lines).is_empty(),
        "a whitespace-only query normalises to an empty one"
    );
}

#[test]
fn the_search_box_fills_the_width_it_is_given_and_drops_what_does_not_fit() {
    init_test_theme();
    let searching = TranscriptSearch {
        editor: LineEditor::at("alpha beta gamma", 16),
        matches: vec![search_match_on_row(0), search_match_on_row(2)],
        current: 1,
        ..TranscriptSearch::new()
    };
    for width in [10usize, 40, 80] {
        for (row, line) in search_box_at(&searching, width).rows.iter().enumerate() {
            assert_eq!(
                text::line_width(line),
                width,
                "box row {row} fills exactly {width} columns"
            );
        }
    }
    let narrow = search_box_at(&searching, 40);
    let content = narrow.rows[1].to_string();
    assert!(
        content.contains(" alpha beta gamma▏") && content.ends_with(" 2/2 │"),
        "the query and the counter survive a box too narrow for the keys: {content:?}"
    );
    assert!(
        !narrow.rows[2].to_string().contains("Esc close"),
        "{:?}",
        narrow.rows
    );
    let wide = search_box_at(&searching, 80);
    assert!(
        wide.rows[2].to_string().contains("Esc close"),
        "{:?}",
        wide.rows
    );
}

#[test]
fn the_pointer_highlights_the_search_button_the_frame_painted() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("history", 7),
        matches: vec![search_match_on_row(0)],
        current: 0,
        ..TranscriptSearch::new()
    });
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let hits = drawn.search_buttons;
    let previous = hits.previous.expect("the box paints the previous button");
    let next = hits.next.expect("the box paints the next button");
    let selected = theme::bg("selectedBg")
        .bg
        .expect("the selectedBg token has a background");

    let idle = draw_frame_buffer(&app, &tabs, 80, 24);
    assert_ne!(
        idle[(previous.start, hits.row)].bg,
        selected,
        "a pointer off the box leaves the buttons plain"
    );

    app.pointer = Some((previous.start, hits.row));
    let hovered = draw_frame_buffer(&app, &tabs, 80, 24);
    assert_eq!(
        hovered[(previous.start, hits.row)].bg,
        selected,
        "the button under the pointer is painted on selectedBg"
    );
    assert_ne!(
        hovered[(next.start, hits.row)].bg,
        selected,
        "the button the pointer left keeps its own style"
    );

    app.pointer = Some((0, hits.row));
    let left = draw_frame_buffer(&app, &tabs, 80, 24);
    assert_ne!(
        left[(previous.start, hits.row)].bg,
        selected,
        "leaving the button restores it"
    );
}

#[test]
fn a_left_press_on_a_search_button_steps_the_matches() {
    let mut app = test_app();
    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("x", 1),
        matches: vec![
            search_match_on_row(0),
            search_match_on_row(2),
            search_match_on_row(4),
        ],
        current: 0,
        ..TranscriptSearch::new()
    });
    let hits = SearchButtonHits {
        row: 3,
        previous: Some(10..18),
        next: Some(21..30),
    };

    let on_next = mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 24);
    assert!(conversation::search_button_press(&mut app, &hits, on_next));
    assert_eq!(search(&app).current, 1, "the press steps to the next match");

    let on_previous = mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 12);
    assert!(conversation::search_button_press(
        &mut app,
        &hits,
        on_previous
    ));
    assert_eq!(
        search(&app).current,
        0,
        "the press wraps back to the previous match"
    );

    for beside in [
        // The rule between the two buttons, the rule beside them, and the box's query row.
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 20),
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 5),
        mouse_event(MouseEventKind::Down(MouseButton::Left), 2, 12),
    ] {
        assert!(
            !conversation::search_button_press(&mut app, &hits, beside),
            "{beside:?} is no button, so the press belongs to the transcript"
        );
    }
    assert_eq!(search(&app).current, 0);

    app.search = None;
    assert!(
        !conversation::search_button_press(&mut app, &hits, on_next),
        "a closed search leaves the press to whatever replaced the box"
    );
}

/// The search box at `width`, one row per line.
fn search_rows(search: &TranscriptSearch, width: usize) -> Vec<String> {
    search_box_at(search, width)
        .rows
        .iter()
        .map(|line| line.to_string())
        .collect()
}

/// The search box `search` at `width`, laid out with the default navigation keys and no button
/// under the pointer.
fn search_box_at(search: &TranscriptSearch, width: usize) -> widgets::status::SearchBox {
    widgets::status::search_box(search, width, &search_button_labels(None))
}

/// The labels the navigation buttons name, with `hovered` under the pointer.
fn search_button_labels(hovered: Option<SearchButton>) -> widgets::status::SearchButtons<'static> {
    widgets::status::SearchButtons {
        previous: "Shift+Enter",
        next: "Enter",
        hovered,
    }
}

/// The text a `line` paints over the display `columns` `span`.
fn line_columns(line: &Line<'_>, span: &std::ops::Range<usize>) -> String {
    let mut column = 0usize;
    let mut painted = String::new();
    for content in line.spans.iter().map(|span| span.content.as_ref()) {
        for character in content.chars() {
            if span.contains(&column) {
                painted.push(character);
            }
            column += display_width(&character.to_string());
        }
    }
    painted
}

#[test]
fn the_search_box_drops_the_button_labels_and_then_the_buttons_themselves() {
    init_test_theme();
    let searching = TranscriptSearch {
        editor: LineEditor::at("a", 1),
        matches: vec![search_match_on_row(0)],
        current: 0,
        ..TranscriptSearch::new()
    };
    let labelled = search_box_at(&searching, 80);
    assert!(labelled.previous.is_some() && labelled.next.is_some());

    let narrow = search_box_at(&searching, 24);
    let bottom = &narrow.rows[2];
    let previous = narrow
        .previous
        .expect("a narrow box still paints the arrows");
    let next = narrow.next.expect("a narrow box still paints the arrows");
    assert_eq!(line_columns(bottom, &previous), "↑", "the label is dropped");
    assert_eq!(line_columns(bottom, &next), "↓", "the label is dropped");
    assert_eq!(text::line_width(bottom), 24, "the rule still fills the box");

    let narrowest = search_box_at(&searching, 7);
    assert!(
        narrowest.previous.is_none() && narrowest.next.is_none(),
        "a box too narrow for the arrows carries the plain rule"
    );
    assert_eq!(narrowest.rows[2].to_string(), "└─────┘");
}

/// The text of the search box's reverse-video cursor span.
fn search_cursor_text(search: &TranscriptSearch, width: usize) -> String {
    search_box_at(search, width).rows[1]
        .spans
        .iter()
        .find(|span| span.style.add_modifier.contains(Modifier::REVERSED))
        .map(|span| span.content.to_string())
        .expect("the search box paints a reverse-video cursor")
}

/// The document row every search occurrence starts on.
fn match_rows(search: &TranscriptSearch) -> Vec<usize> {
    search
        .matches
        .iter()
        .map(|search_match| search_match.segments[0].row)
        .collect()
}

/// Opens the transcript search with its default key.
fn open_search(app: &mut App) {
    handle_key(
        app,
        KeyEvent::new(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        80,
    );
    assert!(app.search.is_some(), "the search key opens the search");
}

#[test]
fn a_bracketed_paste_lands_at_the_search_cursor() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    open_search(&mut app);
    for character in ['a', 'c'] {
        handle_key(
            &mut app,
            key(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);

    assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Search);
    assert!(!route_bracketed_paste(&mut app, "b\n"));
    let search = app.search.as_ref().expect("the search stays open");
    assert_eq!(search.query, "ab c", "the paste's newline becomes a space");
    assert_eq!(search.cursor, 3);
    assert!(app.prompt.is_empty(), "the paste never reaches the prompt");
}

#[test]
fn the_search_box_pans_a_long_query_so_the_cursor_stays_visible() {
    init_test_theme();
    let query = "0123456789abcdefghijklmnopqrst".to_owned();
    let search = |cursor: usize| TranscriptSearch {
        editor: LineEditor::at(query.clone(), cursor),
        matches: vec![search_match_on_row(0)],
        current: 0,
        ..TranscriptSearch::new()
    };

    let end = search(query.chars().count());
    let rows = search_rows(&end, 30);
    assert_eq!(text::line_width(&search_box_at(&end, 30).rows[1]), 30);
    assert!(
        !rows[1].contains('0'),
        "the head of the query scrolls out: {:?}",
        rows[1]
    );
    assert!(
        rows[1].contains("9abcdefghijklmnopqrst"),
        "the window ends at the cursor: {:?}",
        rows[1]
    );

    let middle = search(10);
    assert_eq!(search_cursor_text(&middle, 30), "a");
    let rows = search_rows(&middle, 30);
    assert!(
        rows[1].starts_with("\u{2502} 0123456789"),
        "the window keeps the text before the cursor: {:?}",
        rows[1]
    );
    assert!(
        rows[1].contains("bcdefghijkl"),
        "the window fills the columns after the cursor: {:?}",
        rows[1]
    );
}

#[test]
fn the_open_search_highlights_only_the_matched_columns_and_the_current_one_stronger() {
    init_test_theme();
    let mut app = test_app();
    app.last_transcript_text = TranscriptText::from_rows(vec![
        "alpha".to_owned(),
        "beta".to_owned(),
        "alphabet".to_owned(),
    ]);
    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("alp", 3),
        matches: vec![search_match(0, 0, 3), search_match(2, 0, 3)],
        current: 1,
        ..TranscriptSearch::new()
    });
    let (buffer, hits) = draw_transcript_window_with(
        &app,
        &text::raw_rows("alpha\nbeta\nalphabet"),
        20,
        6,
        6,
        1,
        false,
        ImageProtocol::Off,
    );

    assert_eq!(
        hits.transcript_text
            .expect("an open search reports the document text")
            .rows(),
        ["alpha", "beta", "alphabet"]
    );
    let match_bg = crate::tui::selection::SEARCH_MATCH_BG;
    assert_eq!(
        buffer[(1, 0)].bg,
        match_bg,
        "the first matched column is on yellow"
    );
    assert_eq!(
        buffer[(3, 0)].bg,
        match_bg,
        "the last matched column is on yellow"
    );
    assert_eq!(
        buffer[(1, 0)].fg,
        crate::tui::selection::SEARCH_MATCH_TEXT,
        "a match's text is dark enough to read on yellow"
    );
    assert!(
        !buffer[(1, 0)].modifier.contains(Modifier::BOLD),
        "a match other than the current one is not bold"
    );
    assert_ne!(
        buffer[(4, 0)].bg,
        match_bg,
        "a column past the match keeps its own style"
    );
    assert_ne!(
        buffer[(0, 0)].bg,
        match_bg,
        "the row's left pad is not part of the match"
    );
    assert_eq!(
        buffer[(1, 2)].bg,
        crate::tui::selection::SEARCH_CURRENT_BG,
        "the current match is on orange"
    );
    assert!(
        buffer[(1, 2)].modifier.contains(Modifier::BOLD)
            && !buffer[(1, 2)].modifier.contains(Modifier::REVERSED),
        "the current match is bold, and keeps its colours the right way round"
    );
    assert_ne!(
        buffer[(1, 1)].bg,
        match_bg,
        "an unmatched row keeps its own style"
    );

    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("zzz", 3),
        matches: Vec::new(),
        current: 0,
        ..TranscriptSearch::new()
    });
    let (plain, _) = draw_transcript_window_with(
        &app,
        &text::raw_rows("alpha\nbeta\nalphabet"),
        20,
        6,
        6,
        1,
        false,
        ImageProtocol::Off,
    );
    assert_ne!(
        plain[(1, 0)].bg,
        match_bg,
        "a search without matches highlights nothing"
    );
}

#[test]
fn match_highlights_never_show_through_the_search_box() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    // Every row is matched from edge to edge, so the rows the box floats over are highlighted
    // under every one of its cells.
    let mut app = test_app();
    app.state = RunState::Editing;
    app.transcript
        .push_str(&format!("{}\n", "needle ".repeat(11)).repeat(40));
    open_search(&mut app);
    for character in "needle".chars() {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    settle_frames(&mut app, &tabs, 0, 80, 24);
    assert!(
        search(&app).matches.len() > 100,
        "the document is full of matches"
    );
    // The last match keeps the window on the needle rows, below the document's opening.
    let last = search(&app).matches.len() - 1;
    crate::tui::input::select_transcript_search_match(&mut app, last);
    settle_frames(&mut app, &tabs, 0, 80, 24);

    let buffer = draw_frame_buffer(&app, &tabs, 80, 24);
    let (column, box_width) = crate::tui::search_box_area(80);
    let box_rows =
        1..=widgets::status::search_box(search(&app), box_width, &search_button_labels(None))
            .rows
            .len();
    let highlights = [
        crate::tui::selection::SEARCH_MATCH_BG,
        crate::tui::selection::SEARCH_CURRENT_BG,
    ];
    let left_of_box = (0..column)
        .flat_map(|x| box_rows.clone().map(move |y| (x as u16, y as u16)))
        .filter(|cell| highlights.contains(&buffer[*cell].bg))
        .count();
    assert!(
        left_of_box > 0,
        "the matches beside the box stay highlighted"
    );
    for y in box_rows {
        for x in column..column + box_width {
            let cell = &buffer[(x as u16, y as u16)];
            assert!(
                !highlights.contains(&cell.bg),
                "the box cell at ({x}, {y}) {:?} shows a highlight through it",
                cell.symbol()
            );
        }
    }
}
