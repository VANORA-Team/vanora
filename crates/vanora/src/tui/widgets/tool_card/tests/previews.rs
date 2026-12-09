use serde_json::json;

use crate::tui::{display_width, widgets::init_test_theme};

use super::super::{previews::collapsed_read_preview, *};
use super::{card_texts, failed, running, text_of, texts, tool_detail, with_output};

#[test]
fn collapsed_read_preview_summarises_instead_of_printing_the_body() {
    init_test_theme();
    let detail = with_output(
        tool_detail("read", json!({"path": "src/lib.rs"})),
        "line 1\nline 2",
    );
    let (preview, notice) = collapsed_read_preview(&detail, "Ctrl+O", theme::fg("toolOutput"));

    assert_eq!(texts(&preview), ["2 lines · 13B · ctrl+o to view"]);
    assert!(notice.is_none());

    let one = with_output(tool_detail("read", json!({"path": "a.txt"})), "x");
    assert_eq!(
        texts(&collapsed_read_preview(&one, "Ctrl+O", theme::fg("toolOutput")).0),
        ["1 line · 1B · ctrl+o to view"]
    );
}

#[test]
fn collapsed_read_preview_strips_continuation_notice_and_marks_truncation() {
    init_test_theme();
    let sliced = with_output(
        tool_detail(
            "read",
            json!({"path": "src/session.rs", "offset": 10, "limit": 3}),
        ),
        "line 10\nline 11\n\n\n[42 more lines in file. Use offset=13 to continue.]",
    );
    let (preview, notice) = collapsed_read_preview(&sliced, "Ctrl+O", theme::fg("toolOutput"));
    assert!(notice.is_none());
    assert_eq!(
        texts(&preview),
        ["3 lines · 16B · ctrl+o to view"],
        "a trailing blank line inside a limited slice still counts as a line"
    );

    let mut truncated = with_output(
        tool_detail("read", json!({"path": "src/session.rs"})),
        "line 1\nline 2\n\n[Showing lines 1-2 of 5000. Use offset=3 to continue.]",
    );
    truncated.result_details = Some(json!({
        "truncation": { "truncated": true, "omittedLines": 4998 }
    }));
    let (preview, _) = collapsed_read_preview(&truncated, "Ctrl+O", theme::fg("toolOutput"));
    assert_eq!(
        texts(&preview),
        ["2 lines · 13B · truncated · ctrl+o to view"]
    );
    assert!(
        preview[0]
            .spans
            .iter()
            .any(|span| span.content == "truncated" && span.style == theme::fg("warning")),
        "the truncation marker paints in the warning color: {:?}",
        preview[0].spans
    );
}

#[test]
fn collapsed_read_preview_handles_empty_running_and_image_reads() {
    init_test_theme();
    let running_read = running(tool_detail("read", json!({"path": "src/lib.rs"})));
    let card = render_card(&running_read, CardView::default(), 80, None, "Ctrl+O");
    assert_eq!(card_texts(&card.lines), ["read src/lib.rs", ""]);
    assert!(!card.scrollable);

    let empty_file = with_output(tool_detail("read", json!({"path": "empty.txt"})), "");
    let card = render_card(&empty_file, CardView::default(), 80, None, "Ctrl+O");
    assert_eq!(
        card_texts(&card.lines),
        ["read empty.txt", "0 lines · 0B", ""]
    );
    assert!(!card.scrollable);

    let plain_image = with_output(
        tool_detail("read", json!({"path": "shot.png"})),
        "Read image file [image/png]",
    );
    let card = render_card(&plain_image, CardView::default(), 80, None, "Ctrl+O");
    assert_eq!(
        card_texts(&card.lines),
        ["read shot.png", "Read image file [image/png]", ""]
    );
    assert!(!card.scrollable);

    let mut preview_image = plain_image;
    preview_image.output =
        Some("Read image file [image/png]\n[Image resized from 1200x2670 to 899x2000.]".to_owned());
    preview_image
        .image_previews
        .push(crate::tui::ImagePreview::notice(
            "Image preview · image/png · 6×4",
        ));
    let card = render_card(&preview_image, CardView::default(), 80, None, "Ctrl+O");
    assert_eq!(
        card_texts(&card.lines),
        [
            "read shot.png",
            "Read image file [image/png]",
            "[Image resized from 1200x2670 to 899x2000.]",
            "Image preview · image/png · 6×4",
            ""
        ]
    );
    assert!(!card.scrollable);
    let expanded = render_card(
        &preview_image,
        CardView {
            show_details: true,
            ..CardView::default()
        },
        80,
        None,
        "Ctrl+O",
    );
    assert_eq!(expanded.lines, card.lines);
}

