use serde_json::json;

use crate::{display_width, tool_call_title, widgets::init_test_theme};

use super::super::*;
use super::{card_texts, failed, running, texts, tool_detail, with_output};

#[test]
fn linked_path_titles_carry_a_file_url() {
    init_test_theme();
    let root = Path::new("/work");
    for name in ["read", "edit", "write", "image_generate"] {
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

    let fetch = tool_detail("web_fetch", json!({"url": "https://docs.rs/ratatui"}));
    let linked_url = link_title_url(tool_call_title(&fetch, Some(root)), &fetch, true);
    assert_eq!(linked_url.spans[1].content, " ");
    assert_eq!(
        linked_url.spans[2].content,
        "\x1b]8;;https://docs.rs/ratatui\x1b\\https://docs.rs/ratatui\x1b]8;;\x1b\\"
    );
    let unsafe_fetch = tool_detail("web_fetch", json!({"url": "javascript:alert(1)"}));
    assert!(
        url_link_target(&unsafe_fetch, true).is_none(),
        "only http(s) URLs become OSC8 links"
    );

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
fn cards_are_framed_to_the_full_width() {
    init_test_theme();
    let detail = with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");
    for expanded in [false, true] {
        let lines = render(&detail, expanded, false, 40, None, "Ctrl+O");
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
fn expanded_card_keeps_its_notices_inside_the_frame() {
    init_test_theme();
    let mut expandable = with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");
    expandable.output_truncated = true;
    let lines = render(&expandable, true, false, 60, None, "Ctrl+O");

    let rows = card_texts(&lines);
    assert_eq!(rows[1], "ok", "the expanded bash card prints its output");
    assert_eq!(rows[2], "[Earlier live output omitted from this preview.]");
    assert_eq!(display_width(&texts(&lines)[2]), 60);
    for row in &lines {
        assert!(
            text::line_width(row) <= 60,
            "the expanded card stays inside the frame: {rows:?}"
        );
    }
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
    assert_eq!(copied.trim_end(), "$ ls\na\nb", "{copied:?}");
}

#[test]
fn long_and_multiline_bash_commands_wrap_in_the_card_body_and_stay_visible_when_expanded() {
    init_test_theme();
    let long_command = "export PATH=\"$PATH:/c/Users/dev/AppData/Local/Android/Sdk/platform-tools\"; S=10.27.19.137:1145; adb -s $S logcat -d -v brief | grep MkxpActivity";
    let detail = with_output(
        tool_detail("bash", json!({"command": long_command})),
        "12-30 00:36:47.371 I/ActivityTaskManager(3139): START u0 result code=0",
    );

    for expanded in [false, true] {
        let lines = render(&detail, expanded, false, 72, None, "Ctrl+O");
        assert!(
            lines.iter().all(|row| text::line_width(row) <= 72),
            "every row stays inside the frame: {:?}",
            texts(&lines)
        );
        let rows = card_texts(&lines);
        let joined = rows.join("\n");
        assert!(
            joined.contains("MkxpActivity"),
            "expanded={expanded} must not clip the tail of the command: {rows:?}"
        );
        assert!(
            joined.contains("code=0"),
            "expanded={expanded} keeps the output below the command: {rows:?}"
        );

        let prompt_span = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content == "$ ")
            .expect("the bash command carries a styled prompt");
        assert_eq!(prompt_span.style.fg, theme::fg("bashMode").fg);
        assert!(prompt_span.style.add_modifier.contains(Modifier::BOLD));

        let command_span = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.contains("MkxpActivity"))
            .expect("highlighted command token");
        assert!(command_span.style.add_modifier.contains(Modifier::BOLD));

        let copy_rows = lines.iter().map(text::copy_row_text).collect::<Vec<_>>();
        let copied = text::copied_text(copy_rows.iter().map(|row| (row.as_str(), row.clone())));
        assert!(
            copied.contains(&format!("$ {long_command}")),
            "copying rejoins the wrapped command cleanly: {copied:?}"
        );
        assert!(
            copied.contains("result code=0"),
            "copying rejoins the wrapped output cleanly: {copied:?}"
        );
        assert!(
            !copied.contains("────────"),
            "copying skips the decorative divider row: {copied:?}"
        );
    }

    let multiline = with_output(
        tool_detail("bash", json!({"command": "cd app &&\ncargo test --lib"})),
        "test result: ok",
    );
    let multi_lines = render(&multiline, false, false, 80, None, "Ctrl+O");
    let multi_copy_rows = multi_lines
        .iter()
        .map(text::copy_row_text)
        .collect::<Vec<_>>();
    let multi_copied = text::copied_text(
        multi_copy_rows
            .iter()
            .map(|row| (row.as_str(), row.clone())),
    );
    assert_eq!(
        multi_copied.trim_end(),
        "bash\n$ cd app &&\ncargo test --lib\ntest result: ok"
    );

    let script = (1..=10)
        .map(|index| format!("echo step-{index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let tall = with_output(tool_detail("bash", json!({"command": script})), "done");
    let collapsed = render_card(&tall, CardView::default(), 80, None, "Ctrl+O");
    assert!(
        collapsed.scrollable,
        "a capped multi-line command marks the card scrollable"
    );
    let collapsed_rows = card_texts(&collapsed.lines).join("\n");
    assert!(
        collapsed_rows.contains("more command lines"),
        "{collapsed_rows}"
    );
    assert!(!collapsed_rows.contains("step-10"), "{collapsed_rows}");

    let expanded_rows = card_texts(&render(&tall, true, false, 80, None, "Ctrl+O")).join("\n");
    assert!(expanded_rows.contains("step-10"), "{expanded_rows}");
    assert!(expanded_rows.contains("done"), "{expanded_rows}");
}

#[test]
fn a_patch_card_lists_every_changed_file() {
    init_test_theme();
    // The result text only repeats the file list, so the card paints the
    // per-file records the tool returned instead.
    let mut detail = with_output(
        tool_detail(
            "apply_patch",
            json!({"input": "*** Begin Patch\n*** End Patch\n"}),
        ),
        "Success. Updated the following files:\nM src/main.rs",
    );
    detail.result_details = Some(json!({
        "files": [
            {
                "path": "src/main.rs",
                "action": "modified",
                "addedLines": 1,
                "removedLines": 1,
                "diff": "@@\n-    let timeout = 30;\n+    let timeout = 60;"
            },
            {
                "path": "src/config.rs",
                "action": "added",
                "addedLines": 1,
                "removedLines": 0,
                "diff": "+pub const TIMEOUT: u64 = 60;"
            },
            {
                "path": "src/obsolete.rs",
                "action": "deleted",
                "addedLines": 0,
                "removedLines": 0
            }
        ],
        "applyPatch": {"added": 1, "modified": 1, "deleted": 1, "moved": 0, "operations": 3}
    }));

    for expanded in [false, true] {
        let rows = card_texts(&render(&detail, expanded, false, 100, None, "Ctrl+O"));
        assert!(
            rows.iter()
                .any(|row| row.contains("[Patch: 3 file(s) · +2/−1 lines]")),
            "{rows:?}"
        );
        for expected in [
            "M src/main.rs",
            "-    let timeout = 30;",
            "+    let timeout = 60;",
            "A src/config.rs",
            "+pub const TIMEOUT: u64 = 60;",
            "D src/obsolete.rs",
        ] {
            assert!(
                rows.iter().any(|row| row.trim() == expected),
                "{expected:?} missing from {rows:?}"
            );
        }
        assert!(
            !rows.iter().any(|row| row.contains("Success. Updated")),
            "the file list is painted once: {rows:?}"
        );
    }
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

#[test]
fn rich_titles_unwrap_tool_call_and_highlight_all_tool_types() {
    init_test_theme();
    let cases = [
        (
            "tool_call",
            json!({"name": "web_search", "arguments": "{\"query\":\"rust async\",\"limit\":5}"}),
            "web_search “rust async” (limit 5)",
            Some("“rust async”"),
        ),
        (
            "lsp",
            json!({"operation": "definition", "filePath": "src/lib.rs", "line": 42, "character": 5}),
            "lsp definition src/lib.rs:42:5",
            Some("definition"),
        ),
        (
            "lsp_diagnostics",
            json!({"paths": ["src/a.rs", "src/b.rs"], "severity": "errors"}),
            "lsp_diagnostics src/a.rs and 1 more (errors)",
            Some("src/a.rs"),
        ),
        (
            "web_fetch",
            json!({"url": "https://docs.rs/ratatui"}),
            "web_fetch https://docs.rs/ratatui",
            Some("https://docs.rs/ratatui"),
        ),
        (
            "send_message",
            json!({"session": "reviewer", "delivery": "follow_up", "message": "check edge cases\nmore"}),
            "send_message → reviewer (follow_up): check edge cases",
            Some("→ reviewer"),
        ),
        (
            "goal",
            json!({"action": "update", "progress": "all tests passing"}),
            "goal update: all tests passing",
            Some("update"),
        ),
        (
            "agent_workspaces",
            json!({"action": "diff", "task": "fix-ui"}),
            "agent_workspaces diff fix-ui",
            Some("diff"),
        ),
        (
            "browser_use",
            json!({"action": "navigate", "url": "https://example.com"}),
            "browser_use navigate https://example.com",
            Some("navigate"),
        ),
        (
            "mcp__github__get_issue",
            json!({"repo": "org/vanora", "issue": 42, "api_token": "super-secret"}),
            "mcp__github__get_issue org/vanora issue=42",
            Some("org/vanora"),
        ),
    ];

    for (name, input, expected, accent_piece) in cases {
        let detail = with_output(tool_detail(name, input), "ok");
        let lines = render(&detail, false, false, 100, None, "Ctrl+O");
        let rows = card_texts(&lines);
        assert_eq!(
            crate::visible_span_text(&rows[0]),
            expected,
            "{name}: {rows:?}"
        );
        assert!(
            !rows.join("\n").contains("super-secret"),
            "sensitive keys must never surface in generic tool titles"
        );
        let name_span = lines[0]
            .spans
            .iter()
            .find(|span| !text::is_decoration(span.style) && !span.content.trim().is_empty())
            .expect("tool name span");
        assert!(
            name_span.style.add_modifier.contains(Modifier::BOLD),
            "{name} title name must be bold: {:?}",
            lines[0].spans
        );
        if let Some(piece) = accent_piece {
            assert!(
                lines[0].spans.iter().any(|span| {
                    span.content.contains(piece)
                        && span.style.fg == theme::fg("accent").fg
                        && span.style.add_modifier.contains(Modifier::BOLD)
                }),
                "{name} primary argument {piece:?} must use bold accent: {:?}",
                lines[0].spans
            );
        }
        for line in &lines {
            for span in &line.spans {
                assert!(
                    span.style
                        .bg
                        .is_none_or(|color| color == ratatui::style::Color::Reset),
                    "{name} card must paint no cell background"
                );
            }
        }
    }
}

#[test]
fn overflowing_non_bash_headers_wrap_and_expanded_cards_keep_arguments() {
    init_test_theme();
    let long_path =
        "crates/vanora-core/src/runtime/tools/very_long_directory_name/very_long_tool_module.rs";
    let read_long = with_output(
        tool_detail(
            "read",
            json!({"path": long_path, "offset": 10, "limit": 41}),
        ),
        "fn target() {}",
    );
    for expanded in [false, true] {
        let lines = render(&read_long, expanded, false, 48, None, "Ctrl+O");
        assert!(
            lines.iter().all(|row| text::line_width(row) <= 48),
            "expanded={expanded} stays inside width 48: {:?}",
            texts(&lines)
        );
        let rows = card_texts(&lines);
        assert!(
            rows[0].starts_with("read"),
            "top border keeps the tool name: {rows:?}"
        );
        let copy_rows = lines.iter().map(text::copy_row_text).collect::<Vec<_>>();
        let copied = text::copied_text(copy_rows.iter().map(|row| (row.as_str(), row.clone())));
        assert!(
            copied.contains(&format!("read\n{long_path}:10-50")),
            "expanded={expanded} rejoins wrapped path without repeating tool name: {copied:?}"
        );
        assert!(
            !copied.contains("────────"),
            "copy skips decorative divider: {copied:?}"
        );
    }

    // Verify OSC 8 hyperlink spans wrap cleanly across rows without leaving broken escape codes.
    let root = Path::new("/work");
    let linked = link_title_path(
        crate::approval_call_title(&read_long, Some(root)),
        &read_long,
        Some(root),
        true,
    );
    let arg_line = text::line(trim_leading_separator(&linked.spans[1..]));
    let wrapped = text::wrap_lines(&[arg_line], 36);
    assert!(wrapped.len() >= 2, "long linked path wraps: {wrapped:?}");
    for row in &wrapped {
        for span in &row.spans {
            if span.content.contains("\x1b]8;;file://") {
                assert!(
                    span.content.ends_with("\x1b]8;;\x1b\\"),
                    "each wrapped hyperlink piece closes its OSC 8 link: {:?}",
                    span.content
                );
            }
        }
    }

    // Short read card keeps its path and range on the top border when expanded, and drops the hide
    // control on copy.
    let read_short = with_output(
        tool_detail(
            "read",
            json!({"path": "src/lib.rs", "offset": 1, "limit": 10}),
        ),
        "fn main() {}",
    );
    let expanded = render(&read_short, true, false, 80, None, "Ctrl+O");
    let rows = card_texts(&expanded);
    assert_eq!(rows[0], "read src/lib.rs:1-10 · − Hide details");
    let copy_rows = expanded.iter().map(text::copy_row_text).collect::<Vec<_>>();
    let copied = text::copied_text(copy_rows.iter().map(|row| (row.as_str(), row.clone())));
    assert_eq!(copied.trim_end(), "read src/lib.rs:1-10\nfn main() {}");
}
