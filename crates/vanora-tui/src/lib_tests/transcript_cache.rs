//! The transcript render cache against the legacy renderer, thinking runs, tool detail
//! toggles and marker renumbering.

use super::*;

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
    push_tool_call(
        &mut transcript,
        "call-2",
        "gh run list",
        "completed\tcancelled\t构建\r\n",
    );
    app.transcript = transcript;

    app.toggle_all_tool_details();
    assert!(app.all_tool_details_expanded);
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
            .map(|index| line_text(&rendered.line(index)))
            .collect::<Vec<_>>()
            .join("\n")
    });
    assert!(expanded.contains("fourth output line"));

    app.toggle_all_tool_details();
    assert!(!app.all_tool_details_expanded);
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
                .map(|index| line_text(&rendered.line(index)))
                .collect::<Vec<_>>()
                .join("\n")
        });
    assert!(!collapsed.contains("line one"));
    for view in [&collapsed, &expanded] {
        let row = view
            .lines()
            .find(|line| line.contains("completed"))
            .unwrap();
        assert!(row.contains("completed   cancelled   构建"), "{row:?}");
        assert!(
            !row.contains(['\r', char::REPLACEMENT_CHARACTER]),
            "{row:?}"
        );
    }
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
        .map(|(_, row)| crate::line_text(&rows[*row]))
        .filter(|row| !row.trim().is_empty())
        .collect::<Vec<_>>();
    assert_eq!(expanded_content_hits, ["second reasoning"]);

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
        .map(crate::line_text)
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
fn native_thinking_preserves_literal_tags_in_stream_and_replay() {
    init_test_theme();
    let mut app = test_app();
    let stream =
        |app: &mut App, event| app.handle_agent_event(AgentEvent::AssistantStream { event });
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: "<thin".to_owned(),
        },
    );
    assert!(painted_thinking_text(&app.transcript, false).contains("<thin"));
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: "king>**Draft summary**</think".to_owned(),
        },
    );
    assert!(
        painted_thinking_text(&app.transcript, false).contains("<thinking>Draft summary</think")
    );
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: "ing>".to_owned(),
        },
    );
    assert!(
        painted_thinking_text(&app.transcript, false)
            .contains("<thinking>Draft summary</thinking>")
    );
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "Visible reply".to_owned(),
    });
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
    assert_eq!(
        shown.trim(),
        "<thinking>Updated summary</thinking>\n\nVisible reply"
    );
    let folded = painted_thinking_text(&app.transcript, true);
    assert_eq!(folded.matches("Thinking…").count(), 1, "{folded}");
    assert!(
        !folded.contains("<thinking>")
            && !folded.contains("summary")
            && folded.contains("Visible reply"),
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

#[rstest::rstest]
#[case::interleaved_in_one_response(false)]
#[case::new_response_reuses_content_index(true)]
fn thinking_deltas_stream_on_each_side_of_a_tool(#[case] next_response: bool) {
    init_test_theme();
    let mut app = test_app();
    let mut mapper = vanora_core::runtime::pi_events::PiJsonEventMapper::with_vanora_extensions();
    let mut decoder = crate::remote_events::RemoteEventDecoder::default();
    // The local TUI also receives Pi message updates, without a separate stream Start.
    let mut send = |app: &mut App, event| {
        for record in mapper.map(event).unwrap() {
            app.handle_agent_event(decoder.decode(record).unwrap());
        }
    };
    let stream = |event| AgentEvent::AssistantStream { event };
    let start = || AgentEvent::MessageStart {
        message: json!({"role": "assistant", "content": []}),
    };
    let before = "Inspect the layout.";
    let after = "Check the offsets.";
    let command = "printf fixture";
    send(&mut app, start());
    send(
        &mut app,
        stream(AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: format!("{before}\n\n"),
        }),
    );
    if next_response {
        send(
            &mut app,
            stream(AssistantStreamEvent::ThinkingEnd {
                content_index: 0,
                content: before.to_owned(),
            }),
        );
    }
    send(
        &mut app,
        stream(AssistantStreamEvent::ToolCallStart {
            content_index: 1,
            id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: String::new(),
        }),
    );
    send(
        &mut app,
        stream(AssistantStreamEvent::ToolCallEnd {
            content_index: 1,
            id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: json!({"command": command}),
            arguments_error: None,
        }),
    );
    if next_response {
        send(
            &mut app,
            AgentEvent::MessageEnd {
                message: json!({"role": "assistant", "stopReason": "toolUse"}),
            },
        );
        send(
            &mut app,
            AgentEvent::ToolCallStart {
                id: "call-1".to_owned(),
                name: "bash".to_owned(),
                input: json!({"command": command}),
                arguments_error: None,
            },
        );
        send(&mut app, start());
    }
    let _ = painted_thinking_text(&app.transcript, false);
    send(
        &mut app,
        stream(AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: after.to_owned(),
        }),
    );
    let assert_order = |app: &App, before: &str, after: &str| {
        let shown = painted_thinking_text(&app.transcript, false);
        let [before, tool, after] = [before, command, after].map(|text| {
            assert_eq!(shown.matches(text).count(), 1, "{shown}");
            shown.find(text).unwrap()
        });
        assert!(before < tool && tool < after, "{shown}");
    };
    assert_order(&app, before, after);

    let (final_before, final_after) = if next_response {
        (before, after)
    } else {
        (
            "Inspect the transcript layout.",
            "Review the updated offsets.",
        )
    };
    send(
        &mut app,
        stream(AssistantStreamEvent::ThinkingEnd {
            content_index: 0,
            content: if next_response {
                final_after.to_owned()
            } else {
                format!("{final_before}\n\n{final_after}")
            },
        }),
    );
    send(
        &mut app,
        stream(AssistantStreamEvent::Done {
            stop_reason: None,
            usage: None,
        }),
    );
    assert_order(&app, final_before, final_after);
}

