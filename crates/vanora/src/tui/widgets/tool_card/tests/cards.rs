use ratatui::style::Modifier;
use serde_json::json;

use crate::tui::{display_width, widgets::init_test_theme};

use super::super::*;
use super::{card_texts, failed, running, texts, tool_detail, with_output};

/// The collapsed card title's painted parts, without the frame, the status icon and the fill.
fn title_segments(detail: &ToolCallDetails) -> Vec<(String, Style)> {
    let top = &render(detail, false, false, 120, None, "Ctrl+O")[0];
    top.spans[3..top.spans.len() - 1]
        .iter()
        .filter(|span| !span.content.chars().all(|character| character == ' '))
        .map(|span| (span.content.to_string(), span.style))
        .collect()
}

/// The style a title segment paints in: the card rows keep the terminal background.
fn title_style(token: &str, bold: bool) -> Style {
    let style = theme::fg(token);
    if bold {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    }
}
#[test]
fn collapsed_card_titles_paint_the_tool_name_and_path_segments() {
    init_test_theme();
    let read = tool_detail(
        "read",
        json!({"path": "src/lib.rs", "offset": 12, "limit": 19}),
    );
    assert_eq!(
        title_segments(&read),
        [
            ("read".to_owned(), title_style("toolTitle", true)),
            (" src/lib.rs".to_owned(), title_style("accent", false)),
            (":12-30".to_owned(), title_style("warning", false)),
        ]
    );

    assert_eq!(
        title_segments(&tool_detail("read", json!({"path": "notes.md"}))),
        [
            ("read".to_owned(), title_style("toolTitle", true)),
            (" notes.md".to_owned(), title_style("accent", false)),
        ],
        "a read without a range paints no warning segment"
    );
    assert_eq!(
        title_segments(&tool_detail("edit", json!({"path": "src/lib.rs"}))),
        [
            ("edit".to_owned(), title_style("toolTitle", true)),
            (" src/lib.rs".to_owned(), title_style("accent", false)),
        ]
    );
    assert_eq!(
        title_segments(&tool_detail("write", json!({"path": "out.txt"}))),
        [
            ("write".to_owned(), title_style("toolTitle", true)),
            (" out.txt".to_owned(), title_style("accent", false)),
        ]
    );
    assert_eq!(
        title_segments(&tool_detail("ls", json!({"path": "docs", "limit": 50}))),
        [
            ("ls".to_owned(), title_style("toolTitle", true)),
            (" docs".to_owned(), title_style("accent", false)),
            (" (limit 50)".to_owned(), title_style("toolOutput", false)),
        ]
    );
}

#[test]
fn collapsed_card_titles_paint_the_pattern_segments() {
    init_test_theme();
    let grep = tool_detail(
        "grep",
        json!({"pattern": "fn main", "path": "crates", "glob": "*.rs", "limit": 10}),
    );
    assert_eq!(
        title_segments(&grep),
        [
            ("grep".to_owned(), title_style("toolTitle", true)),
            (" /fn main/".to_owned(), title_style("accent", false)),
            (" in crates".to_owned(), title_style("toolOutput", false)),
            (" (*.rs)".to_owned(), title_style("toolOutput", false)),
            (" limit 10".to_owned(), title_style("toolOutput", false)),
        ]
    );

    let find = tool_detail(
        "find",
        json!({"pattern": "*.rs", "path": "src", "limit": 20}),
    );
    assert_eq!(
        title_segments(&find),
        [
            ("find".to_owned(), title_style("toolTitle", true)),
            (" *.rs".to_owned(), title_style("accent", false)),
            (" in src".to_owned(), title_style("toolOutput", false)),
            (" (limit 20)".to_owned(), title_style("toolOutput", false)),
        ]
    );
}

