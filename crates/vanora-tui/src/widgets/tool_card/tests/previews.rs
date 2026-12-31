use serde_json::json;

use crate::widgets::init_test_theme;

use super::super::*;
use super::{card_texts, failed, running, texts, tool_detail, with_output};

#[test]
fn session_search_card_shows_the_query_and_keeps_source_ids_in_details() {
    init_test_theme();
    let search = |output: &str| {
        with_output(
            tool_detail("session_search", json!({"query": "编译错误", "limit": 4})),
            output,
        )
    };
    let empty = render_card(&search("[]"), CardView::default(), 80, None, "F3");
    let rows = card_texts(&empty.lines);
    assert!(
        rows[0].contains("编译错误") && rows[0].contains('4'),
        "{rows:?}"
    );
    assert!(rows[1].chars().any(char::is_alphabetic), "{rows:?}");
    assert!(!empty.scrollable);

    let session = vanora_core::runtime::SessionId::new();
    let entries = (1..=4)
        .map(|index| {
            json!({
                "sessionId": session, "entryId": vanora_core::runtime::EntryId::new(),
                "sessionName": "Build fixes", "createdAtMs": 123456, "role": "user",
                "snippet": format!("排查编译错误 {index}")
            })
        })
        .collect::<Vec<_>>();
    let search_result = search(&serde_json::to_string(&entries).unwrap());
    let preview = render_card(&search_result, CardView::default(), 80, None, "F3");
    let rows = card_texts(&preview.lines);
    assert!(
        rows[1].contains("Build fixes") && rows[1].contains("排查编译错误 1"),
        "{rows:?}"
    );
    assert!(!rows.iter().any(|row| row.contains("排查编译错误 4")));
    assert!(!rows.iter().any(|row| row.contains(&session.to_string())));
    assert!(preview.scrollable);
    let expanded = card_texts(&render(&search_result, true, false, 100, None, "F3")).join("\n");
    assert!(expanded.contains("排查编译错误 4"));
    assert!(expanded.contains(&session.to_string()));
    assert!(expanded.contains(entries[3]["entryId"].as_str().unwrap()));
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
fn copying_a_wrapped_edit_preview_keeps_the_logical_diff_line() {
    init_test_theme();
    let detail = running(tool_detail(
        "edit",
        json!({
            "path": "notes.txt",
            "oldText": "",
            "newText": "\x1b[31mnew words keep wrapping past the edge"
        }),
    ));
    let width = 24;
    let card = render(&detail, false, false, width, None, "Ctrl+O");
    assert!(card.iter().all(|row| text::line_width(row) <= width));

    let rows = card.iter().map(text::copy_row_text).collect::<Vec<_>>();
    let copied = text::copied_text(rows.iter().map(|row| (row.as_str(), row.clone())));
    assert_eq!(
        copied.trim_end(),
        "edit notes.txt\n+new words keep wrapping past the edge"
    );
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

    let rust_write = with_output(
        tool_detail(
            "write",
            json!({"path": "src/new.rs", "content": "pub fn greet() -> &'static str {\n    \"hi\"\n}\n"}),
        ),
        "Successfully wrote to src/new.rs",
    );
    let rust_lines = render(&rust_write, true, false, 80, None, "Ctrl+O");
    assert!(
        rust_lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.content == "fn" && span.style.fg == theme::fg("syntaxKeyword").fg),
        "expanded write highlights Rust files by extension: {:?}",
        texts(&rust_lines)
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
            .map(|row| text::ansi_line(row, Style::new()))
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

/// A command that colours its own output (`cargo fmt --check` paints its diff red and green) has
/// to paint those rows in those colours, and the escape sequences that carry them are framing: a
/// row must keep neither the sequence nor the parameter bytes a per-character reading leaves.
#[test]
fn bash_card_paints_a_coloured_diff_without_its_escape_codes() {
    init_test_theme();
    let output = "\u{1b}[31m-    }\n\u{1b}(B\u{1b}[m\u{1b}[32m+        \"symlink\" => std::os::unix::fs::symlink(\n\u{1b}(B\u{1b}[m\u{1b}[32m+            \"/etc/hostname\",\n";
    let detail = with_output(
        tool_detail("bash", json!({"command": "cargo fmt --all -- --check"})),
        output,
    );
    let rows = render(&detail, false, false, 100, None, "Ctrl+O");
    let added = "+        \"symlink\" => std::os::unix::fs::symlink(";

    assert_eq!(
        card_texts(&rows),
        [
            "$ cargo fmt --all -- --check",
            "-    }",
            added,
            "+            \"/etc/hostname\",",
            ""
        ]
    );
    let colour_of = |row: &str| {
        rows.iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content == row)
            .expect("the row is painted")
            .style
            .fg
    };
    assert_eq!(
        colour_of("-    }"),
        Some(ratatui::style::Color::Indexed(1)),
        "the removed row keeps the red the command asked for"
    );
    assert_eq!(
        colour_of(added),
        Some(ratatui::style::Color::Indexed(2)),
        "the added row keeps the green the command asked for"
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
fn ps_card_shows_its_process_list_without_arguments() {
    init_test_theme();
    let detail = with_output(
        tool_detail("ps", json!({})),
        "Background shell processes (1 running, 0 exited):\n- cmd-1  running  12s  cargo test",
    );
    let expanded = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));
    assert!(
        expanded
            .iter()
            .any(|row| row.contains("Background shell processes")),
        "{expanded:?}"
    );
    assert!(
        !expanded.iter().any(|row| row.contains("Input:")),
        "ps takes no arguments, so its expanded card shows the result: {expanded:?}"
    );
    assert!(
        !expanded.iter().any(|row| row.contains("[Tool details:")),
        "the process list is the result, not a second details dump: {expanded:?}"
    );
    let collapsed = card_texts(&render(&detail, false, false, 80, None, "Ctrl+O"));
    assert!(
        collapsed
            .iter()
            .any(|row| row.contains("Background shell processes")),
        "{collapsed:?}"
    );
}

#[test]
fn background_bash_card_tracks_running_then_settled_state_and_write_stdin_title() {
    init_test_theme();
    let mut transcript = crate::Transcript::default();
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

    // An earlier read can report a running process before a later read observes its exit.
    transcript.record_tool_start(
        "call-early".to_owned(),
        "write_stdin".to_owned(),
        json!({"sessionId": "cmd-99-0"}),
    );
    transcript.record_tool_end(
        "call-early",
        "progress\n\nProcess running with session ID cmd-99-0".to_owned(),
        false,
        None,
        Some(json!({"sessionId": "cmd-99-0", "status": "running"})),
    );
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

    let early = &transcript.tool_details[&transcript.call_detail_ids["call-early"]];
    let early_rows = render(early, false, false, 70, None, "Ctrl+O");
    assert!(
        texts(&early_rows)[0].starts_with("╭─ ✗ "),
        "{:?}",
        texts(&early_rows)
    );
    assert_eq!(card_texts(&early_rows)[1], "progress");

    let poll_detail = &transcript.tool_details[&transcript.call_detail_ids["call-poll"]];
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
    assert!(!transcript.sync_background_processes(&[
        vanora_core::runtime::BackgroundProcessSnapshot {
            session_id: "cmd-99-0".to_owned(),
            command: "cargo test --workspace".to_owned(),
            working_directory: "/tmp".to_owned(),
            status: vanora_core::runtime::BackgroundProcessStatus::Exited,
            exit_code: Some(101),
            timed_out: false,
            started_at_ms: 1,
            ended_at_ms: Some(2),
            output_preview: "test failed".to_owned(),
        }
    ]));
}

#[test]
fn codemode_card_highlights_js_and_keeps_calls_after_completion() {
    init_test_theme();
    let code = [
        "const a = 1;",
        "const b = 2;",
        "const c = 3;",
        "const d = 4;",
        "const e = 5;",
        "const f = 6;",
        "const g = 7;",
        "return a + b + c + d + e + f + g;",
    ]
    .join("\n");
    let mut detail = with_output(tool_detail("codemode", json!({"code": code})), "28");
    detail.result_details = Some(json!({
        "calls": [
            {"name": "grep", "args": "foo", "status": "ok", "durationMs": 12}
        ]
    }));

    let collapsed = render_card(&detail, CardView::default(), 80, None, "Ctrl+O");
    assert!(
        collapsed.scrollable,
        "a folded codemode script marks the card scrollable"
    );
    let rows = card_texts(&collapsed.lines);
    assert_eq!(rows[0], "codemode · 8 lines", "{rows:?}");
    assert!(
        rows.iter().any(|row| row.contains("3 more code lines")),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("grep") && row.contains("12 ms")),
        "completed codemode cards keep inner tool call traces visible: {rows:?}"
    );
    assert!(
        collapsed
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.content == "const" && span.style.fg == theme::fg("syntaxKeyword").fg),
        "codemode code lines are JS syntax-highlighted"
    );

    let expanded = render(&detail, true, false, 80, None, "Ctrl+O");
    let expanded_rows = card_texts(&expanded);
    assert!(
        expanded_rows
            .iter()
            .any(|row| row.contains("return a + b + c + d + e + f + g;")),
        "{expanded_rows:?}"
    );
    assert!(
        expanded_rows.iter().any(|row| row == "28"),
        "{expanded_rows:?}"
    );
    assert!(
        !expanded_rows.iter().any(|row| row.contains("Input:")),
        "expanded codemode renders JS instead of escaped JSON input: {expanded_rows:?}"
    );
}

