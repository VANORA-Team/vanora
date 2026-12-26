//! Sessions opened from the history search: the tab a picked match opens, the conversation search
//! landing on the match, Esc back to the search, and clicks on a highlighted match.

use super::*;

/// A saved session in `directory`, one entry per text, the user's and the agent's in turn.
fn saved_session(directory: &Path, texts: &[&str]) -> (SessionStore, SessionId, Vec<EntryId>) {
    let store = SessionStore::project(directory);
    let id = store
        .create(vanora_core::runtime::SessionMetadata::new(
            json!({"cwd": directory}),
        ))
        .unwrap()
        .id;
    let entries = texts
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let data = if index % 2 == 0 {
                json!({"type": "user", "payload": text})
            } else {
                json!({"type": "assistant", "payload": {"text": text}})
            };
            store.append(id, "message", data).unwrap().id
        })
        .collect();
    (store, id, entries)
}

fn screen_rows(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
    (0..buffer.area.height)
        .map(|row| row_symbols(buffer, row))
        .collect()
}

#[test]
fn a_picked_match_opens_its_session_at_that_match() {
    init_test_theme();
    let directory = tempfile::tempdir().unwrap();
    // The picked match sits between two others, far from either end of a long session.
    let mut texts = vec!["the gap opens here"];
    texts.extend(["filler line"; 30]);
    texts.push("the **second** gap");
    texts.extend(["filler line"; 30]);
    texts.push("a third gap at the end");
    let (store, session_id, entries) = saved_session(directory.path(), &texts);
    let snapshot = store.load(session_id).unwrap();

    // The tab is built the way a resumed session's is: its history merged in, with the picked
    // entry's place carried through the merge.
    let (history, anchor_at) =
        transcript_from_entries(snapshot.active_branch().unwrap(), Some(entries[31]));
    let mut app = test_app();
    app.state = RunState::Editing;
    app.pending_search_anchor = app.transcript.prepend_history_at(history, anchor_at);
    assert!(app.pending_search_anchor.is_some());
    input::open_transcript_search(&mut app, "gap");
    let tabs = vec![test_tab(1)];
    settle_frames(&mut app, &tabs, 0, 70, 16);

    let search = app.search.as_ref().expect("the search is open");
    assert_eq!(search.query, "gap");
    assert_eq!(search.matches.len(), 3);
    assert_eq!(search.current, 1, "the search is on the picked match");
    assert!(app.pending_search_anchor.is_none());
    assert!(
        app.scroll_from_bottom > 0,
        "the window left the end for the match"
    );

    let buffer = draw_frame_buffer(&app, &tabs, 70, 16);
    let rows = screen_rows(&buffer);
    let row = rows
        .iter()
        .position(|row| row.contains("the second gap"))
        .unwrap_or_else(|| panic!("the picked match is on screen: {rows:?}"));
    assert!(
        !rows[row].contains("**"),
        "the reply's markdown is rendered"
    );
    let column = rows[row].find("gap").unwrap();
    let column = u16::try_from(rows[row][..column].chars().count()).unwrap();
    assert_eq!(
        buffer[(column, u16::try_from(row).unwrap())].bg,
        crate::selection::SEARCH_CURRENT_BG,
        "the current match is painted orange"
    );
}