#[test]
fn collapsed_card_titles_keep_bash_and_unknown_tools_plain() {
    init_test_theme();
    assert_eq!(
        title_segments(&tool_detail("bash", json!({"command": "cargo test"}))),
        [("$ cargo test".to_owned(), title_style("toolTitle", false))]
    );
    assert_eq!(
        title_segments(&tool_detail("custom", json!({"query": "hello"}))),
        [("custom".to_owned(), title_style("toolTitle", false))]
    );
    assert_eq!(
        title_segments(&tool_detail(
            "workflow",
            json!({"action": "start", "title": "Status band review", "script": "return 1;"})
        )),
        [
            ("workflow".to_owned(), title_style("toolTitle", true)),
            (
                " Status band review".to_owned(),
                title_style("toolOutput", false)
            ),
        ]
    );
    assert_eq!(
        title_segments(&tool_detail(
            "workflow",
            json!({"action": "status", "run_id": "cell-550e8400-e29b-41d4-a716-446655440000"})
        )),
        [
            ("workflow".to_owned(), title_style("toolTitle", true)),
            (" status".to_owned(), title_style("toolOutput", false)),
        ],
        "workflow status titles never leak run_id"
    );
}
#[test]
fn failed_cards_paint_the_error_state_without_an_extra_label() {
    init_test_theme();
    let cases = [
        ("bash", json!({"command": "false"})),
        // An unknown extension keeps the error body plain; a highlighted read keeps its syntax
        // colours by design, the way the collapsed preview does.
        ("read", json!({"path": "notes.md"})),
        (
            "edit",
            json!({"path": "src/lib.rs", "oldText": "a", "newText": "b"}),
        ),
        ("write", json!({"path": "out.txt", "content": "body"})),
    ];
    for (name, input) in cases {
        let detail = failed(with_output(tool_detail(name, input), "boom"));
        for inset in [0usize, CARD_INSET] {
            let expanded = render_with_inset(&detail, true, false, 60, None, "Ctrl+O", inset);
            assert_eq!(
                expanded[0].spans[0].style.fg,
                theme::fg("error").fg,
                "{name} inset {inset} frames the card in the error color"
            );
            let body = expanded
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains("boom"))
                .unwrap_or_else(|| panic!("{name} paints its error body"));
            let expected = if name == "bash" {
                theme::fg("toolOutput").fg
            } else {
                theme::fg("error").fg
            };
            assert_eq!(body.style.fg, expected, "{name} error body");
            let rows = card_texts(&expanded);
            assert!(
                !rows.iter().any(|row| row.contains("[tool error")),
                "{name} adds no label of its own: {rows:?}"
            );
        }
        let collapsed = render_with_inset(&detail, false, false, 60, None, "Ctrl+O", CARD_INSET);
        let rows = card_texts(&collapsed);
        assert!(
            !rows.iter().any(|row| row.contains("[tool error")),
            "{name} adds no label of its own: {rows:?}"
        );
        assert_eq!(
            collapsed[0].spans[0].style.fg,
            theme::fg("error").fg,
            "{name} keeps the error frame"
        );
        if name != "edit" {
            let body = collapsed
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains("boom"))
                .unwrap_or_else(|| panic!("{name} paints its error body: {rows:?}"));
            assert_eq!(body.style.fg, theme::fg("error").fg, "{name} error body");
        }
    }
}

#[test]
fn linked_path_titles_carry_a_file_url() {
    init_test_theme();
    let root = Path::new("/work");
    for name in ["read", "edit", "write"] {
        let detail = tool_detail(name, json!({"path": "src/lib.rs"}));
        let linked = link_title_path(
            tool_call_title(&detail, Some(root)),
            &detail,
            Some(root),
            true,
        );
        assert_eq!(linked.spans[1].content, " ");
        assert_eq!(
            linked.spans[2].content,
            "\x1b]8;;file:///work/src/lib.rs\x1b\\src/lib.rs\x1b]8;;\x1b\\",
            "{name} links its path with an OSC8 file URL"
        );
        assert!(
            !linked.spans[0].content.contains("\x1b]8"),
            "{name} leaves the tool name unlinked"
        );
    }

    let spaced = tool_detail("read", json!({"path": "a b/c.rs"}));
    let linked = link_title_path(
        tool_call_title(&spaced, Some(root)),
        &spaced,
        Some(root),
        true,
    );
    assert!(
        linked.spans[2].content.contains("file:///work/a%20b/c.rs"),
        "the URL percent-encodes the path: {:?}",
        linked.spans[2].content
    );
    if cfg!(windows) {
        let drive = tool_detail("read", json!({"path": r"C:\work\a b.rs"}));
        assert_eq!(
            path_link_url(&drive, None, true).as_deref(),
            Some("file:///C:/work/a%20b.rs"),
            "a Windows drive path links the way pathToFileURL writes it"
        );
    }

    let plain = link_title_path(
        tool_call_title(&spaced, Some(root)),
        &spaced,
        Some(root),
        false,
    );
    assert_eq!(plain.spans[1].content, " a b/c.rs");
    assert!(
        path_link_url(&spaced, None, true).is_none(),
        "a relative path without a root has no URL"
    );
    assert!(
        path_link_url(&spaced, Some(root), false).is_none(),
        "a terminal without hyperlinks gets no URL"
    );
    assert!(
        path_link_url(
            &tool_detail("bash", json!({"command": "ls"})),
            Some(root),
            true
        )
        .is_none(),
        "bash links no path"
    );
}

