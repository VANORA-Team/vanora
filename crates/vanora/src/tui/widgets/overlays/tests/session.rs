use super::super::session::session_picker;
use super::fixtures::{app_with, row_text, session_items, session_picker_state};
use crate::tui::widgets::{init_test_theme, text};
use crate::tui::{
    LineEditor, SessionId, SessionPickerItem, SessionPickerMode, SessionScope, SessionSort,
    display_width, theme, unix_now_ms,
};
use ratatui::style::Modifier;
use std::path::PathBuf;

#[test]
fn session_picker_query_and_scope_filter_the_rows() {
    init_test_theme();
    let mut items = session_items(3);
    items[0].cwd = Some(PathBuf::from("/work/other"));
    for item in items.iter_mut().skip(1) {
        item.cwd = Some(PathBuf::from("/work/project"));
    }
    let mut picker = session_picker_state(items, 0, None);
    picker.query = LineEditor::at_end("SESSION 2");
    picker.refilter();
    picker.scope = SessionScope::Current;
    picker.refilter();
    picker.current_dir = Some(PathBuf::from("/work/project"));
    picker.refilter();
    let app = app_with(|app| app.session_picker = Some(picker));

    let rows = session_picker(&app, 80);
    let body = rows.iter().map(row_text).collect::<Vec<_>>();
    assert!(
        body[5].starts_with("› session 2"),
        "the filtered match is the selected row: {:?}",
        body[5]
    );
    assert!(
        !body
            .iter()
            .any(|row| row.contains("session 0") || row.contains("session 1")),
        "the scope and query hide the other sessions: {body:?}"
    );
}

#[test]
fn session_picker_header_keeps_the_title_on_the_left_and_the_status_on_the_right() {
    init_test_theme();
    let mut picker = session_picker_state(session_items(1), 0, None);
    picker.scope = SessionScope::Current;
    picker.refilter();
    let app = app_with(|app| app.session_picker = Some(picker));

    let rows = session_picker(&app, 100);
    let title = "Resume Session (Current Folder)";
    let status = "◉ Current Folder | ○ All  Name: All  Sort: Threaded";
    let header = row_text(&rows[1]);
    assert_eq!(
        header,
        format!(
            "{title}{}{status}",
            " ".repeat(100 - display_width(title) - display_width(status))
        ),
        "the title opens the row and the status fills its right edge"
    );
    assert_eq!(
        text::line_width(&rows[1]),
        100,
        "the status ends at the terminal's right edge"
    );
    assert_eq!(rows[1].spans[0].content.as_ref(), title);
    assert!(
        rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD),
        "pi bolds the title"
    );
    assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
    assert!(
        header.ends_with("Name: All  Sort: Threaded"),
        "the header names the name filter and the sort: {header:?}"
    );
}

#[test]
fn session_picker_header_names_the_active_scope_name_filter_and_sort() {
    init_test_theme();
    let mut picker = session_picker_state(session_items(1), 0, None);
    picker.sort = SessionSort::Name;
    picker.refilter();
    picker.named_only = true;
    picker.refilter();
    let app = app_with(|app| app.session_picker = Some(picker));
    let header = row_text(&session_picker(&app, 120)[1]);
    assert!(
        header.starts_with("Resume Session (All)")
            && header.ends_with("○ Current Folder | ◉ All  Name: Named  Sort: Name"),
        "the scope title and the status follow the picker's state: {header:?}"
    );
}

#[test]
fn session_picker_hint_rows_name_the_keymap_keys() {
    init_test_theme();
    let picker = session_picker_state(session_items(1), 0, None);
    let app = app_with(|app| app.session_picker = Some(picker));

    let rows = session_picker(&app, 100);
    assert_eq!(
        row_text(&rows[2]),
        "↑↓ select · tab scope · ctrl+n named · ctrl+p path · ctrl+s sort · ctrl+d delete",
        "the first hint row walks and filters the list"
    );
    assert_eq!(
        row_text(&rows[3]),
        "enter open · ctrl+r rename · esc cancel",
        "the second hint row carries the actions"
    );
    assert_eq!(rows[3].spans[0].style.fg, theme::fg("dim").fg);
}

/// Two picker items: the open session with a file and an age of a minute, and an older
/// session without a display name or a file.
fn aged_session_items(current: SessionId) -> Vec<SessionPickerItem> {
    let now_ms = unix_now_ms();
    vec![
        SessionPickerItem {
            id: current,
            name: "current session".to_owned(),
            display_name: Some("current session".to_owned()),
            entries: 5,
            cwd: None,
            last_message_at_ms: Some(now_ms - 90_000),
            path: Some(PathBuf::from("/work/.vanora/sessions/current.jsonl")),
            parent_session: None,
        },
        SessionPickerItem {
            id: SessionId::new(),
            name: "older session".to_owned(),
            display_name: None,
            entries: 2,
            cwd: None,
            last_message_at_ms: Some(now_ms - 30 * 60_000),
            path: None,
            parent_session: None,
        },
    ]
}