#[test]
fn interrupted_thinking_clears_stream_state_for_reused_content_index() {
    init_test_theme();
    let mut app = test_app();
    let stream =
        |app: &mut App, event| app.handle_agent_event(AgentEvent::AssistantStream { event });

    app.handle_agent_event(AgentEvent::MessageStart {
        message: json!({"role": "assistant", "content": []}),
    });
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: "Interrupted reasoning".to_owned(),
        },
    );
    app.handle_worker_event(UiEvent::RemoteTurnInterrupted);
    assert!(
        app.streaming_thinking.is_empty(),
        "interrupting a turn must clear streaming thinking blocks before content indexes are reused"
    );

    // Without an explicit AgentStart or stream Start, reusing content_index 0 on the next
    // response must open a separate block instead of reconciling the interrupted run.
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: "Next reasoning".to_owned(),
        },
    );
    stream(
        &mut app,
        AssistantStreamEvent::ThinkingEnd {
            content_index: 0,
            content: "Next reasoning".to_owned(),
        },
    );

    let shown = painted_thinking_text(&app.transcript, false);
    let first = shown
        .find("Interrupted reasoning")
        .unwrap_or_else(|| panic!("missing interrupted thinking: {shown}"));
    let notice = shown
        .find("■ Interrupted")
        .unwrap_or_else(|| panic!("missing interrupted notice: {shown}"));
    let second = shown
        .find("Next reasoning")
        .unwrap_or_else(|| panic!("missing next thinking: {shown}"));
    assert_eq!(shown.matches("Interrupted reasoning").count(), 1, "{shown}");
    assert_eq!(shown.matches("Next reasoning").count(), 1, "{shown}");
    assert!(first < notice && notice < second, "{shown}");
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
    for delta in ["**Inspect ", "the layout**\n\n", "**Check"] {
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
        "Inspect the layout\n\n**Check"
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
            .map(crate::line_text)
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
    crate::session_transcript::append_thinking_block(
        &mut history,
        "**Inspect the layout**\n\n**Check offsets**\n\n**Reading `A****B`**\n\n```\n**literal****stars**\n```",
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
    layout: &mut widgets::markdown::legacy::MarkdownLayout,
    width: usize,
    thinking: bool,
) {
    let terminated = if markdown_enabled {
        let rows = widgets::markdown::legacy::markdown_lines(text, layout, width);
        let terminated = rows.ends_with_newline;
        let mut lines = rows.lines;
        legacy_italicize(&mut lines, thinking);
        rendered.push_str(&crate::widgets::text::to_ansi(&lines));
        terminated
    } else if thinking {
        let mut lines = widgets::text::raw_rows(text);
        legacy_italicize(&mut lines, true);
        rendered.push_str(&crate::widgets::text::to_ansi(&lines));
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
    layout: &widgets::markdown::legacy::MarkdownLayout,
    accumulated_ends_with_newline: bool,
) {
    let mut lines = Vec::new();
    widgets::markdown::legacy::close_layout(&mut lines, layout, accumulated_ends_with_newline);
    rendered.push_str(&crate::widgets::text::to_ansi(&lines));
}

/// The ANSI predecessor of the collapsed reasoning row: the label plus its newline.
fn legacy_collapsed_thinking_row() -> String {
    let mut row = crate::widgets::text::to_ansi(&[crate::widgets::text::thinking_label()]);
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
    let mut markdown = widgets::markdown::legacy::MarkdownLayout::default();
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
                markdown = widgets::markdown::legacy::MarkdownLayout::default();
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
                markdown = widgets::markdown::legacy::MarkdownLayout::default();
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
            TranscriptMarkerKind::LiveBash => {
                rest = &rest[LIVE_BASH_MARKER.len()..];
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
                        rendered.push_str(&crate::widgets::text::to_ansi(
                            &crate::widgets::tool_card::render(
                                detail,
                                expanded_details.contains(&detail_id),
                                focused_detail == Some(detail_id),
                                width,
                                workspace_root,
                                tool_details_key,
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
                    Some(preview) => rendered
                        .push_str(&crate::widgets::text::to_ansi(&preview.rows(width, None))),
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
fn user_message_rows_paint_a_full_width_band() {
    init_test_theme();
    let band = theme::color("userMessageBg").expect("the test theme paints the band");
    let width = 28u16;
    let expanded = HashSet::new();
    let long = "the task runner must persist its state between runs ".repeat(3);
    let wrapped = format!("{long}\n\nshort paragraph\n\n{long}\n\nlast line");
    // The wrapped message carries blank rows between paragraphs: the rows after a wrapped one
    // used to read their band flag at the wrong index and lost the margin bar.
    for (text, image_marker) in [
        ("a short message".to_owned(), ""),
        (
            "a user message long enough to wrap well past the terminal width".to_owned(),
            " [image]",
        ),
        (wrapped, ""),
    ] {
        let mut transcript = Transcript::default();
        append_user_transcript_message(&mut transcript, &text, image_marker);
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
fn a_late_reference_relayouts_the_retained_markdown_prefix() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.begin_markdown();
    let mut source = String::new();
    let assert_layout = |transcript: &Transcript, source: &str| {
        let streamed = cached_rows(transcript, 40);
        let mut whole = Transcript::default();
        whole.begin_markdown();
        whole.push_str(source);
        let whole = cached_rows(&whole, 40);
        let paint = |rows: &[Line<'static>]| {
            rows.iter()
                .map(|row| widgets::equivalence::buffer_from_line(row, 40))
                .collect::<Vec<_>>()
        };
        assert_eq!(paint(&streamed), paint(&whole), "after {source:?}");
    };
    for chunk in [
        "See [the guide][guide].\n\n",
        "Another paragraph.\n\n",
        "[guide]: https://example.com",
        "/guide\n",
        "\nFinished.\n\n",
    ] {
        source.push_str(chunk);
        transcript.push_str(chunk);
        assert_layout(&transcript, &source);
    }
    let cut = source.find("[guide]:").unwrap();
    transcript.truncate_text(MARKDOWN_START_MARKER.len() + cut);
    source.truncate(cut);
    assert_layout(&transcript, &source);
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
    lines.extend(["```\n", "\n", "after the fence\n"].map(str::to_owned));

    let mut streamed = Transcript::default();
    streamed.begin_markdown();
    for line in &lines {
        // Each line arrives in two deltas, so frames also see the text end inside a line.
        let (head, tail) = line.split_at(line.len() / 2);
        for delta in [head, tail] {
            streamed.push_str(delta);
            // The legacy renderer parses the whole text once, so every frame proves the blocks
            // the fence settled on render what one parse of the same text renders.
            render_cache_assert_matches_legacy(&streamed, &expanded, None, 40, false);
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

    let toggled_thinking = HashSet::new();
    let toggled_cards = HashSet::new();
    let request = toggle_request(&expanded, &toggled_thinking, &toggled_cards, false, 160);
    whole.with_rendered(&request, |rendered| {
        let body = (0..rendered.line_count())
            .map(|index| rendered.line(index))
            .filter(|line| line_text(line).contains("fn step_"))
            .collect::<Vec<_>>();
        assert_eq!(body.len(), 6);
        let used = body.iter().map(|line| line.spans.len()).sum::<usize>();
        let reserved = body.iter().map(|line| line.spans.capacity()).sum::<usize>();
        assert_eq!(
            reserved, used,
            "unwrapped code rows retain only their styled spans"
        );
    });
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

    let toggled = HashSet::from([1_usize]);
    let request = toggle_request(&expanded, &toggled, &cards, false, 40);
    let (rows, hits, _, _) = layout_snapshot(&transcript, &request);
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

    let opened_cards = HashSet::from([cards[1]]);
    let opened = toggle_request(&expanded, &none, &opened_cards, false, 60);
    let (rows, _, hits, _) = layout_snapshot(&transcript, &opened);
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

    // Resolving the active theme again moves the palette generation the way a preview, a save
    // or a reload does, so the rows are painted again in the palette now active.
    theme::restore_active_setting().expect("the active theme resolves");
    let restored = layout_snapshot(&transcript, &request).0;
    transcript.drop_render_cache();
    assert_eq!(
        restored,
        layout_snapshot(&transcript, &request).0,
        "a theme change paints the rows a fresh layout builds"
    );
    assert_eq!(restored, painted);

    // A preference such as the mermaid mode or the code-block indent does the same.
    preferences::set_markdown_mermaid(preferences::markdown_mermaid())
        .expect("no settings file is written in tests");
    let preferred = layout_snapshot(&transcript, &request).0;
    transcript.drop_render_cache();
    assert_eq!(
        preferred,
        layout_snapshot(&transcript, &request).0,
        "a preference change paints the rows a fresh layout builds"
    );
    assert_eq!(preferred, painted);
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
            strip_ansi(&expected[*line]).contains(&format!("make target-{}", detail_id - 1)),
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
                    .map(|row| line_text(&rendered.line(row)))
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
fn merging_history_renames_each_marker_once_when_the_id_ranges_overlap() {
    init_test_theme();
    let mut transcript = Transcript::default();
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
    transcript.prepend_history(history);
    // The history's ids 1..=4 move to 3..=6, a range that overlaps the old one: renaming one id at
    // a time turned old 1 into 3 and then both 3s into 5.
    assert_eq!(transcript.tool_detail_ids_in_order(), [3, 4, 5, 6, 1, 2]);
    let rows = cached_rows(&transcript, 60);
    let texts = rows.iter().map(line_text).collect::<Vec<_>>();
    let row_of = |command: &str| {
        let needle = format!("$ {command}");
        let rows = texts
            .iter()
            .enumerate()
            .filter(|(_, row)| row.contains(&needle))
            .map(|(row, _)| row)
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 1, "one row carries {needle:?}: {texts:?}");
        rows[0]
    };
    let old = (1..=4)
        .map(|index| row_of(&format!("old command {index}")))
        .collect::<Vec<_>>();
    assert!(
        old.windows(2).all(|rows| rows[0] < rows[1]),
        "the merged history renders in its own order: {texts:?}"
    );
    let live = [row_of("live one"), row_of("live two")];
    assert!(
        old[3] < live[0],
        "the merged history renders above the live calls: {texts:?}"
    );
    render_cache_assert_matches_legacy(&transcript, &HashSet::new(), None, 60, false);
}

#[test]
fn merging_history_keeps_one_card_for_a_call_the_run_replay_already_started() {
    init_test_theme();
    // A tab opening a running conversation: the run replay starts the tool that the saved
    // message called before the saved history arrives.
    let mut transcript = Transcript::default();
    let input = json!({ "command": "slow command" });
    transcript.record_tool_start("call-1".to_owned(), "bash".to_owned(), input.clone());
    let mut history = Transcript::default();
    history.push_str("the saved prompt\n\n");
    history.record_tool_start("call-1".to_owned(), "bash".to_owned(), input);
    transcript.prepend_history(history);
    transcript.record_tool_end(
        "call-1",
        "finished output\n".to_owned(),
        false,
        Some(120),
        None,
    );

    let texts = cached_rows(&transcript, 60)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>();
    let cards = texts
        .iter()
        .enumerate()
        .filter(|(_, row)| row.contains("$ slow command"))
        .map(|(row, _)| row)
        .collect::<Vec<_>>();
    assert_eq!(cards.len(), 1, "the call has one card: {texts:?}");
    let prompt = texts
        .iter()
        .position(|row| row.contains("the saved prompt"))
        .unwrap_or_else(|| panic!("the saved prompt is rendered: {texts:?}"));
    assert!(
        prompt < cards[0],
        "the card follows the saved prompt: {texts:?}"
    );
    assert!(
        texts.iter().any(|row| row.contains("finished output")),
        "the card shows the result that arrived after the merge: {texts:?}"
    );
    render_cache_assert_matches_legacy(&transcript, &HashSet::new(), None, 60, false);
}

#[test]
fn history_comes_before_an_answer_that_already_streams_and_a_reload_replaces_both() {
    init_test_theme();
    let mut app = test_app();
    let stream = |app: &mut App, text: &str| {
        app.handle_agent_event(AgentEvent::TextDelta {
            text: text.to_owned(),
        });
    };
    let history = || {
        let mut history = Transcript::default();
        append_user_transcript_message(&mut history, "The saved prompt", "");
        history
    };
    let rows = |app: &App| {
        cached_rows(&app.transcript, 60)
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
    };
    let position = |rows: &[String], needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} is rendered: {rows:?}"))
    };

    stream(&mut app, "First paragraph.\n\nSecond ");
    app.handle_worker_event(UiEvent::RemoteHistoryLoaded {
        history: history(),
        anchor_at: None,
        prompts: Vec::new(),
        older_before: None,
    });
    stream(&mut app, "paragraph.");
    let loaded = rows(&app);
    let first = position(&loaded, "First paragraph.");
    assert!(position(&loaded, "The saved prompt") < first, "{loaded:?}");
    assert!(first < position(&loaded, "Second paragraph."), "{loaded:?}");

    app.handle_worker_event(UiEvent::RemoteHistoryReloaded {
        history: history(),
        older_before: None,
    });
    let reloaded = rows(&app);
    let prompts = reloaded
        .iter()
        .filter(|row| row.contains("The saved prompt"))
        .count();
    assert_eq!(prompts, 1, "{reloaded:?}");
    assert!(
        !reloaded.iter().any(|row| row.contains("paragraph.")),
        "{reloaded:?}"
    );
}

#[test]
fn prepending_history_preserves_and_renumbers_bash_blocks() {
    init_test_theme();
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

    live.prepend_history(history);

    let texts = cached_rows(&live, 60)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>();
    let row_of = |needle: &str| {
        texts
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} is rendered: {texts:?}"))
    };
    let old_title = row_of("$ echo old");
    let live_title = row_of("$ echo live");
    let output_row = |output: &str| {
        let command = format!("$ echo {output}");
        texts
            .iter()
            .position(|row| row.contains(output) && !row.contains(&command))
            .unwrap_or_else(|| panic!("the {output:?} output is rendered: {texts:?}"))
    };
    let old_output = output_row("old");
    let live_output = output_row("live");
    assert!(
        old_title < old_output && live_title < live_output,
        "each box keeps its own command and output: {texts:?}"
    );
}

#[test]
fn stream_notice_mid_thinking_preserves_thinking_style_folding_and_adjacent_cards() {
    init_test_theme();
    let render = |app: &App| -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
        let key = app.keymap.current().display_keys(keymap::TOOLS_EXPAND);
        let request = conversation_request(app, 80, &key);
        app.transcript.with_rendered(&request, |rendered| {
            let rows = (0..rendered.line_count())
                .map(|index| rendered.line(index).clone())
                .collect::<Vec<_>>();
            (rows, rendered.thinking_hit_lines().to_vec())
        })
    };
    let thinking_fg = theme::fg("thinkingText").fg;
    let prose_fg = theme::fg("text").fg;
    let span_for = |rows: &[Line<'static>], row_needle: &str, span_needle: &str| {
        let row = rows
            .iter()
            .find(|line| line_text(line).contains(row_needle))
            .unwrap_or_else(|| {
                let texts = rows.iter().map(line_text).collect::<Vec<_>>();
                panic!("row containing {row_needle:?} missing: {texts:?}")
            });
        row.spans
            .iter()
            .find(|span| span.content.contains(span_needle))
            .unwrap_or_else(|| panic!("span {span_needle:?} missing in row {row:?}"))
            .clone()
    };

    // 1. Mid-thinking /goal notice keeps gray italic Markdown thinking style and hit lines.
    let mut app = test_app_with_active_goal();
    app.handle_agent_event(AgentEvent::AgentStart);
    app.handle_agent_event(AgentEvent::MessageStart {
        message: json!({"role": "assistant", "content": []}),
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: "First **bold** thought.".to_owned(),
        },
    });
    let _ = render(&app);
    assert!(handle_tui_goal_command(&mut app, None, "/goal"));
    let _ = render(&app);
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: " Second **bold** thought.\n\nStill thinking.".to_owned(),
        },
    });

    // Check during streaming before ThinkingEnd, then again after ThinkingEnd + final reply.
    let (streaming_rows, streaming_hits) = render(&app);
    let second_streaming = span_for(&streaming_rows, "Second", "Second");
    assert_eq!(
        second_streaming.style.fg, thinking_fg,
        "{second_streaming:?}"
    );
    assert!(
        second_streaming
            .style
            .add_modifier
            .contains(Modifier::ITALIC),
        "{second_streaming:?}"
    );
    let second_bold = span_for(&streaming_rows, "Second", "bold");
    assert_eq!(second_bold.style.fg, thinking_fg, "{second_bold:?}");
    assert!(
        second_bold.style.add_modifier.contains(Modifier::BOLD),
        "Markdown formatting continues after a notice: {second_bold:?}"
    );
    assert!(
        !line_text(
            streaming_rows
                .iter()
                .find(|line| line_text(line).contains("Second"))
                .unwrap()
        )
        .contains("**"),
        "raw markdown delimiters should not leak after a notice"
    );
    let still_streaming = span_for(&streaming_rows, "Still thinking.", "Still thinking.");
    assert_eq!(still_streaming.style.fg, thinking_fg, "{still_streaming:?}");
    assert!(
        still_streaming
            .style
            .add_modifier
            .contains(Modifier::ITALIC),
        "{still_streaming:?}"
    );
    let streaming_texts = streaming_rows.iter().map(line_text).collect::<Vec<_>>();
    let first_row = streaming_texts
        .iter()
        .position(|line| line.contains("First"))
        .unwrap();
    let goal_row = streaming_texts
        .iter()
        .position(|line| line.contains("Objective: Ship /goal"))
        .unwrap();
    let second_row = streaming_texts
        .iter()
        .position(|line| line.contains("Second"))
        .unwrap();
    let still_row = streaming_texts
        .iter()
        .position(|line| line.contains("Still thinking."))
        .unwrap();
    assert!(first_row < goal_row && goal_row < second_row && second_row < still_row);
    assert!(
        streaming_hits.contains(&(0, first_row)),
        "{streaming_hits:?}"
    );
    assert!(
        streaming_hits.contains(&(0, second_row)),
        "{streaming_hits:?}"
    );
    assert!(
        streaming_hits.contains(&(0, still_row)),
        "{streaming_hits:?}"
    );
    assert!(
        !streaming_hits.iter().any(|(_, row)| *row == goal_row),
        "notice rows must not be clickable thinking rows: {streaming_hits:?}"
    );

    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingEnd {
            content_index: 0,
            content: "First **bold** thought. Second **bold** thought.\n\nStill thinking."
                .to_owned(),
        },
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "Visible reply.".to_owned(),
    });
    let (expanded_rows, _) = render(&app);
    let reply_span = span_for(&expanded_rows, "Visible reply.", "Visible reply.");
    assert_eq!(reply_span.style.fg, prose_fg, "{reply_span:?}");
    assert!(
        !reply_span.style.add_modifier.contains(Modifier::ITALIC),
        "{reply_span:?}"
    );

    // 2. Collapsing the thinking run hides both halves without hiding the /goal notice, and
    // expanding restores the exact output of a fresh layout build.
    app.toggled_thinking_runs.insert(0);
    let (collapsed_rows, _) = render(&app);
    let collapsed_text = collapsed_rows
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        collapsed_text.matches("Thinking…").count(),
        1,
        "{collapsed_text}"
    );
    assert!(
        collapsed_text.contains("Objective: Ship /goal"),
        "{collapsed_text}"
    );
    assert!(
        collapsed_text.contains("Visible reply."),
        "{collapsed_text}"
    );
    assert!(!collapsed_text.contains("First"), "{collapsed_text}");
    assert!(!collapsed_text.contains("Second"), "{collapsed_text}");
    assert!(
        !collapsed_text.contains("Still thinking."),
        "{collapsed_text}"
    );

    app.toggled_thinking_runs.remove(&0);
    let (reexpanded_rows, _) = render(&app);
    app.transcript.drop_render_cache();
    let (fresh_rows, _) = render(&app);
    assert_eq!(reexpanded_rows, fresh_rows);

    // 3. Streaming thinking while hide_thinking is active never leaks deltas after a /goal notice.
    let mut hidden_app = test_app_with_active_goal();
    hidden_app.show_thinking_blocks = false;
    hidden_app.handle_agent_event(AgentEvent::AgentStart);
    hidden_app.handle_agent_event(AgentEvent::MessageStart {
        message: json!({"role": "assistant", "content": []}),
    });
    hidden_app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: "Hidden part one.".to_owned(),
        },
    });
    let _ = render(&hidden_app);
    assert!(handle_tui_goal_command(&mut hidden_app, None, "/goal"));
    let _ = render(&hidden_app);
    hidden_app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: " Hidden part two.".to_owned(),
        },
    });
    let (hidden_streaming_rows, _) = render(&hidden_app);
    let hidden_streaming_text = hidden_streaming_rows
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        hidden_streaming_text.matches("Thinking…").count(),
        1,
        "{hidden_streaming_text}"
    );
    assert_eq!(
        hidden_streaming_text
            .matches("Objective: Ship /goal")
            .count(),
        1,
        "{hidden_streaming_text}"
    );
    assert!(
        !hidden_streaming_text.contains("Hidden part one.")
            && !hidden_streaming_text.contains("Hidden part two."),
        "collapsed thinking must not leak across a notice: {hidden_streaming_text}"
    );
    hidden_app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingEnd {
            content_index: 0,
            content: "Hidden part one. Hidden part two.".to_owned(),
        },
    });
    hidden_app.handle_agent_event(AgentEvent::TextDelta {
        text: "After hidden thinking.".to_owned(),
    });
    let (hidden_done_rows, _) = render(&hidden_app);
    let hidden_done_text = hidden_done_rows
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        hidden_done_text.contains("After hidden thinking."),
        "{hidden_done_text}"
    );
    assert!(
        !hidden_done_text.contains("Hidden part"),
        "{hidden_done_text}"
    );

    // 4. Updating or expanding a tool card immediately after a /goal notice does not duplicate it.
    let mut tool_app = test_app_with_active_goal();
    assert!(handle_tui_goal_command(&mut tool_app, None, "/goal"));
    let _ = render(&tool_app);
    tool_app.handle_agent_event(AgentEvent::ToolCallStart {
        id: "call-1".to_owned(),
        name: "bash".to_owned(),
        input: json!({"command": "echo hi"}),
        arguments_error: None,
    });
    let _ = render(&tool_app);
    tool_app.handle_agent_event(AgentEvent::ToolCallEnd {
        id: "call-1".to_owned(),
        name: "bash".to_owned(),
        content: "hi\n".to_owned(),
        is_error: false,
        duration_ms: Some(10),
        details: None,
    });
    let _ = render(&tool_app);
    let detail_id = tool_app.transcript.call_detail_ids["call-1"];
    tool_app.expanded_tool_details.insert(detail_id);
    let (tool_rows, _) = render(&tool_app);
    let tool_text = tool_rows
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        tool_text.matches("Objective: Ship /goal").count(),
        1,
        "re-rendering an adjacent tool card must not duplicate the notice: {tool_text}"
    );
}