#[test]
fn windows_paths_split_into_the_url_parts_node_writes() {
    let parts = |path: &str| {
        let (start, rest) = windows_url_parts(path);
        format!("{start}|{rest}")
    };
    assert_eq!(parts(r"C:\work\src\lib.rs"), "/C:|/work/src/lib.rs");
    assert_eq!(
        parts(r"d:\work/mixed\a b.rs"),
        "/d:|/work/mixed/a b.rs",
        "either separator becomes a slash and the drive keeps its case"
    );
    assert_eq!(
        parts(r"\\?\C:\work\lib.rs"),
        "/C:|/work/lib.rs",
        "a verbatim drive path drops its prefix"
    );
    assert_eq!(
        parts(r"\\server\share\lib.rs"),
        "server|/share/lib.rs",
        "a UNC path puts the server in the host"
    );
    assert_eq!(
        parts(r"\\?\UNC\server\share\lib.rs"),
        "server|/share/lib.rs"
    );
    assert_eq!(
        parts(r"/work\src/lib.rs"),
        "|/work/src/lib.rs",
        "a path without a drive keeps its root"
    );
}
#[test]
fn tool_cards_spell_no_status_word() {
    init_test_theme();
    let cases = [
        running(with_output(
            tool_detail("bash", json!({"command": "cargo test"})),
            "compiling",
        )),
        failed(with_output(
            tool_detail("bash", json!({"command": "cargo test"})),
            "boom",
        )),
        with_output(tool_detail("read", json!({"path": "src/lib.rs"})), "text"),
        with_output(
            failed(tool_detail("read", json!({"path": "src/lib.rs"}))),
            "ENOENT",
        ),
    ];
    for detail in cases {
        for show_details in [false, true] {
            let rows = card_texts(&render(&detail, show_details, false, 80, None, "Ctrl+O"));
            for word in ["running", "completed", "failed", " ms"] {
                assert!(
                    !rows.iter().any(|row| row.contains(word)),
                    "{} details {show_details} spells {word}: {rows:?}",
                    detail.name
                );
            }
        }
    }
}
#[test]
fn cards_are_framed_to_the_full_width() {
    init_test_theme();
    let detail = with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");
    for inset in [0usize, CARD_INSET] {
        for expanded in [false, true] {
            let lines = render_with_inset(&detail, expanded, false, 40, None, "Ctrl+O", inset);
            let rows = texts(&lines);
            let (blank, framed) = rows.split_last().expect("a card has rows");
            assert!(blank.is_empty(), "the card ends on a blank row: {rows:?}");
            assert!(framed[0].starts_with("╭─ ✓ "), "{rows:?}");
            assert!(framed[0].ends_with('╮'), "{rows:?}");
            assert!(framed[framed.len() - 1].starts_with('╰'), "{rows:?}");
            assert!(framed[framed.len() - 1].ends_with('╯'), "{rows:?}");
            for row in &framed[1..framed.len() - 1] {
                assert!(row.starts_with("│ ") && row.ends_with(" │"), "{row:?}");
            }
            for row in framed {
                assert_eq!(display_width(row), 40, "{row:?} fills the width");
            }
        }
    }
    assert_eq!(
        card_texts(&render(&detail, false, false, 40, None, "Ctrl+O")),
        ["$ cargo test", "ok", ""]
    );
}

