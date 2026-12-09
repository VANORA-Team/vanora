//! The transcript render cache against the legacy renderer, thinking runs, tool detail
//! toggles and marker renumbering.

use super::*;

#[test]
fn transcript_prompt_rows_mark_the_first_band_row_of_each_user_message() {
    init_test_theme();
    let width = 20u16;
    let mut transcript = Transcript::default();
    append_user_transcript_message(
        &mut transcript,
        "first prompt long enough to wrap across several transcript rows",
        "",
    );
    transcript.begin_markdown();
    transcript.push_str("first reply\n");
    transcript.end_markdown();
    append_user_transcript_message(&mut transcript, "second prompt", "");
    transcript.begin_markdown();
    transcript.push_str("second reply\n");
    transcript.end_markdown();

    let app = test_app();
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, 40)).expect("test terminal");
    let mut frame = terminal.get_frame();
    let request = TranscriptRenderRequest {
        expanded: &app.expanded_tool_details,
        all_tool_details_expanded: app.all_tool_details_expanded,
        focused: None,
        width: usize::from(width),
        workspace_root: None,
        hide_thinking: false,
        toggled_thinking: &app.toggled_thinking_runs,
        summary_cards_expanded: false,
        toggled_summary_cards: &HashSet::new(),
        tool_details_key: "Ctrl+O",
    };
    let (bands, rows, hits) = transcript.with_rendered(&request, |rendered| {
        let bands = (0..rendered.line_count())
            .map(|index| rendered.line_is_band(index))
            .collect::<Vec<_>>();
        let rows = (0..rendered.line_count())
            .map(|index| line_text(rendered.line(index)))
            .collect::<Vec<_>>();
        let lines = TranscriptLines::with_cached(
            vec![text::line(vec![text::plain("header")])],
            rendered,
            Vec::new(),
        );
        let hits = draw_transcript_lines(
            &mut frame,
            &app,
            &lines,
            Some(rendered),
            TranscriptWindow {
                start_row: 0,
                rows: 40,
                left_pad: 0,
                image_cell_size: None,
                selectable: true,
                outer_width: None,
                viewport_offset: (0, 0),
            },
        );
        (bands, rows, hits)
    });

    // The window opens on one document row of its own, so a prompt row is that row past the
    // cached line the band starts on.
    let message_row = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .expect("the message row is rendered")
    };
    let first = message_row("first prompt");
    let second = message_row("second prompt");
    assert_eq!(
        hits.user_prompts,
        vec![first, second],
        "one prompt row per user message starts on its top padding row, in document rows"
    );
    assert!(
        bands[first - 1] && bands[second - 1],
        "both messages open with a blank band row above the text"
    );
    assert!(
        bands[first + 1..second].iter().any(|band| *band),
        "the first message's band covers more rows than the row it reports"
    );
    assert!(
        !bands[second - 2],
        "the reply between the messages is out of the band"
    );
}

#[test]
fn cached_user_prompt_lines_open_each_band_run() {
    init_test_theme();
    let mut transcript = Transcript::default();
    append_user_transcript_message(&mut transcript, "first prompt", "");
    transcript.begin_markdown();
    transcript.push_str("first reply\n");
    transcript.end_markdown();
    transcript.record_tool_start(
        "call-1".to_owned(),
        "bash".to_owned(),
        json!({ "command": "make" }),
    );
    append_user_transcript_message(&mut transcript, "second prompt", "");
    transcript.begin_markdown();
    transcript.push_str("second reply\n");
    transcript.end_markdown();

    let expanded = HashSet::new();
    let toggled = HashSet::new();
    let rendered = |transcript: &Transcript| {
        transcript.with_rendered(
            &TranscriptRenderRequest {
                expanded: &expanded,
                all_tool_details_expanded: false,
                focused: None,
                width: 40,
                workspace_root: None,
                hide_thinking: false,
                toggled_thinking: &toggled,
                summary_cards_expanded: false,
                toggled_summary_cards: &HashSet::new(),
                tool_details_key: "Ctrl+O",
            },
            |rendered| {
                let rows = (0..rendered.line_count())
                    .map(|index| line_text(rendered.line(index)))
                    .collect::<Vec<_>>();
                (rendered.user_prompt_lines().to_vec(), rows)
            },
        )
    };

    // One prompt line per user message, on the blank band row above its text.
    let prompt_lines = |rows: &[String]| {
        ["first prompt", "second prompt"]
            .map(|needle| {
                rows.iter()
                    .position(|row| row.contains(needle))
                    .expect("the message row is rendered")
                    - 1
            })
            .to_vec()
    };
    let (prompts, rows) = rendered(&transcript);
    assert_eq!(prompts, prompt_lines(&rows));

    // Finishing the tool card rebuilds only the blocks from it on, and the prompt on either
    // side of that block survives the partial refresh.
    transcript.record_tool_end("call-1", "built\n".to_owned(), false, Some(10), None);
    let (rebuilt, rows) = rendered(&transcript);
    assert_eq!(rebuilt, prompt_lines(&rows));
}

#[test]
fn ctrl_o_expands_all_tool_output_and_collapses_it_again() {
    init_test_theme();
    let mut app = test_app();
    let mut transcript = Transcript::default();
    push_tool_call(
        &mut transcript,
        "call-1",
        "one",
        "line one\nline two\nline three\nfourth output line\nline five\nline six\nline seven\nline eight\n",
    );
    push_tool_call(&mut transcript, "call-2", "two", "second tool output\n");
    app.transcript = transcript;

    app.toggle_all_tool_details();
    assert!(app.all_tool_details_expanded);
    assert_eq!(
        app.status,
        "Tool output: expanded · Ctrl+O to collapse · F4 browse calls"
    );
    let expanded_request = TranscriptRenderRequest {
        expanded: &app.expanded_tool_details,
        all_tool_details_expanded: app.all_tool_details_expanded,
        focused: None,
        width: 80,
        workspace_root: None,
        hide_thinking: false,
        toggled_thinking: &app.toggled_thinking_runs,
        summary_cards_expanded: false,
        toggled_summary_cards: &HashSet::new(),
        tool_details_key: "Ctrl+O",
    };
    let expanded = app.transcript.with_rendered(&expanded_request, |rendered| {
        (0..rendered.line_count())
            .map(|index| line_text(rendered.line(index)))
            .collect::<Vec<_>>()
            .join("\n")
    });
    assert!(expanded.contains("fourth output line"));

    app.toggle_all_tool_details();
    assert!(!app.all_tool_details_expanded);
    assert_eq!(
        app.status,
        "Tool output: collapsed · Ctrl+O to expand · F4 browse calls"
    );
    let collapsed_request = TranscriptRenderRequest {
        expanded: &app.expanded_tool_details,
        all_tool_details_expanded: app.all_tool_details_expanded,
        focused: None,
        width: 80,
        workspace_root: None,
        hide_thinking: false,
        toggled_thinking: &app.toggled_thinking_runs,
        summary_cards_expanded: false,
        toggled_summary_cards: &HashSet::new(),
        tool_details_key: "Ctrl+O",
    };
    let collapsed = app
        .transcript
        .with_rendered(&collapsed_request, |rendered| {
            (0..rendered.line_count())
                .map(|index| line_text(rendered.line(index)))
                .collect::<Vec<_>>()
                .join("\n")
        });
    assert!(!collapsed.contains("line one"));
}

#[test]
fn thinking_blocks_can_be_hidden_in_the_rendered_transcript() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.push_str("before\n");
    transcript.begin_theme_style("thinkingText", None);
    transcript.begin_thinking();
    transcript.push_str("private reasoning\n");
    transcript.end_thinking();
    transcript.end_theme_style();
    transcript.push_str("after\n");

    let expanded = HashSet::new();
    let toggled = HashSet::new();
    let (shown, _, _) = transcript.render(&expanded, None, 80, None, false, &toggled, "Ctrl+O");
    assert!(shown.contains("private reasoning"));
    assert!(!shown.contains("Thinking…"));
    assert!(!shown.contains("[thinking]"));
    assert!(!shown.contains("[/thinking]"));
    assert!(shown.contains("before"));
    assert!(shown.contains("after"));

    let (hidden, _, _) = transcript.render(&expanded, None, 80, None, true, &toggled, "Ctrl+O");
    assert!(!hidden.contains("private reasoning"));
    assert!(!hidden.contains("[thinking]"));
    assert!(!hidden.contains("[/thinking]"));
    assert!(hidden.contains("Thinking…"));
    assert!(hidden.contains("before"));
    assert!(hidden.contains("after"));
}

fn push_thinking_run(transcript: &mut Transcript, reasoning: &str) {
    transcript.begin_theme_style("thinkingText", None);
    transcript.begin_thinking();
    transcript.push_str(reasoning);
    transcript.push_str("\n\n");
    transcript.end_thinking();
    transcript.end_theme_style();
}

#[test]
fn clicking_a_thinking_run_flips_it_against_the_global_default() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.push_str("before\n");
    push_thinking_run(&mut transcript, "first reasoning");
    push_thinking_run(&mut transcript, "second reasoning");
    transcript.push_str("after\n");

    let expanded = HashSet::new();
    let mut toggled = HashSet::new();
    toggled.insert(0usize);

    // Shown by default: the toggled run is the only collapsed one.
    let (shown, _, _) = transcript.render(&expanded, None, 80, None, false, &toggled, "Ctrl+O");
    assert_eq!(shown.matches("Thinking…").count(), 1);
    assert!(!shown.contains("first reasoning"));
    assert!(shown.contains("second reasoning"));
    let (rows, collapsed_hits) = thinking_rows(&transcript, false, &toggled);
    assert_eq!(
        collapsed_hits.iter().filter(|(run, _)| *run == 0).count(),
        1,
        "a collapsed run is one clickable row"
    );
    let expanded_content_hits = collapsed_hits
        .iter()
        .filter(|(run, _)| *run == 1)
        .map(|(_, row)| crate::tui::line_text(&rows[*row]))
        .filter(|row| !row.trim().is_empty())
        .collect::<Vec<_>>();
    assert_eq!(expanded_content_hits, ["second reasoning"]);
    let label = rows
        .iter()
        .find(|row| {
            row.spans
                .iter()
                .any(|span| span.content.as_ref() == "Thinking…")
        })
        .expect("the collapsed run paints its label");
    let label_style = label
        .spans
        .last()
        .expect("the collapsed row carries its label span")
        .style;
    assert!(
        label_style
            .add_modifier
            .contains(ratatui::style::Modifier::ITALIC),
        "the collapsed label is italic"
    );
    assert_eq!(
        label_style.fg,
        crate::tui::theme::style(Some("thinkingText"), None).fg,
        "the collapsed label keeps the thinkingText colour"
    );

    // Hidden by default: the same toggle expands the run instead.
    let (hidden, _, _) = transcript.render(&expanded, None, 80, None, true, &toggled, "Ctrl+O");
    assert_eq!(hidden.matches("Thinking…").count(), 1);
    assert!(hidden.contains("first reasoning"));
    assert!(!hidden.contains("second reasoning"));
}