#[test]
fn paginated_split_tool_call_merges_header_on_prepend_without_duplicate_card() {
    init_test_theme();
    let older_assistant = vanora_core::runtime::SessionEntry {
        id: EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({
            "type": "assistant",
            "payload": {
                "text": "Running check.",
                "tool_calls": [{
                    "id": "call-split-1",
                    "name": "bash",
                    "input": { "command": "cargo check --workspace" }
                }],
                "stop_reason": "toolUse"
            }
        }),
    };
    let newer_result = vanora_core::runtime::SessionEntry {
        id: EntryId::new(),
        parent_id: Some(older_assistant.id),
        created_at_ms: 2,
        kind: "message".to_owned(),
        data: json!({
            "type": "tool_result",
            "payload": {
                "id": "call-split-1",
                "content": "Finished dev profile\n",
                "is_error": false,
                "replay": {
                    "toolName": "bash",
                    "content": [{ "type": "text", "text": "Finished dev profile\n" }]
                }
            }
        }),
    };

    let (newer_transcript, _) = transcript_from_entries_with_older([&newer_result], None, true);
    assert_eq!(newer_transcript.tool_details.len(), 1);
    let placeholder = newer_transcript.tool_details.values().next().unwrap();
    assert!(placeholder.awaiting_call_header);
    assert_eq!(
        placeholder.output.as_deref(),
        Some("Finished dev profile\n")
    );

    let (older_transcript, _) = transcript_from_entries_with_older([&older_assistant], None, false);

    let mut app = test_app();
    app.handle_worker_event(UiEvent::RemoteHistoryLoaded {
        history: newer_transcript,
        anchor_at: None,
        prompts: vec!["latest prompt".to_owned()],
        older_before: Some(newer_result.id.to_string()),
    });
    app.document_rows = 40;
    app.transcript_rows = 10;
    app.scroll_from_bottom = 25;
    app.transcript_frozen_row = Some(5);
    app.transcript_reading_source = None;

    let req = app
        .older_history_prefetch_request()
        .expect("scrolling near top should request older page");
    assert!(matches!(
        req,
        SessionSettingRequest::LoadOlderHistory { .. }
    ));
    assert!(app.older_history_loading);

    app.handle_worker_event(UiEvent::RemoteOlderHistoryLoaded {
        before: newer_result.id.to_string(),
        history: older_transcript,
        prompts: vec!["older prompt".to_owned()],
        older_before: None,
    });
    assert!(!app.older_history_loading);
    assert_eq!(app.older_history_before, None);
    assert_eq!(
        app.transcript_frozen_row, None,
        "unmapped scroll anchor drops top-relative frozen row so scroll_from_bottom holds steady"
    );
    assert_eq!(app.scroll_from_bottom, 25);
    assert_eq!(
        app.prompt_history
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["latest prompt", "older prompt"]
    );

    // Split assistant/tool_result merged into one single card with no duplicate markers.
    assert_eq!(app.transcript.tool_details.len(), 1);
    assert_eq!(app.transcript.tool_order.len(), 1);
    let merged = app.transcript.tool_details.values().next().unwrap();
    assert!(!merged.awaiting_call_header);
    assert_eq!(merged.name, "bash");
    assert_eq!(merged.input["command"], json!("cargo check --workspace"));
    assert_eq!(merged.output.as_deref(), Some("Finished dev profile\n"));

    let rendered = cached_rows(&app.transcript, 80)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("cargo check --workspace"), "{rendered}");
    assert!(rendered.contains("Finished dev profile"), "{rendered}");
}