#[test]
fn agent_card_previews_steps_and_expands_readable_assignment() {
    init_test_theme();
    let batch = with_output(
        tool_detail(
            "agent",
            json!({
                "tasks": [
                    {"agent": "researcher", "task": "Inspect tool_card.rs\nCheck previews too"},
                    {"agent": "reviewer", "task": "Audit contrast"},
                    {"agent": "tester", "task": "Run vanora-tui tests"},
                    {"agent": "verifier", "task": "Check clippy"},
                    {"agent": "bench", "task": "Run perf_bench"}
                ]
            }),
        ),
        "All 5 agents completed.",
    );
    let collapsed = render_card(&batch, CardView::default(), 90, None, "Ctrl+O");
    assert!(collapsed.scrollable);
    let rows = card_texts(&collapsed.lines);
    assert!(
        rows.iter()
            .any(|row| row.contains("▸ researcher: Inspect tool_card.rs")),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("⋯ 1 more agents")),
        "{rows:?}"
    );

    let expanded_batch = card_texts(&render(&batch, true, false, 90, None, "Ctrl+O"));
    assert!(
        expanded_batch
            .iter()
            .any(|row| row.contains("Check previews too")),
        "{expanded_batch:?}"
    );
    assert!(
        expanded_batch.iter().any(|row| row.contains("▸ bench")),
        "{expanded_batch:?}"
    );
    assert!(
        !expanded_batch.iter().any(|row| row.contains("Input:")),
        "{expanded_batch:?}"
    );

    let single = with_output(
        tool_detail(
            "agent",
            json!({
                "agent": "fixer",
                "model": "sonnet",
                "cwd": "/work/crates/vanora-tui",
                "task": "Fix card contrast\nPreserve OSC8 links"
            }),
        ),
        "Done fixing cards.",
    );
    let expanded_single = card_texts(&render(
        &single,
        true,
        false,
        90,
        Some(Path::new("/work")),
        "Ctrl+O",
    ));
    assert!(
        expanded_single
            .iter()
            .any(|row| row.contains("model sonnet") && row.contains("cwd crates/vanora-tui")),
        "{expanded_single:?}"
    );
    assert!(
        expanded_single
            .iter()
            .any(|row| row == "Preserve OSC8 links"),
        "{expanded_single:?}"
    );
    assert!(
        expanded_single
            .iter()
            .any(|row| row == "Done fixing cards."),
        "{expanded_single:?}"
    );
    assert!(
        !expanded_single.iter().any(|row| row.contains("Input:")),
        "{expanded_single:?}"
    );
}