/// The painted rows and the thinking click targets of `transcript` for one thinking key.
fn thinking_rows(
    transcript: &Transcript,
    hide_thinking: bool,
    toggled: &HashSet<usize>,
) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
    transcript.with_rendered(
        &TranscriptRenderRequest {
            expanded: &HashSet::new(),
            all_tool_details_expanded: false,
            focused: None,
            width: 80,
            workspace_root: None,
            hide_thinking,
            toggled_thinking: toggled,
            summary_cards_expanded: false,
            toggled_summary_cards: &HashSet::new(),
            tool_details_key: "Ctrl+O",
        },
        |rendered| {
            let rows = (0..rendered.line_count())
                .map(|index| rendered.line(index).clone())
                .collect::<Vec<_>>();
            (rows, rendered.thinking_hit_lines().to_vec())
        },
    )
}

fn painted_thinking_text(transcript: &Transcript, hide_thinking: bool) -> String {
    let (rows, _) = thinking_rows(transcript, hide_thinking, &HashSet::new());
    rows.iter()
        .map(crate::tui::line_text)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn tagged_thinking_in_streamed_text_folds_before_the_closing_tag_arrives() {
    init_test_theme();
    let mut app = test_app();
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextStart { content_index: 0 },
    });
    let delta = |app: &mut App, text: &str| {
        app.handle_agent_event(AgentEvent::TextDelta {
            text: text.to_owned(),
        });
    };
    delta(&mut app, "<thin");
    assert!(!painted_thinking_text(&app.transcript, false).contains("<thin"));
    delta(&mut app, "king>**Draft summary**</th");

    let shown = painted_thinking_text(&app.transcript, false);
    assert!(shown.contains("Draft summary"), "{shown}");
    assert!(!shown.contains('<') && !shown.contains("**"), "{shown}");
    let folded = painted_thinking_text(&app.transcript, true);
    assert!(folded.contains("Thinking…"), "{folded}");
    assert!(!folded.contains("Draft summary"), "{folded}");

    delta(&mut app, "inking>Draft reply");
    let folded = painted_thinking_text(&app.transcript, true);
    assert!(folded.contains("Draft reply"), "{folded}");
    assert!(!folded.contains("Draft summary"), "{folded}");

    let final_text = "<thinking>**Final summary**</thinking>Final reply";
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextEnd {
            content_index: 0,
            content: final_text.to_owned(),
        },
    });
    let shown = painted_thinking_text(&app.transcript, false);
    assert_eq!(shown.matches("Final summary").count(), 1, "{shown}");
    assert_eq!(shown.matches("Final reply").count(), 1, "{shown}");
    assert!(!shown.contains("Draft") && !shown.contains('<'), "{shown}");
    let folded = painted_thinking_text(&app.transcript, true);
    assert!(folded.contains("Final reply"), "{folded}");
    assert!(!folded.contains("summary"), "{folded}");

    for payload in [
        json!({"replay": {"content": [{"type": "text", "text": final_text}]}}),
        json!({"text": final_text}),
    ] {
        let mut history = Transcript::default();
        append_assistant_content(&mut history, &payload);
        assert_eq!(painted_thinking_text(&history, false).trim(), shown.trim());
        assert_eq!(painted_thinking_text(&history, true).trim(), folded.trim());
    }
}

#[test]
fn unclosed_tagged_thinking_ends_before_tool_execution_and_the_next_reply() {
    init_test_theme();
    let mut app = test_app();
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "<thinking>Inspect the file".to_owned(),
    });
    app.handle_agent_event(AgentEvent::ToolCallStart {
        id: "read-1".to_owned(),
        name: "read".to_owned(),
        input: json!({"path": "example.rs"}),
        arguments_error: None,
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "Finished reading.".to_owned(),
    });
    let shown = painted_thinking_text(&app.transcript, false);
    assert!(shown.contains("Inspect the file"), "{shown}");
    assert!(!shown.contains("<thinking>"), "{shown}");
    let folded = painted_thinking_text(&app.transcript, true);
    assert_eq!(folded.matches("Thinking…").count(), 1, "{folded}");
    assert!(!folded.contains("Inspect the file"), "{folded}");
    assert!(folded.contains("example.rs"), "{folded}");
    assert!(folded.contains("Finished reading."), "{folded}");
}

#[test]
fn native_thinking_strips_redundant_wrappers_in_stream_and_replay() {
    init_test_theme();
    let mut app = test_app();
    let stream =
        |app: &mut App, event| app.handle_agent_event(AgentEvent::AssistantStream { event });
    for delta in ["<thin", "king>**Draft summary**</think"] {
        stream(
            &mut app,
            AssistantStreamEvent::ThinkingDelta {
                content_index: 0,
                delta: delta.to_owned(),
            },
        );
        assert!(!painted_thinking_text(&app.transcript, false).contains('<'));
    }
    assert!(painted_thinking_text(&app.transcript, false).contains("Draft summary"));
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "Visible reply".to_owned(),
    });
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: "ing>".to_owned(),
        },
    );
    let final_summary = "<thinking>**Updated summary**</thinking>";
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingEnd {
            content_index: 0,
            content: final_summary.to_owned(),
        },
    );
    stream(
        &mut app,
        AssistantStreamEvent::TextEnd {
            content_index: 1,
            content: "Visible reply".to_owned(),
        },
    );
    let shown = painted_thinking_text(&app.transcript, false);
    assert_eq!(shown.trim(), "Updated summary\n\nVisible reply");
    let folded = painted_thinking_text(&app.transcript, true);
    assert_eq!(folded.matches("Thinking…").count(), 1, "{folded}");
    assert!(
        !folded.contains("summary") && folded.contains("Visible reply"),
        "{folded}"
    );

    let mut history = Transcript::default();
    append_assistant_content(
        &mut history,
        &json!({"content": [
            {"type": "thinking", "thinking": final_summary},
            {"type": "text", "text": "Visible reply"},
        ]}),
    );
    assert_eq!(painted_thinking_text(&history, false).trim(), shown.trim());
}

#[test]
fn thinking_tag_examples_remain_visible_in_assistant_text() {
    init_test_theme();
    let examples = [
        "Use `<thinking>example</thinking>` in this example.",
        "```xml\n<thinking>example</thinking>\n```",
        "The literal tags are <thinking>example</thinking>.",
    ];
    for example in examples {
        let mut history = Transcript::default();
        append_assistant_content(&mut history, &json!({"text": example}));
        let shown = painted_thinking_text(&history, true);
        assert!(shown.contains("<thinking>example</thinking>"), "{shown}");
        assert!(!shown.contains("Thinking…"), "{shown}");
    }
}

#[test]
fn gpt_thinking_summary_renders_markdown_and_updates_the_original_block() {
    init_test_theme();
    let mut app = test_app();
    let stream =
        |app: &mut App, event| app.handle_agent_event(AgentEvent::AssistantStream { event });
    stream(&mut app, AssistantStreamEvent::Start);
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingStart { content_index: 0 },
    );
    for delta in ["**Inspect ", "the layout**", "**Check"] {
        stream(
            &mut app,
            AssistantStreamEvent::ThinkingDelta {
                content_index: 0,
                delta: delta.to_owned(),
            },
        );
    }
    assert_eq!(
        painted_thinking_text(&app.transcript, false).trim(),
        "Inspect the layout\n\nCheck"
    );
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: " offsets**".to_owned(),
        },
    );
    let (rows, _) = thinking_rows(&app.transcript, false, &HashSet::new());
    let row_text = |rows: &[Line<'static>]| {
        rows.iter()
            .map(crate::tui::line_text)
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        row_text(&rows).trim(),
        "Inspect the layout\n\nCheck offsets"
    );
    for title in ["Inspect the layout", "Check offsets"] {
        let heading = rows
            .iter()
            .flat_map(|row| &row.spans)
            .find(|span| span.content == title)
            .unwrap();
        assert!(
            heading
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::BOLD | ratatui::style::Modifier::ITALIC)
        );
        assert_eq!(heading.style.fg, theme::fg("thinkingText").fg);
    }

    stream(
        &mut app,
        AssistantStreamEvent::ToolCallStart {
            content_index: 1,
            id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: String::new(),
        },
    );
    stream(
        &mut app,
        AssistantStreamEvent::TextStart { content_index: 2 },
    );
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "The first draft".to_owned(),
    });
    let _ = thinking_rows(&app.transcript, false, &HashSet::new());
    let summary = "**Inspect the layout**\n\n**Check offsets**";
    for _ in 0..2 {
        stream(
            &mut app,
            AssistantStreamEvent::ThinkingEnd {
                content_index: 0,
                content: summary.to_owned(),
            },
        );
    }
    stream(
        &mut app,
        AssistantStreamEvent::TextEnd {
            content_index: 2,
            content: "The final reply".to_owned(),
        },
    );
    let (rows, hits) = thinking_rows(&app.transcript, false, &HashSet::new());
    app.transcript.drop_render_cache();
    assert_eq!(
        (rows.clone(), hits),
        thinking_rows(&app.transcript, false, &HashSet::new())
    );
    let plain = row_text(&rows);
    assert_eq!(plain.matches("Inspect the layout").count(), 1, "{plain}");
    assert_eq!(plain.matches("Check offsets").count(), 1, "{plain}");
    assert!(
        plain.contains("Inspect the layout\n\nCheck offsets"),
        "{plain}"
    );
    assert!(plain.contains("The final reply"), "{plain}");
    assert!(
        !plain.contains("The first draft") && !plain.contains("**"),
        "{plain}"
    );

    let mut history = Transcript::default();
    crate::tui::session_transcript::append_thinking_block(
        &mut history,
        "**Inspect the layout****Check offsets**\n\n**Reading `A****B`**\n\n```\n**literal****stars**\n```",
    );
    let (rows, _) = thinking_rows(&history, false, &HashSet::new());
    let replayed = row_text(&rows);
    assert!(
        replayed.starts_with("Inspect the layout\n\nCheck offsets\n"),
        "{replayed}"
    );
    assert!(replayed.contains("Reading A****B"), "{replayed}");
    assert!(replayed.contains("**literal****stars**"), "{replayed}");
}