#[test]
fn collapsed_read_card_summarises_success_and_opens_a_highlighted_viewport() {
    init_test_theme();
    let read = with_output(
        tool_detail("read", json!({"path": "src/lib.rs"})),
        "fn main() {\n    let x = 1;\n}",
    );
    let collapsed = render_card(&read, CardView::default(), 80, None, "Ctrl+O");
    assert_eq!(
        card_texts(&collapsed.lines),
        ["read src/lib.rs", "3 lines · 28B · ctrl+o to view", ""]
    );
    assert!(
        collapsed.scrollable,
        "a successful read opens into a viewport"
    );

    let opened = render_card(
        &read,
        CardView {
            show_details: false,
            focused: false,
            viewport: Some(None),
            viewport_focused: true,
            image_cell_size: None,
        },
        80,
        None,
        "Ctrl+O",
    );
    assert!(opened.viewport.is_some());
    let rows = card_texts(&opened.lines);
    assert_eq!(rows[0], "read src/lib.rs");
    assert_eq!(
        rows[1].trim_end_matches(['│', '┃']).trim_end(),
        "fn main() {"
    );
    assert_eq!(
        rows[2].trim_end_matches(['│', '┃']).trim_end(),
        "    let x = 1;"
    );
    assert_eq!(rows[3].trim_end_matches(['│', '┃']).trim_end(), "}");
    assert!(
        rows[1].ends_with('┃'),
        "the viewport paints its scrollbar: {rows:?}"
    );
    assert!(
        opened.lines[1]
            .spans
            .iter()
            .any(|span| span.content == "fn" && span.style.fg == theme::fg("syntaxKeyword").fg),
        "the viewport keeps the read syntax highlighting: {:?}",
        opened.lines[1].spans
    );

    let failed_read = failed(with_output(
        tool_detail("read", json!({"path": "src/lib.rs"})),
        "ENOENT: no such file",
    ));
    assert_eq!(
        card_texts(&render(&failed_read, false, false, 80, None, "Ctrl+O")),
        ["read src/lib.rs", "ENOENT: no such file", ""]
    );
}
#[test]
fn collapsed_read_preview_limits_errors_to_ten_lines() {
    init_test_theme();
    let output = (1..=12)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let detail = failed(with_output(
        tool_detail("read", json!({"path": "notes.md"})),
        &output,
    ));
    let (preview, notice) = collapsed_read_preview(&detail, "Ctrl+O", theme::fg("error"));

    assert_eq!(
        texts(&preview),
        ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]
    );
    assert_eq!(
        notice.as_deref(),
        Some("... (2 more lines, Ctrl+O to expand)")
    );
}

#[test]
fn collapsed_read_preview_highlights_a_known_extension() {
    init_test_theme();
    let detail = failed(with_output(
        tool_detail("read", json!({"path": "src/main.rs"})),
        "fn main() {\n    let answer = 42;\n}",
    ));
    let (preview, notice) = collapsed_read_preview(&detail, "Ctrl+O", theme::fg("error"));

    assert!(notice.is_none());
    assert_eq!(
        texts(&preview),
        ["fn main() {", "    let answer = 42;", "}"]
    );
    assert!(
        preview[0]
            .spans
            .iter()
            .any(|span| span.content == "fn" && span.style == theme::fg("syntaxKeyword")),
        "the keyword keeps its syntax colour: {:?}",
        preview[0].spans
    );
}