#[test]
fn live_sliding_window_trim_bounds_overgrown_transcript_and_guards_busy_or_scrolled() {
    init_test_theme();
    let mut app = test_app();
    app.state = RunState::Editing;
    app.transcript
        .push_str(&"line of accumulated output\n".repeat(25_000));
    assert!(app.transcript.text.len() > 512 * 1024);

    // Guarded when scrolled up, running, or inspecting an expanded card.
    app.scroll_from_bottom = 5;
    assert!(app.live_history_trim_request().is_none());
    app.scroll_from_bottom = 0;

    app.state = RunState::Running;
    assert!(app.live_history_trim_request().is_none());
    app.state = RunState::Editing;

    app.expanded_tool_details.insert(1);
    assert!(app.live_history_trim_request().is_none());
    app.expanded_tool_details.clear();

    // Idle at bottom triggers TrimLiveHistory once.
    assert!(matches!(
        app.live_history_trim_request(),
        Some(SessionSettingRequest::TrimLiveHistory)
    ));
    assert!(app.live_trim_in_flight);
    assert!(app.live_history_trim_request().is_none());

    let mut recent = Transcript::default();
    recent.push_str("recent window\n");
    app.handle_worker_event(UiEvent::RemoteLiveHistoryTrimmed {
        history: Some(recent),
        older_before: Some("cursor-older".to_owned()),
    });
    assert!(!app.live_trim_in_flight);
    assert_eq!(app.transcript.text, "recent window\n");
    assert_eq!(app.older_history_before.as_deref(), Some("cursor-older"));

    // Even if a trimmed 64-entry recent page itself exceeds 512 KiB, the adaptive threshold must
    // prevent immediate re-triggering.
    let mut big_recent = Transcript::default();
    big_recent.push_str(&"x".repeat(600 * 1024));
    app.handle_worker_event(UiEvent::RemoteLiveHistoryTrimmed {
        history: Some(big_recent),
        older_before: Some("cursor-older-2".to_owned()),
    });
    assert!(
        app.live_history_trim_request().is_none(),
        "adaptive threshold must prevent trim loops on oversized 64-entry tails"
    );
}