/// The ANSI predecessor of `append_transcript_segment`; only this oracle renders strings.
///
/// `thinking` is whether the segment is inside a shown reasoning run: pi renders reasoning
/// text with an italic prose style, so the oracle italicizes the same rows the cached
/// renderer does.
fn legacy_append_transcript_segment(
    rendered: &mut String,
    text: &str,
    markdown_enabled: bool,
    layout: &mut MarkdownLayout,
    width: usize,
    thinking: bool,
) {
    let terminated = if markdown_enabled {
        let rows = widgets::markdown::markdown_lines(text, layout, width);
        let terminated = rows.ends_with_newline;
        let mut lines = rows.lines;
        legacy_italicize(&mut lines, thinking);
        rendered.push_str(&crate::tui::widgets::text::to_ansi(&lines));
        terminated
    } else if thinking {
        let mut lines = widgets::text::raw_rows(text);
        legacy_italicize(&mut lines, true);
        rendered.push_str(&crate::tui::widgets::text::to_ansi(&lines));
        false
    } else {
        rendered.push_str(text);
        false
    };
    if terminated {
        rendered.push('\n');
    }
}

/// The italic the reasoning prose style adds, the way `append_transcript_segment` adds it.
fn legacy_italicize(lines: &mut [Line<'static>], thinking: bool) {
    if !thinking {
        return;
    }
    for row in lines {
        for span in &mut row.spans {
            if span.style.fg == theme::fg("text").fg {
                span.style.fg = theme::fg("thinkingText").fg;
            }
            span.style = span.style.add_modifier(Modifier::ITALIC);
        }
    }
}

/// The ANSI predecessor of `append_markdown_closer`; only this oracle renders strings.
fn legacy_append_markdown_closer(
    rendered: &mut String,
    layout: &MarkdownLayout,
    accumulated_ends_with_newline: bool,
) {
    let mut lines = Vec::new();
    widgets::markdown::close_layout(&mut lines, layout, accumulated_ends_with_newline);
    rendered.push_str(&crate::tui::widgets::text::to_ansi(&lines));
}

/// The ANSI predecessor of the collapsed reasoning row: the label plus its newline.
fn legacy_collapsed_thinking_row() -> String {
    let mut row =
        crate::tui::widgets::text::to_ansi(&[crate::tui::widgets::text::thinking_label()]);
    row.push('\n');
    row
}

/// The ANSI predecessor of the block band flags: the byte ranges of `rendered` the band paints.
fn legacy_push_band_range(ranges: &mut Vec<std::ops::Range<usize>>, start: usize, end: usize) {
    match ranges.last_mut() {
        Some(last) if last.end == start => last.end = end,
        _ => ranges.push(start..end),
    }
}

/// Whether the logical line at `start..start + len` of `rendered` is in the band.
///
/// The range is widened by one byte so a blank line still counts: it belongs to the band when
/// the band painted the newline that opened it.
fn legacy_paints_band(ranges: &[std::ops::Range<usize>], start: usize, len: usize) -> bool {
    let end = start + len.max(1);
    ranges
        .iter()
        .any(|range| range.start < end && start < range.end)
}

/// What the pre-cache single-pass renderer produces.
struct LegacyRender {
    rendered: String,
    focused_detail_offset: Option<usize>,
    tool_detail_offsets: Vec<(u64, usize)>,
    /// Byte ranges of `rendered` that the user message band paints.
    band_ranges: Vec<std::ops::Range<usize>>,
}

impl LegacyRender {
    /// The rows the rendered text wraps into, with the user message band painted.
    ///
    /// The rows are wrapped one logical line at a time with the carried style, like the block
    /// renderer wraps them, so every row keeps the line's band.
    fn rows(&self, width: usize) -> Vec<String> {
        let width = width.max(1);
        let band = theme::style_start(None, Some(USER_MESSAGE_BACKGROUND_TOKEN));
        let normalized = self.rendered.replace("\r\n", "\n").replace('\r', "\n");
        let mut rows = Vec::new();
        let mut tracker = AnsiStyleTracker::default();
        let mut line_start = 0;
        for line in normalized.split('\n') {
            let prefix = if rows.is_empty() {
                String::new()
            } else {
                tracker.active_codes()
            };
            let in_band = legacy_paints_band(&self.band_ranges, line_start, line.len());
            match (&band, in_band) {
                // A user message wraps one column narrower, behind the clear column that keeps
                // it off the margin bar.
                (Some(sequence), true) => {
                    for row in wrap_text(&format!("{prefix}{line}"), width.saturating_sub(1)) {
                        rows.push(band_row_ansi(&format!(" {row}"), sequence, width));
                    }
                }
                _ => rows.extend(wrap_text(&format!("{prefix}{line}"), width)),
            }
            update_style_tracker_from_text(line, &mut tracker);
            line_start += line.len() + 1;
        }
        rows
    }
}

/// The pre-cache single-pass renderer, kept as the reference the block cache must match.
#[allow(clippy::too_many_arguments)] // Mirrors the renderer's inputs; test-only oracle.
fn legacy_render_transcript(
    transcript: &Transcript,
    expanded_details: &HashSet<u64>,
    focused_detail: Option<u64>,
    width: usize,
    workspace_root: Option<&Path>,
    hide_thinking: bool,
    toggled_thinking: &HashSet<usize>,
    tool_details_key: &str,
) -> LegacyRender {
    let mut thinking_run = 0usize;
    let mut rendered = String::with_capacity(transcript.text.len());
    let mut focused_detail_offset = None;
    let mut tool_detail_offsets = Vec::new();
    let mut band_ranges = Vec::new();
    let mut band_start = None;
    let mut markdown = MarkdownLayout::default();
    let mut in_markdown = false;
    let mut in_thinking = false;
    let mut rest = transcript.text.as_str();
    loop {
        let mut next_position = None;
        for (marker, kind) in [
            (TOOL_DETAIL_MARKER_PREFIX, TranscriptMarkerKind::Tool),
            (MARKDOWN_START_MARKER, TranscriptMarkerKind::MarkdownStart),
            (MARKDOWN_END_MARKER, TranscriptMarkerKind::MarkdownEnd),
            (TRANSCRIPT_IMAGE_MARKER_PREFIX, TranscriptMarkerKind::Image),
            (
                TRANSCRIPT_THEME_STYLE_MARKER_PREFIX,
                TranscriptMarkerKind::ThemeStyle,
            ),
            (THINKING_START_MARKER, TranscriptMarkerKind::ThinkingStart),
            (THINKING_END_MARKER, TranscriptMarkerKind::ThinkingEnd),
        ] {
            if let Some(position) = rest.find(marker)
                && next_position.is_none_or(|(best, _)| position < best)
            {
                next_position = Some((position, kind));
            }
        }
        let Some((marker_start, marker_kind)) = next_position else {
            legacy_append_transcript_segment(
                &mut rendered,
                rest,
                in_markdown,
                &mut markdown,
                width,
                in_thinking,
            );
            break;
        };

        legacy_append_transcript_segment(
            &mut rendered,
            &rest[..marker_start],
            in_markdown,
            &mut markdown,
            width,
            in_thinking,
        );
        rest = &rest[marker_start..];

        match marker_kind {
            TranscriptMarkerKind::MarkdownStart => {
                let accumulated_ends_with_newline = rendered.ends_with('\n');
                legacy_append_markdown_closer(
                    &mut rendered,
                    &markdown,
                    accumulated_ends_with_newline,
                );
                markdown = MarkdownLayout::default();
                in_markdown = true;
                rest = &rest[MARKDOWN_START_MARKER.len()..];
            }
            TranscriptMarkerKind::MarkdownEnd => {
                let accumulated_ends_with_newline = rendered.ends_with('\n');
                legacy_append_markdown_closer(
                    &mut rendered,
                    &markdown,
                    accumulated_ends_with_newline,
                );
                markdown = MarkdownLayout::default();
                in_markdown = false;
                rest = &rest[MARKDOWN_END_MARKER.len()..];
            }
            TranscriptMarkerKind::Bash => {
                // The frozen reference predates the `!` command box; no oracle fixture carries
                // that marker.
                let marker_body = &rest[BASH_BLOCK_MARKER_PREFIX.len()..];
                let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                    break;
                };
                rest = &rest[BASH_BLOCK_MARKER_PREFIX.len()
                    + marker_end
                    + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
            }
            TranscriptMarkerKind::Tool => {
                let marker_body = &rest[TOOL_DETAIL_MARKER_PREFIX.len()..];
                let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                    legacy_append_transcript_segment(
                        &mut rendered,
                        rest,
                        in_markdown,
                        &mut markdown,
                        width,
                        in_thinking,
                    );
                    break;
                };
                let marker_id = &marker_body[..marker_end];
                let detail_id = marker_id.parse::<u64>();
                if let Ok(detail_id) = detail_id {
                    if let Some(detail) = transcript.tool_details.get(&detail_id) {
                        tool_detail_offsets.push((detail_id, rendered.len()));
                        if focused_detail == Some(detail_id) {
                            focused_detail_offset = Some(rendered.len());
                        }
                        rendered.push_str(&crate::tui::widgets::text::to_ansi(
                            &crate::tui::widgets::tool_card::render_with_inset(
                                detail,
                                expanded_details.contains(&detail_id),
                                focused_detail == Some(detail_id),
                                width,
                                workspace_root,
                                tool_details_key,
                                0,
                            ),
                        ));
                    } else {
                        rendered.push_str("[tool details unavailable]");
                    }
                } else {
                    rendered.push_str("[invalid tool details marker]");
                }
                rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
            }
            TranscriptMarkerKind::Image => {
                let marker_body = &rest[TRANSCRIPT_IMAGE_MARKER_PREFIX.len()..];
                let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                    legacy_append_transcript_segment(
                        &mut rendered,
                        rest,
                        in_markdown,
                        &mut markdown,
                        width,
                        in_thinking,
                    );
                    break;
                };
                let preview = marker_body[..marker_end]
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| transcript.inline_previews.get(index));
                match preview {
                    Some(preview) => rendered.push_str(&crate::tui::widgets::text::to_ansi(
                        &preview.rows(width, None),
                    )),
                    None => rendered.push_str("[image preview unavailable]"),
                }
                rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
            }
            TranscriptMarkerKind::ThinkingStart => {
                let hidden = !hide_thinking == toggled_thinking.contains(&thinking_run);
                thinking_run += 1;
                if hidden {
                    rendered.push_str(&legacy_collapsed_thinking_row());
                    let after_start = &rest[THINKING_START_MARKER.len()..];
                    let Some(end) = after_start.find(THINKING_END_MARKER) else {
                        break;
                    };
                    rest = &after_start[end + THINKING_END_MARKER.len()..];
                } else {
                    in_thinking = true;
                    rest = &rest[THINKING_START_MARKER.len()..];
                }
            }
            TranscriptMarkerKind::ThinkingEnd => {
                in_thinking = false;
                rest = &rest[THINKING_END_MARKER.len()..];
            }
            // The oracle predates summary cards and its transcripts never carry them: the
            // marker scan above does not look for their markers.
            TranscriptMarkerKind::SummaryCardStart | TranscriptMarkerKind::SummaryCardEnd => {
                unreachable!("the frozen oracle does not render summary cards")
            }
            TranscriptMarkerKind::ThemeStyle => {
                if rest.starts_with(TRANSCRIPT_THEME_STYLE_END_MARKER) {
                    if let Some(start) = band_start.take() {
                        legacy_push_band_range(&mut band_ranges, start, rendered.len());
                    }
                    rendered.push_str("\x1b[0m");
                    rest = &rest[TRANSCRIPT_THEME_STYLE_END_MARKER.len()..];
                    continue;
                }
                let marker_body = &rest[TRANSCRIPT_THEME_STYLE_MARKER_PREFIX.len()..];
                let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                    legacy_append_transcript_segment(
                        &mut rendered,
                        rest,
                        in_markdown,
                        &mut markdown,
                        width,
                        in_thinking,
                    );
                    break;
                };
                if let Some(styles) = marker_body[..marker_end].strip_prefix("start:")
                    && let Some((foreground, background)) = styles.split_once(':')
                {
                    if background == USER_MESSAGE_BACKGROUND_TOKEN {
                        band_start = Some(rendered.len());
                    }
                    if let Some(sequence) = theme::style_start(
                        Some(foreground),
                        (!background.is_empty()).then_some(background),
                    ) {
                        rendered.push_str(&sequence);
                    }
                }
                rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
            }
        }
    }
    if in_markdown {
        let accumulated_ends_with_newline = rendered.ends_with('\n');
        legacy_append_markdown_closer(&mut rendered, &markdown, accumulated_ends_with_newline);
    }
    if let Some(start) = band_start.take() {
        legacy_push_band_range(&mut band_ranges, start, rendered.len());
    }
    LegacyRender {
        rendered,
        focused_detail_offset,
        tool_detail_offsets,
        band_ranges,
    }
}