#[test]
fn a_pick_opens_the_search_in_the_tab_that_shows_its_session() {
    let session = SessionId::new();
    let pick = history_search::HistoryPick {
        session_id: session,
        entry_id: EntryId::new(),
        query: "footer gap".to_owned(),
    };
    let mut tabs = vec![test_tab(1), test_tab(2)];
    tabs[1].remote_session_id = Some(session.to_string());

    // A tab opened for the pick goes back to the search's tab.
    tabs[0].app.search_open = Some(pick.clone());
    open_search_pick(&mut tabs, 1, 1, true);
    assert!(tabs[0].app.search_open.is_none());
    assert_eq!(
        tabs[1]
            .app
            .search
            .as_ref()
            .map(|search| search.query.as_str()),
        Some("footer gap")
    );
    assert_eq!(tabs[1].app.return_to_search, Some(1));

    // A tab that already showed the session stays the reader's own.
    tabs[1].app.search = None;
    tabs[1].app.return_to_search = None;
    tabs[0].app.search_open = Some(pick.clone());
    open_search_pick(&mut tabs, 1, 1, false);
    assert!(tabs[1].app.search.is_some());
    assert_eq!(tabs[1].app.return_to_search, None);

    // A tab showing another session is left alone.
    tabs[1].remote_session_id = Some(SessionId::new().to_string());
    tabs[1].app.search = None;
    tabs[0].app.search_open = Some(pick);
    open_search_pick(&mut tabs, 1, 1, true);
    assert!(tabs[1].app.search.is_none());
}

#[test]
fn the_search_tab_does_not_stand_for_the_session_it_searches() {
    let session = SessionId::new();
    let mut tabs = vec![test_tab(1), test_tab(2)];
    tabs[0].remote_session_id = Some(session.to_string());
    tabs[0].app.remote_access = Some(RemoteAccess::Owner);
    let mut search = Tab::new_history_search(&tabs[0], 3);
    search.app.history_search = Some(history_search::Browser::preview(
        "~/codes/vanora",
        "gap",
        Vec::new(),
    ));
    tabs.push(search);

    assert!(tabs[0].is_remote_session(None, &session.to_string()));
    assert!(
        !tabs[2].is_remote_session(None, &session.to_string()),
        "the search tab borrows the session scope without becoming that session"
    );

    tabs[2].app.search_open = Some(history_search::HistoryPick {
        session_id: session,
        entry_id: EntryId::new(),
        query: String::new(),
    });
    open_search_pick(&mut tabs, 3, 0, false);
    assert!(tabs[0].app.search.is_none());
    assert!(tabs[2].app.search_open.is_none());
}

#[test]
fn a_pick_without_a_query_resumes_without_opening_conversation_search() {
    let session = SessionId::new();
    let pick = history_search::HistoryPick {
        session_id: session,
        entry_id: EntryId::new(),
        query: String::new(),
    };
    let mut tabs = vec![test_tab(1), test_tab(2)];
    tabs[1].remote_session_id = Some(session.to_string());

    tabs[0].app.search_open = Some(pick);
    open_search_pick(&mut tabs, 1, 1, true);
    assert!(tabs[1].app.search.is_none());
    assert_eq!(
        tabs[1].app.return_to_search,
        Some(1),
        "Esc at the root still returns to the search"
    );
}

#[test]
fn esc_at_the_root_of_a_picked_session_tab_returns_to_the_search() {
    init_test_theme();
    let esc = || KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let mut app = test_app();
    app.state = RunState::Editing;
    app.return_to_search = Some(1);
    input::open_transcript_search(&mut app, "gap");

    // The search box is above the root view, so the first Esc closes it.
    assert!(matches!(handle_key(&mut app, esc(), 80), Action::None));
    assert!(app.search.is_none());
    assert!(matches!(
        handle_key(&mut app, esc(), 80),
        Action::ReturnToSearch
    ));

    // A draft is not thrown away, and a run is interrupted, not left.
    app.set_prompt("keep this".to_owned());
    assert!(!matches!(
        handle_key(&mut app, esc(), 80),
        Action::ReturnToSearch
    ));
    app.set_prompt(String::new());
    app.state = RunState::Running;
    assert!(!matches!(
        handle_key(&mut app, esc(), 80),
        Action::ReturnToSearch
    ));

    // A tab the search did not open keeps Esc's usual meaning.
    let mut other = test_app();
    other.state = RunState::Editing;
    assert!(matches!(handle_key(&mut other, esc(), 80), Action::None));
}