#[test]
fn collapsed_read_preview_keeps_plain_rows_for_unknown_extensions() {
    init_test_theme();
    let detail = failed(with_output(
        tool_detail("read", json!({"path": "notes.md"})),
        "fn main() {\n}",
    ));
    let (preview, _) = collapsed_read_preview(&detail, "Ctrl+O", theme::fg("error"));

    assert_eq!(texts(&preview), ["fn main() {", "}"]);
    assert!(
        preview
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style == theme::fg("error")),
        "an unknown extension keeps the plain output colour"
    );
}
#[test]
fn collapsed_write_preview_summarises_instead_of_printing_the_body() {
    init_test_theme();
    let content = (1..=13)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n\n";
    let detail = tool_detail("write", json!({"path": "out.txt", "content": content}));
    let (preview, notice) = collapsed_write_preview(&detail, "Ctrl+O");

    assert_eq!(texts(&preview), ["13 lines · 31B · ctrl+o to view"]);
    assert_eq!(notice, None);
    let one = tool_detail("write", json!({"path": "a.txt", "content": "x"}));
    assert_eq!(
        texts(&collapsed_write_preview(&one, "Ctrl+O").0),
        ["1 line · 1B · ctrl+o to view"]
    );
}
#[test]
fn collapsed_edit_preview_marks_removed_and_added_lines() {
    init_test_theme();
    let input = json!({
        "path": "src/lib.rs",
        "oldText": "fn old() {\n    // gone\n}",
        "newText": "fn old() {\n    // kept\n}"
    });
    let lines = collapsed_edit_preview(&input, "Ctrl+O");

    assert_eq!(
        texts(&lines),
        [" fn old() {", "-    // gone", "+    // kept", " }"]
    );
    assert_eq!(lines[0].spans[0].style, theme::fg("toolDiffContext"));
    assert_eq!(lines[1].spans[0].style, theme::fg("toolDiffRemoved"));
    assert_eq!(lines[2].spans[0].style, theme::fg("toolDiffAdded"));
}

#[test]
fn collapsed_edit_preview_reads_the_edits_array() {
    init_test_theme();
    let input = json!({
        "path": "src/lib.rs",
        "edits": [
            {"oldText": "a", "newText": "b"},
            {"oldText": "c", "newText": "d"}
        ]
    });
    let lines = collapsed_edit_preview(&input, "Ctrl+O");

    assert_eq!(texts(&lines), ["-a", "+b", "-c", "+d"]);
}

#[test]
fn collapsed_edit_preview_caps_at_twelve_rows() {
    init_test_theme();
    let content = (1..=20)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let input = json!({"path": "out.txt", "oldText": "", "newText": content});
    let lines = collapsed_edit_preview(&input, "Ctrl+O");

    assert_eq!(lines.len(), 13);
    assert_eq!(text_of(&lines[0]), "+1");
    assert_eq!(text_of(&lines[11]), "+12");
    assert_eq!(text_of(&lines[12]), "... (8 more lines, Ctrl+O to expand)");
}

#[test]
fn collapsed_edit_preview_needs_a_path_and_a_change() {
    init_test_theme();
    assert!(
        collapsed_edit_preview(&json!({"oldText": "a", "newText": "b"}), "Ctrl+O").is_empty(),
        "a missing path has no preview"
    );
    assert!(
        collapsed_edit_preview(
            &json!({"path": "src/lib.rs", "oldText": "a", "newText": "a"}),
            "Ctrl+O"
        )
        .is_empty(),
        "an unchanged replacement has no diff rows"
    );
}

#[test]
fn running_edit_card_previews_the_input_diff() {
    init_test_theme();
    let detail = running(tool_detail(
        "edit",
        json!({"path": "src/lib.rs", "oldText": "old", "newText": "new"}),
    ));
    let lines = render(&detail, false, false, 80, None, "Ctrl+O");

    assert_eq!(card_texts(&lines), ["edit src/lib.rs", "-old", "+new", ""]);
}