/// `row` painted as one full row of the user message band: the background is re-opened after
/// every reset the row closes a span with, so the cells a span left to the terminal default are
/// filled too, and the padding after the text takes the same background.
///
/// Only the background is painted, the way the line painter fills the band: a span keeps its
/// own foreground, and the padding is a run of its own so that a style a wrapped row left open
/// does not reach it.
fn band_row_ansi(row: &str, band_sequence: &str, width: usize) -> String {
    let padding = width.saturating_sub(display_width(row));
    let reopened = row.replace("\x1b[0m", &format!("\x1b[0m{band_sequence}"));
    format!(
        "{band_sequence}{reopened}\x1b[0m{band_sequence}{}\x1b[0m",
        " ".repeat(padding)
    )
}

/// The cells one painted row holds: `(symbol, fg, bg)` per column.
fn painted_cells(
    line: &Line<'static>,
    width: u16,
) -> Vec<(String, ratatui::style::Color, ratatui::style::Color)> {
    let buffer = widgets::equivalence::buffer_from_line(line, width);
    (0..width)
        .map(|column| {
            let cell = &buffer[(column, 0)];
            (cell.symbol().to_string(), cell.fg, cell.bg)
        })
        .collect()
}

#[test]
fn every_wrapped_line_of_a_user_message_stays_in_its_band() {
    init_test_theme();
    // Paragraphs long enough to wrap, with blank rows between them: the rows after a wrapped one
    // used to read their band flag at the wrong index and lost the margin bar.
    let long = "the task runner must persist its state between runs ".repeat(3);
    let message = format!("{long}\n\nshort paragraph\n\n{long}\n\nlast line");
    let mut transcript = Transcript::default();
    append_user_transcript_message(&mut transcript, &message, "");
    transcript.begin_markdown();
    transcript.push_str("assistant reply\n");
    transcript.end_markdown();
    let expanded = HashSet::new();
    let (texts, band) = transcript.with_rendered(
        &TranscriptRenderRequest {
            expanded: &expanded,
            all_tool_details_expanded: false,
            focused: None,
            width: 40,
            workspace_root: None,
            hide_thinking: false,
            toggled_thinking: &HashSet::new(),
            summary_cards_expanded: false,
            toggled_summary_cards: &HashSet::new(),
            tool_details_key: "Ctrl+O",
        },
        |rendered| {
            (0..rendered.line_count())
                .map(|index| {
                    (
                        line_text(rendered.line(index)),
                        rendered.line_is_band(index),
                    )
                })
                .unzip::<_, _, Vec<_>, Vec<_>>()
        },
    );
    let first = band.iter().position(|in_band| *in_band).expect("a band");
    let last = texts
        .iter()
        .position(|text| text.contains("last line"))
        .expect("the message's last line");
    assert!(
        band[first..=last].iter().all(|in_band| *in_band),
        "no line of the message falls out of its band: {:?}",
        texts.iter().zip(&band).collect::<Vec<_>>()
    );
    let reply = texts
        .iter()
        .position(|text| text.contains("assistant reply"))
        .expect("the reply");
    assert!(!band[reply], "the reply is not part of the band");
}

#[test]
fn user_message_rows_paint_a_full_width_band() {
    init_test_theme();
    let band = theme::color("userMessageBg").expect("the test theme paints the band");
    let width = 28u16;
    let expanded = HashSet::new();
    for (text, image_marker) in [
        ("a short message", ""),
        (
            "a user message long enough to wrap well past the terminal width",
            " [image]",
        ),
    ] {
        let mut transcript = Transcript::default();
        append_user_transcript_message(&mut transcript, text, image_marker);
        transcript.begin_markdown();
        transcript.push_str("assistant reply\n");
        transcript.end_markdown();
        let rows = transcript.with_rendered(
            &TranscriptRenderRequest {
                expanded: &expanded,
                all_tool_details_expanded: false,
                focused: None,
                width: usize::from(width),
                workspace_root: None,
                hide_thinking: false,
                toggled_thinking: &HashSet::new(),
                summary_cards_expanded: false,
                toggled_summary_cards: &HashSet::new(),
                tool_details_key: "Ctrl+O",
            },
            |rendered| {
                (0..rendered.line_count())
                    .map(|index| rendered.line(index).clone())
                    .collect::<Vec<_>>()
            },
        );
        let reply = rows
            .iter()
            .position(|row| {
                row.spans
                    .iter()
                    .any(|span| span.content.contains("assistant reply"))
            })
            .expect("the reply row is rendered");
        assert!(reply > 1, "{text:?}: the message owns the rows before it");
        for (index, row) in rows[..reply].iter().enumerate() {
            for (column, (symbol, _fg, background)) in painted_cells(row, width).iter().enumerate()
            {
                assert_eq!(
                    *background, band,
                    "{text:?} row {index} column {column} ({symbol:?}) is not the band"
                );
            }
        }
        let opens_with_padding = rows[0]
            .spans
            .iter()
            .all(|span| span.content.trim().is_empty());
        assert!(
            opens_with_padding,
            "{text:?}: the message opens with a blank band row"
        );
        // pi's Markdown paddingY=1: the blank row under the text is the message's own padding, so
        // it carries the band too and no bare row separates the message from the reply.
        let last_message_row = rows[reply - 1]
            .spans
            .iter()
            .all(|span| span.content.trim().is_empty());
        assert!(
            last_message_row,
            "{text:?}: the message keeps its trailing blank row"
        );
        for (column, (_symbol, _fg, background)) in
            painted_cells(&rows[reply], width).iter().enumerate()
        {
            assert_ne!(
                *background, band,
                "{text:?}: the reply keeps column {column} out of the band"
            );
        }
    }
}

/// The row index of the byte `offset` of a rendered ANSI string.
///
/// The cache carries rows, so a position is a line index; the escapes the frozen renderer emits
/// contain no newline, which makes the count of newlines before `offset` the row it lands on.
fn line_of_offset(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].matches('\n').count()
}

