use super::super::block::block;
use super::super::branch::branch_picker;
use super::super::branch_summary::{branch_summary_editor_block, branch_summary_picker_block};
use super::super::fork::fork_message_details;
use super::fixtures::{
    app_with, assert_panel_hint, fork_items, row_text, session_tree, test_app,
    tree_first_item_index, tree_item, tree_items, tree_picker_app,
};
use crate::tui::widgets::{init_test_theme, text};
use crate::tui::{
    BranchPicker, BranchPickerKind, BranchPickerRow, BranchSummaryEditor, BranchSummaryPicker,
    EntryId, SessionId, SessionTreeFilter, TreeLabelEditor, TreeTextRun, display_width, theme,
};
use ratatui::style::Modifier;
use unicode_segmentation::UnicodeSegmentation;

#[test]
fn tree_header_renders_the_title_help_and_search_line() {
    init_test_theme();
    let app = tree_picker_app(
        tree_items(3),
        0,
        session_tree(SessionTreeFilter::Default, "", false),
    );
    let rows = branch_picker(&app, 240);

    assert_eq!(
        row_text(&rows[1]),
        "  Session Tree",
        "pi's title sits over the tree instead of a bordered header"
    );
    assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
    assert!(
        rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD),
        "the title is bold"
    );

    assert_eq!(
        row_text(&rows[2]),
        "  ↑/↓ move · ←/→ page · ctrl+←/→ branch · ctrl+x copy · shift+l label · shift+t label time · filters ctrl+d/t/u/l/a · cycle ctrl+o/shift+ctrl+o",
        "the help row carries pi's tree keys and wording"
    );
    assert_eq!(rows[2].spans[0].style.fg, theme::fg("muted").fg);

    assert_eq!(
        row_text(&rows[3]),
        "  Type to search:  ",
        "pi's search line names the tree query and ends with the reversed cursor"
    );
    assert!(
        rows[3]
            .spans
            .last()
            .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
        "the search line paints the reversed cursor while the tree has the focus"
    );

    let app = tree_picker_app(
        tree_items(3),
        0,
        session_tree(SessionTreeFilter::Default, "fix", false),
    );
    let rows = branch_picker(&app, 240);
    assert_eq!(row_text(&rows[3]), "  Type to search: fix ");
    assert_eq!(
        rows[3].spans[1].content.as_ref(),
        "fix",
        "the query follows the prompt"
    );

    let app = app_with(|app| {
        app.branch_picker = Some(BranchPicker {
            last_selected: None,
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items: tree_items(3),
            selected: 0,
            tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
        });
        app.tree_label_edit = Some(TreeLabelEditor {
            target: EntryId::new(),
            text: "checkpoint".to_owned(),
            cursor: 4,
        });
    });
    let rows = branch_picker(&app, 240);
    assert!(
        !rows[3]
            .spans
            .last()
            .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
        "the label editor takes the focus away from the search line"
    );
}

#[test]
fn tree_help_wraps_instead_of_clipping_a_narrow_terminal() {
    init_test_theme();
    let app = tree_picker_app(
        tree_items(3),
        0,
        session_tree(SessionTreeFilter::Default, "", false),
    );
    let rows = branch_picker(&app, 60);
    let help = rows
        .iter()
        .map(row_text)
        .filter(|row| row.contains("move") || row.contains("branch") || row.contains("cycle"))
        .collect::<Vec<_>>();
    assert!(
        help.len() > 1,
        "the help wraps instead of clipping: {help:?}"
    );
    for row in &help {
        assert!(
            display_width(row) <= 60,
            "a wrapped help row stays inside the width: {row:?}"
        );
        assert!(row.starts_with("  "), "every help row keeps the indent");
    }
    let joined = rows.iter().map(row_text).collect::<Vec<_>>().join(" ");
    for expected in [
        "↑/↓ move",
        "ctrl+←/→ branch",
        "shift+t label time",
        "cycle ctrl+o/shift+ctrl+o",
    ] {
        assert!(joined.contains(expected), "the help carries {expected:?}");
    }
}