#[test]
fn the_frame_and_the_icon_carry_the_call_state() {
    init_test_theme();
    let bash = |output: &str| {
        with_output(
            tool_detail("bash", json!({"command": "cargo test"})),
            output,
        )
    };
    let mut finished = bash("ok");
    finished.duration_ms = Some(1234);
    let finished = render(&finished, false, false, 80, None, "Ctrl+O");
    assert_eq!(card_texts(&finished), ["$ cargo test", "ok", "Took 1.2s"]);
    let running_card = render(
        &running(bash("compiling")),
        false,
        false,
        80,
        None,
        "Ctrl+O",
    );
    let failed_card = render(&failed(bash("boom")), false, false, 80, None, "Ctrl+O");
    for (card, border, icon, icon_token) in [
        (&finished, "borderMuted", "✓", "success"),
        (&running_card, "accent", "◌", "accent"),
        (&failed_card, "error", "✗", "error"),
    ] {
        assert_eq!(card[0].spans[0].style.fg, theme::fg(border).fg, "{border}");
        assert_eq!(card[0].spans[1].content, icon);
        assert_eq!(card[0].spans[1].style.fg, theme::fg(icon_token).fg);
        let bottom = &card[card.len() - 2];
        assert_eq!(bottom.spans[0].style.fg, theme::fg(border).fg);
        for line in card.iter() {
            for span in &line.spans {
                assert!(
                    span.style
                        .bg
                        .is_none_or(|color| color == ratatui::style::Color::Reset),
                    "a card paints no background: {:?}",
                    texts(card)
                );
            }
        }
        let rows = card_texts(card);
        let status_word = |word: &str| rows.iter().any(|row| row.contains(word));
        assert!(
            !status_word("completed")
                && !status_word("running")
                && !status_word("failed")
                && !status_word(" ms"),
            "the collapsed card carries no status word: {rows:?}"
        );
    }
}

#[test]
fn a_focused_card_is_framed_in_the_accent_color() {
    init_test_theme();
    let detail = with_output(tool_detail("bash", json!({"command": "ls"})), "a");
    let focused = render(&detail, false, true, 40, None, "Ctrl+O");
    assert!(
        texts(&focused)[0].starts_with("╭❯ ✓ "),
        "{:?}",
        texts(&focused)
    );
    assert_eq!(focused[0].spans[0].style.fg, theme::fg("accent").fg);
}

#[test]
fn expanded_card_keeps_its_notices_inside_the_frame() {
    init_test_theme();
    let mut expandable = with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");
    expandable.output_truncated = true;
    let lines = render(&expandable, true, false, 60, None, "Ctrl+O");

    let rows = card_texts(&lines);
    assert_eq!(rows[0], "bash · − Hide details");
    assert_eq!(rows[1], "ok", "the expanded bash card prints its output");
    assert_eq!(rows[2], "[Earlier live output omitted from this preview.]");
    assert_eq!(display_width(&texts(&lines)[2]), 60);
    let notice = lines[2]
        .spans
        .iter()
        .find(|span| span.content.contains("Earlier live output"))
        .expect("the notice row");
    assert_eq!(notice.style.fg, theme::fg("muted").fg);
}

#[test]
fn a_copy_of_an_expanded_card_leaves_out_its_hide_button() {
    init_test_theme();
    let detail = with_output(tool_detail("bash", json!({"command": "ls"})), "a\nb");
    let lines = render(&detail, true, false, 60, None, "Ctrl+O");
    let rows = lines.iter().map(text::copy_row_text).collect::<Vec<_>>();
    let copied = text::copied_text(rows.iter().map(|row| (row.as_str(), row.clone())));
    assert_eq!(copied.trim_end(), "bash\na\nb", "{copied:?}");
}