/// Panics unless the block cache reproduces the frozen renderer's output exactly.
///
/// The cache carries styled rows, so the text is compared with the styles stripped and a tool
/// position is compared as the row the frozen renderer's byte offset lands on. The painted
/// cells are compared row by row by the callers.
#[track_caller]
fn assert_matches_legacy_render(
    label: &str,
    cached: &(String, Option<usize>, Vec<(u64, usize)>),
    legacy: &LegacyRender,
) {
    assert_eq!(
        strip_ansi(&cached.0),
        strip_ansi(&legacy.rendered),
        "{label}: rendered text"
    );
    assert_eq!(
        cached.1,
        legacy
            .focused_detail_offset
            .map(|offset| line_of_offset(&legacy.rendered, offset)),
        "{label}: focused detail offset"
    );
    assert_eq!(
        cached.2,
        legacy
            .tool_detail_offsets
            .iter()
            .map(|(id, offset)| (*id, line_of_offset(&legacy.rendered, *offset)))
            .collect::<Vec<_>>(),
        "{label}: tool detail offsets"
    );
}

fn render_cache_assert_matches_legacy(
    transcript: &Transcript,
    expanded: &HashSet<u64>,
    focused: Option<u64>,
    width: usize,
    hide_thinking: bool,
) {
    let legacy = legacy_render_transcript(
        transcript,
        expanded,
        focused,
        width,
        None,
        hide_thinking,
        &HashSet::new(),
        "Ctrl+O",
    );
    let cached = transcript.render(
        expanded,
        focused,
        width,
        None,
        hide_thinking,
        &HashSet::new(),
        "Ctrl+O",
    );
    assert_matches_legacy_render(
        "cached render against the legacy renderer",
        &cached,
        &legacy,
    );
    let expected_lines = legacy.rows(width);
    let cached_lines = transcript.with_rendered(
        &TranscriptRenderRequest {
            expanded,
            all_tool_details_expanded: false,
            focused,
            width,
            workspace_root: None,
            hide_thinking,
            toggled_thinking: &HashSet::new(),
            summary_cards_expanded: false,
            toggled_summary_cards: &HashSet::new(),
            tool_details_key: "Ctrl+O",
        },
        |rendered| {
            (0..rendered.line_count())
                .map(|index| rendered.line(index).clone())
                .collect::<Vec<_>>()
        },
    );
    widgets::equivalence::assert_same_rows(
        "cached lines against wrap_text of the legacy render",
        &cached_lines,
        &expected_lines,
        width.min(usize::from(u16::MAX)) as u16,
    );
}

fn render_cache_fixtures() -> Vec<(&'static str, Transcript)> {
    let mut fixtures = Vec::new();

    let mut markdown = Transcript::default();
    markdown.push_str("leading paragraph without a trailing newline");
    markdown.begin_markdown();
    for step in 0..3 {
        markdown.push_str(&format!(
                "### Step {step}\n\nThe agent keeps working on the transcript render path and reports progress on wrapping.\n\n- item one\n- item two\n\n> quoted text that wraps a little further than the line\n\n```rust\nfn main() {{\n    println!(\"step {step}\");\n}}\n```\n\n| column a | column b |\n| --- | --- |\n| value {step} | other |\n\n"
            ));
    }
    markdown.end_markdown();
    fixtures.push(("markdown", markdown));

    let mut tools = Transcript::default();
    let mut large_output = String::new();
    for line in 0..2_000 {
        large_output.push_str(&format!(
            "test line {line}: ok with enough words to wrap in a narrow terminal\n"
        ));
    }
    tools.begin_markdown();
    tools.push_str("running the test suite\n");
    tools.end_markdown();
    push_tool_call(&mut tools, "call-1", "cargo test -p vanora", &large_output);
    push_tool_call(&mut tools, "call-2", "cargo fmt --check", "clean\n");
    tools.begin_markdown();
    tools.push_str("all done\n");
    tools.end_markdown();
    fixtures.push(("tools", tools));

    let mut thinking = Transcript::default();
    thinking.push_str("before\n");
    thinking.begin_theme_style("thinkingText", None);
    thinking.begin_thinking();
    thinking.push_str("private reasoning that wraps when narrow\n");
    thinking.end_thinking();
    thinking.end_theme_style();
    thinking.push_str("after\n");
    fixtures.push(("thinking", thinking));

    let mut styled = Transcript::default();
    append_user_transcript_message(&mut styled, "first user message", "");
    append_user_transcript_message(&mut styled, "second user message", " [image]");
    styled.push_str("trailing partial line without a newline");
    fixtures.push(("theme styles", styled));

    let mut images = Transcript::default();
    let png = test_png_base64();
    images.begin_markdown();
    images.push_str("about to show images\n");
    images.end_markdown();
    push_tool_call(&mut images, "image-call", "screenshot", "saved\n");
    images.record_tool_result_images(
        "image-call",
        &[json!({ "type": "image", "mimeType": "image/png", "data": png })],
    );
    images.end_markdown();
    images.record_inline_image_blocks(std::iter::once(&json!({
        "type": "image",
        "mimeType": "image/png",
        "data": png,
    })));
    images.begin_markdown();
    images.push_str("images done\n");
    images.end_markdown();
    fixtures.push(("images", images));

    let mut unterminated = Transcript::default();
    unterminated.begin_markdown();
    unterminated.push_str("intro\n\n```rust\nfn main() {}\n");
    unterminated.end_markdown();
    fixtures.push(("unterminated fence", unterminated));

    let mut streaming_fence = Transcript::default();
    streaming_fence.begin_markdown();
    streaming_fence.push_str("```rust\nfn main() {}\n");
    fixtures.push(("streaming fence", streaming_fence));

    fixtures
}

fn render_cache_option_sets(transcript: &Transcript) -> (Vec<HashSet<u64>>, Vec<Option<u64>>) {
    let ids = transcript.tool_detail_ids_in_order().to_vec();
    let mut expanded_sets = vec![HashSet::new()];
    let mut focused = vec![None];
    if !ids.is_empty() {
        expanded_sets.push(ids.iter().copied().collect::<HashSet<_>>());
        focused.push(ids.first().copied());
        focused.push(ids.last().copied());
    }
    (expanded_sets, focused)
}