#[test]
fn running_edit_card_prefers_the_server_preview_diff() {
    init_test_theme();
    let mut detail = running(tool_detail(
        "edit",
        json!({"path": "src/lib.rs", "oldText": "old", "newText": "new"}),
    ));
    detail.preview_details = Some(json!({
        "diff": "-server\n+server",
        "editDiff": {
            "path": "src/lib.rs",
            "replacementCount": 1,
            "addedLines": 1,
            "removedLines": 1
        }
    }));
    let lines = render(&detail, false, false, 80, None, "Ctrl+O");
    let rows = card_texts(&lines);

    assert!(
        rows.iter().all(|row| !row.contains("-old")),
        "the input preview does not repeat the server diff: {rows:?}"
    );
    assert!(rows.iter().any(|row| row.contains("-server")));
    assert!(rows.iter().any(|row| row.contains("+server")));
}
#[test]
fn expanded_read_card_shows_the_whole_highlighted_output() {
    init_test_theme();
    let body = format!(
        "fn main() {{\n{}",
        (1..=30)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let detail = with_output(tool_detail("read", json!({"path": "src/main.rs"})), &body);
    let lines = render(&detail, true, false, 80, None, "Ctrl+O");
    let rows = card_texts(&lines);

    assert!(
        rows.iter().any(|row| row == "30"),
        "the expanded card keeps every row: {rows:?}"
    );
    assert!(!rows.iter().any(|row| row.contains("more lines")));
    assert!(rows.iter().any(|row| row == "fn main() {"));
    assert!(
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.content == "fn" && span.style.fg == theme::fg("syntaxKeyword").fg),
        "the expanded body keeps the read highlighting"
    );
}

#[test]
fn expanded_read_card_keeps_continuation_notice_muted() {
    init_test_theme();
    let detail = with_output(
        tool_detail(
            "read",
            json!({"path": "src/main.rs", "offset": 1, "limit": 1}),
        ),
        "fn main() {}\n\n[40 more lines in file. Use offset=2 to continue.]",
    );
    let lines = render(&detail, true, false, 80, None, "Ctrl+O");
    let rows = card_texts(&lines);
    assert_eq!(
        rows,
        [
            "read · − Hide details",
            "fn main() {}",
            "",
            "[40 more lines in file. Use offset=2 to continue.]",
            "",
        ]
    );
    let notice_span = lines[3]
        .spans
        .iter()
        .find(|span| span.content.contains("40 more lines"))
        .expect("the continuation notice row");
    assert_eq!(notice_span.style.fg, theme::fg("muted").fg);
}

#[test]
fn expanded_failed_read_card_shows_the_whole_error() {
    init_test_theme();
    let output = (1..=30)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let detail = failed(with_output(
        tool_detail("read", json!({"path": "notes.md"})),
        &output,
    ));
    let lines = render(&detail, true, false, 80, None, "Ctrl+O");
    let rows = card_texts(&lines);

    assert!(rows.iter().any(|row| row == "30"), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains("more lines")));
    assert_eq!(lines[1].spans[1].style.fg, theme::fg("error").fg);
}

#[test]
fn expanded_edit_card_shows_the_diff_without_the_result_line() {
    init_test_theme();
    let mut detail = with_output(
        tool_detail(
            "edit",
            json!({"path": "src/lib.rs", "oldText": "old", "newText": "new"}),
        ),
        "Successfully replaced 1 occurrence(s)",
    );
    detail.preview_details = Some(json!({
        "diff": "-old\n+new",
        "editDiff": {
            "path": "src/lib.rs",
            "replacementCount": 1,
            "addedLines": 1,
            "removedLines": 1
        }
    }));
    let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

    assert!(rows.iter().any(|row| row == "-old"), "{rows:?}");
    assert!(rows.iter().any(|row| row == "+new"), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains("Successfully")));
    assert!(!rows.iter().any(|row| row.contains("Input:")));
}

#[test]
fn expanded_edit_card_falls_back_to_the_result_without_a_diff() {
    init_test_theme();
    let detail = with_output(
        tool_detail(
            "edit",
            json!({"path": "src/lib.rs", "oldText": "a", "newText": "b"}),
        ),
        "No changes made to src/lib.rs",
    );
    let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

    assert!(
        rows.iter()
            .any(|row| row == "No changes made to src/lib.rs"),
        "{rows:?}"
    );
    assert!(!rows.iter().any(|row| row.contains("Input:")));
}

#[test]
fn expanded_write_card_shows_the_whole_file_body() {
    init_test_theme();
    let content = (1..=15)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n\n";
    let detail = with_output(
        tool_detail("write", json!({"path": "out.txt", "content": content})),
        "Successfully wrote to out.txt",
    );
    let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

    assert!(rows.iter().any(|row| row == "15"), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains("more lines")));
    assert!(!rows.iter().any(|row| row.contains("Input:")));
}