#[test]
fn a_collapsed_card_never_prints_raw_details() {
    init_test_theme();
    let mut detail = tool_detail("bash", json!({}));
    detail.preview_details = Some(json!({"arguments": "{\"command\""}));
    let rows = card_texts(&render(&detail, false, false, 80, None, "Ctrl+O"));
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("Tool details") || row.contains("arguments")),
        "{rows:?}"
    );
    let expanded = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));
    assert!(
        expanded.iter().any(|row| row.contains("[Tool details:")),
        "the expanded card still shows them: {expanded:?}"
    );
}
#[test]
fn expanded_known_tool_cards_drop_the_input_arguments() {
    init_test_theme();
    let cases = [
        (
            "bash",
            json!({"command": "cargo test", "env": {"RUST_LOG": "debug"}}),
            "result row",
        ),
        (
            "read",
            json!({"path": "src/lib.rs", "offset": 3, "limit": 9}),
            "result row",
        ),
        (
            "edit",
            json!({"path": "src/lib.rs", "oldText": "old", "newText": "new"}),
            "result row",
        ),
        (
            "write",
            json!({"path": "out.txt", "content": "hello"}),
            "hello",
        ),
        (
            "grep",
            json!({"pattern": "fn main", "glob": "*.rs"}),
            "result row",
        ),
        (
            "find",
            json!({"pattern": "*.rs", "path": "src"}),
            "result row",
        ),
        ("ls", json!({"path": "docs", "limit": 20}), "result row"),
    ];
    for (name, input, result_row) in cases {
        let detail = with_output(tool_detail(name, input.clone()), "result row");
        let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));
        assert!(
            !rows
                .iter()
                .any(|row| row.contains("Input:") || row.contains('{') || row.contains('}')),
            "{name} prints its arguments: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.trim_start() == result_row),
            "{name} prints its result: {rows:?}"
        );

        let bare = tool_detail(name, input);
        let bare_rows = card_texts(&render(&bare, true, false, 80, None, "Ctrl+O"));
        assert!(
            !bare_rows
                .iter()
                .any(|row| row.contains("Input:") || row.contains('{') || row.contains('}')),
            "{name} without output still prints no arguments: {bare_rows:?}"
        );
    }
}
#[test]
fn expanded_unknown_tool_card_keeps_the_input_json_and_labels() {
    init_test_theme();
    let detail = with_output(
        tool_detail("custom", json!({"query": "hello"})),
        "custom result",
    );
    let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

    assert_eq!(rows[1], "Input:");
    assert!(
        rows.iter().any(|row| row.contains("\"query\": \"hello\"")),
        "{rows:?}"
    );
    assert!(rows.iter().any(|row| row == "[tool result: custom]"));
    assert!(rows.iter().any(|row| row == "custom result"));

    let failed = failed(with_output(
        tool_detail("custom", json!({"query": "hello"})),
        "boom",
    ));
    let failed_rows = card_texts(&render(&failed, true, false, 80, None, "Ctrl+O"));
    assert!(failed_rows.iter().any(|row| row == "[tool error: custom]"));
    assert!(failed_rows.iter().any(|row| row == "boom"));
}
#[test]
fn tool_result_details_render_pis_truncation_and_full_output_notices() {
    init_test_theme();
    let line_limited = render_tool_result_details(
        &json!({"truncation": {"truncated": true, "omittedLines": 12}}),
        7,
    );
    assert_eq!(texts(&line_limited), ["[Truncated: showing 7 of 19 lines]"]);

    let byte_limited = render_tool_result_details(
        &json!({"truncation": {
            "truncated": true,
            "truncatedBy": "bytes",
            "outputLines": 100,
            "totalLines": 900,
            "maxBytes": 51200,
        }}),
        100,
    );
    assert_eq!(
        texts(&byte_limited),
        ["[Truncated: 100 lines shown (50.0KB limit)]"]
    );

    let full_output = render_tool_result_details(&json!({"fullOutputPath": "/tmp/out.log"}), 0);
    assert_eq!(texts(&full_output), ["[Full output: /tmp/out.log]"]);

    let combined = render_tool_result_details(
        &json!({
            "fullOutputPath": "/tmp/out.log",
            "truncation": {"truncated": true, "omittedLines": 12}
        }),
        7,
    );
    assert_eq!(
        texts(&combined),
        ["[Full output: /tmp/out.log. Truncated: showing 7 of 19 lines]"]
    );

    assert_eq!(line_limited[0].spans[0].style, theme::fg("warning"));
    assert_eq!(byte_limited[0].spans[0].style, theme::fg("warning"));
    assert_eq!(full_output[0].spans[0].style, theme::fg("warning"));
}

#[test]
fn html_preview_card_hides_the_html_and_the_preview_id() {
    init_test_theme();
    let mut detail = tool_detail(
        "create_preview",
        json!({"html": "<script>example()</script>"}),
    );
    detail.result_details = Some(json!({
        "htmlPreview": {
            "id": "settings-layout",
            "title": "Settings layout",
            "revision": uuid::Uuid::new_v4(),
        }
    }));

    for expanded in [false, true] {
        let lines = render(&detail, expanded, false, 80, None, "F3");
        let rendered = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Open preview"));
        assert!(!rendered.contains("<script>"));
        assert!(!rendered.contains("/preview"));
        assert!(!rendered.contains("settings-layout"));
    }
}