#[test]
fn cached_render_matches_the_legacy_renderer_for_every_key() {
    init_test_theme();
    for (label, transcript) in render_cache_fixtures() {
        let (expanded_sets, focused_options) = render_cache_option_sets(&transcript);
        for width in [24usize, 40, 80, 120] {
            for hide_thinking in [false, true] {
                for expanded in &expanded_sets {
                    for focused in &focused_options {
                        let legacy = legacy_render_transcript(
                            &transcript,
                            expanded,
                            *focused,
                            width,
                            None,
                            hide_thinking,
                            &HashSet::new(),
                            "Ctrl+O",
                        );
                        let cached = transcript.render(
                            expanded,
                            *focused,
                            width,
                            None,
                            hide_thinking,
                            &HashSet::new(),
                            "Ctrl+O",
                        );
                        assert_matches_legacy_render(
                            &format!(
                                "{label} width {width} hide_thinking {hide_thinking} \
                                     expanded {expanded:?} focused {focused:?}"
                            ),
                            &cached,
                            &legacy,
                        );
                        let lines = transcript.with_rendered(
                            &TranscriptRenderRequest {
                                expanded,
                                all_tool_details_expanded: false,
                                focused: *focused,
                                width,
                                workspace_root: None,
                                hide_thinking,
                                toggled_thinking: &HashSet::new(),
                                summary_cards_expanded: false,
                                toggled_summary_cards: &HashSet::new(),
                                tool_details_key: "Ctrl+O",
                            },
                            |rendered| {
                                (0..rendered.line_count())
                                    .map(|index| rendered.line(index).clone())
                                    .collect::<Vec<_>>()
                            },
                        );
                        widgets::equivalence::assert_same_rows(
                            &format!(
                                "{label} width {width} hide_thinking {hide_thinking} \
                                     expanded {expanded:?} focused {focused:?}"
                            ),
                            &lines,
                            &legacy.rows(width),
                            width.min(usize::from(u16::MAX)) as u16,
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn cached_lines_match_wrapping_the_legacy_render() {
    init_test_theme();
    for (label, transcript) in render_cache_fixtures() {
        let (expanded_sets, focused_options) = render_cache_option_sets(&transcript);
        for width in [24usize, 40, 80, 120] {
            for hide_thinking in [false, true] {
                for expanded in &expanded_sets {
                    for focused in &focused_options {
                        let legacy = legacy_render_transcript(
                            &transcript,
                            expanded,
                            *focused,
                            width,
                            None,
                            hide_thinking,
                            &HashSet::new(),
                            "Ctrl+O",
                        );
                        let expected = legacy.rows(width);
                        let cached = transcript.with_rendered(
                            &TranscriptRenderRequest {
                                expanded,
                                all_tool_details_expanded: false,
                                focused: *focused,
                                width,
                                workspace_root: None,
                                hide_thinking,
                                toggled_thinking: &HashSet::new(),
                                summary_cards_expanded: false,
                                toggled_summary_cards: &HashSet::new(),
                                tool_details_key: "Ctrl+O",
                            },
                            |rendered| {
                                (0..rendered.line_count())
                                    .map(|index| rendered.line(index).clone())
                                    .collect::<Vec<_>>()
                            },
                        );
                        widgets::equivalence::assert_same_rows(
                            &format!(
                                "{label} width {width} hide_thinking {hide_thinking} \
                                     expanded {expanded:?} focused {focused:?}"
                            ),
                            &cached,
                            &expected,
                            width.min(usize::from(u16::MAX)) as u16,
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn streaming_text_and_tool_output_only_extend_the_cached_tail() {
    init_test_theme();
    let expanded = HashSet::new();
    let mut transcript = Transcript::default();
    transcript.push_str("header line\n\n");
    transcript.begin_markdown();
    for chunk in [
        "streamed ",
        "markdown ",
        "text that keeps arriving\n",
        "- a list item that is long enough to wrap around\n",
        "## heading\n",
    ] {
        transcript.push_str(chunk);
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
    }
    transcript.end_markdown();
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);

    transcript.record_tool_start(
        "stream-call".to_owned(),
        "bash".to_owned(),
        json!({ "command": "make" }),
    );
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
    for line in 0..40 {
        transcript.record_tool_output(
            "stream-call",
            &format!("build line {line} with some extra words\n"),
            false,
        );
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
    }
    transcript.record_tool_end("stream-call", "done\n".to_owned(), false, Some(9), None);
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
}

/// The cached rows of `transcript`, wiped afterwards so the next render reads it anew.
fn cached_rows(transcript: &Transcript, width: usize) -> Vec<Line<'static>> {
    transcript.with_rendered(
        &TranscriptRenderRequest {
            expanded: &HashSet::new(),
            all_tool_details_expanded: false,
            focused: None,
            width,
            workspace_root: None,
            hide_thinking: false,
            toggled_thinking: &HashSet::new(),
            summary_cards_expanded: false,
            toggled_summary_cards: &HashSet::new(),
            tool_details_key: "Ctrl+O",
        },
        |rendered| {
            (0..rendered.line_count())
                .map(|index| rendered.line(index).clone())
                .collect::<Vec<_>>()
        },
    )
}

#[test]
fn a_streamed_tail_settles_at_its_blank_lines_and_renders_like_one_parse() {
    init_test_theme();
    let expanded = HashSet::new();
    let chunks = [
        "first paragraph that streams in.\n",
        "\n",
        "second paragraph, longer than the first one so that it has to wrap.\n",
        "\n",
        "- a list item, whose blank line still ends the block\n",
        "\n",
        "```rust\n",
        "fn main() {}\n",
        "\n",
        "```\n",
        "\n",
        "trailing paragraph\n",
    ];
    let mut streamed = Transcript::default();
    streamed.begin_markdown();
    for chunk in chunks {
        streamed.push_str(chunk);
        // The legacy renderer parses the whole text once, so every frame proves the blocks the
        // tail settled on render what one parse of the same text renders.
        render_cache_assert_matches_legacy(&streamed, &expanded, None, 40, false);
    }
    streamed.end_markdown();

    let settled = streamed.text.rfind("\n\n").map_or(0, |blank| blank + 2);
    {
        let layout = streamed.layout.borrow();
        let cache = layout
            .as_ref()
            .expect("the streamed render filled the layout");
        let tail = cache.blocks.last().expect("the transcript has blocks");
        assert_eq!(
            tail.text_start, settled,
            "the tail re-parses only the block after the last blank line"
        );
    }

    let mut whole = Transcript::default();
    whole.begin_markdown();
    whole.push_str(&chunks.concat());
    whole.end_markdown();
    assert_eq!(
        cached_rows(&streamed, 40),
        cached_rows(&whole, 40),
        "a tail extended across frames renders like parsing the text once"
    );
}

#[test]
fn touching_one_tool_detail_rerenders_that_block() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.begin_markdown();
    transcript.push_str("first message\n");
    transcript.end_markdown();
    transcript.record_tool_start(
        "edit-1".to_owned(),
        "edit".to_owned(),
        json!({ "path": "src/lib.rs" }),
    );
    transcript.begin_markdown();
    transcript.push_str("second message\n");
    transcript.end_markdown();
    push_tool_call(&mut transcript, "call-2", "make", "clean\n");

    let expanded = HashSet::from([1_u64]);
    render_cache_assert_matches_legacy(&transcript, &expanded, Some(1), 60, false);
    assert!(transcript.record_tool_preview("edit-1", json!({ "diff": "-old\n+new\n" })));
    render_cache_assert_matches_legacy(&transcript, &expanded, Some(1), 60, false);
    assert!(transcript.record_tool_end("edit-1", "applied".to_owned(), false, Some(12), None));
    render_cache_assert_matches_legacy(&transcript, &expanded, Some(1), 60, false);
    render_cache_assert_matches_legacy(&transcript, &HashSet::new(), None, 60, false);
    render_cache_assert_matches_legacy(&transcript, &expanded, Some(2), 60, true);
}

#[test]
fn cached_render_recovers_when_streamed_text_is_truncated() {
    init_test_theme();
    let expanded = HashSet::new();
    let mut transcript = Transcript::default();
    transcript.begin_markdown();
    transcript.push_str("kept text\n");
    let mark = transcript.text.len();
    transcript.push_str("attempt one that will be rolled back\n");
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);

    // The retry path truncates the streamed text directly on the field.
    transcript.text.truncate(mark);
    transcript.push_str("attempt two\n");
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);

    transcript.text.clear();
    transcript.push_str("rebuilt from scratch\n");
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
    transcript.end_markdown();
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
}

#[test]
fn truncation_without_a_following_append_keeps_the_final_line() {
    init_test_theme();
    let expanded = HashSet::new();
    let mut transcript = Transcript::default();
    transcript.push_str("alpha\n");
    // The markdown marker gives the tail its own block, so `consumed` sits at the truncation
    // point and the tail re-parse is empty.
    transcript.begin_markdown();
    transcript.push_str("beta");
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 40, false);

    // Truncating exactly at the open tail's start leaves nothing to re-parse, so the retained
    // block becomes the transcript's final line and must be re-wrapped as such.
    transcript.text.truncate("alpha\n".len());
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 40, false);
}

#[test]
fn empty_delta_keeps_the_synthesized_closing_fence() {
    init_test_theme();
    let expanded = HashSet::new();
    let mut transcript = Transcript::default();
    transcript.begin_markdown();
    transcript.push_str("```rust\nfn main() {}\n");
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 40, false);

    transcript.push_str("");
    render_cache_assert_matches_legacy(&transcript, &expanded, None, 40, false);
}

#[test]
fn a_streamed_fence_settles_line_by_line_and_renders_like_one_parse() {
    init_test_theme();
    let expanded = HashSet::new();
    let mut lines = vec![
        "intro paragraph\n".to_owned(),
        "\n".to_owned(),
        "```rust\n".to_owned(),
    ];
    for index in 0..30 {
        lines.push(match index % 5 {
            0 => format!("/* a block comment {index} that opens here\n"),
            1 => format!("   and closes {index} */ let value_{index} = {index};\n"),
            2 => "\n".to_owned(),
            3 => format!(
                "fn step_{index}() {{ println!(\"a call long enough to wrap at forty columns\"); }}\n"
            ),
            _ => format!("    // trailing comment {index}\n"),
        });
    }
    let fence_end = lines.len();
    lines.extend(["```\n", "\n", "after the fence\n"].map(str::to_owned));

    let mut streamed = Transcript::default();
    streamed.begin_markdown();
    for (index, line) in lines.iter().enumerate() {
        // Each line arrives in two deltas, so frames also see the text end inside a line.
        let (head, tail) = line.split_at(line.len() / 2);
        for delta in [head, tail] {
            streamed.push_str(delta);
            // The legacy renderer parses the whole text once, so every frame proves the blocks
            // the fence settled on render what one parse of the same text renders.
            render_cache_assert_matches_legacy(&streamed, &expanded, None, 40, false);
        }
        if (2..fence_end).contains(&index) {
            let layout = streamed.layout.borrow();
            let starts = layout
                .as_ref()
                .expect("the streamed render filled the layout")
                .blocks
                .iter()
                .map(|block| block.text_start)
                .collect::<Vec<_>>();
            // The line just completed is a block of its own, followed only by the closer the
            // open fence is drawn with: the next frame parses neither the lines above it again.
            assert_eq!(
                starts[starts.len().saturating_sub(2)..],
                [streamed.text.len() - line.len(), streamed.text.len()],
                "line {index} settled inside the fence"
            );
        }
    }
    streamed.end_markdown();
    render_cache_assert_matches_legacy(&streamed, &expanded, None, 40, false);

    let mut whole = Transcript::default();
    whole.begin_markdown();
    whole.push_str(&lines.concat());
    whole.end_markdown();
    assert_eq!(
        cached_rows(&streamed, 40),
        cached_rows(&whole, 40),
        "a fence streamed line by line renders like parsing the text once"
    );
}

#[test]
fn a_streamed_mermaid_fence_stays_in_the_open_tail_until_it_closes() {
    init_test_theme();
    let expanded = HashSet::new();
    let mut streamed = Transcript::default();
    streamed.begin_markdown();
    streamed.push_str("intro\n\n");
    render_cache_assert_matches_legacy(&streamed, &expanded, None, 60, false);
    let fence_start = streamed.text.len();
    streamed.push_str("```mermaid\ngraph TD\n    A --> B\n");
    render_cache_assert_matches_legacy(&streamed, &expanded, None, 60, false);
    let layout = streamed.layout.borrow();
    let starts = layout
        .as_ref()
        .expect("the streamed render filled the layout")
        .blocks
        .iter()
        .map(|block| block.text_start)
        .collect::<Vec<_>>();
    // The closer turns the fence into a diagram, so its code rows cannot settle before it: the
    // whole fence is one block, followed only by the closer it is drawn with for now.
    assert_eq!(
        starts[starts.len().saturating_sub(2)..],
        [fence_start, streamed.text.len()],
        "{starts:?}"
    );
}

fn toggle_request<'a>(
    expanded: &'a HashSet<u64>,
    toggled_thinking: &'a HashSet<usize>,
    toggled_summary_cards: &'a HashSet<EntryId>,
    hide_thinking: bool,
    width: usize,
) -> TranscriptRenderRequest<'a> {
    TranscriptRenderRequest {
        expanded,
        all_tool_details_expanded: false,
        focused: None,
        width,
        workspace_root: None,
        hide_thinking,
        toggled_thinking,
        summary_cards_expanded: false,
        toggled_summary_cards,
        tool_details_key: "Ctrl+O",
    }
}

/// The rows a layout holds, with its thinking, summary card and tool lines.
type LayoutSnapshot = (
    Vec<Line<'static>>,
    Vec<(usize, usize)>,
    Vec<(EntryId, usize)>,
    Vec<(u64, usize)>,
);

/// The rows the layout holds for `request`, with its thinking, summary card and tool lines.
fn layout_snapshot(
    transcript: &Transcript,
    request: &TranscriptRenderRequest<'_>,
) -> LayoutSnapshot {
    transcript.with_rendered(request, |rendered| {
        (
            (0..rendered.line_count())
                .map(|index| rendered.line(index).clone())
                .collect(),
            rendered.thinking_hit_lines().to_vec(),
            rendered.summary_card_hit_lines().to_vec(),
            rendered.tool_detail_lines().to_vec(),
        )
    })
}

/// Where the rows of the layout's first block live, which only rendering that block again moves.
fn first_block_rows(transcript: &Transcript) -> *const Line<'static> {
    transcript
        .layout
        .borrow()
        .as_ref()
        .and_then(|cache| cache.blocks.first())
        .map(|block| block.lines.as_ptr())
        .expect("the transcript is laid out")
}

/// Panics unless the layout `request` refreshed to matches a layout built from scratch for it.
#[track_caller]
fn assert_refresh_matches_rebuild(
    label: &str,
    transcript: &mut Transcript,
    request: &TranscriptRenderRequest<'_>,
) {
    let refreshed = layout_snapshot(transcript, request);
    transcript.drop_render_cache();
    let rebuilt = layout_snapshot(transcript, request);
    assert_eq!(refreshed, rebuilt, "{label}");
}

/// A transcript of replies and thinking runs, rendered after every piece so the tail refresh
/// splits it into blocks the way a streamed session is.
fn streamed_thinking_transcript(width: usize) -> Transcript {
    let expanded = HashSet::new();
    let none = HashSet::new();
    let cards = HashSet::new();
    let request = toggle_request(&expanded, &none, &cards, false, width);
    let mut transcript = Transcript::default();
    transcript.push_str("header line\n\n");
    let _ = layout_snapshot(&transcript, &request);
    for index in 0..3 {
        transcript.begin_markdown();
        transcript.push_str(&format!("reply {index} before the reasoning\n\n"));
        transcript.end_markdown();
        let _ = layout_snapshot(&transcript, &request);
        push_thinking_run(
            &mut transcript,
            &format!("reasoning {index} that wraps when the terminal is narrow\n\nand goes on"),
        );
        let _ = layout_snapshot(&transcript, &request);
        transcript.begin_markdown();
        transcript.push_str(&format!("reply {index} after the reasoning\n\n"));
        transcript.end_markdown();
        let _ = layout_snapshot(&transcript, &request);
    }
    transcript
}

#[test]
fn toggling_one_thinking_run_parses_only_its_stretch_again() {
    init_test_theme();
    let mut transcript = streamed_thinking_transcript(40);
    let expanded = HashSet::new();
    let cards = HashSet::new();
    let header = first_block_rows(&transcript);

    let toggled = HashSet::from([1_usize]);
    let request = toggle_request(&expanded, &toggled, &cards, false, 40);
    let (rows, hits, _, _) = layout_snapshot(&transcript, &request);
    assert_eq!(
        first_block_rows(&transcript),
        header,
        "the blocks before the run are kept"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| line_text(row).contains("Thinking…"))
            .count(),
        1,
        "only the toggled run collapses"
    );
    assert!(hits.iter().any(|(run, _)| *run == 1));
    assert_refresh_matches_rebuild("one run collapsed", &mut transcript, &request);

    // Opening it again, from a layout built in one parse, renders like a fresh build too.
    let none = HashSet::new();
    let reopened = toggle_request(&expanded, &none, &cards, false, 40);
    assert_refresh_matches_rebuild("the run opened again", &mut transcript, &reopened);
}

#[test]
fn hiding_every_thinking_run_parses_only_the_runs_again() {
    init_test_theme();
    let mut transcript = streamed_thinking_transcript(40);
    let expanded = HashSet::new();
    let none = HashSet::new();
    let cards = HashSet::new();
    let header = first_block_rows(&transcript);

    let hidden = toggle_request(&expanded, &none, &cards, true, 40);
    let (rows, _, _, _) = layout_snapshot(&transcript, &hidden);
    assert_eq!(
        first_block_rows(&transcript),
        header,
        "the blocks before the first run are kept"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| line_text(row).contains("Thinking…"))
            .count(),
        3,
        "every run collapses"
    );
    assert_refresh_matches_rebuild("every run hidden", &mut transcript, &hidden);

    // One run flipped back open against the hidden default.
    let toggled = HashSet::from([2_usize]);
    let one_open = toggle_request(&expanded, &toggled, &cards, true, 40);
    assert_refresh_matches_rebuild("one run open while hidden", &mut transcript, &one_open);
}

#[test]
fn toggling_one_summary_card_parses_only_its_stretch_again() {
    init_test_theme();
    let expanded = HashSet::new();
    let none = HashSet::new();
    let collapsed_cards = HashSet::new();
    let collapsed = toggle_request(&expanded, &none, &collapsed_cards, false, 60);
    let mut transcript = Transcript::default();
    transcript.push_str("header line\n\n");
    let _ = layout_snapshot(&transcript, &collapsed);
    let mut cards = Vec::new();
    for index in 0..3 {
        let card = EntryId::new();
        cards.push(card);
        append_summary_card(
            &mut transcript,
            SummaryCardKind::Compaction,
            card,
            1_000 * (index + 1),
            &format!("summary {index} of the work so far\n\nwith a second paragraph"),
        );
        let _ = layout_snapshot(&transcript, &collapsed);
        transcript.begin_markdown();
        transcript.push_str(&format!("reply {index} after the card\n\n"));
        transcript.end_markdown();
        let _ = layout_snapshot(&transcript, &collapsed);
    }
    let header = first_block_rows(&transcript);

    let opened_cards = HashSet::from([cards[1]]);
    let opened = toggle_request(&expanded, &none, &opened_cards, false, 60);
    let (rows, _, hits, _) = layout_snapshot(&transcript, &opened);
    assert_eq!(
        first_block_rows(&transcript),
        header,
        "the blocks before the card are kept"
    );
    assert!(
        rows.iter()
            .any(|row| line_text(row).contains("summary 1 of the work so far")),
        "the toggled card shows its summary"
    );
    assert!(hits.iter().any(|(card, _)| *card == cards[1]));
    assert_refresh_matches_rebuild("one card opened", &mut transcript, &opened);
    assert_refresh_matches_rebuild("the card closed again", &mut transcript, &collapsed);
}

#[test]
fn a_held_layout_keeps_its_width_until_it_is_let_go() {
    init_test_theme();
    let expanded = HashSet::new();
    let none = HashSet::new();
    let cards = HashSet::new();
    let wide = toggle_request(&expanded, &none, &cards, false, 80);
    let narrow = toggle_request(&expanded, &none, &cards, false, 30);
    let mut transcript = Transcript::default();
    transcript.begin_markdown();
    transcript.push_str(
        "a paragraph long enough to wrap differently at thirty and at eighty columns\n\n",
    );
    let wide_rows = layout_snapshot(&transcript, &wide).0;

    transcript.hold_layout_width(true);
    assert_eq!(
        layout_snapshot(&transcript, &narrow).0,
        wide_rows,
        "a held layout keeps the width it was laid out at"
    );
    transcript.push_str("text that streams in while the layout is held\n");
    let held_rows = layout_snapshot(&transcript, &narrow).0;
    assert!(
        held_rows
            .iter()
            .any(|row| line_text(row).contains("text that streams in while the layout is held")),
        "text keeps streaming into a held layout: {held_rows:?}"
    );

    transcript.hold_layout_width(false);
    let let_go = layout_snapshot(&transcript, &narrow).0;
    assert_ne!(let_go, held_rows, "let go, the layout takes the new width");
    transcript.drop_render_cache();
    assert_eq!(let_go, layout_snapshot(&transcript, &narrow).0);
}

#[test]
fn theme_and_preference_changes_paint_the_transcript_again() {
    init_test_theme();
    let expanded = HashSet::new();
    let none = HashSet::new();
    let cards = HashSet::new();
    let request = toggle_request(&expanded, &none, &cards, false, 60);
    let mut transcript = Transcript::default();
    transcript.begin_markdown();
    transcript.push_str("# heading\n\nsome `code` text\n\n```rust\nfn main() {}\n```\n");
    transcript.end_markdown();
    let painted = layout_snapshot(&transcript, &request).0;

    // Cached spans hold resolved colours; a stale cache is one that still holds these.
    let paint_stale = |transcript: &Transcript| {
        let stale = Style::new().fg(Color::Rgb(1, 2, 3));
        let mut layout = transcript.layout.borrow_mut();
        for block in &mut layout.as_mut().expect("the transcript is laid out").blocks {
            for line in &mut block.lines {
                for span in &mut line.spans {
                    span.style = stale;
                }
            }
        }
    };
    paint_stale(&transcript);
    assert_ne!(
        layout_snapshot(&transcript, &request).0,
        painted,
        "an unchanged key reuses the cached rows"
    );

    // Resolving the active theme again moves the palette generation the way a preview, a save
    // or a reload does, so the rows are painted again in the palette now active.
    theme::restore_active_setting().expect("the active theme resolves");
    assert_eq!(layout_snapshot(&transcript, &request).0, painted);

    // A preference such as the mermaid mode or the code-block indent does the same.
    paint_stale(&transcript);
    preferences::set_markdown_mermaid(preferences::markdown_mermaid())
        .expect("no settings file is written in tests");
    assert_eq!(layout_snapshot(&transcript, &request).0, painted);
}

#[test]
fn transcript_view_lines_match_wrapping_the_concatenated_body() {
    init_test_theme();
    let overlays = [
        String::new(),
        "\n── Agent interaction ──\nWhat now?\n".to_owned(),
        "\n── Login ──\n› ChatGPT · current\n".to_owned(),
        theme::foreground("accent", "\n── Thinking level ──\n"),
    ];
    for (label, transcript) in render_cache_fixtures() {
        for width in [40usize, 80, 120] {
            let expanded = HashSet::new();
            let body = legacy_render_transcript(
                &transcript,
                &expanded,
                None,
                width,
                None,
                false,
                &HashSet::new(),
                "Ctrl+O",
            )
            .rows(width);
            let request = TranscriptRenderRequest {
                expanded: &expanded,
                all_tool_details_expanded: false,
                focused: None,
                width,
                workspace_root: None,
                hide_thinking: false,
                toggled_thinking: &HashSet::new(),
                summary_cards_expanded: false,
                toggled_summary_cards: &HashSet::new(),
                tool_details_key: "Ctrl+O",
            };
            for overlay in &overlays {
                // The body rows are already wrapped, so re-wrapping the concatenation only has
                // to place the overlay rows after them.
                let expected = wrap_text(&format!("{}{overlay}", body.join("\n")), width);
                // An empty overlay appended no rows at all, not the one blank row of empty text.
                let rows = if overlay.is_empty() {
                    Vec::new()
                } else {
                    widgets::text::from_ansi(overlay)
                };
                transcript.with_rendered(&request, |cached| {
                    let view = TranscriptLines::with_cached(
                        Vec::new(),
                        cached,
                        overlay_lines(&rows, width),
                    );
                    let lines = (0..view.line_count())
                        .map(|index| view.line(index).clone())
                        .collect::<Vec<_>>();
                    widgets::equivalence::assert_same_rows(
                        &format!(
                            "transcript view fixture {label} width {width} overlay \
                                 {overlay:?}"
                        ),
                        &lines,
                        &expected,
                        width.min(usize::from(u16::MAX)) as u16,
                    );
                });
            }
        }
    }
}

#[test]
fn cached_tool_detail_lines_follow_transcript_order() {
    init_test_theme();
    let mut transcript = Transcript::default();
    for index in 0..3_u64 {
        let call_id = format!("call-{index}");
        push_tool_call(
            &mut transcript,
            &call_id,
            &format!("make target-{index}"),
            &format!("output {index}\n"),
        );
        transcript.begin_markdown();
        transcript.push_str(&format!("message {index}\n\n"));
        transcript.end_markdown();
    }
    assert_eq!(transcript.tool_detail_ids_in_order(), [1, 2, 3]);

    let expanded = HashSet::new();
    let width = 60;
    let expected = legacy_render_transcript(
        &transcript,
        &expanded,
        Some(2),
        width,
        None,
        false,
        &HashSet::new(),
        "Ctrl+O",
    )
    .rows(width);
    let (tool_lines, focused_line) = transcript.with_rendered(
        &TranscriptRenderRequest {
            expanded: &expanded,
            all_tool_details_expanded: false,
            focused: Some(2),
            width,
            workspace_root: None,
            hide_thinking: false,
            toggled_thinking: &HashSet::new(),
            summary_cards_expanded: false,
            toggled_summary_cards: &HashSet::new(),
            tool_details_key: "Ctrl+O",
        },
        |rendered| {
            (
                rendered.tool_detail_lines().to_vec(),
                rendered.focused_line(),
            )
        },
    );
    assert_eq!(tool_lines.len(), 3);
    for (detail_id, line) in &tool_lines {
        // The card's top border carries its title.
        assert!(
            expected[*line].contains(&format!("make target-{}", detail_id - 1)),
            "detail {detail_id} points at its card title"
        );
    }
    assert_eq!(
        focused_line,
        tool_lines
            .iter()
            .find(|(detail_id, _)| *detail_id == 2)
            .map(|(_, line)| *line)
    );
}

#[test]
fn tool_card_cache_reuses_the_cards_a_rebuild_does_not_change() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.record_tool_start(
        "call-1".to_owned(),
        "bash".to_owned(),
        json!({ "command": "make first" }),
    );
    transcript.record_tool_start(
        "call-2".to_owned(),
        "bash".to_owned(),
        json!({ "command": "make second" }),
    );
    let toggled = HashSet::new();
    // The card's rows start at the blank row the card opens with.
    let card = |transcript: &Transcript, expanded: &HashSet<u64>, focused: Option<u64>| {
        transcript.with_rendered(
            &TranscriptRenderRequest {
                expanded,
                all_tool_details_expanded: false,
                focused,
                width: 60,
                workspace_root: None,
                hide_thinking: false,
                toggled_thinking: &toggled,
                summary_cards_expanded: false,
                toggled_summary_cards: &HashSet::new(),
                tool_details_key: "Ctrl+O",
            },
            |rendered| {
                let lines = rendered.tool_detail_lines();
                let line = lines
                    .iter()
                    .find(|(detail_id, _)| *detail_id == 1)
                    .expect("the first card is on the transcript")
                    .1;
                // The card's rows end where the next card starts.
                let end = lines
                    .iter()
                    .filter(|(detail_id, _)| *detail_id != 1)
                    .map(|(_, line)| *line)
                    .min()
                    .unwrap_or_else(|| rendered.line_count());
                (line..end)
                    .map(|row| line_text(rendered.line(row)))
                    .collect::<Vec<_>>()
            },
        )
    };

    let collapsed = HashSet::new();
    let settled = card(&transcript, &collapsed, None);
    assert!(
        settled[0].contains("$ make first"),
        "the card opens with its call: {settled:?}"
    );

    // Moving the focus onto the other card rebuilds the cache and leaves this card unchanged.
    let unfocused = card(&transcript, &collapsed, Some(2));
    assert_eq!(
        unfocused, settled,
        "a rebuild the card does not change paints the same rows"
    );

    // The card still renders again when its own detail changes.
    transcript.record_tool_end(
        "call-1",
        "first output\n".to_owned(),
        false,
        Some(120),
        None,
    );
    let streamed = card(&transcript, &collapsed, None);
    assert!(
        streamed[1].contains("│ first output "),
        "the card previews the output it just got: {streamed:?}"
    );

    // Expanding the card changes the rows the cache holds for it.
    let expanded = HashSet::from([1u64]);
    let expanded_rows = card(&transcript, &expanded, None);
    assert_ne!(
        expanded_rows, streamed,
        "expanding the card repaints it with its details: {expanded_rows:?}"
    );
}