#[test]
fn expanded_write_error_card_shows_the_error_text() {
    init_test_theme();
    let detail = failed(with_output(
        tool_detail("write", json!({"path": "out.txt", "content": "body"})),
        "permission denied\nsecond row",
    ));
    let lines = render(&detail, true, false, 80, None, "Ctrl+O");
    let rows = card_texts(&lines);

    assert_eq!(rows[1], "permission denied");
    assert_eq!(rows[2], "second row");
    assert_eq!(lines[1].spans[1].style.fg, theme::fg("error").fg);
    assert!(
        !rows.iter().any(|row| row == "body"),
        "a failed write paints no file body: {rows:?}"
    );
}

#[test]
fn collapsed_bash_preview_keeps_last_five_logical_lines() {
    init_test_theme();
    let (preview, notice) =
        collapsed_bash_preview("1\n2\n3\n4\n5\n6\n7", 80, "Ctrl+O", theme::fg("toolOutput"));

    assert_eq!(texts(&preview), ["3", "4", "5", "6", "7"]);
    assert_eq!(
        notice.as_deref(),
        Some("... (2 earlier lines, Ctrl+O to expand)")
    );
}

#[test]
fn collapsed_bash_preview_counts_wrapped_visual_lines() {
    init_test_theme();
    let (preview, notice) = collapsed_bash_preview(
        "abcdefghi\n2\n3\n4\n5\n6",
        4,
        "Ctrl+O",
        theme::fg("toolOutput"),
    );

    assert_eq!(texts(&preview), ["2", "3", "4", "5", "6"]);
    assert_eq!(
        notice.as_deref(),
        Some("... (3 earlier lines, Ctrl+O to expand)")
    );
}

/// The preview wraps only the rows it shows and counts the rest, so it has to show and count
/// exactly what wrapping every row of the output does.
#[test]
fn collapsed_bash_preview_matches_wrapping_every_row() {
    init_test_theme();
    let style = theme::fg("toolOutput");
    let wrap_every_row = |output: &str, width: usize| {
        let rows = output
            .lines()
            .map(|row| text::line(vec![text::span(Style::new(), sanitize_terminal_text(row))]))
            .collect::<Vec<_>>();
        let visual = text::wrap_lines(&rows, width);
        let omitted = visual.len().saturating_sub(5);
        (texts(&visual[omitted..]), omitted)
    };
    let long = "word ".repeat(40);
    let outputs = [
        "one line".to_owned(),
        "a\nb\n".to_owned(),
        "\n\n\n".to_owned(),
        format!("{long}\nshort\n{long}"),
        format!("short\n{long}"),
        (0..50)
            .map(|row| format!("line {row}"))
            .collect::<Vec<_>>()
            .join("\n"),
        format!(
            "{}\n{long}\n日本語のテキスト{long}\ttab\x07bell\r\nend\r\n",
            "x".repeat(100)
        ),
        "αβγ δεζ ηθι\nκλμ\n".repeat(10),
    ];
    for output in &outputs {
        for width in [0, 1, 3, 10, 37, 80] {
            let (preview, notice) = collapsed_bash_preview(output, width, "Ctrl+O", style);
            let (expected, omitted) = wrap_every_row(output, width);
            assert_eq!(texts(&preview), expected, "{output:?} at width {width}");
            assert_eq!(
                notice,
                (omitted > 0).then(|| format!("... ({omitted} earlier lines, Ctrl+O to expand)")),
                "{output:?} at width {width}"
            );
        }
    }
}
#[test]
fn collapsed_search_preview_respects_pi_line_limits() {
    init_test_theme();
    let output = (1..=25)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let (preview, notice) =
        collapsed_search_preview(&output, 20, "Ctrl+O", theme::fg("toolOutput"));
    assert_eq!(preview.len(), 20);
    assert_eq!(text_of(&preview[0]), "1");
    assert_eq!(text_of(&preview[19]), "20");
    assert_eq!(
        notice.as_deref(),
        Some("... (5 more lines, Ctrl+O to expand)")
    );

    let (preview, notice) =
        collapsed_search_preview(&output, 15, "Ctrl+O", theme::fg("toolOutput"));
    assert_eq!(preview.len(), 15);
    assert_eq!(
        notice.as_deref(),
        Some("... (10 more lines, Ctrl+O to expand)")
    );
}
#[test]
fn collapsed_bash_card_hints_only_the_lines_it_hides() {
    init_test_theme();
    let bash = |output: &str| {
        with_output(
            tool_detail("bash", json!({"command": "cargo test"})),
            output,
        )
    };

    let hidden = render(
        &bash("1\n2\n3\n4\n5\n6\n7\n8"),
        false,
        false,
        80,
        None,
        "Ctrl+O",
    );
    assert_eq!(
        card_texts(&hidden),
        [
            "$ cargo test",
            "... (3 earlier lines, Ctrl+O to expand)",
            "4",
            "5",
            "6",
            "7",
            "8",
            "",
        ]
    );

    assert_eq!(
        display_width(&texts(&hidden)[2]),
        80,
        "the notice row fills the frame"
    );
    assert_eq!(hidden[1].spans[1].style.fg, theme::fg("muted").fg);

    let complete = render(&bash("1\n2\n3"), false, false, 80, None, "Ctrl+O");
    assert_eq!(card_texts(&complete), ["$ cargo test", "1", "2", "3", ""]);
}
#[test]
fn expanded_search_and_list_cards_show_the_whole_output() {
    init_test_theme();
    let output = (1..=25)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    for (name, input) in [
        ("grep", json!({"pattern": "fn main", "path": "crates"})),
        ("find", json!({"pattern": "*.rs", "path": "src"})),
        ("ls", json!({"path": "docs"})),
    ] {
        let detail = with_output(tool_detail(name, input), &output);
        let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));
        assert!(
            rows.iter().any(|row| row == "25"),
            "{name} keeps every row: {rows:?}"
        );
        assert!(
            !rows
                .iter()
                .any(|row| row.contains("more lines") || row.contains("Input:")),
            "{name}: {rows:?}"
        );
    }
}