#[test]
fn tree_rows_paint_the_gutter_connector_fold_and_active_path() {
    init_test_theme();
    let mut deep = tree_item("│   ├⊟ ", "", None);
    let BranchPickerRow::Tree(row) = &mut deep.row else {
        panic!("the fixture is a tree row");
    };
    row.on_active_path = true;
    row.label = Some("checkpoint".to_owned());
    row.label_timestamp = Some("12:34".to_owned());
    row.content = vec![
        TreeTextRun {
            text: "assistant: ".to_owned(),
            foreground: Some("success"),
        },
        TreeTextRun {
            text: "done".to_owned(),
            foreground: None,
        },
    ];
    let mut folded_root = tree_item("", "user: hello", Some("accent"));
    let BranchPickerRow::Tree(root_row) = &mut folded_root.row else {
        panic!("the fixture is a tree row");
    };
    root_row.fold_marker = "⊞ ";
    root_row.on_active_path = true;
    let app = tree_picker_app(
        vec![deep, folded_root],
        0,
        session_tree(SessionTreeFilter::Default, "", false),
    );

    let rows = branch_picker(&app, 120);
    let first = tree_first_item_index(&rows);
    assert_eq!(
        row_text(&rows[first]),
        "› │   ├⊟ • [checkpoint] 12:34 assistant: done",
        "the row keeps pi's gutter, connector, fold marker, path marker, label, and timestamp"
    );
    assert_eq!(
        rows[first].spans[0].style.fg,
        theme::fg("accent").fg,
        "the cursor takes the accent colour"
    );
    assert_eq!(
        rows[first].spans[1].style.fg,
        theme::fg("dim").fg,
        "the indentation takes the dim colour"
    );
    assert_eq!(
        row_text(&rows[first + 1]),
        "  ⊞ • user: hello",
        "a folded root carries its fold marker without a connector"
    );
}

#[test]
fn tree_selected_row_takes_the_selected_background_and_bold_entry_text() {
    init_test_theme();
    let app = tree_picker_app(
        vec![
            tree_item("├─ ", "user: hello", Some("accent")),
            tree_item("└─ ", "second entry", None),
        ],
        0,
        session_tree(SessionTreeFilter::Default, "", false),
    );
    let rows = branch_picker(&app, 80);
    let first = tree_first_item_index(&rows);

    assert!(
        rows[first]
            .spans
            .iter()
            .all(|span| span.style.bg == theme::bg("selectedBg").bg),
        "every span of the selected row takes pi's selected background"
    );
    assert!(
        rows[first]
            .spans
            .last()
            .is_some_and(|span| span.style.add_modifier.contains(Modifier::BOLD)),
        "the selected entry text is bold"
    );
    assert!(
        text::line_width(&rows[first]) < 80,
        "pi bands the selected row's text instead of padding it to the width"
    );
    assert!(
        rows[first + 1]
            .spans
            .iter()
            .all(|span| span.style.bg != theme::bg("selectedBg").bg),
        "an unselected row keeps the terminal background"
    );
    assert_eq!(row_text(&rows[first + 1]), "  └─ second entry");
}

#[test]
fn tree_rows_pan_horizontally_instead_of_clipping_the_entry_text() {
    init_test_theme();
    let prefix = format!("{}├─ ", "│   ".repeat(12));
    let deep = tree_item(&prefix, "deep entry", None);
    let shallow = tree_item("", "shallow entry", None);
    let app = tree_picker_app(
        vec![shallow, deep],
        1,
        session_tree(SessionTreeFilter::Default, "", false),
    );

    let rows = branch_picker(&app, 40);
    let deep_row = &rows[tree_first_item_index(&rows)];
    assert!(
        row_text(deep_row).starts_with("› "),
        "the fixed gutter stays visible while the body pans"
    );
    assert!(
        row_text(deep_row).contains("deep entry"),
        "the panned row keeps the entry text: {:?}",
        row_text(deep_row)
    );
    assert!(
        !row_text(deep_row).contains(&prefix),
        "the body panned left instead of clipping the entry text"
    );
    assert!(
        display_width(&row_text(deep_row)) <= 40,
        "the panned row stays inside the width"
    );

    let app = tree_picker_app(
        vec![tree_item("", "shallow entry", None)],
        0,
        session_tree(SessionTreeFilter::Default, "", false),
    );
    let rows = branch_picker(&app, 40);
    let first = tree_first_item_index(&rows);
    assert_eq!(
        row_text(&rows[first]),
        "› shallow entry",
        "a selected row whose body fits keeps the whole body"
    );
}