#[test]
fn tool_detail_order_is_rebuilt_when_history_is_merged_in() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.push_str("session header\n\n");
    let mut history = Transcript::default();
    push_tool_call(&mut history, "old-call", "old command", "old output\n");
    transcript.merge_history_after_header(history);
    push_tool_call(&mut transcript, "new-call", "new command", "new output\n");
    // The merged history detail is renumbered and lands after the header, so it precedes the
    // tool call recorded afterwards.
    assert_eq!(transcript.tool_detail_ids_in_order(), [1, 2]);
    render_cache_assert_matches_legacy(&transcript, &HashSet::new(), None, 60, false);
}

#[test]
fn merging_history_renames_each_marker_once_when_the_id_ranges_overlap() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.push_str("session header\n\n");
    push_tool_call(&mut transcript, "live-1", "live one", "live output\n");
    push_tool_call(&mut transcript, "live-2", "live two", "live output\n");
    let mut history = Transcript::default();
    for index in 1..=4 {
        push_tool_call(
            &mut history,
            &format!("old-{index}"),
            &format!("old command {index}"),
            "old output\n",
        );
    }
    transcript.merge_history_after_header(history);
    // The history's ids 1..=4 move to 3..=6, a range that overlaps the old one: renaming one id at
    // a time turned old 1 into 3 and then both 3s into 5.
    assert_eq!(transcript.tool_detail_ids_in_order(), [3, 4, 5, 6, 1, 2]);
    for index in 1..=4_u64 {
        let new_id = index + 2;
        assert_eq!(
            transcript.text.matches(&tool_detail_marker(new_id)).count(),
            1,
            "detail {new_id} has exactly one marker"
        );
        assert_eq!(
            transcript.call_detail_ids.get(&format!("old-{index}")),
            Some(&new_id)
        );
        assert_eq!(
            transcript.tool_details[&new_id].input["command"].as_str(),
            Some(format!("old command {index}").as_str()),
            "detail {new_id} keeps its own call"
        );
    }
    render_cache_assert_matches_legacy(&transcript, &HashSet::new(), None, 60, false);
}