#[test]
fn expanded_bash_card_shows_the_whole_output_and_its_timer() {
    init_test_theme();
    let output = (1..=12)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let mut detail = with_output(
        tool_detail("bash", json!({"command": "cargo test"})),
        &output,
    );
    detail.duration_ms = Some(4200);
    let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

    assert_eq!(rows[0], "bash · − Hide details");
    assert_eq!(rows[1], "1");
    assert_eq!(rows[12], "12");
    assert_eq!(
        rows[13], "Took 4.2s",
        "the timer rides on the bottom border"
    );
    assert_eq!(rows.len(), 14);
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("earlier lines") || row.contains("Input:"))
    );
}
#[test]
fn tool_durations_use_pis_seconds_minutes_hours_format() {
    init_test_theme();

    assert_eq!(format_tool_duration(4200), "4.2s");
    assert_eq!(format_tool_duration(90_000), "1m 30s");
    assert_eq!(format_tool_duration(7_384_000), "2h 3m 4s");
    assert_eq!(format_tool_duration(0), "0.0s");
    assert_eq!(
        format_tool_duration(59_900),
        "59.9s",
        "the last second below a minute still keeps its tenth"
    );
}

#[test]
fn bash_card_ends_with_pis_timer_line() {
    init_test_theme();
    let bash = || with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");

    let mut took = bash();
    took.duration_ms = Some(4200);
    assert_eq!(
        card_texts(&render(&took, false, false, 80, None, "Ctrl+O")),
        ["$ cargo test", "ok", "Took 4.2s"],
        "the timer rides on the bottom border"
    );
    let expanded = card_texts(&render(&took, true, false, 80, None, "Ctrl+O"));
    assert_eq!(expanded.last().map(String::as_str), Some("Took 4.2s"));
    assert_eq!(expanded[expanded.len() - 2], "ok");

    let mut elapsed = running(bash());
    elapsed.duration_ms = Some(90_000);
    assert_eq!(
        card_texts(&render(&elapsed, false, false, 80, None, "Ctrl+O")),
        ["$ cargo test", "ok", "Elapsed 1m 30s"]
    );

    let mut read = with_output(tool_detail("read", json!({"path": "src/lib.rs"})), "text");
    read.duration_ms = Some(4200);
    for show_details in [false, true] {
        let rows = card_texts(&render(&read, show_details, false, 80, None, "Ctrl+O"));
        assert!(
            !rows.iter().any(|row| row.contains("Took"))
                && !rows.iter().any(|row| row.contains("Elapsed")),
            "only bash reports a duration: {rows:?}"
        );
    }
}
#[test]
fn the_todo_preview_shows_the_active_form_while_a_step_runs() {
    let input = json!({"todos": [
        {"title": "Run the tests", "activeForm": "Running the tests", "status": "in_progress"},
        {"title": "Write the note", "status": "pending"}
    ]});
    let (lines, omitted) =
        collapsed_todo_list_preview(&input, Style::default()).expect("the checklist renders");
    let rows = texts(&lines);
    assert_eq!(rows[0], "Plan 0/2 completed");
    assert_eq!(
        rows[1], "▸ Running the tests",
        "the running step is marked and read the way the pinned plan shows it"
    );
    assert_eq!(rows[2], "○ Write the note");
    assert_eq!(omitted, 0);
}