#[test]
fn session_picker_rows_put_the_cursor_first_and_the_stats_last() {
    init_test_theme();
    let current = SessionId::new();
    let mut picker = session_picker_state(aged_session_items(current), 0, None);
    picker.current_session = Some(current);
    let app = app_with(|app| app.session_picker = Some(picker));

    let rows = session_picker(&app, 80);
    let selected = row_text(&rows[5]);
    assert_eq!(
        selected,
        format!("› current session{}5 1m", " ".repeat(80 - 2 - 15 - 4)),
        "the selected row opens with the cursor and ends with its stats"
    );
    let other = row_text(&rows[6]);
    assert_eq!(
        other,
        format!("  older session{}2 30m", " ".repeat(80 - 2 - 13 - 5)),
        "an unselected row keeps the two-column cursor gap"
    );
    assert_eq!(
        rows[6].spans.len(),
        4,
        "the unselected row paints the cursor gap, the name, the spacing, and the stats"
    );
    assert!(
        !other.contains('›'),
        "the open-session marker is a colour, not a character: {other:?}"
    );
}

#[test]
fn session_picker_rows_colour_the_name_by_its_state() {
    init_test_theme();
    let current = SessionId::new();
    let mut items = aged_session_items(current);
    items.push(SessionPickerItem {
        id: SessionId::new(),
        name: "named session".to_owned(),
        display_name: Some("named session".to_owned()),
        entries: 1,
        cwd: None,
        last_message_at_ms: None,
        path: None,
        parent_session: None,
    });
    let mut picker = session_picker_state(items, 0, None);
    picker.current_session = Some(current);
    let app = app_with(|app| app.session_picker = Some(picker));

    let rows = session_picker(&app, 80);
    let selected = &rows[5];
    assert_eq!(
        selected.spans[0].style.fg,
        theme::fg("accent").fg,
        "the cursor takes the accent colour"
    );
    assert_eq!(
        selected.spans[1].style.fg,
        theme::fg("accent").fg,
        "the open session's name takes the accent colour"
    );
    assert!(
        selected.spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD),
        "the selected row bolds its name"
    );
    assert!(
        selected
            .spans
            .iter()
            .all(|span| span.style.bg == theme::bg("selectedBg").bg),
        "the selected band covers every span of the row"
    );
    assert_eq!(
        selected.spans.last().map(|span| span.style.fg),
        Some(theme::fg("dim").fg),
        "the stats take the dim colour"
    );
    let other = &rows[6];
    assert_eq!(
        other.spans[0].style.fg,
        theme::style(None, None).fg,
        "an unselected row paints no cursor"
    );
    assert_eq!(
        other.spans[0].style.bg,
        theme::style(None, None).bg,
        "an unselected row paints no band"
    );
    let named = rows[7].spans[1].clone();
    assert_eq!(
        named.style.fg,
        theme::fg("warning").fg,
        "a name the user set takes the warning colour"
    );
    assert!(
        !named.style.add_modifier.contains(Modifier::BOLD),
        "the unselected name keeps its weight"
    );
}

#[test]
fn session_picker_threaded_rows_put_the_tree_prefix_before_the_name() {
    init_test_theme();
    let parent = SessionId::new();
    let first_child = SessionId::new();
    let last_child = SessionId::new();
    let grandchild = SessionId::new();
    let child_item = |id: SessionId, name: &str, parent: SessionId| SessionPickerItem {
        id,
        name: name.to_owned(),
        display_name: None,
        entries: 1,
        cwd: None,
        last_message_at_ms: None,
        path: None,
        parent_session: Some(parent.to_string()),
    };
    let mut parent_item = session_items(1).remove(0);
    parent_item.id = parent;
    parent_item.name = "parent".to_owned();
    let items = vec![
        child_item(first_child, "first child", parent),
        child_item(grandchild, "grandchild", first_child),
        child_item(last_child, "last child", parent),
        parent_item,
    ];
    let app = app_with(|app| {
        app.session_picker = Some(session_picker_state(items, 0, None));
    });

    let rows = session_picker(&app, 80);
    let body = rows.iter().map(row_text).collect::<Vec<_>>();
    assert!(
        body[5].starts_with("› parent"),
        "a root starts at the cursor: {:?}",
        body[5]
    );
    assert!(
        body[6].starts_with("     ├─ first child"),
        "the first child gets the branch under a continuing root: {:?}",
        body[6]
    );
    assert!(
        body[7].starts_with("     │  └─ grandchild"),
        "the grandchild keeps the parent's line above it: {:?}",
        body[7]
    );
    assert!(
        body[8].starts_with("     └─ last child"),
        "the last child closes the branch: {:?}",
        body[8]
    );
    assert_eq!(
        rows[6].spans[1].content.as_ref(),
        "   ├─ ",
        "the prefix is its own run in front of the name"
    );
    assert_eq!(
        rows[6].spans[1].style.fg,
        theme::fg("dim").fg,
        "pi paints the tree prefix dim"
    );
    assert_eq!(
        rows[6].spans[2].content.as_ref(),
        "first child",
        "the name follows the prefix"
    );
}