#[test]
fn the_tab_keys_leave_the_search_tab_for_the_session_tab() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.history_search = Some(history_search::Browser::preview(
        "~/codes/vanora",
        "gap",
        Vec::new(),
    ));
    // The frame loop hands these keys past the page to the tab handling, which switches tabs.
    let next = KeyEvent::new(
        KeyCode::PageDown,
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    let previous = KeyEvent::new(KeyCode::PageUp, KeyModifiers::CONTROL | KeyModifiers::SHIFT);
    assert!(matches!(handle_key(&mut app, next, 80), Action::NextTab));
    assert!(matches!(
        handle_key(&mut app, previous, 80),
        Action::PreviousTab
    ));
    assert!(
        app.history_search.is_some(),
        "the page stays open behind them"
    );
}

/// A window painted from screen row 1 with a one-column margin over `rows`, the search open on
/// `matches` with the first one current.
fn searched_window(rows: &[&str], matches: Vec<TranscriptSearchMatch>) -> (App, DrawnRows) {
    let mut app = test_app();
    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("alp", 3),
        matches,
        current: 0,
        ..TranscriptSearch::new()
    });
    app.scroll_from_bottom = 7;
    let drawn = DrawnRows {
        transcript: TranscriptRows {
            first_row: 1,
            first_line: 0,
            left_pad: 1,
            width: 30,
            rows: rows.iter().map(|row| format!(" {row}")).collect(),
            ..TranscriptRows::default()
        },
        ..DrawnRows::default()
    };
    (app, drawn)
}

fn mouse(kind: MouseEventKind, row: u16, column: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

/// A press and its release at `row` × `column`, through the conversation's own mouse handling, a
/// click of its own rather than the next of a double click.
fn click(app: &mut App, drawn: &DrawnRows, row: u16, column: u16) {
    let now = Instant::now();
    app.transcript_last_click = None;
    conversation::clear_gestures(app);
    conversation::press(
        app,
        drawn,
        mouse(MouseEventKind::Down(MouseButton::Left), row, column),
        now,
    );
    conversation::release(app, drawn, now);
}

#[test]
fn a_click_inside_a_highlighted_match_makes_it_current_where_it_is() {
    let (mut app, drawn) = searched_window(
        &["alpha", "beta", "alpha alp"],
        vec![
            search_match(0, 0, 3),
            search_match(2, 0, 3),
            search_match(2, 6, 9),
        ],
    );
    let current = |app: &App| app.search.as_ref().unwrap().current;
    // The third match: document row 2, columns 6..9, painted on screen row 3 after the margin.
    click(&mut app, &drawn, 3, 8);
    assert_eq!(current(&app), 2);
    assert_eq!(app.scroll_from_bottom, 7, "the window stays where it is");
    assert!(app.transcript_selection.is_none());

    // A click beside a match, or in the margin a selection would clamp onto it, picks nothing.
    click(&mut app, &drawn, 3, 5);
    assert_eq!(current(&app), 2);
    click(&mut app, &drawn, 1, 0);
    assert_eq!(current(&app), 2);
    click(&mut app, &drawn, 1, 1);
    assert_eq!(current(&app), 0);
}

#[test]
fn a_drag_from_a_match_selects_text_instead() {
    let (mut app, drawn) = searched_window(
        &["alpha", "beta", "alpha alp"],
        vec![search_match(0, 0, 3), search_match(2, 0, 3)],
    );
    app.copy_on_select = true;
    let now = Instant::now();
    conversation::clear_gestures(&mut app);
    conversation::press(
        &mut app,
        &drawn,
        mouse(MouseEventKind::Down(MouseButton::Left), 3, 1),
        now,
    );
    conversation::drag(
        &mut app,
        &drawn,
        mouse(MouseEventKind::Drag(MouseButton::Left), 3, 5),
        now,
    );
    let copied = conversation::release(&mut app, &drawn, now);
    assert_eq!(
        app.search.as_ref().unwrap().current,
        0,
        "the drag picked no match"
    );
    assert_eq!(copied.map(|(text, _)| text).as_deref(), Some("alpha"));
    assert!(
        app.transcript_selection
            .is_some_and(|selection| selection.dragged)
    );
}