#[test]
fn tree_counter_and_empty_state_carry_the_filter_labels() {
    init_test_theme();
    let app = tree_picker_app(
        tree_items(3),
        1,
        session_tree(SessionTreeFilter::NoTools, "", false),
    );
    let rows = branch_picker(&app, 80);
    assert_eq!(
        row_text(&rows[rows.len() - 3]),
        "  (2/3) [no-tools]",
        "the count row carries the filter instead of the title"
    );
    assert!(
        !row_text(&rows[1]).contains("no-tools"),
        "the title only names the panel"
    );

    let app = tree_picker_app(
        tree_items(3),
        0,
        session_tree(SessionTreeFilter::LabeledOnly, "", true),
    );
    let rows = branch_picker(&app, 80);
    assert_eq!(
        row_text(&rows[rows.len() - 3]),
        "  (1/3) [labeled] [+label time]"
    );

    let app = tree_picker_app(
        Vec::new(),
        0,
        session_tree(SessionTreeFilter::UserOnly, "fix", false),
    );
    let rows = branch_picker(&app, 80);
    assert_eq!(
        row_text(&rows[rows.len() - 4]),
        "  No entries found",
        "the empty state uses pi's wording"
    );
    assert_eq!(row_text(&rows[rows.len() - 3]), "  (0/0) [user]");
}

