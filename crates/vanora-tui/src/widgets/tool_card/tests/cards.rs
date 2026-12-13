use serde_json::json;

use crate::{display_width, widgets::init_test_theme};

use super::super::*;
use super::{card_texts, failed, running, texts, tool_detail, with_output};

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
    assert_eq!(copied.trim_end(), "bash\na\nb", "{copied:?}");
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