#[test]
fn the_todo_preview_keeps_five_steps_and_counts_the_rest() {
    let todos = (1..=7)
        .map(|index| json!({"title": format!("Step {index}"), "status": "pending"}))
        .collect::<Vec<_>>();
    let (lines, omitted) = collapsed_todo_list_preview(&json!({"todos": todos}), Style::default())
        .expect("the checklist renders");
    assert_eq!(lines.len(), 6, "a heading and five steps");
    assert_eq!(omitted, 2);
}
#[test]
fn background_bash_card_tracks_running_then_settled_state_and_write_stdin_title() {
    init_test_theme();
    let mut transcript = crate::tui::Transcript::default();
    transcript.record_tool_start(
        "call-bg".to_owned(),
        "bash".to_owned(),
        json!({"command": "cargo test --workspace"}),
    );
    transcript.record_tool_end(
        "call-bg",
        "compiling...\n\nProcess running with session ID cmd-99-0. An exit notification will arrive in this session."
            .to_owned(),
        false,
        Some(10_000),
        Some(json!({"sessionId": "cmd-99-0", "status": "running", "completionNotification": true})),
    );

    let bg_detail = transcript.tool_details.values().next().unwrap();
    let rendered = render(bg_detail, false, false, 70, None, "Ctrl+O");
    assert!(
        texts(&rendered)[0].starts_with("╭─ ● "),
        "background running bash must use ● instead of ✓: {:?}",
        texts(&rendered)
    );
    let rows = card_texts(&rendered);
    assert_eq!(rows[0], "$ cargo test --workspace");
    assert_eq!(rows[1], "compiling...");
    assert_eq!(rows.last().unwrap(), "Running in background");

    transcript.record_tool_start(
        "call-poll".to_owned(),
        "write_stdin".to_owned(),
        json!({"sessionId": "cmd-99-0"}),
    );
    transcript.record_tool_end(
        "call-poll",
        "test failed\n\nProcess exited with code 101".to_owned(),
        true,
        None,
        Some(json!({"sessionId": "cmd-99-0", "status": "exited", "exitCode": 101})),
    );

    let poll_detail = transcript.tool_details.get(&2).unwrap();
    let poll_collapsed = card_texts(&render(poll_detail, false, false, 70, None, "Ctrl+O"));
    assert_eq!(poll_collapsed[0], "bash (output) · cargo test --workspace");
    assert!(
        !poll_collapsed.iter().any(|row| row.contains("cmd-99-0")),
        "{poll_collapsed:?}"
    );
    let poll_expanded = card_texts(&render(poll_detail, true, false, 70, None, "Ctrl+O"));
    assert!(
        !poll_expanded
            .iter()
            .any(|row| row.contains("[Tool details:")),
        "internal process metadata must not dump raw JSON: {poll_expanded:?}"
    );

    let settled_bg = transcript.tool_details.get(&1).unwrap();
    let settled_lines = render(settled_bg, false, false, 70, None, "Ctrl+O");
    assert!(
        texts(&settled_lines)[0].starts_with("╭─ ✗ "),
        "settled non-zero background bash card must flip to ✗: {:?}",
        texts(&settled_lines)
    );
    assert!(
        !transcript.sync_background_processes(&[crate::runtime::BackgroundProcessSnapshot {
            session_id: "cmd-99-0".to_owned(),
            command: "cargo test --workspace".to_owned(),
            working_directory: "/tmp".to_owned(),
            status: crate::runtime::BackgroundProcessStatus::Exited,
            exit_code: Some(101),
            timed_out: false,
            started_at_ms: 1,
            ended_at_ms: Some(2),
            output_preview: "test failed".to_owned(),
        }])
    );
}