#[test]
fn block_row_cache_evicts_past_budget_and_rematerializes_identically() {
    init_test_theme();
    let mut transcript = Transcript::default();
    for i in 0..450 {
        transcript.begin_markdown();
        transcript.push_str(&format!(
            "## Heading {i}\n\nParagraph {i} with **bold** and `code_{i}`.\n\n- bullet a {i}\n- bullet b {i}\n\n"
        ));
        transcript.end_markdown();
    }

    let expanded = HashSet::new();
    let toggled_thinking = HashSet::new();
    let toggled_cards = HashSet::new();
    let request = TranscriptRenderRequest {
        expanded: &expanded,
        all_tool_details_expanded: false,
        focused: None,
        width: 80,
        workspace_root: None,
        hide_thinking: false,
        toggled_thinking: &toggled_thinking,
        summary_cards_expanded: false,
        toggled_summary_cards: &toggled_cards,
        tool_details_key: "Ctrl+O",
    };

    let (total_rows, head_line, mid_line, tail_line) =
        transcript.with_rendered(&request, |rendered| {
            let total = rendered.line_count();
            assert!(
                total > MAX_CACHED_VISUAL_ROWS * 2,
                "expected > 2x cache budget rows, got {total}"
            );
            assert!(
                rendered.cache.row_cache.borrow().cached_visual_rows() <= MAX_CACHED_VISUAL_ROWS,
                "initial build must bound cached visual rows"
            );
            assert!(
                rendered.cache.row_cache.borrow().cached_block_count() < rendered.blocks.len(),
                "older blocks should be evicted from row_cache"
            );
            // Reading the evicted head, middle, and tail must rematerialize cleanly and keep the
            // cache bounded.
            let head = line_text(&rendered.line(0));
            let mid = line_text(&rendered.line(total / 2));
            let tail = line_text(&rendered.line(total - 1));
            assert!(
                rendered.cache.row_cache.borrow().cached_visual_rows() <= MAX_CACHED_VISUAL_ROWS
            );
            (total, head, mid, tail)
        });

    assert!(head_line.contains("Heading 0"), "{head_line:?}");
    assert!(
        mid_line.contains("Heading")
            || mid_line.contains("Paragraph")
            || mid_line.contains("bullet")
            || mid_line.is_empty(),
        "{mid_line:?}"
    );
    // Verify rematerialized lines match full sequential scan verbatim.
    let all_rows = cached_rows(&transcript, 80);
    assert_eq!(all_rows.len(), total_rows);
    assert_eq!(line_text(&all_rows[0]), head_line);
    assert_eq!(line_text(&all_rows[total_rows / 2]), mid_line);
    assert_eq!(line_text(&all_rows[total_rows - 1]), tail_line);
}