#[test]
fn session_picker_all_scope_prefixes_the_working_directory() {
    init_test_theme();
    let mut items = aged_session_items(SessionId::new());
    items[1].cwd = Some(PathBuf::from("/work/project"));
    let picker = session_picker_state(items, 0, None);
    let app = app_with(|app| app.session_picker = Some(picker));

    let rows = session_picker(&app, 120);
    assert!(
        row_text(&rows[6]).ends_with("/work/project 2 30m"),
        "the all scope shows the folder in front of the stats: {:?}",
        row_text(&rows[5])
    );
    assert!(
        !row_text(&rows[6]).contains("/work/project /work/project"),
        "a row without a folder keeps the stats alone: {:?}",
        row_text(&rows[5])
    );
}

#[test]
fn session_picker_path_toggle_prefixes_the_session_file() {
    init_test_theme();
    let mut picker = session_picker_state(aged_session_items(SessionId::new()), 0, None);
    picker.show_path = true;
    let app = app_with(|app| app.session_picker = Some(picker));

    let rows = session_picker(&app, 120);
    let current_row = row_text(&rows[5]);
    assert!(
        current_row.ends_with("/work/.vanora/sessions/current.jsonl 5 1m"),
        "the path leads the stats instead of replacing the age: {current_row:?}"
    );
    assert!(
        row_text(&rows[6]).ends_with("2 30m"),
        "a session without a file keeps the stats: {:?}",
        row_text(&rows[5])
    );
}

#[test]
fn session_picker_empty_states_name_the_key_that_widens_the_list() {
    init_test_theme();
    let mut picker = session_picker_state(session_items(2), 0, None);
    picker.named_only = true;
    picker.refilter();
    let app = app_with(|app| app.session_picker = Some(picker));
    assert_eq!(
        row_text(&session_picker(&app, 80)[5]),
        "  No named sessions found. Press ctrl+n to show all.",
        "the named filter names the key that drops it"
    );

    let mut picker = session_picker_state(session_items(2), 0, None);
    picker.scope = SessionScope::Current;
    picker.refilter();
    picker.current_dir = Some(PathBuf::from("/work/project"));
    picker.refilter();
    let app = app_with(|app| app.session_picker = Some(picker));
    assert_eq!(
        row_text(&session_picker(&app, 80)[5]),
        "  No sessions in current folder. Press tab to view all.",
        "the current scope names the key that widens it"
    );

    let app = app_with(|app| app.session_picker = Some(session_picker_state(Vec::new(), 0, None)));
    assert_eq!(
        row_text(&session_picker(&app, 80)[5]),
        "  No sessions found",
        "an empty all-scope list only says it is empty"
    );
}

#[test]
fn session_picker_delete_confirmation_colours_the_row_and_asks() {
    init_test_theme();
    let items = aged_session_items(SessionId::new());
    let id = items[1].id;
    let mut picker = session_picker_state(items, 1, None);
    picker.mode = SessionPickerMode::ConfirmDelete(id);
    let app = app_with(|app| app.session_picker = Some(picker));

    let rows = session_picker(&app, 120);
    assert!(
        row_text(&rows[1]).starts_with("Resume Session (All)"),
        "the header keeps naming the scope: {:?}",
        row_text(&rows[1])
    );
    assert_eq!(
        row_text(&rows[2]),
        "Delete session? enter confirm · esc cancel",
        "the first hint row asks for the confirmation"
    );
    assert_eq!(rows[2].spans[0].style.fg, theme::fg("error").fg);
    assert_eq!(row_text(&rows[3]), "", "the second hint row is empty");
    let pending = &rows[6];
    assert_eq!(
        pending.spans[1].style.fg,
        theme::fg("error").fg,
        "the pending session's name takes the error colour"
    );
    assert_eq!(
        pending.spans.last().map(|span| span.style.fg),
        Some(theme::fg("error").fg),
        "the pending session's stats take the error colour"
    );
}