#[test]
fn renumbering_markers_moves_overlapping_image_indexes_once() {
    let text = format!(
        "a{}b{}c{}d{}e\u{e000}vanora-image:01\u{e001}",
        transcript_image_marker(0),
        transcript_image_marker(1),
        tool_detail_marker(7),
        bash_block_marker(3),
    );
    let renumbered = renumber_transcript_markers(
        &text,
        &HashMap::from([(7, 2)]),
        &HashMap::from([(3, 9)]),
        1,
        2,
    );
    assert_eq!(
        renumbered,
        format!(
            "a{}b{}c{}d{}e\u{e000}vanora-image:01\u{e001}",
            transcript_image_marker(1),
            transcript_image_marker(2),
            tool_detail_marker(2),
            bash_block_marker(9),
        ),
        "every marker moves once and a non-canonical body stays text"
    );
}

#[test]
fn merge_history_after_header_preserves_and_renumbers_bash_blocks() {
    let mut live = Transcript::default();
    live.record_bash_block(BashBlock {
        command: "echo live".to_owned(),
        output: "live\n".to_owned(),
        is_error: false,
        cancelled: false,
        exit_code: Some(0),
        full_output_path: None,
        full_output_error: None,
        exclude_from_context: false,
        truncated: false,
    });

    let mut history = Transcript::default();
    history.record_bash_block(BashBlock {
        command: "echo old".to_owned(),
        output: "old\n".to_owned(),
        is_error: false,
        cancelled: false,
        exit_code: Some(0),
        full_output_path: None,
        full_output_error: None,
        exclude_from_context: false,
        truncated: false,
    });

    live.merge_history_after_header(history);

    assert_eq!(live.bash_blocks.len(), 2);
    let commands: Vec<&str> = live
        .bash_blocks
        .values()
        .map(|block| block.command.as_str())
        .collect();
    assert!(commands.contains(&"echo live"), "{commands:?}");
    assert!(commands.contains(&"echo old"), "{commands:?}");
    for id in live.bash_blocks.keys() {
        assert!(
            live.text.contains(&bash_block_marker(*id)),
            "merged transcript text must reference renumbered bash block {id}"
        );
    }
}