#[test]
fn cold_tool_details_compress_aged_cards_render_identically_and_unpack_on_mutation() {
    init_test_theme();
    let mut transcript = Transcript::default();
    let big_output: String = (0..120)
        .map(|line| format!("compiling crate-{line} v0.1.0 (/work/crates/crate-{line})\n"))
        .collect();
    assert!(big_output.len() > 4096);

    for idx in 0..24usize {
        let call_id = format!("call-{idx}");
        transcript.record_tool_start(
            call_id.clone(),
            "bash".to_owned(),
            json!({ "command": format!("cargo test -p pkg-{idx}") }),
        );
        assert!(transcript.record_tool_end(&call_id, big_output.clone(), false, Some(250), None,));
    }

    let cold_count = transcript
        .tool_details
        .values()
        .filter(|detail| detail.is_cold())
        .count();
    let hot_count = transcript
        .tool_details
        .values()
        .filter(|detail| !detail.is_cold())
        .count();
    assert_eq!(hot_count, HOT_RECENT_TOOL_DETAILS);
    assert_eq!(cold_count, 24 - HOT_RECENT_TOOL_DETAILS);

    let first_id = transcript.call_detail_ids["call-0"];
    let first = &transcript.tool_details[&first_id];
    assert!(first.is_cold());
    assert!(first.output.is_none());
    let compressed_len = first.cold_payload.as_ref().unwrap().len();
    assert!(
        compressed_len * 4 < big_output.len(),
        "expected strong zstd compression on repetitive tool output, got {compressed_len} vs {}",
        big_output.len()
    );

    // Build an uncompressed reference card and verify `tool_card` renders identically.
    let mut reference = Transcript::default();
    reference.record_tool_start(
        "call-0".to_owned(),
        "bash".to_owned(),
        json!({ "command": "cargo test -p pkg-0" }),
    );
    reference.record_tool_end("call-0", big_output.clone(), false, Some(250), None);
    let ref_id = reference.call_detail_ids["call-0"];

    let expanded = HashSet::from([first_id, ref_id]);
    let toggled_thinking = HashSet::new();
    let toggled_cards = HashSet::new();
    let key = RenderKey::new(&TranscriptRenderRequest {
        expanded: &expanded,
        all_tool_details_expanded: false,
        focused: None,
        width: 100,
        workspace_root: None,
        hide_thinking: false,
        toggled_thinking: &toggled_thinking,
        summary_cards_expanded: false,
        toggled_summary_cards: &toggled_cards,
        tool_details_key: "Ctrl+O",
    });
    let cold_rendered = transcript.tool_card(first_id, &transcript.tool_details[&first_id], &key);
    let hot_rendered = reference.tool_card(ref_id, &reference.tool_details[&ref_id], &key);
    assert_eq!(
        cold_rendered
            .lines
            .iter()
            .map(line_text)
            .collect::<Vec<_>>(),
        hot_rendered.lines.iter().map(line_text).collect::<Vec<_>>(),
    );

    // Unpacking in place restores full original input and output verbatim.
    let detail_mut = transcript.tool_details.get_mut(&first_id).unwrap();
    detail_mut.unpack_in_place();
    assert!(!detail_mut.is_cold());
    assert_eq!(detail_mut.input["command"], json!("cargo test -p pkg-0"));
    assert_eq!(detail_mut.output.as_deref(), Some(big_output.as_str()));
}

fn test_run_config(directory: &Path) -> vanora_core::runtime::RunConfig {
    vanora_core::runtime::RunConfig {
        provider: "openai".parse().unwrap(),
        api: Some(vanora_core::runtime::ProviderApi::OpenAiResponses),
        model: "gpt-4o-mini".into(),
        api_key: "test-key".into(),
        api_key_override: None,
        base_url_override: None,
        base_url: None,
        google_cloud_project: None,
        google_cloud_location: None,
        tool_dir: directory.to_path_buf(),
        workspace_trusted: true,
        no_context_files: true,
        system_prompt: None,
        append_system_prompt: Vec::new(),
        agent_user_dir: directory.join("user-agents"),
        agent_project_dir: directory.join("project-agents"),
        request_options: Default::default(),
        thinking_selection: vanora_core::runtime::ThinkingSelection::Unspecified,
        permission_mode: Default::default(),
        permission_preset: None,
        sandbox_mode: None,
        approval_policy: None,
        auto_review: None,
        tool_execution_mode: Default::default(),
        mcp: Default::default(),
        scoped_models: Vec::new(),
        auto_resize_images: true,
        project: None,
    }
}