#[test]
fn fork_picker_renders_pi_title_description_and_two_line_messages() {
    init_test_theme();
    let app = app_with(|app| {
        app.branch_picker = Some(BranchPicker {
            last_selected: None,
            session_id: SessionId::new(),
            kind: BranchPickerKind::Fork,
            items: fork_items(3),
            selected: 1,
            tree: None,
        });
    });
    let rows = branch_picker(&app, 240);

    assert_eq!(row_text(&rows[1]), "Fork from Message");
    assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
    assert!(rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(
        row_text(&rows[2]),
        "Select a user message to copy the active path up to that point into a new session"
    );
    assert_eq!(rows[2].spans[0].style.fg, theme::fg("muted").fg);
    assert!(
        !rows
            .iter()
            .any(|row| row_text(row).contains("Fork session")),
        "the fork picker no longer paints the generic branch header"
    );

    assert_eq!(row_text(&rows[3]), "  turn 0");
    assert_eq!(row_text(&rows[4]), "  Message 1 of 3");
    assert_eq!(row_text(&rows[6]).trim_end(), "› turn 1");
    assert_eq!(row_text(&rows[7]).trim_end(), "  Message 2 of 3");
    // The selected entry, its message and its counter, is on the selection band across the
    // width; the others are not.
    let selection = theme::bg("selectedBg").bg;
    for row in [6, 7] {
        assert_eq!(text::line_width(&rows[row]), 240, "row {row}");
        assert!(
            rows[row]
                .spans
                .iter()
                .all(|span| span.style.bg == selection),
            "row {row}"
        );
    }
    for row in [3, 4, 9, 10] {
        assert!(
            rows[row]
                .spans
                .iter()
                .all(|span| span.style.bg != selection),
            "row {row}"
        );
    }
    assert_eq!(row_text(&rows[9]), "  turn 2");
    assert_eq!(row_text(&rows[10]), "  Message 3 of 3");
    for blank in [5, 8] {
        assert_eq!(
            text::line_width(&rows[blank]),
            0,
            "entries are separated by a blank row"
        );
    }
    assert_eq!(rows[6].spans[0].content.as_ref(), "› ");
    assert_eq!(rows[6].spans[0].style.fg, theme::fg("accent").fg);
    assert!(rows[6].spans[1].style.add_modifier.contains(Modifier::BOLD));
    assert!(!rows[3].spans[1].style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(
        row_text(&rows[12]),
        "  ↑↓ select · enter open · esc cancel",
        "the footer carries pi's keys under the list"
    );
}

#[test]
fn fork_picker_keeps_the_full_selected_message_available() {
    init_test_theme();
    let app = app_with(|app| {
        let mut items = fork_items(13);
        if let BranchPickerRow::Fork(message) = &mut items[12].row {
            *message = "x".repeat(200);
        }
        app.branch_picker = Some(BranchPicker {
            last_selected: None,
            session_id: SessionId::new(),
            kind: BranchPickerKind::Fork,
            items,
            selected: 12,
            tree: None,
        });
    });
    let rows = branch_picker(&app, 40);

    assert_eq!(
        row_text(&rows[3]),
        "  turn 3",
        "the window starts at the selected message"
    );
    let selected = rows
        .iter()
        .position(|row| row_text(row).starts_with("› "))
        .expect("the fork list paints its selected message");
    assert!(row_text(&rows[selected]).starts_with("› xxx"));
    assert_eq!(
        text::line_width(&rows[selected]),
        40,
        "the selection row fits the picker"
    );
    let details = fork_message_details(&app, 40);
    let full = details.iter().map(row_text).collect::<Vec<_>>().join("\n");
    assert!(full.contains(&"x".repeat(200)), "{full}");
    assert!(
        rows.iter().any(|row| row_text(row) == "  (13/13)"),
        "the window counter follows the messages"
    );
    assert!(
        rows.iter()
            .any(|row| row_text(row) == "  ↑↓ select · enter open · esc cancel"),
        "the footer stays after the counter"
    );
}

#[test]
fn fork_picker_empty_state_names_no_user_messages() {
    init_test_theme();
    let app = app_with(|app| {
        app.branch_picker = Some(BranchPicker {
            last_selected: None,
            session_id: SessionId::new(),
            kind: BranchPickerKind::Fork,
            items: Vec::new(),
            selected: 0,
            tree: None,
        });
    });
    let rows = branch_picker(&app, 240);

    assert_eq!(row_text(&rows[1]), "Fork from Message");
    assert_eq!(row_text(&rows[3]), "  No user messages found");
    assert_eq!(rows[3].spans[0].style.fg, theme::fg("muted").fg);
    assert_panel_hint(
        "fork empty",
        &rows,
        &["↑↓ select", "enter open", "esc cancel"],
    );
}

#[test]
fn branch_summary_selector_renders_pis_three_answers() {
    init_test_theme();
    let mut app = test_app();
    app.branch_summary_picker = Some(BranchSummaryPicker {
        target: EntryId::new(),
        selected: 1,
    });
    let rendered = block(branch_summary_picker_block(&app, 60).rows)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Summarize branch?"), "{rendered}");
    assert!(rendered.contains("→ Summarize"), "{rendered}");
    assert!(rendered.contains("  No summary"), "{rendered}");
    assert!(
        rendered.contains("Summarize with custom prompt"),
        "{rendered}"
    );
}

#[test]
fn branch_summary_editor_shows_the_instructions_cursor() {
    init_test_theme();
    let mut app = test_app();
    app.branch_summary_editor = Some(BranchSummaryEditor {
        target: EntryId::new(),
        text: "focus tests".to_owned(),
        cursor: "focus tests".graphemes(true).count(),
    });
    let rendered = block(branch_summary_editor_block(&app, 60).rows)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("Custom summarization instructions"),
        "{rendered}"
    );
    assert!(rendered.contains("[focus tests▏]"), "{rendered}");
    assert!(rendered.contains("summarize"), "{rendered}");
    assert!(rendered.contains("back"), "{rendered}");
}