#[test]
fn long_session_memory_structures_stay_bounded() {
    use std::num::NonZeroUsize;
    use vanora_core::runtime::{
        AgentSession, COMPACTION_ENTRY_KIND, SessionMetadata, SessionStore,
    };

    init_test_theme();
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::from_data_dir(dir.path().join("data"));
    let created = store
        .create(SessionMetadata(json!({ "cwd": dir.path() })))
        .unwrap();
    let id = created.id;

    let big_output = "output line for memory bound check\n".repeat(400);
    let mut kept_anchor = None;
    for turn in 0..80usize {
        let u = store
            .append(
                id,
                "message",
                json!({ "type": "user", "payload": format!("turn {turn}") }),
            )
            .unwrap();
        if turn == 70 {
            kept_anchor = Some(u.id);
        }
        let call_id = format!("call-{turn}");
        store
            .append(
                id,
                "message",
                json!({
                    "type": "assistant",
                    "payload": {
                        "text": format!("Handling turn {turn}"),
                        "tool_calls": [{
                            "id": call_id,
                            "name": "bash",
                            "input": { "command": format!("echo {turn}") }
                        }],
                        "stop_reason": "toolUse"
                    }
                }),
            )
            .unwrap();
        store
            .append(
                id,
                "message",
                json!({
                    "type": "tool_result",
                    "payload": {
                        "id": call_id,
                        "content": big_output,
                        "is_error": false
                    }
                }),
            )
            .unwrap();
        if turn == 79 {
            let summary = "## Summary\nEarlier 70 turns compacted.";
            store
                .append(
                    id,
                    COMPACTION_ENTRY_KIND,
                    json!({
                        "summary": summary,
                        "firstKeptEntryId": kept_anchor.unwrap().to_string(),
                        "tokensBefore": 120_000,
                        "fromHook": false,
                        "details": {
                            "kind": "vanora_compaction_checkpoint",
                            "checkpoint": {
                                "version": 1,
                                "summary": summary,
                                "tokensBefore": 120_000,
                                "retainedMessages": 30,
                                "retainedSourceStart": 210,
                            }
                        }
                    }),
                )
                .unwrap();
        }
    }

    let config = test_run_config(dir.path());
    let resumed = AgentSession::resume(config, store.clone(), id).unwrap();

    let reader = resumed.session_read_handle().unwrap();
    let (recent, older_before) = reader
        .load_recent_active(
            NonZeroUsize::new(INITIAL_TUI_HISTORY_PAGE_ENTRIES).unwrap(),
            512 * 1024,
        )
        .unwrap();
    assert!(older_before.is_some());
    assert!(recent.messages.len() <= INITIAL_TUI_HISTORY_PAGE_ENTRIES);

    let transcript =
        remote_transcript_from_messages_with_older(&recent.messages, older_before.is_some());
    assert!(transcript.tool_details.len() <= INITIAL_TUI_HISTORY_PAGE_ENTRIES);
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
#[ignore = "heap benchmark; run with --release --ignored --nocapture --test-threads=1"]
fn heap_bench_long_session_100x_reduction() {
    use std::num::NonZeroUsize;
    use vanora_core::runtime::{
        AgentSession, COMPACTION_ENTRY_KIND, SessionEntry, SessionMetadata, SessionStore,
    };

    #[repr(C)]
    struct Mallinfo2 {
        arena: usize,
        ordblks: usize,
        smblks: usize,
        hblks: usize,
        hblkhd: usize,
        usmblks: usize,
        fsmblks: usize,
        uordblks: usize,
        fordblks: usize,
        keepcost: usize,
    }
    unsafe extern "C" {
        fn mallinfo2() -> Mallinfo2;
    }
    let live_heap = || -> usize {
        let info = unsafe { mallinfo2() };
        info.uordblks.saturating_add(info.hblkhd)
    };

    init_test_theme();
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::from_data_dir(dir.path().join("data"));
    let created = store
        .create(SessionMetadata(json!({ "cwd": dir.path() })))
        .unwrap();
    let id = created.id;

    // Build a realistic 1,000-turn (~42 MiB JSONL) session with multi-compaction checkpoints,
    // markdown replies, and ~25 KiB tool outputs + Pi replay envelopes per turn.
    const TURNS: usize = 1000;
    const LAST_KEPT_TURN: usize = 994;
    let mut kept_entry_for_compaction = None;
    for turn in 0..TURNS {
        let user_entry = store
            .append(
                id,
                "message",
                json!({
                    "type": "user",
                    "payload": format!("Turn {turn}: investigate module_{turn} and verify the test suite.")
                }),
            )
            .unwrap();
        if turn == LAST_KEPT_TURN {
            kept_entry_for_compaction = Some(user_entry.id);
        }
        let call_id = format!("call-{turn}");
        let reply_text = format!(
            "## Step {turn}\n\nInvestigated `crates/mod_{turn}/src/lib.rs` and updated the handler.\n\n\
             ```rust\nfn step_{turn}(n: usize) -> usize {{ n * 2 + {turn} }}\n```\n"
        );
        let cmd = format!("cargo test -p mod_{turn} --all-targets");
        store
            .append(
                id,
                "message",
                json!({
                    "type": "assistant",
                    "payload": {
                        "text": reply_text,
                        "tool_calls": [{
                            "id": call_id,
                            "name": "bash",
                            "input": { "command": cmd }
                        }],
                        "stop_reason": "toolUse",
                        "replay": {
                            "role": "assistant",
                            "content": [
                                { "type": "text", "text": reply_text },
                                { "type": "toolCall", "id": call_id, "name": "bash", "arguments": { "command": cmd } }
                            ],
                            "api": "openai-responses",
                            "provider": "openai",
                            "model": "gpt-5.4",
                            "usage": {
                                "input": 1000,
                                "output": 200,
                                "cacheRead": 0,
                                "cacheWrite": 0,
                                "totalTokens": 1200,
                                "cost": {
                                    "input": 0.0,
                                    "output": 0.0,
                                    "cacheRead": 0.0,
                                    "cacheWrite": 0.0,
                                    "total": 0.0
                                }
                            },
                            "stopReason": "toolUse",
                            "timestamp": (turn as i64) * 1000,
                            "responseId": format!("resp-{turn}")
                        }
                    }
                }),
            )
            .unwrap();

        let tool_output: String = (0..220)
            .map(|line| {
                format!(
                    "turn {turn} line {line}: compiling module_{turn}_{line} v0.1.{line} (/work/crates/module_{turn}/src/part_{line}.rs)\n"
                )
            })
            .collect();
        store
            .append(
                id,
                "message",
                json!({
                    "type": "tool_result",
                    "payload": {
                        "id": call_id,
                        "content": tool_output,
                        "is_error": false,
                        "replay": {
                            "role": "toolResult",
                            "toolCallId": call_id,
                            "toolName": "bash",
                            "content": [{ "type": "text", "text": tool_output }],
                            "isError": false,
                            "timestamp": (turn as i64) * 1000 + 500,
                            "duration_ms": 420
                        }
                    }
                }),
            )
            .unwrap();

        if turn > 0 && turn % 100 == 0 && turn < LAST_KEPT_TURN {
            let summary = format!("## Summary up to turn {turn}\nCompacted earlier work.");
            store
                .append(
                    id,
                    COMPACTION_ENTRY_KIND,
                    json!({
                        "summary": summary,
                        "firstKeptEntryId": user_entry.id.to_string(),
                        "tokensBefore": 180_000,
                        "fromHook": false,
                        "details": {
                            "kind": "vanora_compaction_checkpoint",
                            "checkpoint": {
                                "version": 1,
                                "summary": summary,
                                "tokensBefore": 180_000,
                                "retainedMessages": 3,
                                "retainedSourceStart": turn * 3,
                            }
                        }
                    }),
                )
                .unwrap();
        }
    }
    let final_summary = "## Summary up to turn 994\nCompacted earlier 994 turns.";
    store
        .append(
            id,
            COMPACTION_ENTRY_KIND,
            json!({
                "summary": final_summary,
                "firstKeptEntryId": kept_entry_for_compaction.unwrap().to_string(),
                "tokensBefore": 195_000,
                "fromHook": false,
                "details": {
                    "kind": "vanora_compaction_checkpoint",
                    "checkpoint": {
                        "version": 1,
                        "summary": final_summary,
                        "tokensBefore": 195_000,
                        "retainedMessages": (TURNS - LAST_KEPT_TURN) * 3,
                        "retainedSourceStart": LAST_KEPT_TURN * 3,
                    }
                }
            }),
        )
        .unwrap();

    let jsonl_path = dir
        .path()
        .join("data")
        .join("sessions")
        .join(format!("{id}.jsonl"));
    let jsonl_bytes = std::fs::metadata(&jsonl_path).unwrap().len();
    let expanded = HashSet::new();
    let toggled_thinking = HashSet::new();
    let toggled_cards = HashSet::new();
    let request = TranscriptRenderRequest {
        expanded: &expanded,
        all_tool_details_expanded: false,
        focused: None,
        width: 140,
        workspace_root: None,
        hide_thinking: false,
        toggled_thinking: &toggled_thinking,
        summary_cards_expanded: false,
        toggled_summary_cards: &toggled_cards,
        tool_details_key: "Ctrl+O",
    };

    // Warm up one-time process-wide lazy statics (syntect/markdown caches + AgentSession's
    // model catalog and built-in tool schemas) on a throwaway 1-turn session before measuring.
    {
        let mut warm = Transcript::default();
        warm.begin_markdown();
        warm.push_str("## Warm\n\n```rust\nfn w() {}\n```\n");
        warm.end_markdown();
        let _ = cached_rows(&warm, 140);

        let warm_dir = tempfile::tempdir().unwrap();
        let warm_store = SessionStore::from_data_dir(warm_dir.path().join("data"));
        let warm_id = warm_store
            .create(SessionMetadata(json!({ "cwd": warm_dir.path() })))
            .unwrap()
            .id;
        warm_store
            .append(
                warm_id,
                "message",
                json!({ "type": "user", "payload": "warmup" }),
            )
            .unwrap();
        let warm_session =
            AgentSession::resume(test_run_config(warm_dir.path()), warm_store, warm_id).unwrap();
        drop(warm_session);
    }

    // --- Scenario 1: Open / Resume ---
    // Legacy baseline models the pre-optimization retained copies we removed:
    //   1) SessionStore ParsedSessionCache `SessionSnapshot` DOM (`store.load`),
    //   2) AgentSession `read_snapshot` retained `SessionSnapshot` DOM clone,
    //   3) unarchived active-branch entry copies,
    //   4) unpaginated full TUI `Transcript` with uncompressed `ToolCallDetails`
    //      and all blocks materialized (`cached_rows`).
    let legacy_before = live_heap();
    let legacy_open_bytes = {
        let snapshot = store.load(id).unwrap();
        let read_snapshot_dom = snapshot.clone();
        let branch = snapshot.active_branch().unwrap();
        let unarchived_entries: Vec<SessionEntry> = branch.iter().copied().cloned().collect();
        let (mut full_tui, _) = transcript_from_entries(branch.iter().copied(), None);
        for detail in full_tui.tool_details.values_mut() {
            detail.unpack_in_place();
        }
        let all_materialized: Vec<Line<'static>> = cached_rows(&full_tui, 140);
        let delta = live_heap().saturating_sub(legacy_before);
        std::hint::black_box((
            &snapshot,
            &read_snapshot_dom,
            &unarchived_entries,
            &full_tui,
            &all_materialized,
        ));
        delta
    };

    let fresh_store = SessionStore::from_data_dir(dir.path().join("data"));
    let config = test_run_config(dir.path());
    let opt_before = live_heap();
    let opt_open_bytes = {
        let resumed = AgentSession::resume(config.clone(), fresh_store.clone(), id).unwrap();
        let reader = resumed.session_read_handle().unwrap();
        let (recent, older_before) = reader
            .load_recent_active(
                NonZeroUsize::new(INITIAL_TUI_HISTORY_PAGE_ENTRIES).unwrap(),
                512 * 1024,
            )
            .unwrap();
        let tui =
            remote_transcript_from_messages_with_older(&recent.messages, older_before.is_some());
        drop(recent);
        let viewport_lines: Vec<Line<'static>> = tui.with_rendered(&request, |rendered| {
            let total = rendered.line_count();
            let start = total.saturating_sub(50);
            (start..total).map(|i| rendered.line(i).clone()).collect()
        });
        let delta = live_heap().saturating_sub(opt_before);
        std::hint::black_box((&fresh_store, &resumed, &tui, &viewport_lines));
        delta
    };

    let open_ratio = legacy_open_bytes as f64 / opt_open_bytes.max(1) as f64;
    println!(
        "[heap_bench OPEN] jsonl={:.2} MiB | legacy={:.2} MiB | optimized={:.2} MiB | reduction={:.1}x",
        jsonl_bytes as f64 / (1024.0 * 1024.0),
        legacy_open_bytes as f64 / (1024.0 * 1024.0),
        opt_open_bytes as f64 / (1024.0 * 1024.0),
        open_ratio,
    );

    // --- Scenario 2: Continuous Live Accumulation ---
    let live_legacy_before = live_heap();
    let live_legacy_bytes = {
        let snapshot = store.load(id).unwrap();
        let read_snapshot_dom = snapshot.clone();
        let branch = snapshot.active_branch().unwrap();
        let unarchived_entries: Vec<SessionEntry> = branch.iter().copied().cloned().collect();
        let (mut full_tui, _) = transcript_from_entries(branch.iter().copied(), None);
        for detail in full_tui.tool_details.values_mut() {
            detail.unpack_in_place();
        }
        let all_rows = cached_rows(&full_tui, 140);
        let delta = live_heap().saturating_sub(live_legacy_before);
        std::hint::black_box((
            &snapshot,
            &read_snapshot_dom,
            &unarchived_entries,
            &full_tui,
            &all_rows,
        ));
        delta
    };

    let live_store = SessionStore::from_data_dir(dir.path().join("data"));
    let live_opt_before = live_heap();
    let live_opt_bytes = {
        let resumed = AgentSession::resume(config, live_store.clone(), id).unwrap();
        let reader = resumed.session_read_handle().unwrap();
        let mut live_app = test_app();
        live_app.state = RunState::Editing;
        for chunk in 0..40 {
            live_app.transcript.push_str(&format!("turn {chunk} "));
            live_app.transcript.push_str(&"x".repeat(16 * 1024));
            live_app.transcript.push('\n');
        }
        assert!(live_app.live_history_trim_request().is_some());
        let (recent, older_before) = reader
            .load_recent_active(
                NonZeroUsize::new(INITIAL_TUI_HISTORY_PAGE_ENTRIES).unwrap(),
                512 * 1024,
            )
            .unwrap();
        let trimmed =
            remote_transcript_from_messages_with_older(&recent.messages, older_before.is_some());
        drop(recent);
        live_app.handle_worker_event(UiEvent::RemoteLiveHistoryTrimmed {
            history: Some(trimmed),
            older_before: older_before.map(|entry| entry.to_string()),
        });
        let viewport_lines: Vec<Line<'static>> =
            live_app.transcript.with_rendered(&request, |rendered| {
                let total = rendered.line_count();
                let start = total.saturating_sub(50);
                (start..total).map(|i| rendered.line(i).clone()).collect()
            });
        let delta = live_heap().saturating_sub(live_opt_before);
        std::hint::black_box((&live_store, &resumed, &live_app, &viewport_lines));
        delta
    };

    let live_ratio = live_legacy_bytes as f64 / live_opt_bytes.max(1) as f64;
    println!(
        "[heap_bench LIVE] jsonl={:.2} MiB | legacy={:.2} MiB | optimized={:.2} MiB | reduction={:.1}x",
        jsonl_bytes as f64 / (1024.0 * 1024.0),
        live_legacy_bytes as f64 / (1024.0 * 1024.0),
        live_opt_bytes as f64 / (1024.0 * 1024.0),
        live_ratio,
    );

    assert!(
        open_ratio >= 100.0,
        "expected >= 100x open/resume heap reduction, got {open_ratio:.1}x (legacy={legacy_open_bytes}, opt={opt_open_bytes})"
    );
    assert!(
        live_ratio >= 100.0,
        "expected >= 100x continuous live heap reduction, got {live_ratio:.1}x (legacy={live_legacy_bytes}, opt={live_opt_bytes})"
    );
}
