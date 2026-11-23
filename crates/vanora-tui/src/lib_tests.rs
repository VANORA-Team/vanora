use super::*;

fn bash_detail(command: &str) -> ToolCallDetails {
    ToolCallDetails {
        name: "bash".to_owned(),
        input: json!({ "command": command }),
        output: None,
        output_newlines: 0,
        preview_details: None,
        result_details: None,
        finished: true,
        output_truncated: false,
        image_previews: Vec::new(),
        is_error: false,
        duration_ms: None,
    }
}

#[test]
fn default_model_setting_splits_provider_and_model() {
    assert_eq!(
        default_model_identity("openai/gpt-6.1-sol"),
        Some((Some("openai"), "gpt-6.1-sol"))
    );
    assert_eq!(
        default_model_identity("openrouter/moonshotai/kimi-k2.7-code"),
        Some((Some("openrouter"), "moonshotai/kimi-k2.7-code")),
        "the provider is only the part before the first slash"
    );
    assert_eq!(
        default_model_identity("gpt-6.1-sol"),
        Some((None, "gpt-6.1-sol")),
        "a bare model ID keeps Pi's provider choice"
    );
    assert_eq!(default_model_identity("  "), None);
    assert_eq!(default_model_identity("openai/"), None);
    assert_eq!(default_model_identity("/gpt-6.1-sol"), None);
}

#[test]
fn model_scope_patterns_split_on_commas_and_trim() {
    assert_eq!(
        split_model_patterns(" openai/gpt-5 , anthropic/*,,"),
        vec!["openai/gpt-5".to_owned(), "anthropic/*".to_owned()]
    );
    assert!(split_model_patterns(" , ").is_empty());
}

#[test]
fn bash_call_summary_uses_dollar_prompt() {
    let detail = bash_detail("printf 'hello'");

    assert_eq!(tool_call_summary(&detail, None), "$ printf 'hello'");
}

fn init_test_theme() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = theme::initialize(Some("dark"));
    });
}

fn strip_terminal_sequences(text: &str) -> String {
    let mut stripped = String::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            cursor += sequence_len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty text suffix");
        stripped.push_str(grapheme);
        cursor += grapheme.len();
    }
    stripped
}

#[test]
fn wrap_text_uses_word_boundaries_and_drops_wrap_spaces() {
    assert_eq!(wrap_text("alpha beta gamma", 10), ["alpha beta", "gamma"]);
    assert_eq!(wrap_text("one two three", 7), ["one two", "three"]);
    assert!(
        wrap_text("alpha beta gamma", 10)
            .iter()
            .all(|line| !line.ends_with(' '))
    );
}

#[test]
fn wrap_text_breaks_cjk_graphemes_within_width() {
    let wrapped = wrap_text("日本語の文章です", 5);
    for line in &wrapped {
        assert!(display_width(line) <= 5, "line {line:?} exceeds width");
    }
    assert_eq!(wrapped.concat(), "日本語の文章です");
}

#[test]
fn wrap_text_reopens_ansi_styles_on_continuation_lines() {
    let wrapped = wrap_text("\x1b[31mhello world\x1b[0m", 6);
    assert_eq!(wrapped.len(), 2);
    assert_eq!(wrapped[0], "\x1b[31mhello");
    assert_eq!(wrapped[1], "\x1b[31mworld\x1b[0m");
}

#[test]
fn wrap_text_closes_and_reopens_osc8_links() {
    let link = "\x1b]8;;https://example.com\x1b\\click here\x1b]8;;\x1b\\";
    let wrapped = wrap_text(link, 6);
    assert_eq!(wrapped.len(), 2);
    assert!(wrapped[0].starts_with("\x1b]8;;https://example.com\x1b\\click"));
    assert!(wrapped[0].ends_with("\x1b]8;;\x1b\\"));
    assert!(wrapped[1].starts_with("\x1b]8;;https://example.com\x1b\\here"));
    assert!(wrapped[1].ends_with("\x1b]8;;\x1b\\"));
}

#[test]
fn truncate_to_width_preserves_ansi_and_adds_ellipsis() {
    let truncated = truncate_to_width("\x1b[31mabcdef\x1b[0m", 4, "…", false);
    assert_eq!(display_width(&truncated), 4);
    assert_eq!(strip_terminal_sequences(&truncated), "abc…");
}

#[test]
fn visible_width_handles_ansi_cjk_tabs_and_emoji() {
    assert_eq!(display_width("\x1b[31m日本\x1b[0m"), 4);
    assert_eq!(display_width("a\tb"), 5);
    assert_eq!(display_width("😀"), 2);
    assert_eq!(
        display_width("\x1b]8;;https://example.com\x1b\\x\x1b]8;;\x1b\\"),
        1
    );
}

fn tool_detail(name: &str, input: Value) -> ToolCallDetails {
    ToolCallDetails {
        name: name.to_owned(),
        input,
        output: None,
        output_newlines: 0,
        preview_details: None,
        result_details: None,
        finished: true,
        output_truncated: false,
        image_previews: Vec::new(),
        is_error: false,
        duration_ms: None,
    }
}

#[test]
fn pi_tool_call_summaries_render_paths_patterns_and_limits() {
    assert_eq!(
        tool_call_summary(
            &tool_detail(
                "find",
                json!({"pattern": "*.rs", "path": "src", "limit": 20})
            ),
            None
        ),
        "find *.rs in src (limit 20)"
    );
    assert_eq!(
        tool_call_summary(&tool_detail("find", json!({"pattern": "*.rs"})), None),
        "find *.rs in ."
    );
    assert_eq!(
        tool_call_summary(
            &tool_detail(
                "grep",
                json!({"pattern": "fn main", "path": "crates", "glob": "*.rs", "limit": 10})
            ),
            None
        ),
        "grep /fn main/ in crates (*.rs) limit 10"
    );
    assert_eq!(
        tool_call_summary(
            &tool_detail("ls", json!({"path": "docs", "limit": 50})),
            None
        ),
        "ls docs (limit 50)"
    );
    assert_eq!(
        tool_call_summary(
            &tool_detail("write", json!({"path": "out.txt", "content": "hi"})),
            None
        ),
        "write out.txt"
    );
}

#[test]
fn remapped_shortcuts_dispatch_through_the_keymap() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('o'), KeyModifiers::CONTROL), 80),
        Action::ToggleToolDetails
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('t'), KeyModifiers::CONTROL), 80),
        Action::ToggleThinkingBlocks
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('x'), KeyModifiers::CONTROL), 80),
        Action::CopyLastMessage
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('s'), KeyModifiers::CONTROL), 80),
        Action::SaveThinkingLevel
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('g'), KeyModifiers::CONTROL), 80),
        Action::ExternalEditor
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            key(
                KeyCode::Char('A'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            80
        ),
        Action::ToggleAccess
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('o'), KeyModifiers::ALT), 80),
        Action::ToggleProgressDetails
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            key(
                KeyCode::Char('N'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            80
        ),
        Action::NewTab
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::CONTROL), 80),
        Action::NextTab
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            key(
                KeyCode::BackTab,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            80
        ),
        Action::PreviousTab
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            key(
                KeyCode::Char('W'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            80
        ),
        Action::CloseTab
    ));
}

#[test]
fn ctrl_page_keys_page_the_prompt_and_ctrl_shift_page_switches_tabs() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    assert!(matches!(
        handle_key(&mut app, key(KeyCode::PageUp, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert_eq!(
        app.scroll_from_bottom, 5,
        "Ctrl+PageUp pages the prompt instead of switching tabs"
    );
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::PageDown, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert_eq!(app.scroll_from_bottom, 0);

    assert!(matches!(
        handle_key(
            &mut app,
            key(
                KeyCode::PageDown,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            80
        ),
        Action::NextTab
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            key(KeyCode::PageUp, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            80
        ),
        Action::PreviousTab
    ));
}

#[test]
fn shift_backspace_and_shift_delete_remove_a_prompt_character() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    app.set_prompt("ab".to_owned());

    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Backspace, KeyModifiers::SHIFT), 80),
        Action::None
    ));
    assert_eq!(app.prompt, "a", "Shift+Backspace deletes backward");

    handle_key(&mut app, key(KeyCode::Home, KeyModifiers::NONE), 80);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Delete, KeyModifiers::SHIFT), 80),
        Action::None
    ));
    assert_eq!(app.prompt, "", "Shift+Delete deletes forward");
}

#[test]
fn ctrl_x_copies_the_transcript_selection_when_copy_on_select_is_off() {
    let mut app = test_app();
    let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    app.copy_on_select = true;

    assert!(matches!(
        handle_key(&mut app, ctrl_x, 80),
        Action::CopyLastMessage
    ));
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    assert!(
        matches!(handle_key(&mut app, ctrl_x, 80), Action::CopyLastMessage),
        "copy-on-select still copies the last message"
    );

    app.copy_on_select = false;
    assert!(matches!(
        handle_key(&mut app, ctrl_x, 80),
        Action::CopyTranscriptSelection
    ));
    app.transcript_selection = None;
    assert!(
        matches!(handle_key(&mut app, ctrl_x, 80), Action::CopyLastMessage),
        "without a selection the key copies the last assistant message"
    );
}

#[test]
fn alt_screen_scroll_actions_step_by_the_painted_transcript_rows() {
    let mut app = test_app();
    app.transcript_rows = 12;
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    assert!(matches!(
        handle_key(&mut app, key(KeyCode::PageUp, KeyModifiers::NONE), 80),
        Action::None
    ));
    assert_eq!(
        app.scroll_from_bottom, 8,
        "a page step scrolls a screenful but keeps four rows of overlap"
    );
    handle_key(&mut app, key(KeyCode::PageDown, KeyModifiers::NONE), 80);
    assert_eq!(app.scroll_from_bottom, 0);
    handle_key(&mut app, key(KeyCode::PageDown, KeyModifiers::NONE), 80);
    assert_eq!(
        app.scroll_from_bottom, 0,
        "scrolling below the latest row stays at the bottom"
    );

    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Home, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert_eq!(app.scroll_from_bottom, usize::MAX);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::End, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert_eq!(app.scroll_from_bottom, 0);
}

#[test]
fn transcript_prompt_rows_mark_the_first_band_row_of_each_user_message() {
    init_test_theme();
    let width = 20u16;
    let mut transcript = Transcript::default();
    append_user_transcript_message(
        &mut transcript,
        "first prompt long enough to wrap across several transcript rows",
        "",
        1,
    );
    transcript.begin_markdown();
    transcript.push_str("first reply\n");
    transcript.end_markdown();
    append_user_transcript_message(&mut transcript, "second prompt", "", 1);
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
                image_protocol: ImageProtocol::Off,
                selectable: true,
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
    append_user_transcript_message(&mut transcript, "first prompt", "", 1);
    transcript.begin_markdown();
    transcript.push_str("first reply\n");
    transcript.end_markdown();
    transcript.record_tool_start(
        "call-1".to_owned(),
        "bash".to_owned(),
        json!({ "command": "make" }),
    );
    append_user_transcript_message(&mut transcript, "second prompt", "", 1);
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
fn alt_screen_prompt_jumps_centre_the_previous_and_next_prompt() {
    let mut app = test_app();
    app.transcript_rows = 10;
    app.document_rows = 40;
    app.last_transcript_text =
        TranscriptText::from_rows((0..40).map(|row| format!("row {row}")).collect());
    app.last_user_prompt_rows = vec![2, 15, 28];
    let up = || KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL);
    let down = || KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL);

    assert!(matches!(handle_key(&mut app, up(), 80), Action::None));
    assert_eq!(
        app.scroll_from_bottom, 6,
        "the prompt above the window middle (row 34) is row 28, centred"
    );
    assert!(matches!(handle_key(&mut app, down(), 80), Action::None));
    assert_eq!(
        app.scroll_from_bottom, 6,
        "the last prompt has no successor, so the offset stays"
    );
    handle_key(&mut app, up(), 80);
    assert_eq!(app.scroll_from_bottom, 19, "row 15 is the prompt above");
    handle_key(&mut app, down(), 80);
    assert_eq!(app.scroll_from_bottom, 6, "row 28 is the prompt below");
    handle_key(&mut app, up(), 80);
    handle_key(&mut app, up(), 80);
    assert_eq!(
        app.scroll_from_bottom, 32,
        "row 2 cannot be centred, so the window stops at the document start"
    );
    handle_key(&mut app, up(), 80);
    assert_eq!(
        app.scroll_from_bottom, 32,
        "the first prompt has no predecessor, so the offset stays"
    );
    handle_key(&mut app, down(), 80);
    assert_eq!(app.scroll_from_bottom, 19, "the walk turns around");
}

#[test]
fn an_open_interaction_keeps_prompt_jump_keys_off_the_transcript() {
    let mut app = test_app();
    app.transcript_rows = 10;
    app.document_rows = 40;
    app.last_transcript_text =
        TranscriptText::from_rows((0..40).map(|row| format!("row {row}")).collect());
    app.last_user_prompt_rows = vec![2, 15, 28];
    app.scroll_from_bottom = 4;
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions.push_back(question_interaction());

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL),
            80
        ),
        Action::None
    ));
    assert_eq!(
        app.scroll_from_bottom, 4,
        "the interaction owns Ctrl+Up, not the transcript"
    );
}

#[test]
fn alt_screen_line_and_half_page_steps_follow_user_bindings() {
    let path = std::env::temp_dir().join(format!(
        "vanora-tui-alt-screen-scroll-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(
        &path,
        r#"{"tui.altScreen.lineUp":"alt+k","tui.altScreen.halfPageDown":"alt+j"}"#,
    )
    .unwrap();
    let mut app = test_app();
    app.keymap = keymap::KeymapCell::new(Some(path.clone()));
    app.transcript_rows = 9;
    app.scroll_from_bottom = 5;

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::ALT),
        80,
    );
    assert_eq!(app.scroll_from_bottom, 6, "a line step moves one row");
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT),
        80,
    );
    assert_eq!(
        app.scroll_from_bottom, 2,
        "a half page step moves half the painted rows"
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn open_panels_and_interactions_keep_page_keys_off_the_transcript() {
    let page_up = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);

    let mut todos = test_app();
    todos.transcript_rows = 12;
    todos.show_todos = true;
    handle_key(&mut todos, page_up, 80);
    assert_eq!(todos.scroll_from_bottom, 0, "the TODO panel owns PageUp");
    assert_eq!(todos.todos_scroll_from_bottom, 5);

    let mut interaction = test_app();
    interaction.transcript_rows = 12;
    interaction.state = RunState::AwaitingInteraction;
    handle_key(&mut interaction, page_up, 80);
    assert_eq!(
        interaction.scroll_from_bottom, 0,
        "an open interaction owns PageUp"
    );
}

#[test]
fn plain_enter_steers_while_running() {
    let mut app = test_app();
    app.state = RunState::Running;
    app.prompt = "hello".to_owned();
    app.cursor = app.prompt.graphemes(true).count();
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::QueueSteer
    ));

    app.prompt = "/model".to_owned();
    app.cursor = app.prompt.graphemes(true).count();
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 80),
        Action::Submit(prompt) if prompt == "/model"
    ));
}

#[test]
fn alt_enter_and_alt_up_use_queue_actions_while_running() {
    let mut app = test_app();
    app.state = RunState::Running;
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            80
        ),
        Action::QueueFollowUp
    ));
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), 80),
        Action::Dequeue
    ));
}

#[test]
fn alt_enter_submits_and_alt_up_dequeues_without_a_run() {
    let mut app = test_app();
    app.prompt = "hello".to_owned();
    app.cursor = app.prompt.graphemes(true).count();
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            80
        ),
        Action::Submit(prompt) if prompt == "hello"
    ));
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), 80),
        Action::Dequeue
    ));
}

#[test]
fn plain_enter_queues_steering_during_compaction() {
    let mut app = test_app();
    app.state = RunState::Running;
    app.manual_compaction_pending = true;
    app.prompt = "steer now".to_owned();
    app.cursor = app.prompt.graphemes(true).count();
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::QueueSteer
    ));
}

#[test]
fn alt_enter_queues_and_alt_up_dequeues_during_compaction() {
    let mut app = test_app();
    app.state = RunState::Running;
    app.manual_compaction_pending = true;
    app.prompt = "follow up".to_owned();
    app.cursor = app.prompt.graphemes(true).count();
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            80
        ),
        Action::QueueFollowUp
    ));
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), 80),
        Action::Dequeue
    ));
}

#[test]
fn alt_enter_and_alt_up_stay_out_of_pickers_and_interactions() {
    let mut picker_app = test_app();
    picker_app.model_picker =
        Some(picker_app.model_picker_with(Vec::new(), LineEditor::default(), 0));
    assert!(!matches!(
        handle_key(
            &mut picker_app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            80
        ),
        Action::QueueFollowUp
    ));
    assert!(!matches!(
        handle_key(
            &mut picker_app,
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
            80
        ),
        Action::Dequeue
    ));

    let mut compaction = test_app();
    compaction.state = RunState::Running;
    compaction.manual_compaction_pending = true;
    compaction.model_picker =
        Some(compaction.model_picker_with(Vec::new(), LineEditor::default(), 0));
    assert!(matches!(
        handle_key(
            &mut compaction,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            80
        ),
        Action::None
    ));

    let mut interaction = test_app();
    interaction.state = RunState::AwaitingInteraction;
    assert!(matches!(
        handle_key(
            &mut interaction,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            80
        ),
        Action::None
    ));
}

#[test]
fn alt_word_moves_cross_prompt_lines_in_one_step() {
    let mut app = test_app();
    app.prompt = "alpha beta\ngamma delta".to_owned();
    app.cursor = "alpha beta\n".graphemes(true).count();
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
        80,
    );
    assert_eq!(
        app.cursor, 6,
        "alt+left skips the newline and stops at the start of the previous word"
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Right, KeyModifiers::ALT),
        80,
    );
    assert_eq!(app.cursor, 10, "alt+right stops at the end of beta");
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Right, KeyModifiers::ALT),
        80,
    );
    assert_eq!(
        app.cursor, 16,
        "alt+right skips the newline and stops at the end of gamma"
    );
}

#[test]
fn word_deletes_take_the_newline_in_one_step() {
    let mut app = test_app();
    app.prompt = "alpha beta\ngamma delta".to_owned();
    app.cursor = "alpha beta\n".graphemes(true).count();
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        80,
    );
    assert_eq!(
        app.prompt, "alpha gamma delta",
        "ctrl+w takes the previous word and the newline behind the line start"
    );
    assert_eq!(app.cursor, 6);

    let mut app = test_app();
    app.prompt = "alpha beta\ngamma delta".to_owned();
    app.cursor = "alpha beta".graphemes(true).count();
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT),
        80,
    );
    assert_eq!(
        app.prompt, "alpha beta delta",
        "alt+d takes the newline ahead of the line end and the next word"
    );
    assert_eq!(app.cursor, 10);
}

#[test]
fn word_edits_stop_at_the_prompt_edges() {
    let mut app = test_app();
    app.prompt = "alpha\nbeta".to_owned();
    let end = app.prompt.graphemes(true).count();
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
        80,
    );
    assert_eq!(app.cursor, 0, "alt+left at the start stays put");
    app.cursor = end;
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Right, KeyModifiers::ALT),
        80,
    );
    assert_eq!(app.cursor, end, "alt+right at the end stays put");
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        80,
    );
    assert_eq!(app.prompt, "alpha\n");
    app.cursor = 0;
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        80,
    );
    assert_eq!(
        app.prompt, "alpha\n",
        "ctrl+w at the start keeps the prompt"
    );
    app.cursor = app.prompt.graphemes(true).count();
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT),
        80,
    );
    assert_eq!(app.prompt, "alpha\n", "alt+d at the end keeps the prompt");
}

#[test]
fn user_keybinding_override_changes_dispatch() {
    let path = std::env::temp_dir().join(format!(
        "vanora-tui-keymap-dispatch-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, r#"{"app.tools.expand":"ctrl+n"}"#).unwrap();
    let mut app = test_app();
    app.keymap = keymap::KeymapCell::new(Some(path.clone()));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            80
        ),
        Action::ToggleToolDetails
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            80
        ),
        Action::None
    ));
    let _ = std::fs::remove_file(path);
}

#[test]
fn retry_status_counts_down_and_clears_at_the_deadline() {
    let mut app = test_app();
    app.start_retry_status(2, 3, 2_500);
    let retry = app.retry_status.expect("the retry countdown is tracked");
    assert_eq!(app.status, "Retrying (2/3) in 3s… · Esc cancel");

    assert!(app.refresh_retry_status(retry.deadline - Duration::from_millis(2_000)));
    assert_eq!(app.status, "Retrying (2/3) in 2s… · Esc cancel");
    assert!(
        !app.refresh_retry_status(retry.deadline - Duration::from_millis(1_900)),
        "the status row is only repainted when the remaining second changes"
    );

    assert!(app.refresh_retry_status(retry.deadline));
    assert!(
        app.retry_status.is_none(),
        "the countdown is dropped at zero"
    );
    assert_eq!(app.status, "Retrying (2/3)…");

    app.start_retry_status(1, 3, 1_000);
    app.clear_retry_status();
    assert!(app.retry_status.is_none());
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
    assert!(!shown.contains("Thinking..."));
    assert!(!shown.contains("[thinking]"));
    assert!(!shown.contains("[/thinking]"));
    assert!(shown.contains("before"));
    assert!(shown.contains("after"));

    let (hidden, _, _) = transcript.render(&expanded, None, 80, None, true, &toggled, "Ctrl+O");
    assert!(!hidden.contains("private reasoning"));
    assert!(!hidden.contains("[thinking]"));
    assert!(!hidden.contains("[/thinking]"));
    assert!(hidden.contains("Thinking..."));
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
    assert_eq!(shown.matches("Thinking...").count(), 1);
    assert!(!shown.contains("first reasoning"));
    assert!(shown.contains("second reasoning"));
    let (rows, collapsed_hits) = thinking_rows(&transcript, false, &toggled);
    assert_eq!(
        collapsed_hits.iter().filter(|(run, _)| *run == 0).count(),
        1,
        "a collapsed run is one clickable row"
    );
    assert_eq!(
        collapsed_hits.iter().filter(|(run, _)| *run == 1).count(),
        2,
        "an expanded run reports its content row and the blank row the previous theme reset \
             joins it to"
    );
    let label = rows
        .iter()
        .find(|row| {
            row.spans
                .iter()
                .any(|span| span.content.as_ref() == "Thinking...")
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
        crate::theme::style(Some("thinkingText"), None).fg,
        "the collapsed label keeps the thinkingText colour"
    );

    // Hidden by default: the same toggle expands the run instead.
    let (hidden, _, _) = transcript.render(&expanded, None, 80, None, true, &toggled, "Ctrl+O");
    assert_eq!(hidden.matches("Thinking...").count(), 1);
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
            for row in wrap_text(&format!("{prefix}{line}"), width) {
                rows.push(match (&band, in_band) {
                    (Some(sequence), true) => band_row_ansi(&row, sequence, width),
                    _ => row,
                });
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
                        rendered.push_str(&crate::widgets::text::to_ansi(
                            &crate::widgets::tool_card::render_with_inset(
                                detail,
                                expanded_details.contains(&detail_id),
                                focused_detail == Some(detail_id),
                                width,
                                workspace_root,
                                tool_details_key,
                                crate::preferences::current().output_pad.min(1),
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
                    Some(preview) => rendered.push_str(&crate::widgets::text::to_ansi(preview)),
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
    for (text, image_marker) in [
        ("a short message", ""),
        (
            "a user message long enough to wrap well past the terminal width",
            " [image]",
        ),
    ] {
        let mut transcript = Transcript::default();
        append_user_transcript_message(&mut transcript, text, image_marker, 1);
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

fn push_tool_call(transcript: &mut Transcript, call_id: &str, command: &str, output: &str) {
    transcript.record_tool_start(
        call_id.to_owned(),
        "bash".to_owned(),
        json!({ "command": command }),
    );
    transcript.record_tool_end(call_id, output.to_owned(), false, Some(120), None);
}

fn test_png_base64() -> String {
    use image::ImageEncoder;
    let mut buffer = image::RgbaImage::new(6, 4);
    for (x, y, pixel) in buffer.enumerate_pixels_mut() {
        *pixel = image::Rgba([(x * 40) as u8, (y * 60) as u8, 128, 255]);
    }
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(buffer.as_raw(), 6, 4, image::ExtendedColorType::Rgba8)
        .expect("encode test png");
    STANDARD.encode(bytes)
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
    push_tool_call(
        &mut tools,
        "call-1",
        "cargo test -p vanora-tui",
        &large_output,
    );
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
    append_user_transcript_message(&mut styled, "first user message", "", 1);
    append_user_transcript_message(&mut styled, "second user message", " [image]", 1);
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
            .filter(|row| line_text(row).contains("Thinking..."))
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
            .filter(|row| line_text(row).contains("Thinking..."))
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

fn strip_ansi(text: &str) -> String {
    let mut visible = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(length) = terminal_escape_sequence_len(rest) {
            rest = &rest[length..];
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("non-empty text has a grapheme");
        visible.push_str(grapheme);
        rest = &rest[grapheme.len()..];
    }
    visible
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
        // The card opens with the Box(1, 1) blank band row; its title follows.
        assert!(
            expected[*line + 1].contains(&format!("make target-{}", detail_id - 1)),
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
        settled[1].trim_end().ends_with("$ make first"),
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
        streamed[2].trim_end().ends_with("first output"),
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
        "a{}b{}c{}d\u{e000}vanora-image:01\u{e001}",
        transcript_image_marker(0),
        transcript_image_marker(1),
        tool_detail_marker(7),
    );
    let renumbered = renumber_transcript_markers(&text, &HashMap::from([(7, 2)]), 1, 2);
    assert_eq!(
        renumbered,
        format!(
            "a{}b{}c{}d\u{e000}vanora-image:01\u{e001}",
            transcript_image_marker(1),
            transcript_image_marker(2),
            tool_detail_marker(2),
        ),
        "every marker moves once and a non-canonical body stays text"
    );
}

#[test]
fn model_cycle_shortcuts_are_dispatched_through_the_keymap() {
    let mut app = test_app();
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            80
        ),
        Action::CycleModel(ModelCycleDirection::Forward)
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(
                KeyCode::Char('P'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            80
        ),
        Action::CycleModel(ModelCycleDirection::Backward)
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('P'), KeyModifiers::CONTROL),
            80
        ),
        Action::CycleModel(ModelCycleDirection::Backward)
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT),
            80
        ),
        Action::None
    ));
    assert_eq!(
        parse_tui_model_command("/model").and_then(std::result::Result::ok),
        Some(ModelCommand::Open)
    );
}

#[test]
fn model_picker_filter_matches_provider_id_and_name() {
    let items = vec![
        prompt_model_autocomplete_item("anthropic", "claude-sonnet", Some("Claude Sonnet")),
        prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        prompt_model_autocomplete_item("google", "gemini-pro", Some("Gemini Pro")),
    ];

    let filtered = filtered_model_picker_items(&items, "gpt", ModelScope::All, &[], None, None);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].value, "openai/gpt-5");

    let filtered = filtered_model_picker_items(&items, "gemini", ModelScope::All, &[], None, None);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].value, "google/gemini-pro");

    let filtered = filtered_model_picker_items(&items, "sonnet", ModelScope::All, &[], None, None);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].value, "anthropic/claude-sonnet");

    assert_eq!(
        filtered_model_picker_items(&items, "", ModelScope::All, &[], None, None).len(),
        3
    );
    assert!(
        filtered_model_picker_items(&items, "no-such-model", ModelScope::All, &[], None, None)
            .is_empty()
    );
}

#[test]
fn model_picker_empty_query_promotes_current_then_default_then_provider() {
    let items = vec![
        prompt_model_autocomplete_item("google", "gemini-pro", Some("Gemini Pro")),
        prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        prompt_model_autocomplete_item("anthropic", "claude-sonnet", Some("Claude Sonnet")),
    ];

    let filtered = filtered_model_picker_items(
        &items,
        "",
        ModelScope::All,
        &[],
        Some("openai/gpt-5"),
        Some("anthropic/claude-sonnet"),
    );
    assert_eq!(
        filtered
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec![
            "openai/gpt-5",
            "anthropic/claude-sonnet",
            "google/gemini-pro"
        ],
        "the current model leads, the default model follows, then providers sort"
    );

    let filtered = filtered_model_picker_items(&items, "", ModelScope::All, &[], None, None);
    assert_eq!(
        filtered
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec![
            "anthropic/claude-sonnet",
            "google/gemini-pro",
            "openai/gpt-5"
        ],
        "without a current or default model the list groups by provider"
    );
}

#[test]
fn model_picker_query_keeps_the_fuzzy_order() {
    let items = vec![
        prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        prompt_model_autocomplete_item("openai", "gpt-4", Some("GPT-4")),
        prompt_model_autocomplete_item("anthropic", "claude-sonnet", Some("Claude Sonnet")),
    ];

    let filtered = filtered_model_picker_items(
        &items,
        "gpt",
        ModelScope::All,
        &[],
        Some("openai/gpt-5"),
        Some("anthropic/claude-sonnet"),
    );
    assert_eq!(
        filtered
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["openai/gpt-4", "openai/gpt-5"],
        "a query keeps the fuzzy score order instead of promoting the current model"
    );
}

#[test]
fn model_picker_default_query_promotes_the_default_model() {
    let items = vec![
        prompt_model_autocomplete_item("deepseek", "deepseek-chat", Some("DeepSeek Chat")),
        prompt_model_autocomplete_item("anthropic", "claude-sonnet", Some("Claude Sonnet")),
    ];

    let filtered = filtered_model_picker_items(
        &items,
        "default",
        ModelScope::All,
        &[],
        Some("deepseek/deepseek-chat"),
        Some("anthropic/claude-sonnet"),
    );
    assert_eq!(
        filtered
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["anthropic/claude-sonnet"],
        "the default model answers a `default` query"
    );

    let filtered = filtered_model_picker_items(
        &items,
        "de",
        ModelScope::All,
        &[],
        Some("deepseek/deepseek-chat"),
        Some("anthropic/claude-sonnet"),
    );
    assert_eq!(
        filtered
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["anthropic/claude-sonnet", "deepseek/deepseek-chat"],
        "a `default` prefix ranks the default model ahead of the other fuzzy matches"
    );
}

#[test]
fn distinct_model_name_omits_names_that_restate_the_id() {
    assert_eq!(
        distinct_model_name(
            "eu.anthropic.claude-sonnet-4-5-20250929-v1:0",
            "Claude Sonnet 4.5 (EU)"
        ),
        None,
        "a name that only restates the id tokens adds nothing"
    );
    assert_eq!(
        distinct_model_name("openai/gpt-5", "GPT-5"),
        None,
        "casing and separators do not make a name distinct"
    );
    assert_eq!(
        distinct_model_name(
            "minimax/minimax-m3",
            "MiniMax M3 [rasmus@openrouter, parasail]"
        ),
        Some("MiniMax M3 [rasmus@openrouter, parasail]"),
        "a name with words the id does not have stays visible"
    );
    assert_eq!(
        distinct_model_name("mistral/mistral-small-2603", "Mistral Small 4"),
        Some("Mistral Small 4"),
        "a single-character word must match a whole id token"
    );
}

#[test]
fn model_picker_scoped_filter_keeps_only_the_exact_scope_entries() {
    let items = vec![
        prompt_model_autocomplete_item("anthropic", "claude-sonnet", Some("Claude Sonnet")),
        prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        prompt_model_autocomplete_item("google", "org/gemini-pro", Some("Gemini Pro")),
    ];
    let scoped = vec![
        ScopedModel {
            provider: "google".to_owned(),
            model_id: "org/gemini-pro".to_owned(),
            thinking_level: None,
        },
        ScopedModel {
            provider: "openai".to_owned(),
            model_id: "gpt-5".to_owned(),
            thinking_level: None,
        },
    ];

    let filtered = filtered_model_picker_items(&items, "", ModelScope::Scoped, &scoped, None, None);
    assert_eq!(
        filtered
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["google/org/gemini-pro", "openai/gpt-5"],
        "the scope keeps the exact provider/model keys, including model ids with a slash"
    );
    let filtered =
        filtered_model_picker_items(&items, "gemini", ModelScope::Scoped, &scoped, None, None);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].value, "google/org/gemini-pro");
    assert!(
        filtered_model_picker_items(&items, "", ModelScope::Scoped, &[], None, None).is_empty(),
        "a scoped picker with no scoped models lists nothing"
    );
}

#[test]
fn prompt_template_and_skill_items_join_slash_autocomplete() {
    let resources = vec![
        PromptAutocompleteItem {
            value: "plan".to_owned(),
            label: "/plan".to_owned(),
            description: "Plan work before editing".to_owned(),
            is_directory: false,
        },
        PromptAutocompleteItem {
            value: "skill:review".to_owned(),
            label: "/skill:review".to_owned(),
            description: "Review a diff".to_owned(),
            is_directory: false,
        },
    ];
    let matches = prompt_command_suggestions("pl", RunState::Editing, &resources);
    assert!(matches.iter().any(|item| {
        item.value == "plan" && item.label == "/plan" && item.description.contains("Plan work")
    }));

    let matches = prompt_command_suggestions("skill:", RunState::Editing, &resources);
    assert!(
        matches
            .iter()
            .any(|item| { item.value == "skill:review" && item.label == "/skill:review" })
    );

    let matches = prompt_command_suggestions("model", RunState::Editing, &resources);
    assert!(matches.iter().any(|item| item.value == "model"));
}

#[test]
fn plugin_commands_join_slash_autocomplete() {
    let command = PluginCommandSpec {
        plugin: "grill".into(),
        name: "grill-me".to_owned(),
        description: "Interview the user".to_owned(),
        argument_hint: Some("<topic>".to_owned()),
    };
    let items = plugin_prompt_autocomplete_items(std::iter::once(&command));
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].value, "grill-me");
    assert_eq!(items[0].label, "/grill-me");
    assert!(items[0].description.contains("<topic>"));
    assert!(
        prompt_command_suggestions("grill", RunState::Editing, &items)
            .iter()
            .any(|item| item.value == "grill-me")
    );
}

#[test]
fn remote_history_exposes_last_assistant_text_for_copy() {
    let entries = vec![
        json!({"type": "user", "payload": "hello"}),
        json!({"type": "assistant", "payload": {"content": [{"type": "text", "text": "first"}]}}),
        json!({"type": "assistant", "payload": {"replay": {"content": [
            {"type": "thinking", "thinking": "hidden"},
            {"type": "text", "text": "second"}
        ]}}}),
        json!({"type": "assistant", "payload": {"content": [{"type": "thinking", "thinking": "only"}]}}),
    ];
    assert_eq!(
        last_assistant_text_from_entries(&entries).as_deref(),
        Some("second")
    );

    let entries = vec![json!({"type": "assistant", "payload": {"text": "fallback"}})];
    assert_eq!(
        last_assistant_text_from_entries(&entries).as_deref(),
        Some("fallback")
    );
    assert_eq!(last_assistant_text_from_entries(&[]), None);
}

#[test]
fn a_response_model_different_from_the_selected_model_is_recorded_as_routed() {
    let mut app = test_app();
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: json!({
            "role": "assistant",
            "model": "auto",
            "responseModel": "claude-sonnet-4-5",
            "content": [{"type": "text", "text": "hi"}],
        }),
    });
    assert_eq!(app.last_routed_model.as_deref(), Some("claude-sonnet-4-5"));

    app.handle_agent_event(AgentEvent::MessageEnd {
        message: json!({
            "role": "assistant",
            "model": "claude-sonnet-4-5",
            "responseModel": "claude-sonnet-4-5",
            "content": [{"type": "text", "text": "hi"}],
        }),
    });
    assert_eq!(app.last_routed_model, None);

    app.handle_agent_event(AgentEvent::MessageEnd {
        message: json!({
            "role": "assistant",
            "model": "claude-sonnet-4-5",
            "content": [],
        }),
    });
    assert_eq!(app.last_routed_model, None);
}

#[test]
fn rpc_prompt_command_metadata_maps_templates_and_skills() {
    let metadata = json!({
        "commands": [
            {"name": "plan", "description": "Plan work", "source": "prompt"},
            {"name": "skill:review", "description": "Review a diff", "source": "skill"},
            {"name": "", "description": "ignored", "source": "prompt"}
        ]
    });
    let items = prompt_resource_commands_from_rpc_metadata(&metadata);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].value, "plan");
    assert_eq!(items[0].label, "/plan");
    assert_eq!(items[0].description, "Plan work");
    assert_eq!(items[1].value, "skill:review");
    assert_eq!(items[1].label, "/skill:review");
}

fn scoped_option(provider: &str, model_id: &str, name: &str) -> ScopedModelOption {
    ScopedModelOption {
        provider: provider.to_owned(),
        model_id: model_id.to_owned(),
        name: name.to_owned(),
    }
}

#[test]
fn scoped_model_toggle_enable_all_clear_and_scope_building() {
    let options = vec![
        scoped_option("anthropic", "claude-sonnet", "Claude Sonnet"),
        scoped_option("openai", "gpt-5", "GPT-5"),
        scoped_option("openrouter", "vendor/model", "Vendor Model"),
    ];
    let all_ids = options
        .iter()
        .map(ScopedModelOption::key)
        .collect::<Vec<_>>();
    assert_eq!(
        all_ids,
        [
            "anthropic/claude-sonnet",
            "openai/gpt-5",
            "openrouter/vendor/model"
        ]
    );
    assert!(scoped_selection_is_enabled(None, &all_ids[0]));

    let enabled = scoped_selection_toggle(None, &all_ids, &all_ids[1]);
    assert_eq!(enabled, Some(vec![all_ids[0].clone(), all_ids[2].clone()]));
    assert_eq!(
        scoped_scope_from_selection(enabled.as_deref(), &options),
        vec![
            ScopedModel {
                provider: "anthropic".to_owned(),
                model_id: "claude-sonnet".to_owned(),
                thinking_level: None,
            },
            ScopedModel {
                provider: "openrouter".to_owned(),
                model_id: "vendor/model".to_owned(),
                thinking_level: None,
            },
        ]
    );

    let reenabled = scoped_selection_toggle(enabled.as_deref(), &all_ids, &all_ids[1]);
    assert_eq!(reenabled, None);
    assert!(scoped_scope_from_selection(reenabled.as_deref(), &options).is_empty());

    let single = scoped_selection_toggle(Some(&[]), &all_ids, &all_ids[2]);
    assert_eq!(single, Some(vec![all_ids[2].clone()]));
    assert_eq!(
        scoped_selection_label(single.as_deref(), all_ids.len()),
        "1/3 enabled"
    );

    let scope = vec![ScopedModel {
        provider: "openai".to_owned(),
        model_id: "gpt-5".to_owned(),
        thinking_level: None,
    }];
    assert_eq!(
        scoped_selection_from_scope(&scope, &options),
        Some(vec![all_ids[1].clone()])
    );
    assert_eq!(scoped_selection_from_scope(&[], &options), None);
    assert!(scoped_scope_from_selection(Some(&[]), &options).is_empty());
}

#[test]
fn scoped_model_save_action_uses_patterns_or_clears_the_scope() {
    let options = vec![
        scoped_option("anthropic", "claude-sonnet", "Claude Sonnet"),
        scoped_option("openai", "gpt-5", "GPT-5"),
    ];
    let all_ids = options
        .iter()
        .map(ScopedModelOption::key)
        .collect::<Vec<_>>();

    assert_eq!(
        scoped_models_save_action(None, &options),
        ScopedModelsSave::Clear
    );
    assert_eq!(
        scoped_models_save_action(Some(&[]), &options),
        ScopedModelsSave::Clear
    );
    assert_eq!(
        scoped_models_save_action(Some(&all_ids), &options),
        ScopedModelsSave::Clear
    );
    assert_eq!(
        scoped_models_save_action(Some(&[all_ids[0].clone()]), &options),
        ScopedModelsSave::Persist(vec![all_ids[0].clone()])
    );
    assert_eq!(
        scoped_models_save_action(
            Some(&["unavailable/model".to_owned(), all_ids[1].clone()]),
            &options
        ),
        ScopedModelsSave::Persist(vec![all_ids[1].clone()])
    );
}

fn scoped_editor_app(models: &[(&str, &str)], enabled_ids: Option<Vec<String>>) -> App {
    let mut app = test_app();
    app.scoped_model_options = models
        .iter()
        .map(|(provider, model_id)| scoped_option(provider, model_id, model_id))
        .collect();
    let items = app
        .scoped_model_options
        .iter()
        .map(|option| ScopedModelsEditorItem {
            provider: option.provider.clone(),
            model_id: option.model_id.clone(),
            key: option.key(),
            name: option.name.clone(),
            current: false,
        })
        .collect();
    app.scoped_models_editor = Some(ScopedModelsEditor {
        items,
        selected: 0,
        enabled_ids,
        dirty: false,
    });
    app
}

fn scoped_editor_rows(app: &App) -> Vec<String> {
    app.scoped_models_editor
        .as_ref()
        .expect("the scope editor is open")
        .items
        .iter()
        .map(|item| item.key.clone())
        .collect()
}

fn scoped_model(provider: &str, model_id: &str) -> ScopedModel {
    ScopedModel {
        provider: provider.to_owned(),
        model_id: model_id.to_owned(),
        thinking_level: None,
    }
}

#[test]
fn scoped_models_editor_reorders_rows_and_saves_that_order() {
    let mut app = scoped_editor_app(
        &[
            ("anthropic", "claude"),
            ("anthropic", "haiku"),
            ("openai", "gpt"),
        ],
        Some(vec![
            "anthropic/claude".to_owned(),
            "anthropic/haiku".to_owned(),
        ]),
    );

    // Alt+Down moves the selected row one place down and keeps it selected.
    let action = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        80,
    );
    assert!(matches!(action, Action::ApplyScopedModels(_)));
    assert_eq!(
        scoped_editor_rows(&app),
        ["anthropic/haiku", "anthropic/claude", "openai/gpt"]
    );
    assert_eq!(app.scoped_models_editor.as_ref().unwrap().selected, 1);
    // The session scope follows the rows, so `/model`'s Ctrl+P cycles in the new order.
    assert_eq!(
        app.scoped_models,
        vec![
            scoped_model("anthropic", "haiku"),
            scoped_model("anthropic", "claude")
        ]
    );
    assert!(app.status.contains("claude moved down"), "{}", app.status);

    // Ctrl+S writes the row order, not the order the picks were made in.
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        80,
    ) {
        Action::SaveScopedModels(save) => assert_eq!(
            save,
            ScopedModelsSave::Persist(vec![
                "anthropic/haiku".to_owned(),
                "anthropic/claude".to_owned(),
            ])
        ),
        _ => panic!("Ctrl+S did not save the model scope"),
    }

    // Alt+Up moves the row back; on the top row it has nothing to swap with.
    let action = handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), 80);
    assert!(matches!(action, Action::ApplyScopedModels(_)));
    assert_eq!(
        scoped_editor_rows(&app),
        ["anthropic/claude", "anthropic/haiku", "openai/gpt"]
    );
    let action = handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), 80);
    assert!(matches!(action, Action::None));
    assert_eq!(
        scoped_editor_rows(&app),
        ["anthropic/claude", "anthropic/haiku", "openai/gpt"]
    );

    // Reordering while every model is enabled keeps the new order in the scope, and the save
    // still clears `enabledModels` because no model is excluded.
    let mut all_enabled = scoped_editor_app(&[("anthropic", "claude"), ("openai", "gpt")], None);
    handle_key(
        &mut all_enabled,
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        80,
    );
    assert_eq!(
        all_enabled.scoped_models,
        vec![
            scoped_model("openai", "gpt"),
            scoped_model("anthropic", "claude")
        ]
    );
    match handle_key(
        &mut all_enabled,
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        80,
    ) {
        Action::SaveScopedModels(save) => {
            assert_eq!(save, ScopedModelsSave::Clear)
        }
        _ => panic!("Ctrl+S did not save the model scope"),
    }
}

#[test]
fn scoped_models_editor_toggles_a_provider_and_reports_it() {
    let mut app = scoped_editor_app(
        &[
            ("anthropic", "claude"),
            ("openai", "gpt"),
            ("anthropic", "haiku"),
        ],
        None,
    );

    // Ctrl+P turns every model of the selected row's provider off when they are all on.
    let action = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        80,
    );
    assert!(matches!(action, Action::ApplyScopedModels(_)));
    assert_eq!(
        app.scoped_models_editor.as_ref().unwrap().enabled_ids,
        Some(vec!["openai/gpt".to_owned()])
    );
    assert_eq!(app.scoped_models, vec![scoped_model("openai", "gpt")]);
    assert!(
        app.status.contains("anthropic") && app.status.contains(" disabled"),
        "the status names the provider and what happened: {}",
        app.status
    );

    // Ctrl+P again turns the provider back on, which enables every model again.
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        80,
    );
    assert_eq!(app.scoped_models_editor.as_ref().unwrap().enabled_ids, None);
    assert!(app.scoped_models.is_empty());
    assert!(
        app.status.contains("anthropic") && app.status.contains(" enabled"),
        "the status names the provider and what happened: {}",
        app.status
    );
}

#[test]
fn scoped_models_editor_scope_actions_toggle_one_row_and_close() {
    let mut app = scoped_editor_app(
        &[("anthropic", "claude"), ("openai", "gpt")],
        Some(vec!["anthropic/claude".to_owned()]),
    );

    // Ctrl+X clears the scope, and Enter turns the selected row back on.
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        80,
    );
    assert_eq!(
        app.scoped_models_editor.as_ref().unwrap().enabled_ids,
        Some(Vec::new())
    );
    assert!(app.scoped_models.is_empty());
    assert!(app.status.contains("none selected"), "{}", app.status);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert_eq!(
        app.scoped_models_editor.as_ref().unwrap().enabled_ids,
        Some(vec!["anthropic/claude".to_owned()])
    );

    // Ctrl+A enables every model; Enter then toggles the selected row.
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        80,
    );
    assert_eq!(app.scoped_models_editor.as_ref().unwrap().enabled_ids, None);
    assert!(app.scoped_models.is_empty());
    assert_eq!(app.status, "Model scope · all 2 enabled");
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert_eq!(
        app.scoped_models_editor.as_ref().unwrap().enabled_ids,
        Some(vec!["openai/gpt".to_owned()])
    );

    // The plain keys the editor used before are no longer scope actions.
    for character in ['a', 'c', 's', 'x'] {
        let action = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
        assert!(matches!(action, Action::None));
    }
    assert_eq!(
        app.scoped_models_editor.as_ref().unwrap().enabled_ids,
        Some(vec!["openai/gpt".to_owned()])
    );
    assert_eq!(
        app.scoped_models_query.as_str(),
        "acsx",
        "plain keys edit the search row instead of the scope"
    );

    // Esc closes and the dirty flag reports that the saved scope is behind.
    let action = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(matches!(action, Action::None));
    assert!(app.scoped_models_editor.is_none());
    assert!(app.scoped_models_query.is_empty());
    assert!(
        app.status.contains("not saved with Ctrl+S"),
        "{}",
        app.status
    );
}

#[test]
fn scoped_models_editor_search_filters_rows_and_clamps_the_selection() {
    let mut app = scoped_editor_app(
        &[
            ("anthropic", "claude"),
            ("openai", "gpt"),
            ("anthropic", "haiku"),
        ],
        None,
    );
    app.scoped_models_editor.as_mut().unwrap().selected = 2;

    // Typing filters by id, and a selection past the matches clamps to the last match.
    for character in "claude".chars() {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    let editor = app
        .scoped_models_editor
        .as_ref()
        .expect("the editor is open");
    assert_eq!(
        filtered_scoped_models_indices(&editor.items, &app.scoped_models_query),
        [0],
        "only the claude row matches the query"
    );
    assert_eq!(
        editor.selected, 0,
        "the selection clamps onto the matching row"
    );

    // Enter toggles the filtered row, not the row the unfiltered index pointed at.
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert_eq!(
        app.scoped_models_editor.as_ref().unwrap().enabled_ids,
        Some(vec!["openai/gpt".to_owned(), "anthropic/haiku".to_owned()]),
        "the filtered row is the one toggled"
    );

    // The provider and the name are search text too, not only the id.
    app.scoped_models_query.clear();
    app.scoped_models_query.insert("haiku");
    let editor = app
        .scoped_models_editor
        .as_ref()
        .expect("the editor is open");
    assert_eq!(
        filtered_scoped_models_indices(&editor.items, &app.scoped_models_query),
        [2],
        "the name and the provider take part in the match"
    );
}

#[test]
fn scoped_provider_toggle_flips_one_provider_and_keeps_the_row_order() {
    let rows = vec![
        "anthropic/claude".to_owned(),
        "openai/gpt".to_owned(),
        "anthropic/haiku".to_owned(),
    ];
    let anthropic = vec!["anthropic/claude".to_owned(), "anthropic/haiku".to_owned()];

    let off = scoped_provider_toggle(None, &rows, &anthropic);
    assert!(!off.enabled);
    assert_eq!(off.enabled_ids, Some(vec!["openai/gpt".to_owned()]));

    let on = scoped_provider_toggle(Some(&["anthropic/claude".to_owned()]), &rows, &anthropic);
    assert!(on.enabled);
    assert_eq!(
        on.enabled_ids,
        Some(vec![
            "anthropic/claude".to_owned(),
            "anthropic/haiku".to_owned(),
        ])
    );
    assert_eq!(
        scoped_selection_in_row_order(
            Some(&["anthropic/haiku".to_owned(), "openai/gpt".to_owned(),]),
            &rows
        ),
        ["openai/gpt", "anthropic/haiku"]
    );
    assert_eq!(
        scoped_selection_in_row_order(None, &rows).as_slice(),
        rows.as_slice()
    );
}

fn durable_task(id: i64) -> RemoteDurableTask {
    RemoteDurableTask {
        id,
        conversation_id: 3,
        request_id: Some("request-1".to_owned()),
        kind: "vanora.agent".to_owned(),
        version: 1,
        input: json!({"prompt": "hello"}),
        state: json!({"status": "running"}),
        owner: Some(1),
        background: false,
        abort_requested: false,
        abort_reason: None,
        abandon_on_restart: None,
        started_at_ms: Some(10),
        ended_at_ms: None,
        restarts: 2,
        blocked_reason: Some("waiting for signal".to_owned()),
        memos: BTreeMap::new(),
    }
}

fn durable_entry(id: i64) -> RemoteDurableEntry {
    RemoteDurableEntry {
        id,
        conversation_id: 3,
        kind: "message".to_owned(),
        model: None,
        data: Some(json!({"text": format!("entry {id}")})),
        head: None,
        edits: Vec::new(),
        by_task_id: Some(7),
    }
}

#[test]
fn durable_task_and_entry_rows_show_status_and_optional_fields() {
    let task = durable_task(7);
    assert_eq!(durable_task_status(&task), "running");
    assert_eq!(
        durable_task_row(&task),
        "#7 · vanora.agent v1 · running · restarts 2 · blocked: waiting for signal"
    );

    let mut task = task;
    task.state = json!({});
    task.blocked_reason = None;
    assert_eq!(durable_task_status(&task), "unknown");
    assert_eq!(
        durable_task_row(&task),
        "#7 · vanora.agent v1 · unknown · restarts 2"
    );

    assert_eq!(
        durable_entry_row(&durable_entry(4)),
        "#4 · message · task #7 · {\"text\":\"entry 4\"}"
    );
}

#[test]
fn durable_page_navigation_tracks_next_after_and_deduplicates_entries() {
    let mut detail = DurableTaskDetail {
        task: durable_task(7),
        entries: Vec::new(),
        next_after: Some(2),
        loading: false,
    };
    assert_eq!(durable_detail_begin_next_page(&mut detail), Some(2));
    assert!(detail.loading);
    assert_eq!(durable_detail_begin_next_page(&mut detail), None);

    durable_detail_append_page(
        &mut detail,
        RemoteDurableEntriesPage {
            entries: vec![durable_entry(3), durable_entry(4)],
            next_after: Some(4),
        },
    );
    assert_eq!(
        detail
            .entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [3, 4]
    );
    assert_eq!(detail.next_after, Some(4));
    assert!(!detail.loading);
    assert_eq!(durable_detail_begin_next_page(&mut detail), Some(4));

    durable_detail_append_page(
        &mut detail,
        RemoteDurableEntriesPage {
            entries: vec![durable_entry(4), durable_entry(5)],
            next_after: None,
        },
    );
    assert_eq!(
        detail
            .entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [3, 4, 5]
    );
    assert_eq!(detail.next_after, None);
    assert!(!detail.loading);
    assert_eq!(durable_detail_begin_next_page(&mut detail), None);
}

fn question_interaction() -> UiInteractionRequest {
    UiInteractionRequest::Remote {
        id: 1,
        kind: InteractionKind::Question {
            question: "Continue?".to_owned(),
            choices: Vec::new(),
        },
    }
}

fn plan_approval_interaction() -> UiInteractionRequest {
    UiInteractionRequest::Remote {
        id: 2,
        kind: InteractionKind::PlanApproval {
            plan: "1. Wire the plan prompt\n2. Ship it".to_owned(),
        },
    }
}

fn awaiting_plan_app() -> App {
    let mut app = test_app();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions
        .push_back(plan_approval_interaction());
    app
}

#[test]
fn plan_approval_selection_reaches_all_three_choices() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    // Down walks every plan choice and stops at the last one; Up walks back.
    let mut app = awaiting_plan_app();
    for expected in [1, 2, 2] {
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Down), 80),
            Action::None
        ));
        assert_eq!(app.interaction_choice, expected);
    }
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Up), 80),
        Action::None
    ));
    assert_eq!(app.interaction_choice, 1);

    // Number keys answer immediately.
    for (code, decision) in [
        (KeyCode::Char('1'), PlanDecision::Execute),
        (KeyCode::Char('2'), PlanDecision::KeepPlanning),
        (KeyCode::Char('3'), PlanDecision::Deny),
    ] {
        let mut app = awaiting_plan_app();
        match handle_key(&mut app, key(code), 80) {
            Action::Respond(InteractionResponse::Plan(got)) => assert_eq!(got, decision),
            _ => panic!("number key {code:?} must answer with {decision:?}"),
        }
    }

    // Enter answers with the highlighted choice.
    let mut app = awaiting_plan_app();
    app.interaction_choice = 2;
    match handle_key(&mut app, key(KeyCode::Enter), 80) {
        Action::Respond(InteractionResponse::Plan(PlanDecision::Deny)) => {}
        _ => panic!("Enter must answer with the highlighted plan choice"),
    }

    let mut app = awaiting_plan_app();
    app.interaction_choice = 1;
    match handle_key(&mut app, key(KeyCode::Enter), 80) {
        Action::Respond(InteractionResponse::Plan(PlanDecision::KeepPlanning)) => {}
        _ => panic!("Enter must answer with the highlighted plan choice"),
    }
}

#[test]
fn permissions_picker_marks_the_current_preset_and_applies_each_option() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.permission_preset = Some(PermissionPreset::ReadOnly);

    assert!(handle_tui_permissions_command(
        &mut app,
        Some(&setting_tx),
        "/permissions"
    ));
    let picker = app.permission_preset_picker.as_ref().expect("picker opens");
    assert_eq!(
        picker.selected,
        PermissionPreset::ALL
            .iter()
            .position(|preset| *preset == PermissionPreset::ReadOnly)
            .unwrap(),
        "the picker highlights the current preset"
    );
    // Approve for me is now backed by the provider auto-reviewer.
    app.permission_preset_picker.as_mut().unwrap().selected = 1;
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::None
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::PermissionPreset(
            PermissionPreset::ApproveForMe
        ))
    ));

    // Reopen the picker and select a different supported preset.
    assert!(handle_tui_permissions_command(
        &mut app,
        Some(&setting_tx),
        "/permissions"
    ));
    app.permission_preset_picker.as_mut().unwrap().selected = 2;
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::None
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::PermissionPreset(
            PermissionPreset::FullAccess
        ))
    ));
    assert!(app.permission_preset_picker.is_none());
}

fn access_panel_for_test() -> AccessPanel {
    AccessPanel {
        identity: RemoteAccess::Grant {
            grant_id: "grant".to_owned(),
            session_id: "session".to_owned(),
            permission: RemoteGrantPermission::View,
            expires_at_ms: None,
        },
        session_id: "session".to_owned(),
        grants: Vec::new(),
        selected: 0,
        created_token: None,
        revoke_confirmation: None,
        status: "access".to_owned(),
    }
}

#[test]
fn global_and_tab_shortcuts_do_not_leak_into_interactions_or_panels() {
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    let mut app = test_app();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions.push_back(question_interaction());
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('o'), KeyModifiers::CONTROL), 80),
        Action::None
    ));

    let mut app = test_app();
    app.tool_detail_focus = Some(0);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::CONTROL), 80),
        Action::None
    ));

    let mut app = test_app();
    app.access_panel = Some(access_panel_for_test());
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            key(
                KeyCode::Char('A'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            80
        ),
        Action::Access(AccessAction::Close)
    ));

    let mut app = test_app();
    app.model_picker = Some(app.model_picker_with(Vec::new(), LineEditor::default(), 0));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80),
        Action::None
    ));
}

#[test]
fn ctrl_w_deletes_a_word_and_shift_ctrl_w_closes_the_tab() {
    let mut app = test_app();
    app.prompt = "alpha beta".to_owned();
    app.cursor = app.prompt.graphemes(true).count();
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            80
        ),
        Action::None
    ));
    assert_eq!(app.prompt, "alpha ");
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(
                KeyCode::Char('W'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            80
        ),
        Action::CloseTab
    ));
}

#[test]
fn bracketed_paste_routes_to_the_model_filter_and_ignores_panels() {
    let mut app = test_app();
    assert!(route_bracketed_paste(&mut app, "hello\nworld"));
    assert_eq!(app.prompt, "hello\nworld");

    let mut app = test_app();
    app.model_picker = Some(app.model_picker_with(Vec::new(), LineEditor::default(), 0));
    assert!(!route_bracketed_paste(&mut app, "gpt\r\n4"));
    assert_eq!(
        app.model_picker
            .as_ref()
            .map(|picker| picker.query.as_str()),
        Some("gpt 4")
    );
    assert!(app.prompt.is_empty());

    let mut app = test_app();
    app.access_panel = Some(access_panel_for_test());
    assert!(!route_bracketed_paste(&mut app, "hidden"));
    assert!(app.prompt.is_empty());
    assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

    let mut app = test_app();
    app.theme_picker = Some(ThemePicker {
        items: Vec::new(),
        selected: 0,
    });
    assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

    let mut app = test_app();
    app.session_picker = Some(SessionPicker::new(Vec::new(), None, None));
    assert_eq!(
        bracketed_paste_target(&app),
        BracketedPasteTarget::SessionPicker
    );
    assert!(!route_bracketed_paste(&mut app, "beta\r\ngamma"));
    assert_eq!(
        app.session_picker.as_ref().unwrap().query,
        "beta gamma",
        "the session query takes the paste's line break as a space"
    );

    let mut app = test_app();
    app.settings_picker = Some(SettingsPicker {
        items: Vec::new(),
        selected: 0,
    });
    assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

    let mut app = test_app();
    app.branch_picker = Some(BranchPicker {
        session_id: SessionId::new(),
        kind: BranchPickerKind::Fork,
        items: Vec::new(),
        selected: 0,
        last_selected: None,
        tree: None,
    });
    assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

    let mut app = test_app();
    app.scoped_models_editor = Some(ScopedModelsEditor {
        items: Vec::new(),
        selected: 0,
        enabled_ids: None,
        dirty: false,
    });
    assert_eq!(
        bracketed_paste_target(&app),
        BracketedPasteTarget::ScopedModels
    );
    assert!(!route_bracketed_paste(&mut app, "gpt\r\n4"));
    assert_eq!(
        app.scoped_models_query.as_str(),
        "gpt 4",
        "the scope search row takes the paste's line break as a space"
    );

    let mut app = test_app();
    app.durable_panel = Some(DurablePanel {
        tasks: Vec::new(),
        selected: 0,
        loading: false,
        detail: None,
    });
    assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

    let mut app = test_app();
    app.show_todos = true;
    assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

    let mut app = test_app();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions.push_back(question_interaction());
    assert_eq!(
        bracketed_paste_target(&app),
        BracketedPasteTarget::Interaction
    );
    assert!(!route_bracketed_paste(&mut app, "yes"));
    assert_eq!(app.interaction_input, "yes");
}

#[test]
fn clipboard_paste_prefers_images_and_handles_failures() {
    assert!(matches!(
        choose_clipboard_payload(Some(vec![1, 2, 3]), Some("text".to_owned())),
        ClipboardPayload::Image(image) if image == vec![1, 2, 3]
    ));
    assert!(
        matches!(choose_clipboard_payload(None, Some("text".to_owned())), ClipboardPayload::Text(text) if text == "text")
    );
    assert!(matches!(
        choose_clipboard_payload(None, None),
        ClipboardPayload::Empty
    ));

    let mut app = test_app();
    assert!(apply_clipboard_paste(
        &mut app,
        ClipboardPasteTarget::Prompt,
        ClipboardPayload::Text("pasted".to_owned())
    ));
    assert_eq!(app.prompt, "pasted");

    let mut app = test_app();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions.push_back(question_interaction());
    assert!(!apply_clipboard_paste(
        &mut app,
        ClipboardPasteTarget::Interaction,
        ClipboardPayload::Image(vec![1])
    ));
    assert!(app.status.contains("only be attached to a prompt"));
    assert!(app.pending_images.is_empty());

    let mut app = test_app();
    app.block_images = true;
    assert!(!apply_clipboard_paste(
        &mut app,
        ClipboardPasteTarget::Prompt,
        ClipboardPayload::Image(vec![1])
    ));
    assert!(app.status.contains("blockImages"));
    assert!(app.pending_images.is_empty());

    let mut app = test_app();
    assert!(!apply_clipboard_paste(
        &mut app,
        ClipboardPasteTarget::Prompt,
        ClipboardPayload::Error("clipboard exploded".to_owned())
    ));
    assert!(app.status.contains("clipboard exploded"));
    assert!(app.prompt.is_empty());
}

#[test]
fn the_paste_request_a_right_click_runs_matches_ctrl_v_and_keeps_the_selection() {
    let selection = TranscriptSelection {
        anchor: TranscriptCell {
            document_row: 2,
            column: 4,
        },
        cursor: TranscriptCell {
            document_row: 3,
            column: 1,
        },
        dragged: true,
    };
    let mut app = test_app();
    app.transcript_selection = Some(selection);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    // The clipboard read is a task, so the test only needs the runtime context that lets the
    // request spawn it; nothing drives the task, and no real clipboard is read.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let _entered = runtime.enter();

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            80
        ),
        Action::PasteClipboard
    ));
    request_clipboard_paste(&mut app, 7, &event_tx);

    assert_eq!(app.status, "Reading clipboard…");
    assert_eq!(
        app.transcript_selection,
        Some(selection),
        "a right click keeps the transcript selection a left press drops"
    );
    assert!(
        event_rx.try_recv().is_err(),
        "the paste reports its status without waiting for the clipboard"
    );

    let mut blocked = test_app();
    blocked.show_todos = true;
    request_clipboard_paste(&mut blocked, 7, &event_tx);
    assert_eq!(
        blocked.status,
        "Clipboard paste is available while editing or answering a question"
    );
}

#[test]
fn settings_picker_survives_child_picker_cancel() {
    init_test_theme();
    let mut app = test_app();
    app.model_autocomplete_items = vec![prompt_model_autocomplete_item(
        "test-provider",
        "test-model",
        Some("Test Model"),
    )];
    open_settings_picker(&mut app);
    assert!(app.settings_picker.is_some());
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.model_picker.is_some());
    assert!(app.settings_picker.is_some());
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.model_picker.is_none());
    assert!(app.settings_picker.is_some());
}

#[test]
fn settings_theme_submenu_receives_keys_until_it_closes() {
    init_test_theme();
    let mut app = test_app();
    open_settings_picker(&mut app);
    app.settings_picker
        .as_mut()
        .expect("settings open")
        .selected = 2;
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.theme_picker.is_some(), "the theme submenu opens");
    assert!(app.settings_picker.is_some(), "settings stays underneath");

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.theme_picker.is_none(), "Esc closes the theme submenu");
    assert!(
        app.settings_picker.is_some(),
        "Esc returns to the settings list, not out of it"
    );
}

#[test]
fn ctrl_c_clears_the_prompt_with_the_autocomplete_menu_open() {
    let mut app = test_app();
    app.set_prompt("@".to_owned());
    app.prompt_autocomplete_menu = Some(PromptAutocompleteMenu {
        items: vec![PromptAutocompleteItem {
            value: "@src/".to_owned(),
            label: "src/".to_owned(),
            description: "directory".to_owned(),
            is_directory: true,
        }],
        selected: 0,
    });
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

    assert!(matches!(handle_key(&mut app, ctrl_c, 80), Action::None));
    assert!(
        app.prompt.is_empty(),
        "the first press clears the draft instead of closing the list"
    );
    assert!(app.last_ctrl_c.is_some());
    assert!(matches!(handle_key(&mut app, ctrl_c, 80), Action::Quit));
}

#[test]
fn ctrl_c_clears_the_draft_while_a_command_runs_without_cancelling() {
    let ctrl_c = |app: &mut App| {
        handle_key(
            app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            80,
        )
    };

    let mut app = test_app();
    app.state = RunState::Running;
    app.bash_running = true;
    app.set_prompt("draft".to_owned());
    assert!(matches!(ctrl_c(&mut app), Action::None));
    assert!(
        app.prompt.is_empty(),
        "the first press only clears the draft"
    );
    assert!(
        app.status.is_empty(),
        "the clear press writes no status: {:?}",
        app.status
    );
    assert!(
        app.last_ctrl_c.is_some(),
        "the clear press arms the double-press quit"
    );
    assert!(matches!(ctrl_c(&mut app), Action::Quit));
    assert!(app.last_ctrl_c.is_none());

    let mut app = test_app();
    app.state = RunState::Running;
    app.last_ctrl_c = Some(Instant::now() - Duration::from_millis(600));
    assert!(matches!(ctrl_c(&mut app), Action::None));
    assert!(
        app.last_ctrl_c
            .is_some_and(|last| last.elapsed() < Duration::from_millis(500)),
        "a press outside the window re-arms instead of quitting"
    );
}

#[test]
fn ctrl_c_clears_the_draft_during_an_interaction_without_cancelling() {
    let mut app = test_app();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions.push_back(question_interaction());
    app.set_prompt("half-written answer".to_owned());
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

    assert!(matches!(handle_key(&mut app, ctrl_c, 80), Action::None));
    assert!(
        app.prompt.is_empty(),
        "the first press only clears the draft"
    );
    assert_eq!(app.state, RunState::AwaitingInteraction);
    assert_eq!(
        app.pending_interactions.len(),
        1,
        "the open question keeps waiting for an answer"
    );
    assert!(
        app.status.is_empty(),
        "the clear press writes no status: {:?}",
        app.status
    );
    assert!(matches!(handle_key(&mut app, ctrl_c, 80), Action::Quit));
}

#[tokio::test]
async fn shutdown_tab_detaches_a_worker_that_is_still_busy() {
    let (_event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (prompt_tx, _prompt_rx) = mpsc::unbounded_channel();
    let (queue_tx, _queue_rx) = mpsc::unbounded_channel();
    let (dequeue_tx, _dequeue_rx) = mpsc::unbounded_channel();
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(CancelCommand::Idle);
    let tab = Tab {
        id: 7,
        title: "Busy tab".to_owned(),
        app: test_app(),
        autocomplete_root: None,
        git_branch: None,
        session_reader: None,
        session_store: None,
        session_id: None,
        bash_control: BashControlHandle::default(),
        queue_control: None,
        remote_session_id: None,
        prompt_tx,
        queue_tx,
        dequeue_tx,
        setting_tx,
        remote_interaction_tx: None,
        cancel_tx,
        // Both workers ignore the shutdown request for far longer than the
        // grace window, mirroring a command that is still running.
        worker: Some(tokio::spawn(async {
            time::sleep(Duration::from_secs(30)).await;
            Ok::<(), anyhow::Error>(())
        })),
        interaction_worker: Some(tokio::spawn(async {
            time::sleep(Duration::from_secs(30)).await;
        })),
    };
    let mut deferred_events =
        VecDeque::from([(8, UiEvent::CommandRefreshFailed("other tab".to_owned()))]);

    let started = Instant::now();
    shutdown_tab(tab, &mut event_rx, &mut deferred_events).await;

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "shutdown waits for the grace window instead of the running command"
    );
    assert!(matches!(*cancel_rx.borrow(), CancelCommand::Shutdown));
    assert_eq!(
        deferred_events.len(),
        1,
        "events from other tabs survive the shutdown"
    );
}

#[tokio::test]
async fn detach_tab_returns_without_waiting_for_a_busy_worker() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (prompt_tx, _prompt_rx) = mpsc::unbounded_channel();
    let (queue_tx, _queue_rx) = mpsc::unbounded_channel();
    let (dequeue_tx, _dequeue_rx) = mpsc::unbounded_channel();
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(CancelCommand::Idle);
    let tab = Tab {
        id: 7,
        title: "Busy tab".to_owned(),
        app: test_app(),
        autocomplete_root: None,
        git_branch: None,
        session_reader: None,
        session_store: None,
        session_id: None,
        bash_control: BashControlHandle::default(),
        queue_control: None,
        remote_session_id: None,
        prompt_tx,
        queue_tx,
        dequeue_tx,
        setting_tx,
        remote_interaction_tx: None,
        cancel_tx,
        worker: Some(tokio::spawn(async {
            time::sleep(Duration::from_secs(30)).await;
            Ok::<(), anyhow::Error>(())
        })),
        interaction_worker: Some(tokio::spawn(async {
            time::sleep(Duration::from_secs(30)).await;
        })),
    };
    let mut deferred_events = VecDeque::from([
        (8, UiEvent::CommandRefreshFailed("other tab".to_owned())),
        (7, UiEvent::CommandRefreshFailed("closed tab".to_owned())),
    ]);
    event_tx
        .send((7, UiEvent::CommandRefreshFailed("closed tab".to_owned())))
        .unwrap();
    event_tx
        .send((9, UiEvent::CommandRefreshFailed("new tab".to_owned())))
        .unwrap();

    let started = Instant::now();
    detach_tab(tab, &mut event_rx, &mut deferred_events);

    assert!(
        started.elapsed() < Duration::from_millis(100),
        "closing a tab waited for its workers: {:?}",
        started.elapsed()
    );
    assert!(matches!(*cancel_rx.borrow(), CancelCommand::Shutdown));
    assert_eq!(
        deferred_events
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        vec![8, 9],
        "events for the closed tab are dropped, the others stay queued"
    );
}

#[test]
fn reset_double_key_timers_clears_pending_quit_and_tree_actions() {
    let mut app = test_app();
    app.last_ctrl_c = Some(Instant::now());
    app.last_escape = Some(Instant::now());
    reset_double_key_timers(&mut app);
    assert!(app.last_ctrl_c.is_none());
    assert!(app.last_escape.is_none());
}

#[test]
fn double_escape_runs_the_configured_action() {
    let escape = || KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let double_escape = |action| {
        let mut app = test_app();
        app.double_escape_action = action;
        handle_key(&mut app, escape(), 80);
        handle_key(&mut app, escape(), 80)
    };
    assert!(matches!(
        double_escape(preferences::DoubleEscapeAction::Disabled),
        Action::None
    ));
    assert!(matches!(
        double_escape(preferences::DoubleEscapeAction::Tree),
        Action::OpenTree
    ));
    assert!(matches!(
        double_escape(preferences::DoubleEscapeAction::Fork),
        Action::OpenFork
    ));
}

#[test]
fn quiet_startup_hides_the_header_rows() {
    init_test_theme();
    let mut app = test_app();
    assert_eq!(widgets::header::header(&app).len(), 7);
    app.quiet_startup = true;
    assert!(widgets::header::header(&app).is_empty());
}

#[test]
fn thinking_without_argument_opens_a_model_level_picker() {
    let mut app = test_app();
    app.thinking_autocomplete_items = prompt_model_thinking_items(true, None);
    app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Low);
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    assert!(handle_tui_thinking_command(
        &mut app,
        &setting_tx,
        "/thinking"
    ));
    let picker = app.thinking_picker.as_ref().expect("picker opens");
    assert_eq!(
        picker
            .items
            .get(picker.selected)
            .map(|item| item.value.as_str()),
        Some("low")
    );
    assert!(app.status.contains("current: low"));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::SetThinking(ThinkingSelection::Level(ThinkingLevel::Medium))
    ));
}

#[test]
fn saving_the_model_picker_default_writes_default_model() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"light"}"#).unwrap();

    let mut app = test_app();
    save_default_model_value(&mut app, &path, "test-provider/model-1");
    assert_eq!(
        app.default_model_value.as_deref(),
        Some("test-provider/model-1")
    );
    assert_eq!(app.status, "Default model: test-provider/model-1");

    let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["defaultModel"], "test-provider/model-1");
    assert_eq!(value["theme"], "light");
}

#[test]
fn saving_thinking_writes_default_thinking_level() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"light"}"#).unwrap();

    let mut app = test_app();
    app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
    let status = thinking_save_status(&app, &path);
    assert!(status.contains("Thinking level high"));
    assert!(status.contains("saved as the defaultThinkingLevel setting"));

    let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["defaultThinkingLevel"], "high");
    assert_eq!(value["theme"], "light");

    app.thinking_selection = ThinkingSelection::Unspecified;
    let status = thinking_save_status(&app, &path);
    assert!(status.contains("provider default"));
    assert!(status.contains("defaultThinkingLevel"));
    let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["defaultThinkingLevel"], "high");
}

#[test]
fn session_tree_hides_bookkeeping_entries_by_default() {
    let root = EntryId::new();
    let model = EntryId::new();
    let assistant = EntryId::new();
    let mut nodes = HashMap::new();
    nodes.insert(root, tree_node(root, None, "user: hello"));
    nodes.insert(model, tree_node(model, Some(root), "[model: claude]"));
    nodes.insert(
        assistant,
        tree_node(assistant, Some(model), "assistant: done"),
    );
    nodes.get_mut(&root).unwrap().children = vec![model];
    nodes.get_mut(&model).unwrap().children = vec![assistant];
    let mut active_path = HashSet::new();
    active_path.insert(root);
    active_path.insert(model);
    active_path.insert(assistant);
    let tree = SessionTreeState {
        nodes,
        roots: vec![root],
        active_path,
        folded: HashSet::new(),
        leaf: Some(assistant),
        filter: SessionTreeFilter::Default,
        search_query: LineEditor::default(),
        show_label_timestamps: false,
    };
    let items = flatten_session_tree(&tree);
    assert_eq!(items.len(), 2);
    assert!(
        items
            .iter()
            .all(|item| !branch_item_text(item).contains("[model:"))
    );
    assert!(
        items
            .iter()
            .any(|item| branch_item_text(item).contains("assistant: done"))
    );
    assert!(session_tree_text_is_bookkeeping("[thinking: high]"));
    assert!(session_tree_text_is_bookkeeping("[settings]"));
    assert!(session_tree_text_is_bookkeeping("[goal]"));
    assert!(session_tree_text_is_bookkeeping("[todos]"));
    assert!(!session_tree_text_is_bookkeeping("user: hello"));
}

#[test]
fn tree_navigation_s_requires_a_second_press_and_dispatches_summary_request() {
    let (tree, _root, _assistant, sibling) = sample_session_tree();
    let mut app = test_app();
    let items = flatten_session_tree(&tree);
    let selected = items
        .iter()
        .position(|item| item.entry_id == Some(sibling))
        .unwrap();
    app.branch_picker = Some(BranchPicker {
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        items,
        selected,
        last_selected: None,
        tree: Some(tree),
    });

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.tree_navigation_confirm);
    assert!(app.status.contains("Press s again"));
    let picker = app.branch_picker.as_ref().unwrap();
    assert!(picker.tree.as_ref().unwrap().search_query.is_empty());

    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        80,
    ) {
        Action::NavigateTree {
            target,
            summarize,
            custom_instructions,
        } => {
            assert_eq!(target, sibling);
            assert!(summarize);
            assert!(custom_instructions.is_none());
        }
        _ => panic!("the second s should dispatch a NavigateTree action"),
    }
    assert!(!app.tree_navigation_confirm);
    assert!(app.branch_picker.is_none());
}

#[test]
fn tree_navigation_confirm_is_cancelled_by_any_other_key() {
    let (tree, _root, _assistant, _sibling) = sample_session_tree();
    let mut app = test_app();
    app.branch_picker = Some(BranchPicker {
        last_selected: None,
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        items: flatten_session_tree(&tree),
        selected: 0,
        tree: Some(tree),
    });

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        80,
    );
    assert!(app.tree_navigation_confirm);

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(!app.tree_navigation_confirm);
    assert!(app.branch_picker.is_some());
}

#[test]
fn tree_navigation_finished_loads_text_only_into_an_empty_editor() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::TreeNavigationFinished {
        editor_text: Some("draft from the tree".to_owned()),
        error: None,
    });
    assert_eq!(app.prompt, "draft from the tree");
    assert_eq!(app.cursor, "draft from the tree".graphemes(true).count());
    assert!(app.status.contains("loaded into the editor"));

    app.set_prompt("existing work".to_owned());
    app.handle_worker_event(UiEvent::TreeNavigationFinished {
        editor_text: Some("other draft".to_owned()),
        error: None,
    });
    assert_eq!(app.prompt, "existing work");
    assert!(app.status.contains("editor already has content"));
}

#[test]
fn tree_navigation_finished_reports_errors_without_touching_the_editor() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::TreeNavigationFinished {
        editor_text: None,
        error: Some("Wait for the current response to finish".to_owned()),
    });
    assert!(app.prompt.is_empty());
    assert!(app.status.contains("Could not navigate the session tree"));
    assert!(app.status.contains("Wait for the current response"));
}

#[test]
fn replacing_a_transcript_drops_the_old_session_id_header() {
    let mut transcript = Transcript::default();
    transcript.push_str("[session id: old-session]\n\nold text\n");
    let mut history = Transcript::default();
    history.push_str("new text\n");

    transcript.replace_history_after_header(history);

    assert_eq!(transcript.text, "new text\n");
}

#[test]
fn new_and_failed_prompts_do_not_print_session_ids() {
    let mut app = App::new(
        "test-provider",
        None,
        "test-model",
        String::new(),
        Some("s1".to_owned()),
    );
    assert!(!app.transcript.text.contains("[session id:"));

    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::PromptFinished {
        error: Some("provider overloaded".to_owned()),
    });
    assert!(!app.transcript.text.contains("session id"));
    assert!(!app.transcript.text.contains("previous session retained"));
    assert_eq!(app.status, "Request failed · enter another prompt");
    assert!(
        app.transcript
            .text
            .contains("[request failed] provider overloaded")
    );
}

fn without_theme_markers(text: &str) -> String {
    let mut plain = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('\u{e000}') {
        plain.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('\u{e001}') else {
            return plain;
        };
        rest = &rest[start + end + '\u{e001}'.len_utf8()..];
    }
    plain.push_str(rest);
    plain
}

#[test]
fn session_info_reports_the_session_file_or_in_memory_storage() {
    let stats = vanora_core::SessionStatsSnapshot {
        session_id: Some("session-1".to_owned()),
        ..vanora_core::SessionStatsSnapshot::default()
    };
    let mut transcript = Transcript::default();
    append_session_info(
        &mut transcript,
        Some("demo"),
        Some(Path::new("/sessions/session-1.jsonl")),
        &stats,
    );
    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("File: /sessions/session-1.jsonl"), "{text}");

    let mut transcript = Transcript::default();
    append_session_info(
        &mut transcript,
        None,
        None,
        &vanora_core::SessionStatsSnapshot::default(),
    );
    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("File: In-memory"), "{text}");
}

#[test]
fn session_info_splits_the_prompt_into_cached_and_uncached_tokens_and_reports_cost() {
    let stats = vanora_core::SessionStatsSnapshot {
        tokens: vanora_core::SessionStatsTokens {
            input: 1_000,
            output: 200,
            cache_read: 600,
            cache_write: 100,
            total: 1_900,
        },
        cost: 1.5,
        ..vanora_core::SessionStatsSnapshot::default()
    };
    let mut transcript = Transcript::default();
    append_session_info(&mut transcript, None, None, &stats);

    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("Input: 1,700"), "{text}");
    assert!(text.contains("  Cached: 600 (35.3%)"), "{text}");
    assert!(
        text.contains("  Uncached: 1,100 (100 written to cache)"),
        "{text}"
    );
    assert!(text.contains("Output: 200"), "{text}");
    assert!(text.contains("Cost\nTotal: $1.500"), "{text}");

    // A free session reports no cost section, and without a cache there is no
    // cached/uncached split.
    let mut transcript = Transcript::default();
    append_session_info(
        &mut transcript,
        None,
        None,
        &vanora_core::SessionStatsSnapshot {
            tokens: vanora_core::SessionStatsTokens {
                input: 40,
                ..vanora_core::SessionStatsTokens::default()
            },
            ..vanora_core::SessionStatsSnapshot::default()
        },
    );
    let text = transcript.text.as_str();
    assert!(!text.contains("Cost"), "{text}");
    assert!(!text.contains("  Cached:"), "{text}");
    assert!(!text.contains("  Uncached:"), "{text}");
}

#[test]
fn session_info_lists_cost_per_model_and_hides_cache_rebilled_without_data() {
    let mut stats = vanora_core::SessionStatsSnapshot {
        cost: 2.25,
        ..vanora_core::SessionStatsSnapshot::default()
    };
    stats
        .cost_by_model
        .insert("anthropic/claude".to_owned(), 2.0);
    stats.cost_by_model.insert("openai/gpt".to_owned(), 0.25);
    let mut transcript = Transcript::default();
    append_session_info(&mut transcript, None, None, &stats);

    let text = without_theme_markers(&transcript.text);
    // Ascending provider/model order, indented like the cached/uncached rows.
    assert!(
        text.contains("Cost\nTotal: $2.250\n  anthropic/claude: $2.000\n  openai/gpt: $0.250\n"),
        "{text}"
    );
    assert!(!text.contains("Cache Re-billed"), "{text}");

    // A re-billed cache cost appears only when the session recorded one.
    let stats = vanora_core::SessionStatsSnapshot {
        cache_rebilled: 0.125,
        ..stats
    };
    let mut transcript = Transcript::default();
    append_session_info(&mut transcript, None, None, &stats);
    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("\n  openai/gpt: $0.250\n"), "{text}");
    assert!(text.contains("Cache Re-billed: $0.125\n"), "{text}");

    // A cost without a model breakdown keeps the total as the only cost row.
    let mut transcript = Transcript::default();
    append_session_info(
        &mut transcript,
        None,
        None,
        &vanora_core::SessionStatsSnapshot {
            cost: 0.5,
            ..vanora_core::SessionStatsSnapshot::default()
        },
    );
    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("Cost\nTotal: $0.500\n"), "{text}");
    assert!(!text.lines().any(|line| line.starts_with("  ")), "{text}");
}

#[test]
fn terminal_progress_tracks_the_active_run_and_compaction() {
    let mut app = test_app();
    assert!(!app.terminal_progress_active());

    app.state = RunState::Running;
    assert!(app.terminal_progress_active());

    app.state = RunState::Editing;
    app.manual_compaction_pending = true;
    assert!(app.terminal_progress_active());
}

#[test]
fn selecting_the_current_leaf_does_not_create_a_branch() {
    let (tree, _root, assistant, _sibling) = sample_session_tree();
    let mut app = test_app();
    app.branch_picker = Some(BranchPicker {
        last_selected: None,
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        items: flatten_session_tree(&tree),
        selected: flatten_session_tree(&tree)
            .iter()
            .position(|item| item.entry_id == Some(assistant))
            .unwrap(),
        tree: Some(tree),
    });
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.pending_branch.is_none());
    assert!(app.status.contains("current session leaf"));
    assert!(app.branch_picker.is_some());
}

fn test_app() -> App {
    App::new("test-provider", None, "test-model", String::new(), None)
}

#[test]
fn dropped_reasoning_notice_names_the_provider_count_and_reasons() {
    let openai = json!({
        "role": "assistant",
        "diagnostics": [{
            "type": "openai_input_transformations",
            "details": {"transformations": [
                {"type": "reasoning", "reason": "prefix_mismatch"},
                {"type": "reasoning", "reason": "prefix_mismatch"},
                {"type": "reasoning", "reason": "turn_boundary"}
            ]}
        }]
    });
    let dropped = dropped_reasoning_from_message(&openai).expect("OpenAI drops");
    assert_eq!(dropped.count, 3);
    assert_eq!(dropped.reasons, ["prefix_mismatch", "turn_boundary"]);
    assert_eq!(
        dropped_reasoning_notice(&dropped),
        "OpenAI dropped 3 reasoning items: prefix_mismatch, turn_boundary (details in session)"
    );

    let anthropic = json!({
        "role": "assistant",
        "diagnostics": [{
            "type": "anthropic_input_transformations",
            "details": {"transformations": [{"type": "thinking_dropped"}]}
        }]
    });
    let dropped = dropped_reasoning_from_message(&anthropic).expect("Anthropic drops");
    assert_eq!(
        dropped_reasoning_notice(&dropped),
        "Anthropic dropped 1 thinking block (details in session)"
    );
}

#[test]
fn message_end_shows_only_new_dropped_reasoning_losses_when_enabled() {
    let message = |count: usize| {
        json!({
            "role": "assistant",
            "content": [],
            "diagnostics": [{
                "type": "openai_input_transformations",
                "details": {"transformations": (0..count)
                    .map(|_| json!({"type": "reasoning", "reason": "prefix_mismatch"}))
                    .collect::<Vec<_>>()}
            }]
        })
    };

    let mut app = test_app();
    app.show_cache_miss_notices = false;
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: message(2),
    });
    assert!(!app.transcript.text.contains("OpenAI dropped"));

    app.show_cache_miss_notices = true;
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: message(2),
    });
    assert_eq!(app.transcript.text.matches("OpenAI dropped").count(), 0);

    app.handle_agent_event(AgentEvent::MessageEnd {
        message: message(3),
    });
    assert_eq!(app.transcript.text.matches("OpenAI dropped").count(), 1);
    assert!(
        app.transcript
            .text
            .contains("OpenAI dropped 3 reasoning items: prefix_mismatch (details in session)")
    );

    app.handle_agent_event(AgentEvent::MessageEnd {
        message: message(3),
    });
    assert_eq!(app.transcript.text.matches("OpenAI dropped").count(), 1);
}

#[test]
fn image_preview_settings_reach_the_transcript() {
    let mut app = test_app();
    assert_eq!(app.transcript.image_width_cells, 60);
    assert!(app.transcript.image_previews_enabled);

    app.image_width_cells = 80;
    app.sync_image_preview_settings();
    assert_eq!(app.transcript.image_width_cells, 80);

    app.show_images = false;
    app.sync_image_preview_settings();
    assert!(!app.transcript.image_previews_enabled);

    app.show_images = true;
    app.block_images = true;
    app.sync_image_preview_settings();
    assert!(!app.transcript.image_previews_enabled);

    app.block_images = false;
    app.sync_image_preview_settings();
    assert!(app.transcript.image_previews_enabled);
}

#[test]
fn logout_command_parses_the_supported_argument_forms() {
    assert_eq!(
        parse_logout_command("/logout"),
        Some(Ok(TuiLogoutCommand::List))
    );
    assert_eq!(
        parse_logout_command("  /logout   openai  "),
        Some(Ok(TuiLogoutCommand::Provider("openai".to_owned())))
    );
    assert_eq!(parse_logout_command("/logoutx"), None);
    assert_eq!(parse_logout_command("logout"), None);
    assert_eq!(
        parse_logout_command("/logout openai extra"),
        Some(Err("Use /logout or /logout <provider>".to_owned()))
    );
}

#[test]
fn sandbox_command_parses_its_subcommands() {
    use vanora_core::sandbox_admin::InstallOperation;

    assert_eq!(SandboxAction::parse(""), Ok(SandboxAction::Status));
    assert_eq!(SandboxAction::parse(" status "), Ok(SandboxAction::Status));
    assert_eq!(
        SandboxAction::parse("upgrade"),
        Ok(SandboxAction::Install(InstallOperation::Upgrade))
    );
    assert_eq!(
        SandboxAction::parse("suggest add"),
        Ok(SandboxAction::Suggest { add: true })
    );
    assert_eq!(SandboxAction::parse("trust"), Ok(SandboxAction::Trust));
    assert!(SandboxAction::parse("install now").is_err());
    assert!(SandboxAction::parse("frobnicate").is_err());
}

#[test]
fn sandbox_command_refuses_usage_errors_and_remote_tabs_without_running() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();

    assert!(!handle_tui_sandbox_command(
        &mut app,
        1,
        false,
        &event_tx,
        "/sandboxes"
    ));

    assert!(handle_tui_sandbox_command(
        &mut app,
        1,
        false,
        &event_tx,
        "/sandbox frobnicate"
    ));
    assert!(app.status.starts_with("Usage: /sandbox"), "{}", app.status);
    assert!(!app.sandbox_command_pending);

    assert!(handle_tui_sandbox_command(
        &mut app,
        1,
        true,
        &event_tx,
        "/sandbox install"
    ));
    assert!(app.status.contains("vanora sandbox"), "{}", app.status);
    assert!(!app.sandbox_command_pending);
    assert!(event_rx.try_recv().is_err());
}

#[test]
fn sandbox_command_results_land_in_the_transcript() {
    let mut app = test_app();
    app.sandbox_command_pending = true;
    app.handle_worker_event(UiEvent::SandboxCommandProgress(
        "Approve the Windows UAC prompt".to_owned(),
    ));
    assert_eq!(app.status, "Approve the Windows UAC prompt");
    app.handle_worker_event(UiEvent::SandboxCommandFinished {
        markdown: Some("### Sandbox\r\n\r\n**Ready**\r\n".to_owned()),
        status: "Sandbox ready (workspace-write)".to_owned(),
    });
    assert!(!app.sandbox_command_pending);
    assert_eq!(app.status, "Sandbox ready (workspace-write)");
    let rendered = app.transcript.text.as_str();
    assert!(rendered.contains("### Sandbox"), "{rendered}");
    assert!(!rendered.contains('\r'), "{rendered:?}");
}

#[test]
fn hotkeys_command_renders_the_current_keymap() {
    let path =
        std::env::temp_dir().join(format!("vanora-tui-hotkeys-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&path, r#"{"tui.altScreen.search": "f2"}"#).unwrap();
    let mut app = test_app();
    app.keymap = keymap::KeymapCell::new(Some(path.clone()));

    assert!(handle_tui_hotkeys_command(&mut app, "/hotkeys"));

    let rendered = app.transcript.text.as_str();
    assert!(rendered.contains("### Keyboard Shortcuts"), "{rendered}");
    assert!(
        rendered.contains("**Navigation**\n\n| Key | Action |\n| --- | --- |"),
        "{rendered}"
    );
    assert!(
        rendered.contains("| `F2` | Search the transcript |"),
        "{rendered}"
    );
    assert!(!rendered.contains("Ctrl+Shift+F"), "{rendered}");
    assert!(rendered.contains("| `Ctrl+P` | Next model |"), "{rendered}");
    assert!(!rendered.contains("\n- "), "{rendered}");
    let _ = std::fs::remove_file(path);
}

#[test]
fn slash_autocomplete_includes_settings_import_and_reload() {
    let settings = prompt_command_suggestions("settings", RunState::Editing, &[]);
    assert!(
        settings
            .iter()
            .any(|item| item.value == "settings" && item.label == "/settings")
    );

    let import = prompt_command_suggestions("import", RunState::Editing, &[]);
    assert!(import.iter().any(|item| {
        item.value == "import"
            && item.label == "/import"
            && item.description.starts_with("<path> · ")
    }));

    let reload = prompt_command_suggestions("reload", RunState::Editing, &[]);
    assert!(
        reload
            .iter()
            .any(|item| item.value == "reload" && item.label == "/reload")
    );
}

#[test]
fn slash_autocomplete_includes_trust() {
    let trust = prompt_command_suggestions("trust", RunState::Editing, &[]);
    assert!(trust.iter().any(|item| {
        item.value == "trust"
            && item.label == "/trust"
            && item.description == "Save project trust decision for future sessions"
    }));
}

fn write_test_project_plugin(workspace: &Path, name: &str) {
    let plugin = workspace.join(".vanora/plugins").join(name);
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.json"),
        json!({
            "apiVersion": 1,
            "name": name,
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(plugin.join("index.js"), "module.exports = function () {};").unwrap();
}

#[test]
fn trust_command_reports_when_the_project_has_no_plugins() {
    let workspace = tempfile::tempdir().unwrap();
    let settings_path = workspace.path().join("settings.json");
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());

    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));

    assert_eq!(app.status, "No project plugins to trust");
    assert!(app.trust_picker.is_none());
    assert!(!settings_path.exists());
}

#[test]
fn trust_command_opens_the_picker_without_saving() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "demo");
    let settings_path = workspace.path().join("settings.json");
    std::fs::write(&settings_path, r#"{"theme":"light"}"#).unwrap();
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());

    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));

    let picker = app.trust_picker.as_ref().expect("the picker opens");
    assert_eq!(picker.plugins.len(), 1);
    assert_eq!(picker.plugins[0].name, "demo");
    assert!(!picker.plugins[0].trusted);
    assert!(!picker.session_trusted);
    assert_eq!(picker.saved_decision(), TrustSavedDecision::Untrusted);
    let value: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(
        value,
        json!({ "theme": "light" }),
        "/trust opens the picker without writing trustedPlugins"
    );
}

#[test]
fn trust_command_trust_option_saves_every_project_hash() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "demo");
    let settings_path = workspace.path().join("settings.json");
    std::fs::write(
        &settings_path,
        r#"{"theme":"light","trustedPlugins":{"old":"sha256:old"}}"#,
    )
    .unwrap();
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());
    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));
    let mut picker = app.trust_picker.take().expect("the picker opens");
    picker.selected = 0;

    let status = picker.save(&settings_path).unwrap();

    assert_eq!(status, "Trusted 1 project plugin(s) for future sessions");
    let value: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(value["theme"], "light");
    assert_eq!(value["trustedPlugins"]["old"], "sha256:old");
    assert!(
        value["trustedPlugins"]["demo"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
}

#[test]
fn trust_command_dont_trust_option_removes_the_project_plugins() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "demo");
    let settings_path = workspace.path().join("settings.json");
    std::fs::write(
        &settings_path,
        r#"{"theme":"light","trustedPlugins":{"old":"sha256:old","demo":"sha256:stale"}}"#,
    )
    .unwrap();
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());
    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));
    let mut picker = app.trust_picker.take().expect("the picker opens");
    picker.selected = 1;

    let status = picker.save(&settings_path).unwrap();

    assert_eq!(status, "Untrusted 1 project plugin(s) for future sessions");
    let value: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(value["theme"], "light");
    assert_eq!(value["trustedPlugins"]["old"], "sha256:old");
    assert!(
        value["trustedPlugins"].get("demo").is_none(),
        "Don't trust removes only the current project's plugin names"
    );
}

#[test]
fn trust_picker_reports_a_partially_trusted_project() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "alpha");
    write_test_project_plugin(workspace.path(), "beta");
    let hashes = vanora_core::plugins::project_plugin_hashes(workspace.path()).unwrap();
    let trusted = [hashes[0].clone()].into_iter().collect::<BTreeMap<_, _>>();

    let picker = TrustPicker::new(workspace.path().to_path_buf(), hashes, &trusted);

    assert_eq!(picker.saved_decision(), TrustSavedDecision::Partial);
    assert!(!picker.option_is_saved(0));
    assert!(!picker.option_is_saved(1));
    assert!(
        !picker.session_trusted,
        "only a fully trusted hash set marks the open session trusted"
    );
    assert!(picker.plugins[0].trusted);
    assert!(!picker.plugins[1].trusted);
}

#[test]
fn trust_picker_escape_closes_without_writing() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "demo");
    let settings_path = workspace.path().join("settings.json");
    std::fs::write(&settings_path, r#"{"theme":"light"}"#).unwrap();
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());
    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));

    assert!(app.trust_picker.is_none());
    assert_eq!(app.status, "Project trust unchanged");
    let value: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(value, json!({ "theme": "light" }));
}

#[test]
fn export_path_selects_jsonl_only_for_jsonl_suffix() {
    assert!(is_jsonl_export_path("session.jsonl"));
    assert!(is_jsonl_export_path("archive/SESSION.JSONL"));
    assert!(!is_jsonl_export_path("session.html"));
    assert!(!is_jsonl_export_path("session"));
    assert!(!is_jsonl_export_path("session.jsonl.html"));
}

#[test]
fn importing_an_exported_session_starts_a_resume() {
    let source_directory = tempfile::tempdir().unwrap();
    let target_directory = tempfile::tempdir().unwrap();
    let source = SessionStore::project(source_directory.path());
    let metadata = vanora_core::SessionMetadata::new(json!({
        "provider": "openai",
        "api": "openai-responses",
        "model": "gpt-4o-mini",
        "cwd": source_directory.path(),
    }));
    let created = source.create(metadata).unwrap();
    source
        .append(
            created.id,
            "message",
            json!({"role": "user", "content": "hi"}),
        )
        .unwrap();
    let mut export = Vec::new();
    source.export_jsonl(created.id, &mut export).unwrap();
    let path = source_directory.path().join("export.jsonl");
    std::fs::write(&path, &export).unwrap();

    let target = SessionStore::project(target_directory.path());
    let mut app = test_app();
    assert!(handle_tui_import_command(
        &mut app,
        Some(&target),
        &format!("/import {}", path.display())
    ));
    assert_eq!(app.pending_resume_session, Some(created.id));
    assert!(app.status.contains("Imported"), "{}", app.status);

    let mut app = test_app();
    assert!(handle_tui_import_command(
        &mut app,
        Some(&target),
        "/import /nonexistent/session.jsonl"
    ));
    assert!(app.status.contains("Could not import"), "{}", app.status);
}

#[test]
fn remote_queue_texts_fill_the_pending_area() {
    widgets::init_test_theme();
    let mut app = test_app();
    app.handle_worker_event(UiEvent::RemoteQueueTexts {
        steering: vec!["first steer".to_owned()],
        follow_up: vec!["first follow".to_owned(), "second follow".to_owned()],
    });
    assert_eq!(app.remote_queue_steering, ["first steer"]);
    let lines = widgets::composer::pending_rows(
        &app,
        &app.remote_queue_steering,
        &app.remote_queue_follow_up,
        40,
    );
    let text = lines
        .iter()
        .map(crate::line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Steering: first steer"), "{text}");
    assert!(text.contains("Follow-up: second follow"), "{text}");
    assert!(text.contains("to edit all queued messages"), "{text}");

    app.handle_worker_event(UiEvent::RemoteQueueTexts {
        steering: Vec::new(),
        follow_up: Vec::new(),
    });
    let lines = widgets::composer::pending_rows(
        &app,
        &app.remote_queue_steering,
        &app.remote_queue_follow_up,
        40,
    );
    assert!(lines.is_empty(), "an empty queue takes no rows");
}

fn test_app_with_active_goal() -> App {
    let mut app = test_app();
    app.goal_state
        .execute(&serde_json::json!({
            "action": "set",
            "title": "Ship /goal",
            "description": "Add a TUI slash command for the session goal",
            "success_criteria": "cargo test --package vanora-tui passes",
            "verification": "Open /goal and read the panel",
            "constraints": "No new dependencies"
        }))
        .expect("goal set");
    app.goal_state
        .execute(&serde_json::json!({
            "action": "update",
            "progress": "Panel wired"
        }))
        .expect("goal update");
    app
}

#[test]
fn goal_command_parses_the_codex_command_surface() {
    assert!(matches!(
        parse_tui_goal_command("/goal"),
        Some(Ok(TuiGoalCommand::Show))
    ));
    assert!(matches!(
        parse_tui_goal_command("  /goal  "),
        Some(Ok(TuiGoalCommand::Show))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal clear"),
        Some(Ok(TuiGoalCommand::Clear))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal pause"),
        Some(Ok(TuiGoalCommand::Pause))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal resume"),
        Some(Ok(TuiGoalCommand::Resume))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal edit"),
        Some(Ok(TuiGoalCommand::Edit {
            objective: None,
            options
        })) if options.token_budget.is_none() && options.automatic_turn_limit.is_none()
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal improve benchmark coverage"),
        Some(Ok(TuiGoalCommand::Set(objective, _))) if objective == "improve benchmark coverage"
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal --tokens 1500 --turns 30 improve benchmark coverage"),
        Some(Ok(TuiGoalCommand::Set(objective, options)))
            if objective == "improve benchmark coverage"
            && options.token_budget == Some(1500)
            && options.automatic_turn_limit == Some(30)
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal --turns 30 --tokens 1500 improve coverage"),
        Some(Ok(TuiGoalCommand::Set(_, options)))
            if options.token_budget == Some(1500)
            && options.automatic_turn_limit == Some(30)
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal --tokens zero improve coverage"),
        Some(Err(_))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal --tokens"),
        Some(Err(_))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal edit --tokens 25000"),
        Some(Ok(TuiGoalCommand::Edit {
            objective: None,
            options
        })) if options.token_budget == Some(25000)
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal edit keep the scope"),
        Some(Ok(TuiGoalCommand::Edit {
            objective: Some(objective),
            ..
        })) if objective == "keep the scope"
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal editor"),
        Some(Ok(TuiGoalCommand::Set(objective, _))) if objective == "editor"
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal help"),
        Some(Err(message)) if message == GOAL_USAGE
    ));
    assert!(parse_tui_goal_command("/goals").is_none());
    assert!(parse_tui_goal_command("/todos").is_none());
    assert!(parse_tui_goal_command("goal").is_none());
}

#[test]
fn goal_command_opens_scrolls_and_closes_the_goal_panel() {
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app_with_active_goal();
    app.prompt = "/goal".to_owned();
    app.cursor = app.prompt.len();
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal"
    ));
    assert!(app.show_goal);
    assert!(app.prompt.is_empty());
    assert_eq!(app.status, "Goal · ↑/↓ scroll · PgUp/PgDn page · Esc close");

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.goal_scroll_from_bottom, 5);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.goal_scroll_from_bottom, 0);

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(!app.show_goal);
    assert_eq!(app.status, "Closed goal");
}

#[test]
fn plan_command_requests_plan_actions() {
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    assert!(handle_tui_plan_command(
        &mut app,
        Some(&setting_tx),
        "/plan"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Plan(input)) if input["action"] == "on"
    ));
    assert!(handle_tui_plan_command(
        &mut app,
        Some(&setting_tx),
        "/plan off"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Plan(input)) if input["action"] == "off"
    ));
    assert!(handle_tui_plan_command(
        &mut app,
        Some(&setting_tx),
        "/plan set 1. Add the gate"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Plan(input))
            if input["action"] == "set" && input["plan"] == "1. Add the gate"
    ));
}

#[test]
fn goal_command_requests_codex_lifecycle_actions() {
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app_with_active_goal();

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal pause"
    ));
    match setting_rx.try_recv().expect("pause request") {
        SessionSettingRequest::Goal(input) => {
            assert_eq!(input["action"], "pause");
        }
        _ => panic!("expected a goal request"),
    }
    assert_eq!(app.status, "Pausing goal…");

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal resume"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Goal(input)) if input["action"] == "resume"
    ));

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal clear"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Goal(input)) if input["action"] == "clear"
    ));

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal improve benchmark coverage"
    ));
    match setting_rx.try_recv().expect("set request") {
        SessionSettingRequest::Goal(input) => {
            assert_eq!(input["action"], "set");
            assert_eq!(input["objective"], "improve benchmark coverage");
        }
        _ => panic!("expected a goal request"),
    }

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal edit tighten the scope"
    ));
    match setting_rx.try_recv().expect("edit request") {
        SessionSettingRequest::Goal(input) => {
            assert_eq!(input["action"], "edit");
            assert_eq!(input["objective"], "tighten the scope");
        }
        _ => panic!("expected a goal request"),
    }
    assert_eq!(app.status, "Updating goal…");

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal --tokens 50000 --turns 40 improve benchmark coverage"
    ));
    match setting_rx.try_recv().expect("budgeted set request") {
        SessionSettingRequest::Goal(input) => {
            assert_eq!(input["action"], "set");
            assert_eq!(input["token_budget"], 50000);
            assert_eq!(input["automatic_turn_limit"], 40);
        }
        _ => panic!("expected a goal request"),
    }
}

#[test]
fn goal_command_reports_missing_goals_and_guards_editing() {
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal pause"
    ));
    assert_eq!(app.status, "No goal is currently set.");
    assert!(setting_rx.try_recv().is_err());

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal edit"
    ));
    assert_eq!(app.status, "Create a goal before editing it.");

    let mut app = test_app_with_active_goal();
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal edit"
    ));
    assert_eq!(app.prompt, "/goal edit Ship /goal");
    assert_eq!(app.cursor, app.prompt.len());
    assert!(setting_rx.try_recv().is_err());

    let mut app = test_app_with_active_goal();
    app.state = RunState::Running;
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal pause"
    ));
    assert!(
        app.status.contains("after the current turn"),
        "{}",
        app.status
    );
    assert!(setting_rx.try_recv().is_err());
}

#[test]
fn goal_and_todos_panels_are_mutually_exclusive() {
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app_with_active_goal();
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal"
    ));
    assert!(handle_tui_todos_command(&mut app, "/todos"));
    assert!(app.show_todos);
    assert!(!app.show_goal);
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal"
    ));
    assert!(app.show_goal);
    assert!(!app.show_todos);
}

#[test]
fn goal_panel_shows_the_goal_details_and_a_placeholder() {
    init_test_theme();
    let app = test_app_with_active_goal();
    let text = strip_ansi(&text::to_ansi(&render_goal_panel(&app)));
    assert!(text.contains("Goal"), "{text}");
    assert!(text.contains("active"), "{text}");
    assert!(text.contains("Objective: Ship /goal"), "{text}");
    assert!(text.contains("Progress: Panel wired"), "{text}");
    assert!(
        text.contains("Success: cargo test --package vanora-tui passes"),
        "{text}"
    );
    assert!(
        text.contains("Commands: /goal edit, /goal pause, /goal clear"),
        "{text}"
    );
    assert!(!text.contains("Plan"), "{text}");

    let empty = strip_ansi(&text::to_ansi(&render_goal_panel(&test_app())));
    assert!(empty.contains("No goal is currently set."), "{empty}");
    assert!(empty.contains("Set one with"), "{empty}");
}

fn tree_node(_id: EntryId, parent_id: Option<EntryId>, text: &str) -> SessionTreeNode {
    SessionTreeNode {
        parent_id,
        children: Vec::new(),
        text: text.to_owned(),
        tool_call_only: false,
        label: None,
        label_timestamp: None,
    }
}

/// The plain text of a branch picker row, without its colours.
fn branch_item_text(item: &BranchPickerItem) -> String {
    match &item.row {
        BranchPickerRow::Fork(label) => label.clone(),
        BranchPickerRow::Tree(row) => {
            let mut text = format!("{}{}", row.prefix, row.fold_marker);
            if row.on_active_path {
                text.push_str("• ");
            }
            if let Some(label) = &row.label {
                text.push_str(&format!("[{label}] "));
            }
            if let Some(timestamp) = &row.label_timestamp {
                text.push_str(&format!("{timestamp} "));
            }
            text.extend(row.content.iter().map(|run| run.text.as_str()));
            text
        }
    }
}

fn sample_session_tree() -> (SessionTreeState, EntryId, EntryId, EntryId) {
    let root = EntryId::new();
    let assistant = EntryId::new();
    let sibling = EntryId::new();
    let mut nodes = HashMap::new();
    nodes.insert(root, tree_node(root, None, "user: hello"));
    nodes.insert(
        assistant,
        tree_node(assistant, Some(root), "assistant: done"),
    );
    nodes.insert(sibling, tree_node(sibling, Some(root), "user: follow-up"));
    nodes.get_mut(&root).unwrap().children = vec![assistant, sibling];
    let mut active_path = HashSet::new();
    active_path.insert(root);
    active_path.insert(assistant);
    let tree = SessionTreeState {
        nodes,
        roots: vec![root],
        active_path,
        folded: HashSet::new(),
        leaf: Some(assistant),
        filter: SessionTreeFilter::Default,
        search_query: LineEditor::default(),
        show_label_timestamps: false,
    };
    (tree, root, assistant, sibling)
}

#[test]
fn image_auto_resize_request_and_completion_update_status() {
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    assert!(send_image_auto_resize_request(&setting_tx, false));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::ImageAutoResize(false))
    ));

    let (closed_tx, closed_rx) = mpsc::unbounded_channel();
    drop(closed_rx);
    assert!(!send_image_auto_resize_request(&closed_tx, true));

    let mut app = test_app();
    app.handle_worker_event(UiEvent::ImageAutoResizeFinished {
        enabled: Some(false),
        error: None,
    });
    assert!(!app.auto_resize_images);
    assert_eq!(app.status, "Auto-resize images: false");

    app.handle_worker_event(UiEvent::ImageAutoResizeFinished {
        enabled: None,
        error: Some("session unavailable".to_owned()),
    });
    assert!(app.status.contains("session unavailable"), "{}", app.status);
}

#[test]
fn settings_rows_use_pis_labels() {
    assert_eq!(SettingsRow::AutoCompaction.label(), "Auto-compact");
    assert_eq!(SettingsRow::HideThinking.label(), "Hide thinking");
    assert_eq!(
        SettingsRow::ShowCacheMissNotices.label(),
        "Cache miss notices"
    );
    assert_eq!(SettingsRow::DoubleEscape.label(), "Double-escape action");
    assert_eq!(SettingsRow::TreeFilter.label(), "Tree filter mode");
    assert_eq!(SettingsRow::HardwareCursor.label(), "Show hardware cursor");
}

#[test]
fn settings_rows_show_current_values_and_hide_remote_view_only_actions() {
    init_test_theme();
    let mut app = test_app();
    assert_eq!(
        available_settings_rows(&app),
        vec![
            SettingsRow::Model,
            SettingsRow::ThinkingLevel,
            SettingsRow::Theme,
            SettingsRow::TuiMode,
            SettingsRow::FullscreenExitOutput,
            SettingsRow::DefaultProjectTrust,
            SettingsRow::AutoCompaction,
            SettingsRow::AutoRetry,
            SettingsRow::TaskCompletionNotifications,
            SettingsRow::SteeringMode,
            SettingsRow::FollowUpMode,
            SettingsRow::Transport,
            SettingsRow::HttpIdleTimeout,
            SettingsRow::EditorPadding,
            SettingsRow::OutputPadding,
            SettingsRow::AutocompleteMaxVisible,
            SettingsRow::ClearOnShrink,
            SettingsRow::HideThinking,
            SettingsRow::ShowCacheMissNotices,
            SettingsRow::QuietStartup,
            SettingsRow::InstallTelemetry,
            SettingsRow::DoubleEscape,
            SettingsRow::TreeFilter,
            SettingsRow::Warnings,
            SettingsRow::SkillCommands,
            SettingsRow::ShowImages,
            SettingsRow::ImageWidth,
            SettingsRow::AutoResizeImages,
            SettingsRow::BlockImages,
            SettingsRow::HardwareCursor,
            SettingsRow::TerminalProgress,
            SettingsRow::Scrollbar,
            SettingsRow::CopyOnSelect,
            SettingsRow::WheelScroll,
            SettingsRow::Mermaid,
            SettingsRow::ModelThinking,
            SettingsRow::CodeIndent,
        ]
    );
    assert_eq!(available_settings_rows(&app).len(), 37);
    assert_eq!(
        settings_row_value(&app, SettingsRow::AutoCompaction),
        "true"
    );
    app.auto_retry_enabled = false;
    assert_eq!(settings_row_value(&app, SettingsRow::AutoRetry), "false");
    assert_eq!(
        settings_row_value(&app, SettingsRow::TaskCompletionNotifications),
        "background"
    );
    app.steering_mode = QueueMode::All;
    assert_eq!(settings_row_value(&app, SettingsRow::SteeringMode), "all");
    app.follow_up_mode = QueueMode::OneAtATime;
    assert_eq!(
        settings_row_value(&app, SettingsRow::FollowUpMode),
        "one-at-a-time"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::Transport), "auto");
    assert_eq!(
        settings_row_value(&app, SettingsRow::HttpIdleTimeout),
        "5 min"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::EditorPadding), "0");
    assert_eq!(settings_row_value(&app, SettingsRow::OutputPadding), "1");
    assert_eq!(
        settings_row_value(&app, SettingsRow::AutocompleteMaxVisible),
        "5"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::ClearOnShrink),
        "false"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::HideThinking), "false");
    assert_eq!(
        settings_row_value(&app, SettingsRow::ShowCacheMissNotices),
        "false"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::QuietStartup), "false");
    assert_eq!(
        settings_row_value(&app, SettingsRow::InstallTelemetry),
        "true"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::DoubleEscape), "tree");
    assert_eq!(settings_row_value(&app, SettingsRow::TreeFilter), "default");
    assert_eq!(settings_row_value(&app, SettingsRow::Warnings), "1 enabled");
    assert_eq!(settings_row_value(&app, SettingsRow::SkillCommands), "true");
    assert_eq!(settings_row_value(&app, SettingsRow::ShowImages), "true");
    assert_eq!(settings_row_value(&app, SettingsRow::ImageWidth), "60");
    assert_eq!(
        settings_row_value(&app, SettingsRow::AutoResizeImages),
        "true"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::BlockImages), "false");
    assert_eq!(
        settings_row_value(&app, SettingsRow::HardwareCursor),
        "false"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::TerminalProgress),
        "false"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::Scrollbar), "auto");
    assert_eq!(settings_row_value(&app, SettingsRow::CopyOnSelect), "true");
    assert_eq!(settings_row_value(&app, SettingsRow::WheelScroll), "auto");
    assert_eq!(settings_row_value(&app, SettingsRow::TuiMode), "fullscreen");
    assert_eq!(
        settings_row_value(&app, SettingsRow::FullscreenExitOutput),
        "transcript"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::DefaultProjectTrust),
        "ask"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::Mermaid), "streaming");
    assert_eq!(settings_row_value(&app, SettingsRow::ModelThinking), "none");
    assert_eq!(settings_row_value(&app, SettingsRow::CodeIndent), "\"  \"");
    app.show_thinking_blocks = false;
    app.show_cache_miss_notices = true;
    app.quiet_startup = true;
    app.install_telemetry = false;
    app.double_escape_action = preferences::DoubleEscapeAction::Fork;
    app.tree_filter_mode = SessionTreeFilter::NoTools;
    app.enable_skill_commands = false;
    app.show_images = false;
    app.image_width_cells = 80;
    app.auto_resize_images = false;
    app.block_images = true;
    app.show_hardware_cursor = true;
    app.show_terminal_progress = true;
    app.scrollbar_mode = preferences::ScrollbarMode::Always;
    app.copy_on_select = false;
    app.wheel_scroll_lines = Some(5);
    assert_eq!(settings_row_value(&app, SettingsRow::HideThinking), "true");
    assert_eq!(
        settings_row_value(&app, SettingsRow::ShowCacheMissNotices),
        "true"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::QuietStartup), "true");
    assert_eq!(
        settings_row_value(&app, SettingsRow::InstallTelemetry),
        "false"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::DoubleEscape), "fork");
    assert_eq!(
        settings_row_value(&app, SettingsRow::TreeFilter),
        "no-tools"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::SkillCommands),
        "false"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::ShowImages), "false");
    assert_eq!(settings_row_value(&app, SettingsRow::ImageWidth), "80");
    assert_eq!(
        settings_row_value(&app, SettingsRow::AutoResizeImages),
        "false"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::BlockImages), "true");
    assert_eq!(
        settings_row_value(&app, SettingsRow::HardwareCursor),
        "true"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::TerminalProgress),
        "true"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::Scrollbar), "always");
    assert_eq!(settings_row_value(&app, SettingsRow::CopyOnSelect), "false");
    assert_eq!(settings_row_value(&app, SettingsRow::WheelScroll), "5");
    assert_eq!(next_queue_mode(QueueMode::All), QueueMode::OneAtATime);
    assert_eq!(next_queue_mode(QueueMode::OneAtATime), QueueMode::All);
    assert_eq!(queue_mode_label(QueueMode::All), "all");

    app.remote_access = Some(RemoteAccess::Grant {
        grant_id: "grant".to_owned(),
        session_id: "session".to_owned(),
        permission: RemoteGrantPermission::View,
        expires_at_ms: None,
    });
    assert_eq!(available_settings_rows(&app), vec![SettingsRow::Theme]);
}

#[test]
fn settings_clear_on_shrink_row_matches_pi() {
    init_test_theme();
    let app = test_app();
    let rows = available_settings_rows(&app);
    let index = rows
        .iter()
        .position(|row| *row == SettingsRow::ClearOnShrink)
        .expect("the settings list offers the clear-on-shrink toggle");
    assert_eq!(rows[index - 1], SettingsRow::AutocompleteMaxVisible);
    let terminal_progress = rows
        .iter()
        .position(|row| *row == SettingsRow::TerminalProgress)
        .expect("the settings list offers the terminal progress toggle");
    assert!(index < terminal_progress);
    assert_eq!(SettingsRow::ClearOnShrink.label(), "Clear on shrink");
    assert_eq!(
        SettingsRow::ClearOnShrink.description(),
        "Clear empty rows when content shrinks (may cause flicker)"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::ClearOnShrink),
        "false"
    );
}

#[test]
fn settings_http_idle_timeout_row_matches_pi() {
    init_test_theme();
    let app = test_app();
    let rows = available_settings_rows(&app);
    let index = rows
        .iter()
        .position(|row| *row == SettingsRow::HttpIdleTimeout)
        .expect("the settings list offers the HTTP idle timeout");
    assert_eq!(rows[index - 1], SettingsRow::Transport);
    assert_eq!(SettingsRow::HttpIdleTimeout.label(), "HTTP idle timeout");
    assert_eq!(
        SettingsRow::HttpIdleTimeout.description(),
        "Maximum idle gap while waiting for HTTP headers or body chunks. Disable for local models that pause longer than five minutes."
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::HttpIdleTimeout),
        "5 min"
    );
    assert_eq!(next_http_idle_timeout(300_000), 0);
    assert_eq!(next_http_idle_timeout(0), 30_000);
    assert_eq!(next_http_idle_timeout(30_000), 60_000);
    assert_eq!(next_http_idle_timeout(60_000), 120_000);
    assert_eq!(next_http_idle_timeout(1_000), 30_000);
}

#[test]
fn settings_http_idle_timeout_cycles_and_persists() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = test_app();
    for expected in [0_u64, 30_000, 60_000, 120_000, 300_000] {
        let timeout_ms = next_http_idle_timeout(app.http_idle_timeout_ms);
        run::set_http_idle_timeout(&mut app, &path, timeout_ms);
        assert_eq!(app.http_idle_timeout_ms, expected);
        assert_eq!(vanora_core::http_idle_timeout_ms(), expected);
        assert_eq!(
            vanora_core::http_idle_timeout_at(&path).unwrap(),
            Some(expected)
        );
        assert_eq!(
            settings_row_value(&app, SettingsRow::HttpIdleTimeout),
            vanora_core::format_http_idle_timeout(expected)
        );
    }
    assert_eq!(app.status, "HTTP idle timeout: 5 min");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains(r#""theme":"dark""#)
    );
}

#[test]
fn settings_http_idle_timeout_keeps_the_value_when_saving_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::create_dir(&path).unwrap();
    let mut app = test_app();
    run::set_http_idle_timeout(&mut app, &path, 0);
    assert_eq!(app.http_idle_timeout_ms, 300_000);
    assert_eq!(
        settings_row_value(&app, SettingsRow::HttpIdleTimeout),
        "5 min"
    );
    assert!(
        app.status
            .starts_with("HTTP idle timeout: could not save: "),
        "{}",
        app.status
    );
}

#[test]
fn settings_transport_row_matches_pi() {
    init_test_theme();
    let app = test_app();
    let rows = available_settings_rows(&app);
    let index = rows
        .iter()
        .position(|row| *row == SettingsRow::Transport)
        .expect("the settings list offers the transport row");
    assert_eq!(rows[index - 1], SettingsRow::FollowUpMode);
    assert_eq!(rows[index + 1], SettingsRow::HttpIdleTimeout);
    assert_eq!(SettingsRow::Transport.label(), "Transport");
    assert_eq!(
        SettingsRow::Transport.description(),
        "Preferred transport for providers that support multiple transports"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::Transport), "auto");
    assert_eq!(
        next_transport(PreferredTransport::Auto),
        PreferredTransport::Sse
    );
    assert_eq!(
        next_transport(PreferredTransport::Sse),
        PreferredTransport::Websocket
    );
    assert_eq!(
        next_transport(PreferredTransport::Websocket),
        PreferredTransport::WebsocketCached
    );
    assert_eq!(
        next_transport(PreferredTransport::WebsocketCached),
        PreferredTransport::Auto
    );
}

#[test]
fn settings_transport_cycles_persists_and_notifies_the_session() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = test_app();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    for expected in [
        PreferredTransport::Sse,
        PreferredTransport::Websocket,
        PreferredTransport::WebsocketCached,
        PreferredTransport::Auto,
    ] {
        assert_eq!(next_transport(app.preferred_transport), expected);
        run::set_preferred_transport(&mut app, &path, &setting_tx, expected, true);
        assert_eq!(app.preferred_transport, expected);
        assert_eq!(
            vanora_core::read_preferred_transport_at(&path).unwrap(),
            Some(expected)
        );
        assert_eq!(
            settings_row_value(&app, SettingsRow::Transport),
            expected.as_str()
        );
        match setting_rx.try_recv() {
            Ok(SessionSettingRequest::Transport(sent)) => assert_eq!(sent, expected),
            _ => panic!("expected a transport setting request for {expected:?}"),
        }
    }
    assert_eq!(app.status, "Transport: auto");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains(r#""theme":"dark""#)
    );
}

#[test]
fn settings_transport_keeps_the_value_when_saving_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::create_dir(&path).unwrap();
    let mut app = test_app();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    run::set_preferred_transport(
        &mut app,
        &path,
        &setting_tx,
        PreferredTransport::Websocket,
        true,
    );
    assert_eq!(app.preferred_transport, PreferredTransport::Auto);
    assert_eq!(settings_row_value(&app, SettingsRow::Transport), "auto");
    assert!(setting_rx.try_recv().is_err());
    assert!(
        app.status.starts_with("Transport: could not save: "),
        "{}",
        app.status
    );
}

#[test]
fn settings_transport_persists_without_applying_to_a_remote_session() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = test_app();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    run::set_preferred_transport(
        &mut app,
        &path,
        &setting_tx,
        PreferredTransport::WebsocketCached,
        false,
    );
    assert_eq!(app.preferred_transport, PreferredTransport::Auto);
    assert_eq!(settings_row_value(&app, SettingsRow::Transport), "auto");
    assert_eq!(
        vanora_core::read_preferred_transport_at(&path).unwrap(),
        Some(PreferredTransport::WebsocketCached)
    );
    assert!(setting_rx.try_recv().is_err());
    assert_eq!(
        app.status,
        "Transport: websocket-cached saved · remote session keeps its server transport"
    );
}

#[test]
fn settings_install_telemetry_row_matches_pi() {
    init_test_theme();
    let app = test_app();
    let rows = available_settings_rows(&app);
    let index = rows
        .iter()
        .position(|row| *row == SettingsRow::InstallTelemetry)
        .expect("the settings list offers install telemetry");
    assert_eq!(rows[index - 1], SettingsRow::QuietStartup);
    assert_eq!(rows[index + 1], SettingsRow::DoubleEscape);
    assert_eq!(SettingsRow::InstallTelemetry.label(), "Install telemetry");
    assert_eq!(
        SettingsRow::InstallTelemetry.description(),
        "Send an anonymous version/update ping after changelog-detected updates"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::InstallTelemetry),
        "true"
    );
}

#[test]
fn settings_install_telemetry_toggles_persists_and_notifies_the_session() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = test_app();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();

    run::set_install_telemetry(&mut app, &path, &setting_tx, false, true);
    assert!(!app.install_telemetry);
    assert_eq!(
        settings_row_value(&app, SettingsRow::InstallTelemetry),
        "false"
    );
    assert_eq!(
        vanora_core::read_install_telemetry_at(&path).unwrap(),
        Some(false)
    );
    match setting_rx.try_recv() {
        Ok(SessionSettingRequest::InstallTelemetry(sent)) => assert!(!sent),
        _ => panic!("expected an install telemetry setting request"),
    }
    assert_eq!(app.status, "Install telemetry: false");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains(r#""theme":"dark""#)
    );

    run::set_install_telemetry(&mut app, &path, &setting_tx, true, true);
    assert!(app.install_telemetry);
    assert_eq!(
        vanora_core::read_install_telemetry_at(&path).unwrap(),
        Some(true)
    );
    match setting_rx.try_recv() {
        Ok(SessionSettingRequest::InstallTelemetry(sent)) => assert!(sent),
        _ => panic!("expected an install telemetry setting request"),
    }
    assert_eq!(app.status, "Install telemetry: true");

    app.handle_worker_event(UiEvent::InstallTelemetryFinished { enabled: true });
    assert!(app.install_telemetry);
    assert_eq!(app.status, "Install telemetry: true");
}

#[test]
fn settings_install_telemetry_keeps_the_value_when_saving_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::create_dir(&path).unwrap();
    let mut app = test_app();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();

    run::set_install_telemetry(&mut app, &path, &setting_tx, false, true);

    assert!(app.install_telemetry);
    assert_eq!(
        settings_row_value(&app, SettingsRow::InstallTelemetry),
        "true"
    );
    assert!(setting_rx.try_recv().is_err());
    assert!(
        app.status
            .starts_with("Install telemetry: could not save: "),
        "{}",
        app.status
    );
}

#[test]
fn settings_install_telemetry_persists_without_applying_to_a_remote_session() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = test_app();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();

    run::set_install_telemetry(&mut app, &path, &setting_tx, false, false);

    assert!(app.install_telemetry);
    assert_eq!(
        settings_row_value(&app, SettingsRow::InstallTelemetry),
        "true"
    );
    assert_eq!(
        vanora_core::read_install_telemetry_at(&path).unwrap(),
        Some(false)
    );
    assert!(setting_rx.try_recv().is_err());
    assert_eq!(
        app.status,
        "Install telemetry: false saved · remote session keeps its server telemetry"
    );
}

fn model_thinking_test_app() -> App {
    let mut app = test_app();
    app.model_autocomplete_items = vec![prompt_model_autocomplete_item(
        "anthropic",
        "claude",
        Some("Claude"),
    )];
    app.current_model_value = Some("anthropic/claude".to_owned());
    app
}

fn open_model_thinking_from_settings(app: &mut App) {
    open_settings_picker(app);
    let row = available_settings_rows(app)
        .iter()
        .position(|row| *row == SettingsRow::ModelThinking)
        .expect("the settings list offers per-model thinking");
    app.settings_picker
        .as_mut()
        .expect("settings open")
        .selected = row;
    handle_key(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 80);
}

#[test]
fn settings_lists_the_model_thinking_row_and_its_override_count() {
    let mut app = test_app();
    let rows = available_settings_rows(&app);
    let row = rows
        .iter()
        .position(|row| *row == SettingsRow::ModelThinking)
        .expect("the settings list offers per-model thinking");
    assert_eq!(
        SettingsRow::ModelThinking.label(),
        "Default thinking level per model"
    );
    assert_eq!(rows[row - 1], SettingsRow::Mermaid);
    assert_eq!(rows[row + 1], SettingsRow::CodeIndent);
    assert_eq!(settings_row_value(&app, SettingsRow::ModelThinking), "none");

    app.model_thinking_levels.insert(
        "anthropic/claude".to_owned(),
        ThinkingSelection::Level(ThinkingLevel::High),
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::ModelThinking),
        "1 model"
    );
    app.model_thinking_levels
        .insert("openai/gpt".to_owned(), ThinkingSelection::Off);
    assert_eq!(
        settings_row_value(&app, SettingsRow::ModelThinking),
        "2 models"
    );
}

#[test]
fn settings_enter_opens_the_model_thinking_picker() {
    init_test_theme();
    let mut app = model_thinking_test_app();
    open_model_thinking_from_settings(&mut app);
    assert!(app.settings_picker.is_some());
    assert!(matches!(
        app.model_thinking_picker.as_ref().unwrap().stage,
        ModelThinkingStage::Models
    ));
}

#[test]
fn model_thinking_picker_writes_a_level_and_clears_the_override() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = model_thinking_test_app();
    open_settings_picker(&mut app);
    open_model_thinking_picker_at(&mut app, path.clone());
    assert!(app.settings_picker.is_some());
    assert!(matches!(
        app.model_thinking_picker.as_ref().unwrap().stage,
        ModelThinkingStage::Models
    ));

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert!(matches!(
        app.model_thinking_picker.as_ref().unwrap().stage,
        ModelThinkingStage::Levels { .. }
    ));
    for _ in 0..4 {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            80,
        );
    }
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );

    assert!(matches!(
        app.model_thinking_picker.as_ref().unwrap().stage,
        ModelThinkingStage::Models
    ));
    assert_eq!(
        vanora_core::read_model_thinking_levels_at(&path).unwrap(),
        BTreeMap::from([(
            "anthropic/claude".to_owned(),
            ThinkingSelection::Level(ThinkingLevel::High),
        )])
    );
    assert_eq!(
        app.model_thinking_levels.get("anthropic/claude"),
        Some(&ThinkingSelection::Level(ThinkingLevel::High))
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains(r#""theme":"dark""#)
    );

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
        80,
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );

    assert!(
        vanora_core::read_model_thinking_levels_at(&path)
            .unwrap()
            .is_empty()
    );
    assert!(app.model_thinking_levels.is_empty());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r#"{"theme":"dark"}"#
    );
    assert!(app.settings_picker.is_some());
}

#[test]
fn model_thinking_picker_escape_steps_back_through_models_to_settings() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = model_thinking_test_app();
    open_settings_picker(&mut app);
    open_model_thinking_picker_at(&mut app, path);

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert!(matches!(
        app.model_thinking_picker.as_ref().unwrap().stage,
        ModelThinkingStage::Levels { .. }
    ));

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(matches!(
        app.model_thinking_picker.as_ref().unwrap().stage,
        ModelThinkingStage::Models
    ));
    assert!(app.settings_picker.is_some());

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(app.model_thinking_picker.is_none());
    assert!(app.settings_picker.is_some());
}

#[test]
fn model_thinking_picker_shows_the_empty_model_state() {
    init_test_theme();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = test_app();
    open_model_thinking_picker_at(&mut app, path);
    assert!(
        app.model_thinking_picker
            .as_ref()
            .unwrap()
            .models
            .is_empty()
    );

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert!(matches!(
        app.model_thinking_picker.as_ref().unwrap().stage,
        ModelThinkingStage::Models
    ));
    assert_eq!(app.status, "No models available");

    let rendered = text::to_ansi(&widgets::overlays::transcript_overlay(&app, 80));
    assert!(rendered.contains("No models available"), "{rendered}");
    assert!(
        rendered.contains("Log in to a provider or configure an API key first"),
        "{rendered}"
    );
}

#[test]
fn model_thinking_picker_keeps_the_panel_when_saving_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::create_dir_all(&path).unwrap();
    let mut app = model_thinking_test_app();
    open_model_thinking_picker_at(&mut app, path);

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );

    assert!(matches!(
        app.model_thinking_picker.as_ref().unwrap().stage,
        ModelThinkingStage::Levels { .. }
    ));
    assert!(
        app.status.contains("Could not save thinking level"),
        "{}",
        app.status
    );
}

#[test]
fn fullscreen_exit_output_chooses_the_transcript_or_resume_hint() {
    use preferences::FullscreenExitOutput::{ResumeHint, Transcript};

    assert_eq!(
        fullscreen_exit_output_text(Transcript, Some("alpha\nbeta"), Some("session-1")),
        "alpha\nbeta"
    );
    assert_eq!(
        fullscreen_exit_output_text(ResumeHint, Some("ignored"), Some("session-1")),
        "To resume this session: vanora --resume session-1"
    );
    assert_eq!(
        fullscreen_exit_output_text(ResumeHint, None, None),
        "To resume a session: vanora --resume <session-id>"
    );
    assert_eq!(
        exit_resume_hint(Some("session-1")).as_deref(),
        Some("To resume this session: vanora --resume session-1")
    );
    assert_eq!(exit_resume_hint(None), None);
}

#[test]
fn fullscreen_exit_transcript_prints_the_tail_and_a_notice_when_it_clips() {
    init_test_theme();
    let mut app = test_app();
    app.transcript.push_str("header line\n\n");
    for line in 0..20 {
        app.transcript.push_str(&format!("history line {line}\n"));
    }
    let short = fullscreen_transcript_ansi(&app, 80);
    assert!(
        short
            .iter()
            .all(|row| !row.contains("earlier rows omitted")),
        "a transcript that fits prints no notice: {short:?}"
    );
    assert!(
        short
            .last()
            .is_some_and(|row| row.contains("history line 19"))
    );

    for line in 20..399 {
        app.transcript.push_str(&format!("history line {line}\n"));
    }
    // The last row carries no trailing newline, so no trailing blank row is trimmed and the
    // dump keeps exactly the last `FULLSCREEN_EXIT_MAX_ROWS` document rows.
    app.transcript.push_str("history line 399");
    let clipped = fullscreen_transcript_ansi(&app, 80);
    assert_eq!(
        clipped.len(),
        FULLSCREEN_EXIT_MAX_ROWS + 1,
        "the clipped transcript prints the notice plus the last rows"
    );
    assert!(
        clipped[0].starts_with('[') && clipped[0].contains("earlier rows omitted"),
        "the notice leads the dump: {:?}",
        clipped[0]
    );
    assert!(
        clipped[1..]
            .iter()
            .all(|row| !row.contains("history line 0 ")),
        "the dropped rows are the oldest ones"
    );
    assert!(
        clipped
            .last()
            .is_some_and(|row| row.contains("history line 399"))
    );
}

#[test]
fn project_trust_decision_lets_flags_and_non_tty_win() {
    use preferences::ProjectTrustMode::{Always, Ask, Never};

    assert_eq!(
        project_trust_decision(Ask, true, false, false),
        ProjectTrustDecision::Prompt
    );
    assert_eq!(
        project_trust_decision(Always, true, false, false),
        ProjectTrustDecision::Trust
    );
    assert_eq!(
        project_trust_decision(Never, true, false, false),
        ProjectTrustDecision::Skip
    );
    assert_eq!(
        project_trust_decision(Ask, false, false, false),
        ProjectTrustDecision::Skip
    );
    assert_eq!(
        project_trust_decision(Always, false, false, false),
        ProjectTrustDecision::Skip
    );
    assert_eq!(
        project_trust_decision(Never, true, true, false),
        ProjectTrustDecision::Trust
    );
    assert_eq!(
        project_trust_decision(Always, true, false, true),
        ProjectTrustDecision::Skip
    );
}

#[test]
fn session_tree_flattening_marks_active_path_and_folds_children() {
    let (mut tree, root, assistant, sibling) = sample_session_tree();
    let items = flatten_session_tree(&tree);
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].entry_id, Some(root));
    assert_eq!(items[1].entry_id, Some(assistant));
    assert_eq!(items[2].entry_id, Some(sibling));
    assert!(branch_item_text(&items[0]).contains("• user: hello"));
    assert!(branch_item_text(&items[1]).starts_with("├─ • assistant: done"));
    assert!(branch_item_text(&items[2]).starts_with("└─ user: follow-up"));

    tree.folded.insert(root);
    let folded = flatten_session_tree(&tree);
    assert_eq!(folded.len(), 1);
    assert_eq!(folded[0].entry_id, Some(root));
    assert!(branch_item_text(&folded[0]).contains("⊞ "));
}

#[test]
fn session_tree_connector_carries_the_fold_state() {
    let (mut tree, _root, assistant, _sibling) = sample_session_tree();
    let leaf = EntryId::new();
    tree.nodes
        .insert(leaf, tree_node(leaf, Some(assistant), "user: leaf"));
    tree.nodes.get_mut(&assistant).unwrap().children = vec![leaf];

    let items = flatten_session_tree(&tree);
    assert_eq!(
        branch_item_text(&items[0]),
        "• user: hello",
        "an unfolded root has no connector to carry a fold marker"
    );
    assert!(
        branch_item_text(&items[1]).starts_with("├⊟ • assistant: done"),
        "a foldable entry shows the unfolded glyph in its connector: {}",
        branch_item_text(&items[1])
    );
    assert!(
        branch_item_text(&items[2]).starts_with("│     user: leaf"),
        "the gutter keeps the branch alive and a single-child chain stays flat: {}",
        branch_item_text(&items[2])
    );

    tree.folded.insert(assistant);
    let items = flatten_session_tree(&tree);
    assert!(
        branch_item_text(&items[1]).starts_with("├⊞ • assistant: done"),
        "folding the entry swaps the glyph in its connector: {}",
        branch_item_text(&items[1])
    );
    assert_eq!(items.len(), 3, "a folded entry hides its children");
}

#[test]
fn finished_bash_block_paints_pis_box_and_status() {
    init_test_theme();
    let block = BashBlock {
        command: "printf hi".to_owned(),
        output: "hi\n".to_owned(),
        is_error: true,
        cancelled: false,
        exit_code: Some(1),
        full_output_path: None,
        exclude_from_context: false,
        truncated: false,
    };
    let rows = bash_block_rows(&block, 40, false, "ctrl+o");
    let text = strip_ansi(&crate::widgets::text::to_ansi(&rows));
    assert!(text.contains("$ printf hi"), "{text}");
    assert!(text.contains("hi"), "{text}");
    assert!(text.contains("(exit 1)"), "{text}");
    assert_eq!(
        text.matches(&"─".repeat(40)).count(),
        2,
        "the finished block keeps the box's top and bottom rules: {text}"
    );

    let cancelled = BashBlock {
        cancelled: true,
        is_error: false,
        exit_code: None,
        ..block
    };
    let text = strip_ansi(&crate::widgets::text::to_ansi(&bash_block_rows(
        &cancelled, 40, false, "ctrl+o",
    )));
    assert!(text.contains("(cancelled)"), "{text}");
    assert!(!text.contains("(exit"), "{text}");

    let long = BashBlock {
        output: (0..30).map(|index| format!("line {index}\n")).collect(),
        ..cancelled
    };
    let collapsed = strip_ansi(&crate::widgets::text::to_ansi(&bash_block_rows(
        &long, 40, false, "ctrl+o",
    )));
    assert!(
        collapsed.contains("... 10 more lines (ctrl+o to expand)"),
        "{collapsed}"
    );
    let expanded = strip_ansi(&crate::widgets::text::to_ansi(&bash_block_rows(
        &long, 40, true, "ctrl+o",
    )));
    assert!(expanded.contains("line 0"), "{expanded}");
    assert!(expanded.contains("(ctrl+o to collapse)"), "{expanded}");
    assert!(!expanded.contains("more lines"), "{expanded}");
}

#[test]
fn resumed_rpc_bash_message_replays_as_a_bash_block() {
    let command = "printf hi";
    let output = "hi\n";
    let text = format!("Ran `{command}`\n```\n{output}\n```");
    let user = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({
            "type": "user",
            "payload": text,
            "vanoraRpcBash": true,
            "vanoraBash": {
                "command": command,
                "output": output,
                "exitCode": 1,
                "cancelled": false,
                "truncated": false,
                "fullOutputPath": null,
                "excludeFromContext": false
            }
        }),
    };
    let snapshot = vanora_core::SessionSnapshot {
        id: vanora_core::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::SessionMetadata::empty(),
        active_leaf: Some(user.id),
        entries: vec![user],
    };
    let transcript = transcript_from_snapshot(&snapshot).unwrap();
    assert_eq!(transcript.bash_blocks.len(), 1);
    let block = transcript.bash_blocks.values().next().unwrap();
    assert_eq!(block.command, command);
    assert_eq!(block.output, output);
    assert_eq!(block.exit_code, Some(1));
    assert!(block.is_error);
    assert!(
        !transcript.text.contains("Ran `"),
        "the synthetic user text is replaced by the block marker"
    );
}

#[test]
fn legacy_rpc_bash_text_still_replays_as_a_bash_block() {
    let text = "Ran `echo hi`\n```\nhi\n\n[Full output: /tmp/out]\n```";
    let user = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({
            "type": "user",
            "payload": text,
            "vanoraRpcBash": true
        }),
    };
    let snapshot = vanora_core::SessionSnapshot {
        id: vanora_core::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::SessionMetadata::empty(),
        active_leaf: Some(user.id),
        entries: vec![user],
    };
    let transcript = transcript_from_snapshot(&snapshot).unwrap();
    let block = transcript.bash_blocks.values().next().unwrap();
    assert_eq!(block.command, "echo hi");
    assert_eq!(block.output, "hi");
    assert_eq!(block.full_output_path.as_deref(), Some("/tmp/out"));
}

#[test]
fn partial_tool_input_reads_the_fields_that_have_closed() {
    assert_eq!(
        partial_tool_input(r#"{"command":"ls -la""#),
        json!({"command": "ls -la"})
    );
    assert_eq!(
        partial_tool_input(r#"{"path":"src/lib.rs","offset":12"#),
        json!({"path": "src/lib.rs", "offset": 12.0})
    );
    assert!(
        partial_tool_input(r#"{"command":"ls"#)
            .get("command")
            .is_none(),
        "an unfinished string is not painted as if it were the command"
    );
    let complete = json!({"path": "a.rs", "limit": 5});
    assert_eq!(partial_tool_input(&complete.to_string()), complete);
}

#[test]
fn live_bash_streams_the_command_and_its_output() {
    init_test_theme();
    let mut app = test_app();
    app.handle_worker_event(UiEvent::BashStarted {
        command: "printf hi".to_owned(),
        exclude_from_context: false,
    });
    let text = strip_ansi(&crate::widgets::text::to_ansi(
        &widgets::overlays::transcript_document(&app, 60),
    ));
    assert!(text.contains("$ printf hi"), "{text}");
    assert!(text.contains("Running..."), "{text}");
    assert!(text.contains("esc to cancel"), "{text}");

    app.handle_worker_event(UiEvent::BashOutput {
        chunk: "hi\n".to_owned(),
    });
    let text = strip_ansi(&crate::widgets::text::to_ansi(
        &widgets::overlays::transcript_document(&app, 60),
    ));
    assert!(
        text.contains("hi"),
        "the streamed output is painted: {text}"
    );

    app.handle_worker_event(UiEvent::BashFinished {
        command: "printf hi".to_owned(),
        result: Some(vanora_core::BashExecutionResult {
            output: "hi\n".to_owned(),
            exit_code: Some(0),
            cancelled: false,
            truncated: false,
            full_output_path: None,
        }),
        error: None,
    });
    assert!(
        app.live_bash.is_none(),
        "the finished block leaves the live slot"
    );
    let text = strip_ansi(&crate::widgets::text::to_ansi(
        &widgets::overlays::transcript_document(&app, 60),
    ));
    assert!(!text.contains("Running..."), "{text}");
}

#[test]
fn session_tree_rows_use_pis_branch_indentation_and_gutters() {
    let root = EntryId::new();
    let branch_b = EntryId::new();
    let branch_b_leaf = EntryId::new();
    let branch_a = EntryId::new();
    let branch_a_child = EntryId::new();
    let branch_a_leaf = EntryId::new();
    let mut nodes = HashMap::new();
    nodes.insert(root, tree_node(root, None, "user: root"));
    nodes.insert(branch_b, tree_node(branch_b, Some(root), "user: branch B"));
    nodes.insert(
        branch_b_leaf,
        tree_node(branch_b_leaf, Some(branch_b), "assistant: branch B answer"),
    );
    nodes.insert(branch_a, tree_node(branch_a, Some(root), "user: branch A"));
    nodes.insert(
        branch_a_child,
        tree_node(branch_a_child, Some(branch_a), "assistant: branch A answer"),
    );
    nodes.insert(
        branch_a_leaf,
        tree_node(
            branch_a_leaf,
            Some(branch_a_child),
            "user: branch A follow-up",
        ),
    );
    nodes.get_mut(&root).unwrap().children = vec![branch_b, branch_a];
    nodes.get_mut(&branch_b).unwrap().children = vec![branch_b_leaf];
    nodes.get_mut(&branch_a).unwrap().children = vec![branch_a_child];
    nodes.get_mut(&branch_a_child).unwrap().children = vec![branch_a_leaf];
    let mut active_path = HashSet::new();
    for id in [root, branch_b, branch_b_leaf] {
        active_path.insert(id);
    }
    let tree = SessionTreeState {
        nodes,
        roots: vec![root],
        active_path,
        folded: HashSet::new(),
        leaf: Some(branch_b_leaf),
        filter: SessionTreeFilter::Default,
        search_query: LineEditor::default(),
        show_label_timestamps: false,
    };

    let rows = flatten_session_tree(&tree)
        .iter()
        .map(branch_item_text)
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        [
            "• user: root",
            "├⊟ • user: branch B",
            "│     • assistant: branch B answer",
            "└⊟ user: branch A",
            "      assistant: branch A answer",
            "      user: branch A follow-up",
        ],
        "pi keeps single-child chains flat and carries a gutter under the open branch"
    );
}

#[test]
fn session_tree_hides_tool_call_only_assistant_rows() {
    let (mut tree, root, assistant, _sibling) = sample_session_tree();
    let tool_only = EntryId::new();
    let mut node = tree_node(tool_only, Some(root), "assistant: (no content)");
    node.tool_call_only = true;
    tree.nodes.insert(tool_only, node);
    tree.nodes.get_mut(&root).unwrap().children.push(tool_only);
    tree.leaf = Some(assistant);

    let rows = flatten_session_tree(&tree);
    assert!(
        rows.iter().all(|item| item.entry_id != Some(tool_only)),
        "a tool-call-only assistant row is hidden in the default filter"
    );

    tree.filter = SessionTreeFilter::All;
    let rows = flatten_session_tree(&tree);
    assert!(
        rows.iter().all(|item| item.entry_id != Some(tool_only)),
        "pi hides it in every filter mode except when it is the current leaf"
    );

    tree.leaf = Some(tool_only);
    let rows = flatten_session_tree(&tree);
    assert!(
        rows.iter().any(|item| item.entry_id == Some(tool_only)),
        "the current leaf stays visible so the cursor has a row"
    );
}

#[test]
fn session_tree_fold_and_unfold_jump_between_branch_segments() {
    let root = EntryId::new();
    let branch_a = EntryId::new();
    let branch_a_child = EntryId::new();
    let branch_a_leaf = EntryId::new();
    let branch_b = EntryId::new();
    let branch_b_child = EntryId::new();
    let mut nodes = HashMap::new();
    nodes.insert(root, tree_node(root, None, "user: root"));
    nodes.insert(branch_a, tree_node(branch_a, Some(root), "user: branch A"));
    nodes.insert(
        branch_a_child,
        tree_node(branch_a_child, Some(branch_a), "assistant: branch A answer"),
    );
    nodes.insert(
        branch_a_leaf,
        tree_node(branch_a_leaf, Some(branch_a_child), "user: branch A leaf"),
    );
    nodes.insert(branch_b, tree_node(branch_b, Some(root), "user: branch B"));
    nodes.insert(
        branch_b_child,
        tree_node(branch_b_child, Some(branch_b), "assistant: branch B answer"),
    );
    nodes.get_mut(&root).unwrap().children = vec![branch_a, branch_b];
    nodes.get_mut(&branch_a).unwrap().children = vec![branch_a_child];
    nodes.get_mut(&branch_a_child).unwrap().children = vec![branch_a_leaf];
    nodes.get_mut(&branch_b).unwrap().children = vec![branch_b_child];
    let mut active_path = HashSet::new();
    for id in [root, branch_a, branch_a_child, branch_a_leaf] {
        active_path.insert(id);
    }
    let tree = SessionTreeState {
        nodes,
        roots: vec![root],
        active_path,
        folded: HashSet::new(),
        leaf: Some(branch_a_leaf),
        filter: SessionTreeFilter::Default,
        search_query: LineEditor::default(),
        show_label_timestamps: false,
    };
    let items = flatten_session_tree(&tree);
    let selected = |items: &[BranchPickerItem], id| {
        items
            .iter()
            .position(|item| item.entry_id == Some(id))
            .expect("row is visible")
    };
    let mut picker = BranchPicker {
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        selected: selected(&items, branch_a_leaf),
        last_selected: Some(branch_a_leaf),
        items,
        tree: Some(tree),
    };

    session_tree_fold_or_up(&mut picker);
    assert_eq!(picker.items[picker.selected].entry_id, Some(branch_a));
    session_tree_fold_or_up(&mut picker);
    assert_eq!(picker.items[picker.selected].entry_id, Some(branch_a));
    assert!(picker.tree.as_ref().unwrap().folded.contains(&branch_a));

    let down = picker.selected + 1;
    picker.selected = down;
    assert_eq!(picker.items[picker.selected].entry_id, Some(branch_b));

    session_tree_unfold_or_down(&mut picker);
    assert_eq!(picker.items[picker.selected].entry_id, Some(branch_b_child));

    picker.selected = selected(&picker.items, branch_a);
    session_tree_unfold_or_down(&mut picker);
    assert!(!picker.tree.as_ref().unwrap().folded.contains(&branch_a));
    session_tree_unfold_or_down(&mut picker);
    assert_eq!(picker.items[picker.selected].entry_id, Some(branch_a_leaf));
}

#[test]
fn session_tree_keeps_the_selection_through_an_empty_filter() {
    let (tree, _root, assistant, _sibling) = sample_session_tree();
    let items = flatten_session_tree(&tree);
    let selected = items
        .iter()
        .position(|item| item.entry_id == Some(assistant))
        .expect("the assistant row is visible");
    let mut picker = BranchPicker {
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        selected,
        last_selected: Some(assistant),
        items,
        tree: Some(tree),
    };

    picker.tree.as_mut().unwrap().filter = SessionTreeFilter::LabeledOnly;
    refresh_branch_picker_tree(&mut picker);
    assert!(picker.items.is_empty());
    assert_eq!(picker.last_selected, Some(assistant));

    picker.tree.as_mut().unwrap().filter = SessionTreeFilter::Default;
    refresh_branch_picker_tree(&mut picker);
    assert_eq!(picker.items[picker.selected].entry_id, Some(assistant));
}

#[test]
fn session_tree_fold_and_unfold_keep_selection_visible() {
    let (tree, root, assistant, sibling) = sample_session_tree();
    let mut picker = BranchPicker {
        last_selected: None,
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        items: flatten_session_tree(&tree),
        selected: 0,
        tree: Some(tree),
    };
    session_tree_fold_or_up(&mut picker);
    assert!(picker.tree.as_ref().unwrap().folded.contains(&root));
    assert_eq!(picker.items.len(), 1);
    assert_eq!(picker.items[picker.selected].entry_id, Some(root));

    session_tree_unfold_or_down(&mut picker);
    assert!(!picker.tree.as_ref().unwrap().folded.contains(&root));
    assert_eq!(picker.items.len(), 3);

    picker.selected = 1;
    session_tree_fold_or_up(&mut picker);
    assert_eq!(picker.items[picker.selected].entry_id, Some(root));

    picker.selected = 0;
    session_tree_unfold_or_down(&mut picker);
    assert_eq!(picker.items[picker.selected].entry_id, Some(assistant));
    assert_eq!(picker.items[2].entry_id, Some(sibling));
}

#[test]
fn tool_summary_paths_shorten_home_and_workspace_without_changing_input() {
    let base = std::env::temp_dir().join(format!("vanora-paths-{}", uuid::Uuid::new_v4()));
    let workspace = base.join("workspace");
    let home = base.join("home");
    let file = workspace.join("src/main.rs");
    let file_text = file.to_string_lossy().into_owned();
    let home_file = home.join("notes.txt");
    let home_file_text = home_file.to_string_lossy().into_owned();

    assert_eq!(
        shorten_display_path(&file_text, Some(&workspace), Some(&home)),
        "src/main.rs"
    );
    assert_eq!(
        shorten_display_path(&home_file_text, Some(&workspace), Some(&home)),
        "~/notes.txt"
    );
    assert_eq!(
        shorten_display_path("src/main.rs", Some(&workspace), Some(&home)),
        "src/main.rs"
    );
    assert_eq!(
        shorten_display_path(&workspace.to_string_lossy(), Some(&workspace), Some(&home)),
        "."
    );

    let read = tool_detail("read", json!({ "path": file_text, "limit": 10 }));
    assert_eq!(
        tool_call_summary(&read, Some(&workspace)),
        "read src/main.rs:1-10"
    );
    assert_eq!(
        read.input.get("path").and_then(Value::as_str),
        Some(file_text.as_str())
    );

    assert_eq!(
        shorten_paths_in_text(
            &format!("cat {} {}", file_text, home_file_text),
            Some(&workspace),
            Some(&home)
        ),
        format!("cat src/main.rs ~{}notes.txt", std::path::MAIN_SEPARATOR)
    );
    let bash = bash_detail(&format!("cat {}", file_text));
    assert_eq!(
        tool_call_summary(&bash, Some(&workspace)),
        "$ cat src/main.rs"
    );
    assert!(bash.input.get("command").and_then(Value::as_str).is_some());
}

/// The rendered rows of `app`'s transcript with its summary-card state, the styled rows, and the
/// click target of every row a summary card occupies.
fn render_summary_cards(app: &App) -> (Vec<String>, Vec<Line<'static>>, Vec<(EntryId, usize)>) {
    let tool_details_key = app.keymap.current().display_keys(keymap::TOOLS_EXPAND);
    let request = TranscriptRenderRequest {
        expanded: &app.expanded_tool_details,
        all_tool_details_expanded: app.all_tool_details_expanded,
        focused: None,
        width: 80,
        workspace_root: None,
        hide_thinking: !app.show_thinking_blocks,
        toggled_thinking: &app.toggled_thinking_runs,
        summary_cards_expanded: app.summary_cards_expanded,
        toggled_summary_cards: &app.toggled_summary_cards,
        tool_details_key: &tool_details_key,
    };
    app.transcript.with_rendered(&request, |rendered| {
        let lines = (0..rendered.line_count())
            .map(|index| rendered.line(index).clone())
            .collect::<Vec<_>>();
        let rows = lines.iter().map(line_text).collect::<Vec<_>>();
        (rows, lines, rendered.summary_card_hit_lines().to_vec())
    })
}

/// An assistant reply followed by a branch summary and a compaction checkpoint, in transcript
/// order, with the ids of the two summary entries.
fn summary_card_snapshot() -> (
    vanora_core::SessionSnapshot,
    vanora_core::EntryId,
    vanora_core::EntryId,
) {
    let user = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: None,
        created_at_ms: 0,
        kind: "message".to_owned(),
        data: json!({"type": "user", "payload": "earlier prompt"}),
    };
    let assistant = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: Some(user.id),
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({
            "type": "assistant",
            "payload": {"content": [{"type": "text", "text": "earlier reply"}]}
        }),
    };
    let branch_summary = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: Some(assistant.id),
        created_at_ms: 2,
        kind: BRANCH_SUMMARY_ENTRY_KIND.to_owned(),
        data: json!({
            "fromId": assistant.id.to_string(),
            "summary": "branch summary text",
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "total_tokens": 15
            }
        }),
    };
    let compaction = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: Some(branch_summary.id),
        created_at_ms: 3,
        kind: COMPACTION_ENTRY_KIND.to_owned(),
        data: json!({
            "summary": "checkpoint summary text",
            "firstKeptEntryId": user.id.to_string(),
            "tokensBefore": 12_345,
            "fromHook": false
        }),
    };
    let branch_id = branch_summary.id;
    let compaction_id = compaction.id;
    let snapshot = vanora_core::SessionSnapshot {
        id: vanora_core::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::SessionMetadata::empty(),
        active_leaf: Some(compaction_id),
        entries: vec![user, assistant, branch_summary, compaction],
    };
    (snapshot, branch_id, compaction_id)
}

#[test]
fn developer_turns_stay_out_of_the_transcript() {
    init_test_theme();
    let user = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({"type": "user_at", "payload": {"text": "start the migration", "timestamp": 1}}),
    };
    let continuation = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: Some(user.id),
        created_at_ms: 2,
        kind: "message".to_owned(),
        data: json!({
            "type": "developer",
            "payload": {
                "text": "Continue working toward the active goal",
                "timestamp": 2
            }
        }),
    };
    let snapshot = vanora_core::SessionSnapshot {
        id: vanora_core::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::SessionMetadata::empty(),
        active_leaf: Some(continuation.id),
        entries: vec![user, continuation],
    };

    let transcript = transcript_from_snapshot(&snapshot).unwrap();

    assert!(transcript.text.contains("start the migration"));
    assert!(
        !transcript
            .text
            .contains("Continue working toward the active goal")
    );
}

#[test]
fn compaction_entries_render_in_transcripts_and_session_trees() {
    init_test_theme();
    let (snapshot, _, _) = summary_card_snapshot();
    let transcript = transcript_from_snapshot(&snapshot).unwrap();
    assert!(transcript.text.contains("checkpoint summary text"));

    let mut app = test_app();
    app.transcript = transcript;
    let (rows, _, _) = render_summary_cards(&app);
    let text = rows.join("\n");
    assert!(text.contains("[compaction]"));
    assert!(text.contains("Compacted from 12345 tokens (ctrl+o to expand)"));
    assert!(
        !text.contains("checkpoint summary text"),
        "the card starts collapsed: {text}"
    );

    let (text, _) = session_tree_entry_text(
        COMPACTION_ENTRY_KIND,
        &json!({"summary": "checkpoint summary text", "tokensBefore": 12_345}),
        &HashMap::new(),
    );
    assert_eq!(text, "compaction: checkpoint summary text");
}

#[test]
fn branch_summary_and_compaction_render_as_ordered_summary_cards() {
    init_test_theme();
    let (snapshot, _, _) = summary_card_snapshot();
    let mut app = test_app();
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();
    app.toggle_all_tool_details();

    let (rows, _, _) = render_summary_cards(&app);
    let text = rows.join("\n");
    let reply = text.find("earlier reply").expect("assistant reply");
    let branch_title = text.find("[branch]").expect("branch card title");
    let branch_heading = text.find("Branch Summary").expect("branch card heading");
    let branch_body = text
        .find("branch summary text")
        .expect("branch summary body");
    let compaction_title = text.find("[compaction]").expect("compaction card title");
    let compaction_heading = text
        .find("Compacted from 12345 tokens")
        .expect("compaction card heading");
    let compaction_body = text
        .find("checkpoint summary text")
        .expect("compaction summary body");

    assert!(reply < branch_title, "branch card opens after the reply");
    assert!(branch_title < branch_heading);
    assert!(branch_heading < branch_body);
    assert!(branch_body < compaction_title);
    assert!(compaction_title < compaction_heading);
    assert!(compaction_heading < compaction_body);
    assert!(!text.contains('\u{2500}'), "no rule frames the cards");
    assert!(!text.contains("estimated context before compaction"));
    assert!(!text.contains("from root"));
    assert!(!text.contains("total_tokens"));
}

#[test]
fn empty_summary_cards_render_only_their_labels() {
    init_test_theme();
    let branch_summary = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: None,
        created_at_ms: 0,
        kind: BRANCH_SUMMARY_ENTRY_KIND.to_owned(),
        data: json!({"fromId": "root", "summary": "   "}),
    };
    let compaction = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: Some(branch_summary.id),
        created_at_ms: 1,
        kind: COMPACTION_ENTRY_KIND.to_owned(),
        data: json!({"summary": "", "tokensBefore": 0}),
    };
    let snapshot = vanora_core::SessionSnapshot {
        id: vanora_core::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::SessionMetadata::empty(),
        active_leaf: Some(compaction.id),
        entries: vec![branch_summary, compaction],
    };
    let mut app = test_app();
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();

    let (rows, _, _) = render_summary_cards(&app);
    let collapsed = rows.join("\n");
    assert!(collapsed.contains("[branch]"));
    assert!(collapsed.contains("Branch summary (ctrl+o to expand)"));
    assert!(collapsed.contains("[compaction]"));
    assert!(
        collapsed.contains("Compacted (ctrl+o to expand)"),
        "a compaction without a token count uses pi's fallback: {collapsed}"
    );
    assert!(!collapsed.contains("from root"));

    app.toggle_all_tool_details();
    let (rows, _, _) = render_summary_cards(&app);
    let expanded = rows.join("\n");
    assert!(expanded.contains("[branch]"));
    assert!(expanded.contains("Branch Summary"));
    assert!(expanded.contains("[compaction]"));
    assert!(expanded.contains("Compacted"));
    assert!(
        !expanded.contains("with no text summary"),
        "an empty card shows no invented fallback prose: {expanded}"
    );
}

#[test]
fn summary_cards_collapse_by_default_and_expand_per_card() {
    init_test_theme();
    let (snapshot, branch_id, compaction_id) = summary_card_snapshot();
    let mut app = test_app();
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();

    let (rows, _, _) = render_summary_cards(&app);
    let collapsed = rows.join("\n");
    assert!(collapsed.contains("[branch]"));
    assert!(collapsed.contains("Branch summary (ctrl+o to expand)"));
    assert!(collapsed.contains("[compaction]"));
    assert!(collapsed.contains("Compacted from 12345 tokens (ctrl+o to expand)"));
    assert!(!collapsed.contains("Branch Summary"));
    assert!(!collapsed.contains("branch summary text"));
    assert!(!collapsed.contains("checkpoint summary text"));

    app.toggle_summary_card(compaction_id);
    let (rows, _, _) = render_summary_cards(&app);
    let expanded = rows.join("\n");
    assert!(expanded.contains("[compaction]"));
    assert!(expanded.contains("Compacted from 12345 tokens"));
    assert!(expanded.contains("checkpoint summary text"));
    assert!(
        expanded.contains("Branch summary (ctrl+o to expand)"),
        "the other card stays collapsed: {expanded}"
    );
    assert!(!expanded.contains("branch summary text"));
    assert!(!app.toggled_summary_cards.contains(&branch_id));

    app.toggle_summary_card(compaction_id);
    let (rows, _, _) = render_summary_cards(&app);
    assert_eq!(
        rows.join("\n"),
        collapsed,
        "a second click on the card collapses it again"
    );
    assert!(app.toggled_summary_cards.is_empty());
}

#[test]
fn the_expand_key_opens_every_summary_card() {
    init_test_theme();
    let (snapshot, _, compaction_id) = summary_card_snapshot();
    let mut app = test_app();
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();

    app.toggle_all_tool_details();
    assert!(app.summary_cards_expanded);
    let (rows, _, _) = render_summary_cards(&app);
    let expanded = rows.join("\n");
    assert!(expanded.contains("checkpoint summary text"));
    assert!(expanded.contains("branch summary text"));

    app.toggle_summary_card(compaction_id);
    let (rows, _, _) = render_summary_cards(&app);
    let flipped = rows.join("\n");
    assert!(
        !flipped.contains("checkpoint summary text"),
        "a click flips one card against the open default: {flipped}"
    );
    assert!(flipped.contains("branch summary text"));

    app.toggle_summary_card(compaction_id);
    app.toggle_all_tool_details();
    assert!(!app.summary_cards_expanded);
    let (rows, _, _) = render_summary_cards(&app);
    let collapsed = rows.join("\n");
    assert!(collapsed.contains("Compacted from 12345 tokens (ctrl+o to expand)"));
    assert!(collapsed.contains("Branch summary (ctrl+o to expand)"));
}

#[test]
fn summary_card_rows_paint_the_custom_message_background() {
    init_test_theme();
    let (snapshot, _, _) = summary_card_snapshot();
    let mut app = test_app();
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();
    let background = theme::bg("customMessageBg").bg;

    let (_, lines, _) = render_summary_cards(&app);
    let label = lines
        .iter()
        .find(|line| line_text(line).contains("[compaction]"))
        .expect("the collapsed compaction label row");
    assert!(
        label.spans.iter().all(|span| span.style.bg == background),
        "the collapsed card paints the custom message background"
    );

    app.toggle_all_tool_details();
    let (_, lines, _) = render_summary_cards(&app);
    let body = lines
        .iter()
        .find(|line| line_text(line).contains("checkpoint summary text"))
        .expect("the open compaction body row");
    assert!(
        body.spans.iter().all(|span| span.style.bg == background),
        "the open card's markdown body keeps the custom message background"
    );
}

#[test]
fn every_row_of_a_summary_card_is_a_click_target() {
    init_test_theme();
    let (snapshot, branch_id, compaction_id) = summary_card_snapshot();
    let mut app = test_app();
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();

    let (rows, _, hits) = render_summary_cards(&app);
    let label_row = rows
        .iter()
        .position(|row| row.contains("[compaction]"))
        .expect("the compaction label row");
    let summary_row = rows
        .iter()
        .position(|row| row.contains("Compacted from 12345 tokens"))
        .expect("the compaction summary row");
    assert!(hits.contains(&(compaction_id, label_row)));
    assert!(hits.contains(&(compaction_id, summary_row)));
    assert_eq!(
        hits.iter()
            .filter(|(card, _)| *card == compaction_id)
            .count(),
        3,
        "a collapsed card's label, blank, and summary rows all toggle it"
    );
    assert!(hits.iter().any(|(card, _)| *card == branch_id));

    app.toggle_all_tool_details();
    let (rows, _, hits) = render_summary_cards(&app);
    let body_row = rows
        .iter()
        .position(|row| row.contains("checkpoint summary text"))
        .expect("the compaction body row");
    assert!(
        hits.contains(&(compaction_id, body_row)),
        "the open card's body rows toggle it too"
    );
}

#[test]
fn clicking_a_summary_card_toggles_that_card() {
    init_test_theme();
    let (snapshot, branch_id, compaction_id) = summary_card_snapshot();
    let mut app = test_app();
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();
    app.copy_on_select = true;
    app.transcript_selection = Some(TranscriptSelection {
        dragged: false,
        ..drag_selection((4, 1), (4, 1))
    });
    let rows = selection_rows(&[" [compaction]"], 1, 20);

    assert!(apply_transcript_release(&mut app, &rows, &[], &[], &[(compaction_id, 4)]).is_none());
    assert!(app.toggled_summary_cards.contains(&compaction_id));
    assert!(!app.toggled_summary_cards.contains(&branch_id));

    app.transcript_selection = Some(TranscriptSelection {
        dragged: false,
        ..drag_selection((4, 1), (4, 1))
    });
    assert!(apply_transcript_release(&mut app, &rows, &[], &[], &[(compaction_id, 4)]).is_none());
    assert!(
        app.toggled_summary_cards.is_empty(),
        "a second click collapses the card"
    );
}

#[test]
fn summary_card_hint_names_the_configured_expand_key_in_lowercase() {
    init_test_theme();
    let path = std::env::temp_dir().join(format!(
        "vanora-tui-summary-card-keymap-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, r#"{"app.tools.expand":"ctrl+n"}"#).unwrap();
    let (snapshot, _, _) = summary_card_snapshot();
    let mut app = test_app();
    app.keymap = keymap::KeymapCell::new(Some(path.clone()));
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();

    let (rows, _, _) = render_summary_cards(&app);
    let text = rows.join("\n");
    assert!(text.contains("Compacted from 12345 tokens (ctrl+n to expand)"));
    assert!(text.contains("Branch summary (ctrl+n to expand)"));
    let _ = std::fs::remove_file(path);
}

#[test]
fn submitted_skill_commands_render_as_collapsed_skill_cards() {
    init_test_theme();
    let mut app = test_app();
    run::append_submitted_prompt(&mut app.transcript, "/skill:review check the diff", "", 0);

    let (rows, _, hits) = render_summary_cards(&app);
    let collapsed = rows.join("\n");
    assert!(
        collapsed.contains("[skill] review (ctrl+o to expand)"),
        "the skill card starts collapsed: {collapsed}"
    );
    assert!(
        !collapsed.contains("check the diff"),
        "the arguments stay hidden until the card opens: {collapsed}"
    );
    assert!(
        !collapsed.contains("/skill:review"),
        "the submitted command is not repeated as a user message: {collapsed}"
    );
    let title_row = rows
        .iter()
        .position(|row| row.contains("[skill] review"))
        .expect("the skill card title row");
    let card_id = hits
        .iter()
        .find_map(|(card, row)| (*row == title_row).then_some(*card))
        .expect("a click on the title row opens the card");

    app.toggle_summary_card(card_id);
    let (rows, _, _) = render_summary_cards(&app);
    let expanded = rows.join("\n");
    assert!(expanded.contains("[skill]"));
    assert!(expanded.contains("review"));
    assert!(
        expanded.contains("check the diff"),
        "the open card shows the skill arguments: {expanded}"
    );

    app.toggle_summary_card(card_id);
    let (rows, _, _) = render_summary_cards(&app);
    assert_eq!(
        rows.join("\n"),
        collapsed,
        "a second click on the card collapses it again"
    );
}

#[test]
fn resumed_skill_blocks_render_as_skill_cards_without_their_xml_tags() {
    init_test_theme();
    let entry = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: None,
        created_at_ms: 0,
        kind: "message".to_owned(),
        data: json!({
            "type": "user",
            "payload": "<skill name=\"review\" location=\"/tmp/review/SKILL.md\">\nReferences are relative to /tmp/review.\n\nReview the diff carefully.\n</skill>\n\nfocus on tests"
        }),
    };
    let entry_id = entry.id;
    let snapshot = vanora_core::SessionSnapshot {
        id: vanora_core::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::SessionMetadata::empty(),
        active_leaf: Some(entry_id),
        entries: vec![entry],
    };
    let mut app = test_app();
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();

    let (rows, _, hits) = render_summary_cards(&app);
    let collapsed = rows.join("\n");
    assert!(
        collapsed.contains("[skill] review (ctrl+o to expand)"),
        "the resumed skill starts collapsed: {collapsed}"
    );
    assert!(
        !collapsed.contains("<skill") && !collapsed.contains("</skill>"),
        "the card drops the XML shell: {collapsed}"
    );
    assert!(
        !collapsed.contains("Review the diff carefully"),
        "the body stays hidden until the card opens: {collapsed}"
    );
    let title_row = rows
        .iter()
        .position(|row| row.contains("[skill] review"))
        .expect("the resumed skill card title row");
    assert!(
        hits.contains(&(entry_id, title_row)),
        "the resumed card keeps its entry as the click target: {hits:?}"
    );

    app.toggle_all_tool_details();
    let (rows, _, _) = render_summary_cards(&app);
    let expanded = rows.join("\n");
    assert!(expanded.contains("References are relative to /tmp/review."));
    assert!(expanded.contains("Review the diff carefully."));
    assert!(
        expanded.contains("focus on tests"),
        "the arguments after the closing tag stay in the card: {expanded}"
    );
    assert!(!expanded.contains("</skill>"));
}

#[test]
fn prompts_that_are_not_skill_invocations_stay_user_messages() {
    init_test_theme();
    let mut app = test_app();
    run::append_submitted_prompt(&mut app.transcript, "a plain prompt", "", 0);
    let (rows, _, _) = render_summary_cards(&app);
    let text = rows.join("\n");
    assert!(text.contains("a plain prompt"), "{text}");
    assert!(!text.contains("[skill]"), "{text}");

    let unterminated = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: None,
        created_at_ms: 0,
        kind: "message".to_owned(),
        data: json!({"type": "user", "payload": "<skill name=\"review\">\nunterminated"}),
    };
    let snapshot = vanora_core::SessionSnapshot {
        id: vanora_core::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::SessionMetadata::empty(),
        active_leaf: Some(unterminated.id),
        entries: vec![unterminated],
    };
    app.transcript = transcript_from_snapshot(&snapshot).unwrap();
    let (rows, _, _) = render_summary_cards(&app);
    let text = rows.join("\n");
    assert!(
        text.contains("unterminated"),
        "a skill block without its closing tag falls back to a user message: {text}"
    );
    assert!(!text.contains("[skill]"), "{text}");
}

#[test]
fn resumed_user_messages_fill_the_prompt_history_oldest_first() {
    let user = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({"type": "user", "payload": "first question"}),
    };
    let assistant = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: Some(user.id),
        created_at_ms: 2,
        kind: "message".to_owned(),
        data: json!({"type": "assistant", "payload": {"text": "answer"}}),
    };
    let user_at = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: Some(assistant.id),
        created_at_ms: 3,
        kind: "message".to_owned(),
        data: json!({"type": "user_at", "payload": {"text": "second question"}}),
    };
    let skill = vanora_core::SessionEntry {
        id: vanora_core::EntryId::new(),
        parent_id: Some(user_at.id),
        created_at_ms: 4,
        kind: "message".to_owned(),
        data: json!({"type": "user", "payload": "<skill name=\"demo\">body</skill>"}),
    };
    let snapshot = vanora_core::SessionSnapshot {
        id: vanora_core::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::SessionMetadata::empty(),
        active_leaf: Some(skill.id),
        entries: vec![user, assistant, user_at, skill],
    };

    assert_eq!(
        crate::session_transcript::user_prompts_from_snapshot(&snapshot).unwrap(),
        ["first question", "second question"],
        "only the messages the user typed seed the history, oldest first"
    );
}

#[test]
fn session_tree_entry_text_marks_roles_kinds_and_labels() {
    let tools = HashMap::from([(
        "call-1".to_owned(),
        TreeToolCall {
            name: "read".to_owned(),
            input: json!({"path": "src/lib.rs"}),
        },
    )]);
    let (text, label) = session_tree_entry_text(
        "message",
        &json!({"type": "user", "payload": "hello", "label": "first"}),
        &tools,
    );
    assert_eq!(text, "user: hello");
    assert_eq!(label.as_deref(), Some("first"));

    let (text, _) = session_tree_entry_text(
        "message",
        &json!({"type": "user_at", "payload": {"text": "resumed question"}}),
        &tools,
    );
    assert_eq!(text, "user: resumed question");

    let (text, _) = session_tree_entry_text(
        "message",
        &json!({"type": "assistant", "payload": {"replay": {"content": [
            {"type": "text", "text": "done"}
        ]}}}),
        &tools,
    );
    assert_eq!(text, "assistant: done");

    let (text, _) = session_tree_entry_text(
        "message",
        &json!({"type": "tool_result", "payload": {"id": "call-1", "content": "file"}}),
        &tools,
    );
    assert_eq!(text, "[read: src/lib.rs]");

    let (text, _) = session_tree_entry_text(
        "model_change",
        &json!({"modelId": "provider/model"}),
        &tools,
    );
    assert_eq!(text, "[model: provider/model]");
    let (text, _) = session_tree_entry_text("todo_state", &json!({}), &tools);
    assert_eq!(text, "[todos]");
}

#[test]
fn startup_resources_list_context_skills_prompts_and_themes() {
    init_test_theme();
    let base =
        std::env::temp_dir().join(format!("vanora-startup-resources-{}", uuid::Uuid::new_v4()));
    let workspace = base.join("project");
    let agent_user_dir = base.join("vanora/agents");
    std::fs::create_dir_all(workspace.join(".vanora/prompts")).unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/skills/review")).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "instructions\n").unwrap();
    std::fs::write(workspace.join("CLAUDE.md"), "instructions\n").unwrap();
    std::fs::write(
        workspace.join(".vanora/prompts/plan.md"),
        "---\ndescription: Plan work\n---\nPlan the change.\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".vanora/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Review a diff\n---\nReview.\n",
    )
    .unwrap();

    let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir, &[], &[]);
    let resources = startup_resources(&workspace, &templates, &catalog);
    let labels = resources
        .iter()
        .map(|(label, _)| label.as_str())
        .collect::<Vec<_>>();
    assert_eq!(labels, ["Context", "Skills", "Prompts", "Themes"]);
    assert_eq!(resources[0].1, ["AGENTS.md", "CLAUDE.md"]);
    assert_eq!(resources[1].1, ["review"]);
    assert_eq!(resources[2].1, ["plan"]);
    assert!(resources[3].1.iter().any(|name| name == "dark"));
    assert!(resources[3].1.iter().any(|name| name == "light"));

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn reload_rediscovers_prompt_templates_and_skills() {
    let base = std::env::temp_dir().join(format!("vanora-reload-{}", uuid::Uuid::new_v4()));
    let workspace = base.join("project");
    let agent_user_dir = base.join("vanora/agents");
    let prompts = base.join("vanora/prompts");
    let skills = base.join("vanora/skills");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::create_dir_all(&skills).unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/prompts")).unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/skills/review")).unwrap();
    std::fs::write(
        workspace.join(".vanora/prompts/plan.md"),
        "---\ndescription: Plan work\n---\nPlan the change.\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".vanora/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Review a diff\n---\nReview.\n",
    )
    .unwrap();

    let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir, &[], &[]);
    assert!(templates.commands().any(|command| command.name == "plan"));
    assert!(catalog.iter().any(|skill| skill.name == "review"));

    std::fs::write(
        workspace.join(".vanora/prompts/ship.md"),
        "---\ndescription: Ship work\n---\nShip it.\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/skills/ship")).unwrap();
    std::fs::write(
        workspace.join(".vanora/skills/ship/SKILL.md"),
        "---\nname: ship\ndescription: Ship a change\n---\nShip.\n",
    )
    .unwrap();
    let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir, &[], &[]);
    let items = prompt_resource_autocomplete_items(templates.commands(), catalog.iter(), true);
    assert!(items.iter().any(|item| item.value == "plan"));
    assert!(items.iter().any(|item| item.value == "ship"));
    assert!(items.iter().any(|item| item.value == "skill:review"));
    assert!(items.iter().any(|item| item.value == "skill:ship"));

    let without_skills =
        prompt_resource_autocomplete_items(templates.commands(), catalog.iter(), false);
    assert!(without_skills.iter().any(|item| item.value == "plan"));
    assert!(without_skills.iter().any(|item| item.value == "ship"));
    assert!(
        !without_skills
            .iter()
            .any(|item| item.value.starts_with("skill:")),
        "disable_skill_commands drops skill completions but keeps prompt templates"
    );

    std::fs::remove_dir_all(&base).unwrap();
}
#[test]
fn settings_resource_paths_are_discovered_with_project_precedence() {
    let base = std::env::temp_dir().join(format!("vanora-resource-paths-{}", uuid::Uuid::new_v4()));
    let workspace = base.join("project");
    let agent_user_dir = base.join("vanora/agents");
    let configured_prompts = base.join("configured/prompts");
    let configured_skills = base.join("configured/skills");
    std::fs::create_dir_all(workspace.join(".vanora/prompts")).unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/skills/project-skill")).unwrap();
    std::fs::create_dir_all(&configured_prompts).unwrap();
    std::fs::create_dir_all(&configured_skills).unwrap();
    std::fs::write(
        workspace.join(".vanora/prompts/ship.md"),
        "---\ndescription: Project ship\n---\nProject ship.",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".vanora/skills/project-skill/SKILL.md"),
        "---\nname: project-skill\ndescription: Project skill\n---\nProject.",
    )
    .unwrap();
    std::fs::write(configured_prompts.join("ship.md"), "Configured ship.").unwrap();
    std::fs::write(configured_prompts.join("review.md"), "Configured review.").unwrap();
    std::fs::write(
        configured_skills.join("configured.md"),
        "---\nname: configured\ndescription: Configured skill\n---\nConfigured.",
    )
    .unwrap();

    let (templates, catalog) = discover_prompt_resources(
        &workspace,
        &agent_user_dir,
        std::slice::from_ref(&configured_prompts),
        std::slice::from_ref(&configured_skills),
    );
    assert!(templates.commands().any(|command| command.name == "review"));
    assert!(catalog.iter().any(|skill| skill.name == "configured"));
    // Project resources win over the additional settings paths.
    assert_eq!(
        templates
            .commands()
            .find(|command| command.name == "ship")
            .unwrap()
            .description,
        "Project ship"
    );
    assert!(catalog.iter().any(|skill| skill.name == "project-skill"));

    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn tree_labels_and_timestamps_render_and_toggle() {
    let root = EntryId::new();
    let mut node = tree_node(root, None, "user: hello");
    node.label = Some("checkpoint".to_owned());
    node.label_timestamp = Some("2024-07-15T12:34:00.000Z".to_owned());
    let mut tree = SessionTreeState {
        nodes: HashMap::from([(root, node)]),
        roots: vec![root],
        active_path: HashSet::new(),
        folded: HashSet::new(),
        leaf: Some(root),
        filter: SessionTreeFilter::Default,
        search_query: LineEditor::default(),
        show_label_timestamps: false,
    };
    let items = flatten_session_tree(&tree);
    assert!(branch_item_text(&items[0]).contains("[checkpoint] "));
    assert!(!branch_item_text(&items[0]).contains("12:34"));

    let mut app = test_app();
    app.branch_picker = Some(BranchPicker {
        last_selected: None,
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        items,
        selected: 0,
        tree: Some(tree.clone()),
    });
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('T'), KeyModifiers::SHIFT),
            80
        ),
        Action::None
    ));
    let toggled = &app.branch_picker.as_ref().unwrap().items[0];
    assert!(branch_item_text(toggled).contains("[checkpoint] "));
    assert!(
        branch_item_text(toggled).contains("12:34"),
        "timestamp should render when enabled: {}",
        branch_item_text(toggled)
    );
    assert!(app.status.contains("label timestamps on"));

    tree.show_label_timestamps = false;
    let items = flatten_session_tree(&tree);
    assert!(!branch_item_text(&items[0]).contains("12:34"));
}

#[test]
fn tree_label_edit_key_opens_editor_and_dispatches_request() {
    let (tree, _root, assistant, _sibling) = sample_session_tree();
    let mut app = test_app();
    app.branch_picker = Some(BranchPicker {
        last_selected: None,
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        items: flatten_session_tree(&tree),
        selected: 1,
        tree: Some(tree),
    });
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT),
            80
        ),
        Action::None
    ));
    assert!(app.tree_label_edit.is_some());
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) {
        Action::SetTreeLabel {
            target,
            label: Some(label),
        } => {
            assert_eq!(target, assistant);
            assert_eq!(label, "c");
        }
        _ => panic!("label edit should dispatch a SetTreeLabel action"),
    }

    app.tree_label_edit = Some(TreeLabelEditor {
        target: assistant,
        text: "stale".to_owned(),
        cursor: 5,
    });
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        80,
    );
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::SetTreeLabel {
            target,
            label: None
        } if target == assistant
    ));
}

#[test]
fn remote_tree_labels_and_timestamps_are_parsed_from_get_tree_fields() {
    let target = EntryId::new().to_string();
    let tree = json!([{
        "entry": {
            "id": target,
            "parent_id": null,
            "kind": "message",
            "data": { "type": "user", "payload": "hello" }
        },
        "children": [],
        "label": "remote checkpoint",
        "labelTimestamp": "2024-07-15T12:34:00.000Z"
    }]);
    let mut state =
        session_tree_state_from_values(tree.as_array().unwrap(), Some(&target)).unwrap();
    let items = flatten_session_tree(&state);
    assert!(branch_item_text(&items[0]).contains("[remote checkpoint] "));
    assert!(!branch_item_text(&items[0]).contains("12:34"));
    state.show_label_timestamps = true;
    let items = flatten_session_tree(&state);
    assert!(
        branch_item_text(&items[0]).contains("12:34"),
        "{}",
        branch_item_text(&items[0])
    );
}

#[test]
fn tui_referenced_theme_tokens_are_a_subset_of_pi_tokens() {
    const TUI_THEME_TOKENS: &[&str] = &[
        "accent",
        "border",
        "borderMuted",
        "success",
        "error",
        "warning",
        "muted",
        "dim",
        "text",
        "thinkingText",
        "selectedBg",
        "userMessageBg",
        "userMessageText",
        "toolPendingBg",
        "toolSuccessBg",
        "toolErrorBg",
        "toolTitle",
        "toolOutput",
        "mdHeading",
        "mdLink",
        "mdLinkUrl",
        "mdCode",
        "mdCodeBlock",
        "mdCodeBlockBorder",
        "mdQuote",
        "mdQuoteBorder",
        "mdHr",
        "mdListBullet",
        "toolDiffAdded",
        "toolDiffRemoved",
        "toolDiffContext",
        "syntaxComment",
        "syntaxKeyword",
        "syntaxFunction",
        "syntaxVariable",
        "syntaxString",
        "syntaxNumber",
        "syntaxType",
        "syntaxOperator",
        "syntaxPunctuation",
        "thinkingOff",
        "thinkingMinimal",
        "thinkingLow",
        "thinkingMedium",
        "thinkingHigh",
        "thinkingXhigh",
        "thinkingMax",
    ];
    let pi_tokens = theme::color_tokens().collect::<HashSet<_>>();
    for token in TUI_THEME_TOKENS {
        assert!(
            pi_tokens.contains(token),
            "TUI theme token {token:?} is not in Pi's schema"
        );
    }
}

#[test]
fn tmux_hyperlink_probe_is_injectable_and_fails_closed() {
    assert!(tmux_termfeatures_list_hyperlinks("truecolor,hyperlinks"));
    assert!(tmux_termfeatures_list_hyperlinks(" hyperlinks , rgb"));
    assert!(!tmux_termfeatures_list_hyperlinks("truecolor"));
    assert!(!tmux_termfeatures_list_hyperlinks(""));

    assert!(hyperlink_capability(
        None,
        "xterm",
        "",
        "tmux-256color",
        true,
        || true
    ));
    assert!(!hyperlink_capability(
        None,
        "xterm",
        "",
        "tmux-256color",
        true,
        || false
    ));
    assert!(!hyperlink_capability(
        None,
        "screen",
        "",
        "screen-256color",
        false,
        || panic!("screen must not probe tmux")
    ));
    let probed = std::cell::Cell::new(false);
    let _ = hyperlink_capability(None, "xterm", "", "xterm", false, || {
        probed.set(true);
        false
    });
    assert!(!probed.get(), "non-tmux terminals must not probe tmux");
}

#[test]
fn prompt_up_moves_between_lines_of_a_multiline_draft() {
    let mut app = test_app();
    app.prompt_history.push_front("older".to_owned());
    app.prompt = "first\nsecond".to_owned();
    app.cursor = app.prompt.graphemes(true).count();

    handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
    assert_eq!(
        app.prompt, "first\nsecond",
        "a multi-line draft keeps its text when Up moves the cursor"
    );
    assert_eq!(app.cursor, "first".graphemes(true).count());
}

#[test]
fn prompt_input_copy_status_names_the_whole_prompt() {
    let mut app = test_app();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    handle_prompt_input_copy(&mut app, 1, &event_tx);
    assert!(app.status.contains("Prompt input is empty"));

    app.handle_worker_event(UiEvent::ClipboardCopyFinished {
        text: "prompt".to_owned(),
        truncated: false,
        system_error: None,
        source: ClipboardCopySource::PromptInput,
    });
    assert!(app.status.contains("whole prompt input"));
}

#[test]
fn transcript_selection_copy_status_names_the_selection() {
    let mut app = test_app();

    app.handle_worker_event(UiEvent::ClipboardCopyFinished {
        text: "one\ntwo".to_owned(),
        truncated: false,
        system_error: None,
        source: ClipboardCopySource::TranscriptSelection,
    });

    assert!(app.status.contains("transcript selection"));
}

#[test]
fn session_rename_shortcut_prefills_name_and_esc_cancels() {
    let mut app = test_app();
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            80
        ),
        Action::None
    ));
    assert_eq!(app.prompt, "/name ");
    assert!(app.rename_prefill);
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.prompt.is_empty());
    assert!(!app.rename_prefill);
    assert!(app.status.contains("cancelled"));
}

fn filtered_tree_fixture() -> (SessionTreeState, EntryId, EntryId, EntryId, EntryId) {
    let root = EntryId::new();
    let model = EntryId::new();
    let assistant = EntryId::new();
    let tool = EntryId::new();
    let mut nodes = HashMap::new();
    nodes.insert(root, tree_node(root, None, "user: hello"));
    nodes.insert(model, tree_node(model, Some(root), "[model: claude]"));
    nodes.insert(
        assistant,
        tree_node(assistant, Some(root), "assistant: done"),
    );
    nodes.insert(tool, tree_node(tool, Some(root), "tool_result read: file"));
    nodes.get_mut(&root).unwrap().children = vec![model, assistant, tool];
    nodes.get_mut(&assistant).unwrap().label = Some("answer".to_owned());
    let mut active_path = HashSet::new();
    active_path.insert(root);
    let tree = SessionTreeState {
        nodes,
        roots: vec![root],
        active_path,
        folded: HashSet::new(),
        leaf: Some(assistant),
        filter: SessionTreeFilter::Default,
        search_query: LineEditor::default(),
        show_label_timestamps: false,
    };
    (tree, root, model, assistant, tool)
}

#[test]
fn session_tree_filters_and_search_control_flattened_items() {
    let (mut tree, root, model, assistant, tool) = filtered_tree_fixture();
    let ids = |items: &[BranchPickerItem]| {
        items
            .iter()
            .filter_map(|item| item.entry_id)
            .collect::<Vec<_>>()
    };

    let default = flatten_session_tree(&tree);
    assert!(ids(&default).contains(&root));
    assert!(!ids(&default).contains(&model));
    assert!(ids(&default).contains(&assistant));
    assert!(ids(&default).contains(&tool));

    tree.filter = SessionTreeFilter::NoTools;
    let no_tools = flatten_session_tree(&tree);
    assert!(!ids(&no_tools).contains(&tool));
    assert!(ids(&no_tools).contains(&assistant));

    tree.filter = SessionTreeFilter::UserOnly;
    let user_only = flatten_session_tree(&tree);
    assert_eq!(ids(&user_only), vec![root]);

    tree.filter = SessionTreeFilter::LabeledOnly;
    let labeled = flatten_session_tree(&tree);
    assert_eq!(ids(&labeled), vec![assistant]);

    tree.filter = SessionTreeFilter::All;
    assert_eq!(
        flatten_session_tree(&tree).len(),
        4,
        "all should show bookkeeping entries"
    );

    tree.filter = SessionTreeFilter::Default;
    tree.search_query = LineEditor::at_end("done");
    let searched = flatten_session_tree(&tree);
    assert_eq!(ids(&searched), vec![assistant]);

    tree.search_query = LineEditor::at_end("user hello");
    let searched = flatten_session_tree(&tree);
    assert_eq!(ids(&searched), vec![root]);
}

#[test]
fn session_tree_filter_keys_and_typing_update_the_picker() {
    let (tree, _root, _model, assistant, tool) = filtered_tree_fixture();
    let item_ids = |picker: &BranchPicker| {
        picker
            .items
            .iter()
            .filter_map(|item| item.entry_id)
            .collect::<Vec<_>>()
    };
    let mut app = test_app();
    app.branch_picker = Some(BranchPicker {
        last_selected: None,
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        items: flatten_session_tree(&tree),
        selected: 0,
        tree: Some(tree),
    });
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    handle_key(&mut app, key(KeyCode::Char('t'), KeyModifiers::CONTROL), 80);
    let picker = app.branch_picker.as_ref().unwrap();
    assert_eq!(
        picker.tree.as_ref().unwrap().filter,
        SessionTreeFilter::NoTools
    );
    assert!(!item_ids(picker).contains(&tool));

    handle_key(&mut app, key(KeyCode::Char('u'), KeyModifiers::CONTROL), 80);
    assert_eq!(
        app.branch_picker
            .as_ref()
            .unwrap()
            .tree
            .as_ref()
            .unwrap()
            .filter,
        SessionTreeFilter::UserOnly
    );
    assert_eq!(
        item_ids(app.branch_picker.as_ref().unwrap()).len(),
        1,
        "user-only tree should expose just the user entry"
    );

    handle_key(&mut app, key(KeyCode::Char('d'), KeyModifiers::CONTROL), 80);
    for character in "done".chars() {
        handle_key(
            &mut app,
            key(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    let picker = app.branch_picker.as_ref().unwrap();
    assert_eq!(picker.tree.as_ref().unwrap().search_query, "done");
    assert_eq!(item_ids(picker), vec![assistant]);

    handle_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE), 80);
    let picker = app.branch_picker.as_ref().unwrap();
    assert!(picker.tree.as_ref().unwrap().search_query.is_empty());
    assert_eq!(
        picker.tree.as_ref().unwrap().filter,
        SessionTreeFilter::Default
    );
}

#[test]
fn pi_select_actions_route_picker_navigation_and_confirmation() {
    let path = std::env::temp_dir().join(format!(
        "vanora-tui-pi-select-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(
        &path,
        r#"{
                "tui.select.down": "f2",
                "tui.select.pageDown": "f3",
                "tui.select.confirm": "f4",
                "tui.select.cancel": "f5"
            }"#,
    )
    .unwrap();
    let mut app = test_app();
    app.keymap = keymap::KeymapCell::new(Some(path.clone()));
    app.model_picker = Some(app.model_picker_with(
        vec![
            prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
            prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
        ],
        LineEditor::default(),
        0,
    ));
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    handle_key(&mut app, key(KeyCode::F(2)), 80);
    assert_eq!(app.model_picker.as_ref().unwrap().selected, 1);
    handle_key(&mut app, key(KeyCode::Down), 80);
    assert_eq!(
        app.model_picker.as_ref().unwrap().selected,
        1,
        "the remapped-away Down key must not still move the selection"
    );
    handle_key(&mut app, key(KeyCode::F(3)), 80);
    assert_eq!(app.model_picker.as_ref().unwrap().selected, 1);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::F(4)), 80),
        Action::SelectModel(value) if value == "openai/gpt-5"
    ));

    app.model_picker = Some(app.model_picker_with(
        vec![prompt_model_autocomplete_item("openai", "gpt-5", None)],
        LineEditor::default(),
        0,
    ));
    handle_key(&mut app, key(KeyCode::F(5)), 80);
    assert!(app.model_picker.is_none());
    let _ = std::fs::remove_file(path);
}

#[test]
fn model_picker_tab_toggles_scope_when_scoped_models_exist() {
    init_test_theme();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let items = || {
        vec![
            prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
            prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
            prompt_model_autocomplete_item("google", "gemini", Some("Gemini")),
        ]
    };
    let scoped = || {
        vec![
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-5".to_owned(),
                thinking_level: None,
            },
            ScopedModel {
                provider: "anthropic".to_owned(),
                model_id: "claude".to_owned(),
                thinking_level: None,
            },
        ]
    };

    // Without a scoped list the picker stays on All and Tab has no effect.
    let mut app = test_app();
    app.model_autocomplete_items = items();
    open_model_picker(&mut app);
    assert_eq!(app.model_picker_scope, ModelScope::All);
    handle_key(&mut app, key(KeyCode::Tab), 80);
    assert_eq!(app.model_picker_scope, ModelScope::All);
    assert!(app.model_picker.is_some());

    // A non-empty scoped list opens on Scoped and Tab switches between both lists.
    let mut app = test_app();
    app.current_model_value = Some("anthropic/claude".to_owned());
    app.model_autocomplete_items = items();
    app.scoped_models = scoped();
    open_model_picker(&mut app);
    assert_eq!(app.model_picker_scope, ModelScope::Scoped);
    let selected = |app: &App| {
        let picker = app.model_picker.as_ref().expect("picker stays open");
        let filtered = filtered_model_picker_items(
            &picker.items,
            &picker.query,
            app.model_picker_scope,
            &app.scoped_models,
            app.current_model_value.as_deref(),
            app.default_model_value.as_deref(),
        );
        filtered[picker.selected].value.clone()
    };
    assert_eq!(selected(&app), "anthropic/claude");

    handle_key(&mut app, key(KeyCode::Tab), 80);
    assert_eq!(app.model_picker_scope, ModelScope::All);
    assert_eq!(selected(&app), "anthropic/claude");

    handle_key(&mut app, key(KeyCode::Tab), 80);
    assert_eq!(app.model_picker_scope, ModelScope::Scoped);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::SelectModel(value) if value == "anthropic/claude"
    ));
}

#[test]
fn model_info_rebuilds_the_open_picker_rows_for_the_current_model() {
    let mut app = test_app();
    app.model_autocomplete_items = vec![
        prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
        prompt_model_autocomplete_item("google", "gemini", Some("Gemini")),
    ];
    app.current_model_value = Some("openai/gpt-5".to_owned());
    app.model_picker = Some(app.model_picker_with(
        app.model_autocomplete_items.clone(),
        LineEditor::default(),
        1,
    ));
    let selected_value = |app: &App| {
        let picker = app.model_picker.as_ref().expect("the picker stays open");
        picker
            .filtered_item(picker.selected)
            .map(|item| item.value.clone())
    };
    assert_eq!(selected_value(&app).as_deref(), Some("anthropic/claude"));

    // A model change lands from an async event: the open picker rebuilds its rows at once, so
    // the new current model leads them without a keystroke.
    app.update_model_info(&json!({
        "provider": "google",
        "id": "gemini",
        "name": "Gemini"
    }));
    let picker = app.model_picker.as_ref().unwrap();
    assert_eq!(
        picker.filtered_item(0).map(|item| item.value.as_str()),
        Some("google/gemini"),
        "the new current model leads the empty-query rows"
    );
    assert_eq!(
        selected_value(&app).as_deref(),
        Some("anthropic/claude"),
        "the rebuilt rows keep the row the user is on"
    );
}

#[test]
fn model_picker_query_edits_at_the_cursor() {
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    let mut app = test_app();
    app.current_model_value = Some("openai/gpt-5".to_owned());
    app.model_picker = Some(app.model_picker_with(
        vec![
            prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
            prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
        ],
        LineEditor::at_end("gpt"),
        1,
    ));

    // Left moves the cursor back and the next character inserts in the middle; Delete removes
    // the grapheme after the cursor.
    for _ in 0..2 {
        handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);
    }
    handle_key(&mut app, key(KeyCode::Char('x'), KeyModifiers::NONE), 80);
    let picker = app.model_picker.as_ref().unwrap();
    assert_eq!(picker.query, "gxpt");
    assert_eq!(picker.query.cursor, 2);
    assert_eq!(picker.selected, 0, "a query edit resets the selection");

    handle_key(&mut app, key(KeyCode::Delete, KeyModifiers::NONE), 80);
    assert_eq!(app.model_picker.as_ref().unwrap().query, "gxt");

    // Home/End and the word moves edit the query without touching the selection.
    app.model_picker.as_mut().unwrap().selected = 1;
    handle_key(&mut app, key(KeyCode::Home, KeyModifiers::NONE), 80);
    let picker = app.model_picker.as_ref().unwrap();
    assert_eq!(picker.query.cursor, 0);
    assert_eq!(
        picker.selected, 1,
        "moving the query cursor keeps the selection"
    );
    handle_key(&mut app, key(KeyCode::Char('e'), KeyModifiers::CONTROL), 80);
    assert_eq!(app.model_picker.as_ref().unwrap().query.cursor, 3);
    assert_eq!(app.model_picker.as_ref().unwrap().selected, 1);

    app.model_picker.as_mut().unwrap().query = LineEditor::at_end("one two");
    handle_key(&mut app, key(KeyCode::Home, KeyModifiers::NONE), 80);
    handle_key(&mut app, key(KeyCode::Right, KeyModifiers::ALT), 80);
    assert_eq!(app.model_picker.as_ref().unwrap().query.cursor, 3);
    handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80);
    assert_eq!(app.model_picker.as_ref().unwrap().query, " two");
    handle_key(&mut app, key(KeyCode::Char('y'), KeyModifiers::CONTROL), 80);
    assert_eq!(
        app.model_picker.as_ref().unwrap().query,
        "one two",
        "Ctrl+Y yanks the killed word back at the cursor"
    );

    // A bracketed paste lands at the cursor instead of the end of the query.
    app.model_picker.as_mut().unwrap().query = LineEditor::at_end("ac");
    handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);
    assert!(!route_bracketed_paste(&mut app, "b\nc"));
    assert_eq!(app.model_picker.as_ref().unwrap().query, "ab cc");

    // The picker's own keys keep working with a query in the line.
    app.scoped_models = vec![ScopedModel {
        provider: "openai".to_owned(),
        model_id: "gpt-5".to_owned(),
        thinking_level: None,
    }];
    let scope = app.model_picker_scope;
    handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::NONE), 80);
    assert_eq!(app.model_picker_scope, scope.toggle());
    assert_eq!(app.model_picker.as_ref().unwrap().query, "ab cc");
    assert!(
        app.prompt.is_empty(),
        "the query never types into the prompt"
    );
}

#[test]
fn model_catalog_refresh_updates_items_and_keeps_picker_query_and_selection() {
    let mut app = test_app();
    app.current_model_value = Some("openai/gpt-5".to_owned());
    app.model_autocomplete_items = vec![
        prompt_model_autocomplete_item("openai", "gpt-4", Some("GPT-4")),
        prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
    ];
    app.model_picker = Some(app.model_picker_with(
        app.model_autocomplete_items.clone(),
        LineEditor::at_end("gpt"),
        1,
    ));
    let selected_before = app.selected_model_picker_value().unwrap();
    let request = app.begin_model_catalog_refresh().unwrap();
    assert_eq!(request.provider, "openai");
    assert_eq!(app.status, "Refreshing model catalogs…");

    app.handle_worker_event(UiEvent::ModelCatalogRefreshed {
        request_id: request.request_id,
        provider: request.provider,
        result: Ok(vec![
            prompt_model_autocomplete_item("openai", "gpt-6", Some("GPT-6")),
            prompt_model_autocomplete_item("openai", "gpt-4", Some("GPT-4")),
            prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        ]),
    });

    assert_eq!(app.status, "Model catalog refreshed");
    assert!(app.model_catalog_refresh.is_none());
    assert!(
        app.model_autocomplete_items
            .iter()
            .any(|item| item.value == "openai/gpt-6")
    );
    assert!(
        app.model_autocomplete_items
            .iter()
            .any(|item| item.value == "anthropic/claude")
    );
    let picker = app.model_picker.as_ref().unwrap();
    assert_eq!(picker.query, "gpt");
    assert_eq!(app.selected_model_picker_value().unwrap(), selected_before);
}

#[test]
fn model_picker_catalog_refresh_clamps_a_vanished_selection() {
    let mut app = test_app();
    app.current_model_value = Some("openai/gpt-5".to_owned());
    app.model_autocomplete_items = vec![
        prompt_model_autocomplete_item("openai", "gpt-3", Some("GPT-3")),
        prompt_model_autocomplete_item("openai", "gpt-4", Some("GPT-4")),
        prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        prompt_model_autocomplete_item("openai", "gpt-6", Some("GPT-6")),
    ];
    let mut picker = app.model_picker_with(
        app.model_autocomplete_items.clone(),
        LineEditor::at_end("gpt"),
        0,
    );
    let old_index = picker
        .filtered_position("openai/gpt-4")
        .expect("the selected model is in the old catalog");
    picker.selected = old_index;
    app.model_picker = Some(picker);

    let request = app.begin_model_catalog_refresh().unwrap();
    app.handle_worker_event(UiEvent::ModelCatalogRefreshed {
        request_id: request.request_id,
        provider: request.provider,
        result: Ok(vec![prompt_model_autocomplete_item(
            "openai",
            "gpt-7",
            Some("GPT-7"),
        )]),
    });

    let picker = app.model_picker.as_ref().expect("the picker stays open");
    assert!(
        picker.filtered_position("openai/gpt-4").is_none(),
        "the refreshed catalog dropped the selected model"
    );
    assert!(
        !picker.filtered.is_empty(),
        "the current model keeps the list non-empty"
    );
    assert_eq!(
        picker.selected,
        old_index.min(picker.filtered.len() - 1),
        "a vanished selection keeps its index clamped into the new list"
    );
    assert!(
        app.selected_model_picker_value().is_some(),
        "the clamped row still names a model"
    );
}

#[test]
fn model_catalog_refresh_failure_keeps_the_old_items() {
    let mut app = test_app();
    app.current_model_value = Some("openai/gpt-5".to_owned());
    app.model_autocomplete_items = vec![
        prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
    ];
    app.model_picker = Some(app.model_picker_with(
        app.model_autocomplete_items.clone(),
        LineEditor::default(),
        0,
    ));
    let old_items = app.model_autocomplete_items.clone();
    let request = app.begin_model_catalog_refresh().unwrap();
    app.apply_model_catalog_refresh(
        request.request_id,
        &request.provider,
        Err("network unavailable".to_owned()),
    );

    assert_eq!(app.model_autocomplete_items, old_items);
    assert_eq!(app.model_picker.as_ref().unwrap().items, old_items);
    assert_eq!(
        app.status,
        "Model catalog refresh failed: network unavailable"
    );
    assert!(app.model_catalog_refresh.is_none());
}

#[test]
fn model_catalog_refresh_deduplicates_and_discards_stale_provider_results() {
    let mut app = test_app();
    app.current_model_value = Some("openai/gpt-5".to_owned());
    app.model_autocomplete_items = vec![
        prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
    ];
    app.model_picker = Some(app.model_picker_with(
        app.model_autocomplete_items.clone(),
        LineEditor::default(),
        0,
    ));

    let first = app.begin_model_catalog_refresh().unwrap();
    assert!(app.begin_model_catalog_refresh().is_none());
    assert_eq!(
        app.model_catalog_refresh.as_ref().unwrap().request_id,
        first.request_id
    );

    app.current_model_value = Some("anthropic/claude".to_owned());
    let second = app.begin_model_catalog_refresh().unwrap();
    assert_ne!(first.request_id, second.request_id);
    assert_eq!(second.provider, "anthropic");

    let old_items = app.model_autocomplete_items.clone();
    app.apply_model_catalog_refresh(
        first.request_id,
        &first.provider,
        Ok(vec![prompt_model_autocomplete_item(
            "openai",
            "gpt-6",
            Some("GPT-6"),
        )]),
    );
    assert_eq!(app.model_autocomplete_items, old_items);
    assert_eq!(app.status, "Refreshing model catalogs…");

    app.apply_model_catalog_refresh(
        second.request_id,
        &second.provider,
        Ok(vec![prompt_model_autocomplete_item(
            "anthropic",
            "claude-2",
            Some("Claude 2"),
        )]),
    );
    assert!(
        app.model_autocomplete_items
            .iter()
            .any(|item| item.value == "anthropic/claude-2")
    );
}

#[test]
fn model_catalog_refresh_after_picker_close_does_not_update_items() {
    let mut app = test_app();
    app.current_model_value = Some("openai/gpt-5".to_owned());
    app.model_autocomplete_items = vec![prompt_model_autocomplete_item(
        "openai",
        "gpt-5",
        Some("GPT-5"),
    )];
    app.model_picker = Some(app.model_picker_with(
        app.model_autocomplete_items.clone(),
        LineEditor::default(),
        0,
    ));
    let request = app.begin_model_catalog_refresh().unwrap();
    let old_items = app.model_autocomplete_items.clone();
    app.model_picker = None;
    app.cancel_model_catalog_refresh();
    app.status = "Model selection cancelled".to_owned();

    app.apply_model_catalog_refresh(
        request.request_id,
        &request.provider,
        Ok(vec![prompt_model_autocomplete_item(
            "openai",
            "gpt-6",
            Some("GPT-6"),
        )]),
    );

    assert_eq!(app.model_autocomplete_items, old_items);
    assert_eq!(app.status, "Model selection cancelled");
    assert!(app.model_catalog_refresh.is_none());
}

#[test]
fn ctrl_s_without_a_model_match_keeps_the_picker_open() {
    let mut app = test_app();
    app.model_picker = Some(app.model_picker_with(Vec::new(), LineEditor::default(), 0));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            80
        ),
        Action::None
    ));
    assert!(app.model_picker.is_some());
    assert_eq!(app.status, "No matching models");
}

#[test]
fn context_reload_status_reports_changed_unchanged_and_failure() {
    let mut app = test_app();
    app.reload_status_pending = Some("Reloaded resources".to_owned());
    app.handle_worker_event(UiEvent::ContextReloadFinished {
        changed: true,
        error: None,
    });
    assert!(app.status.contains("Reloaded resources"));
    assert!(app.status.contains("context/instruction files reloaded"));

    app.reload_status_pending = Some("Reloaded resources".to_owned());
    app.handle_worker_event(UiEvent::ContextReloadFinished {
        changed: false,
        error: None,
    });
    assert!(app.status.contains("context/instruction files unchanged"));

    app.reload_status_pending = Some("Reloaded resources".to_owned());
    app.handle_worker_event(UiEvent::ContextReloadFinished {
        changed: false,
        error: Some("permission denied".to_owned()),
    });
    assert!(app.status.contains("were not reloaded"));
}

#[test]
fn session_picker_rename_dispatches_for_the_selected_session() {
    let mut app = test_app();
    let id = SessionId::new();
    app.session_picker = Some(SessionPicker::new(
        vec![session_item(id, "old", None)],
        None,
        None,
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            80
        ),
        Action::None
    ));
    assert!(app.session_picker.as_ref().unwrap().rename.is_some());
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) {
        Action::RenameSession { session_id, name } => {
            assert_eq!(session_id, id);
            assert_eq!(name, "oldx");
        }
        _ => panic!("session picker rename should dispatch RenameSession"),
    }
}

fn session_picker_with(
    items: Vec<SessionPickerItem>,
    current_dir: Option<PathBuf>,
) -> SessionPicker {
    SessionPicker::new(items, current_dir, None)
}

fn session_item(id: SessionId, name: &str, cwd: Option<&str>) -> SessionPickerItem {
    SessionPickerItem {
        id,
        name: name.to_owned(),
        display_name: None,
        entries: 1,
        cwd: cwd.map(PathBuf::from),
        last_message_at_ms: None,
        path: None,
        parent_session: None,
    }
}

fn threaded_item(id: SessionId, name: &str, parent: Option<SessionId>) -> SessionPickerItem {
    SessionPickerItem {
        parent_session: parent.map(|parent| parent.to_string()),
        ..session_item(id, name, None)
    }
}

#[test]
fn resume_lists_sessions_off_the_event_loop_and_opens_the_picker() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::project(directory.path());
    let mut created = Vec::new();
    for name in ["older", "newer"] {
        let metadata = vanora_core::SessionMetadata::new(json!({
            "provider": "openai",
            "api": "openai-responses",
            "model": "gpt-4o-mini",
            "cwd": directory.path(),
        }));
        let session = store.create(metadata).unwrap();
        store
            .append(
                session.id,
                "message",
                json!({"role": "user", "content": name}),
            )
            .unwrap();
        store.set_display_name(session.id, name).unwrap();
        created.push(session.id);
    }

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.prompt = "/resume".to_owned();
    app.cursor = app.prompt.graphemes(true).count();
    runtime.block_on(async {
        assert!(handle_tui_resume_command(
            &mut app,
            3,
            Some(&store),
            Some(directory.path().to_path_buf()),
            Some(created[0]),
            &event_tx,
            "/resume",
        ));
    });
    assert_eq!(app.status, "Loading sessions…");
    assert!(app.session_picker.is_none());
    assert_eq!(app.session_picker_request_id, 1);

    let (tab_id, event) = runtime
        .block_on(event_rx.recv())
        .expect("the listing is delivered");
    assert_eq!(tab_id, 3);
    app.handle_worker_event(event);

    let picker = app.session_picker.as_ref().expect("the picker opens");
    let summaries = store.list_sessions().unwrap();
    assert_eq!(picker.items.len(), summaries.len());
    for summary in &summaries {
        let item = picker
            .items
            .iter()
            .find(|item| item.id == summary.id)
            .expect("every listed session has a row");
        assert_eq!(item.display_name, summary.display_name);
        assert_eq!(item.name, summary.display_name.clone().unwrap());
        assert_eq!(item.entries, summary.entry_count);
        assert_eq!(item.cwd, summary.cwd.clone().map(PathBuf::from));
        assert_eq!(item.path, Some(store.session_path(summary.id)));
        assert_eq!(item.parent_session, summary.parent_session);
    }
    assert_eq!(picker.selected, 0);
    assert_eq!(picker.scope, SessionScope::All);
    assert_eq!(picker.sort, SessionSort::Threaded);
    assert_eq!(picker.current_dir, Some(directory.path().to_path_buf()));
    assert_eq!(picker.current_session, Some(created[0]));
    assert_eq!(app.status, "Resume session");
}

/// A tab the resume tests move between tabs; nothing sends on its channels.
fn test_tab(id: usize) -> Tab {
    let (prompt_tx, _) = mpsc::unbounded_channel();
    let (queue_tx, _) = mpsc::unbounded_channel();
    let (dequeue_tx, _) = mpsc::unbounded_channel();
    let (setting_tx, _) = mpsc::unbounded_channel();
    let (cancel_tx, _) = tokio::sync::watch::channel(CancelCommand::Idle);
    Tab {
        id,
        title: format!("Tab {id}"),
        app: test_app(),
        autocomplete_root: None,
        git_branch: None,
        session_reader: None,
        session_store: None,
        session_id: None,
        bash_control: BashControlHandle::default(),
        queue_control: None,
        remote_session_id: None,
        prompt_tx,
        queue_tx,
        dequeue_tx,
        setting_tx,
        remote_interaction_tx: None,
        cancel_tx,
        worker: None,
        interaction_worker: None,
    }
}

#[test]
fn a_loaded_resume_becomes_one_active_tab_with_the_next_id() {
    let mut tabs = vec![test_tab(3), test_tab(7)];
    tabs[1].app.status = RESUME_LOADING_STATUS.to_owned();
    let mut active_tab = 0;
    let mut next_tab_id = 8;

    place_resumed_tab(
        &mut tabs,
        &mut active_tab,
        &mut next_tab_id,
        7,
        Ok(test_tab(8)),
    );

    assert_eq!(tabs.len(), 3, "the resume adds exactly one tab");
    assert_eq!(tabs[2].id, 8, "the new tab takes the next tab id");
    assert_eq!(active_tab, 2, "the frame follows the resumed tab");
    assert_eq!(next_tab_id, 9);
    assert_eq!(
        tabs[1].app.status, "",
        "the requester's loading status ends with the load"
    );
}

#[test]
fn a_failed_resume_reports_on_the_requesting_tab_and_pushes_nothing() {
    let mut tabs = vec![test_tab(3), test_tab(7)];
    let mut active_tab = 0;
    let mut next_tab_id = 8;

    place_resumed_tab(
        &mut tabs,
        &mut active_tab,
        &mut next_tab_id,
        7,
        Err("session file is unreadable".to_owned()),
    );

    assert_eq!(tabs.len(), 2, "a failed load leaves the tab list alone");
    assert_eq!(tabs[0].app.status, "", "another tab keeps its status");
    assert_eq!(
        tabs[1].app.status, "Could not resume session: session file is unreadable",
        "the event names the tab by id, not by its position"
    );
    assert_eq!(active_tab, 0, "the frame stays on the tab that asked");
    assert_eq!(next_tab_id, 8, "a failed load does not use a tab id");
}

#[test]
fn session_listings_that_are_stale_or_after_the_picker_opens_are_ignored() {
    let mut app = test_app();
    app.session_picker_request_id = 7;
    app.status = "Loading sessions…".to_owned();
    app.handle_worker_event(UiEvent::SessionsLoaded {
        request_id: 6,
        current_dir: None,
        current_session: None,
        result: Ok(vec![session_item(SessionId::new(), "stale", None)]),
    });
    assert!(app.session_picker.is_none());
    assert_eq!(app.status, "Loading sessions…");

    let open = SessionId::new();
    app.session_picker = Some(session_picker_with(
        vec![session_item(open, "open", None)],
        None,
    ));
    app.handle_worker_event(UiEvent::SessionsLoaded {
        request_id: 7,
        current_dir: None,
        current_session: None,
        result: Err("late failure".to_owned()),
    });
    let picker = app.session_picker.as_ref().expect("the open picker stays");
    assert_eq!(picker.items.len(), 1);
    assert_eq!(picker.items[0].id, open);
    assert_eq!(app.status, "Loading sessions…");
}

#[test]
fn session_picker_query_filters_and_backspace_restores_the_list() {
    let alpha = SessionId::new();
    let beta = SessionId::new();
    let mut app = test_app();
    app.session_picker = Some(session_picker_with(
        vec![
            session_item(alpha, "alpha notes", None),
            session_item(beta, "beta notes", None),
        ],
        None,
    ));

    for character in "BETA".chars() {
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                80,
            ),
            Action::None
        ));
    }
    let picker = app.session_picker.as_ref().expect("the picker stays open");
    assert_eq!(picker.query, "BETA");
    assert_eq!(picker.selected, 0, "typing resets the selection");
    let filtered = filtered_session_picker_items(
        &picker.items,
        &picker.query,
        picker.scope,
        picker.current_dir.as_deref(),
        picker.sort,
        picker.named_only,
    );
    assert_eq!(
        filtered.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![beta],
        "the name matches case-insensitively"
    );

    for _ in 0..4 {
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                80,
            ),
            Action::None
        ));
    }
    let picker = app.session_picker.as_ref().expect("the picker stays open");
    assert_eq!(picker.query, "");
    assert_eq!(picker.selected, 0);
    assert_eq!(
        filtered_session_picker_items(
            &picker.items,
            &picker.query,
            picker.scope,
            picker.current_dir.as_deref(),
            picker.sort,
            picker.named_only,
        )
        .len(),
        2,
        "an empty query shows every session again"
    );

    for character in "beta".chars() {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) {
        Action::ResumeTab(id) => assert_eq!(id, beta),
        _ => panic!("Enter resumes the filtered session"),
    }
}

#[test]
fn session_picker_query_edits_at_the_cursor() {
    let alpha = SessionId::new();
    let beta = SessionId::new();
    let mut app = test_app();
    app.session_picker = Some(session_picker_with(
        vec![
            session_item(alpha, "alpha notes", None),
            session_item(beta, "beta notes", None),
        ],
        None,
    ));
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    app.session_picker.as_mut().unwrap().query = LineEditor::at_end("beta");
    app.session_picker.as_mut().unwrap().refilter();

    // Left and a character insert in the middle; Delete removes the grapheme after the cursor.
    for _ in 0..2 {
        handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);
    }
    handle_key(&mut app, key(KeyCode::Char('a'), KeyModifiers::NONE), 80);
    let picker = app.session_picker.as_ref().unwrap();
    assert_eq!(picker.query, "beata");
    assert_eq!(picker.query.cursor, 3);
    handle_key(&mut app, key(KeyCode::Delete, KeyModifiers::NONE), 80);
    assert_eq!(app.session_picker.as_ref().unwrap().query, "beaa");

    // Home/End and the word moves edit the query but leave the selected session alone.
    let mut picker = session_picker_with(Vec::new(), None);
    picker.selected = 1;
    picker.query = LineEditor::at_end("one two");
    picker.refilter();
    app.session_picker = Some(picker);
    handle_key(&mut app, key(KeyCode::Home, KeyModifiers::NONE), 80);
    assert_eq!(app.session_picker.as_ref().unwrap().query.cursor, 0);
    assert_eq!(app.session_picker.as_ref().unwrap().selected, 1);
    handle_key(&mut app, key(KeyCode::Right, KeyModifiers::ALT), 80);
    assert_eq!(app.session_picker.as_ref().unwrap().query.cursor, 3);
    handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80);
    assert_eq!(app.session_picker.as_ref().unwrap().query, " two");
    handle_key(&mut app, key(KeyCode::Char('y'), KeyModifiers::CONTROL), 80);
    assert_eq!(app.session_picker.as_ref().unwrap().query, "one two");
    handle_key(&mut app, key(KeyCode::Char('e'), KeyModifiers::CONTROL), 80);
    assert_eq!(
        app.session_picker.as_ref().unwrap().query.cursor,
        7,
        "Ctrl+E moves to the line end"
    );

    // A paste lands at the cursor, and the picker's own keys keep working.
    app.session_picker.as_mut().unwrap().query = LineEditor::at_end("ac");
    app.session_picker.as_mut().unwrap().refilter();
    handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);
    assert!(!route_bracketed_paste(&mut app, "b\nc"));
    assert_eq!(app.session_picker.as_ref().unwrap().query, "ab cc");

    handle_key(&mut app, key(KeyCode::Char('n'), KeyModifiers::CONTROL), 80);
    assert!(app.session_picker.as_ref().unwrap().named_only);
    assert_eq!(app.session_picker.as_ref().unwrap().query, "ab cc");
    handle_key(&mut app, key(KeyCode::Char('p'), KeyModifiers::CONTROL), 80);
    assert!(app.session_picker.as_ref().unwrap().show_path);
    assert_eq!(app.session_picker.as_ref().unwrap().query, "ab cc");
    let scope = app.session_picker.as_ref().unwrap().scope;
    handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::NONE), 80);
    assert_eq!(app.session_picker.as_ref().unwrap().scope, scope.toggle());
    assert_eq!(app.session_picker.as_ref().unwrap().query, "ab cc");
    assert!(
        app.prompt.is_empty(),
        "the query never types into the prompt"
    );
}

#[test]
fn session_picker_tab_scopes_to_the_current_directory() {
    let local = SessionId::new();
    let elsewhere = SessionId::new();
    let current = PathBuf::from("/work/project");
    let items = vec![
        session_item(local, "local", Some("/work/project")),
        session_item(elsewhere, "elsewhere", Some("/work/other")),
    ];
    assert_eq!(
        filtered_session_picker_items(
            &items,
            "",
            SessionScope::Current,
            None,
            SessionSort::Recent,
            false,
        )
        .len(),
        2,
        "Current without a working directory behaves like All"
    );

    let mut app = test_app();
    app.session_picker = Some(SessionPicker {
        selected: 1,
        ..session_picker_with(items, Some(current))
    });
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            80,
        ),
        Action::None
    ));
    let picker = app.session_picker.as_ref().expect("the picker stays open");
    assert_eq!(picker.scope, SessionScope::Current);
    assert_eq!(picker.selected, 0, "the scope change resets the selection");
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) {
        Action::ResumeTab(id) => assert_eq!(id, local),
        _ => panic!("Enter resumes the session in the current directory"),
    }
}

#[test]
fn session_picker_rename_uses_the_filtered_selection() {
    let alpha = SessionId::new();
    let beta = SessionId::new();
    let mut app = test_app();
    app.session_picker = Some(session_picker_with(
        vec![
            session_item(alpha, "alpha notes", None),
            session_item(beta, "beta notes", None),
        ],
        None,
    ));
    for character in "beta".chars() {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    let rename = app
        .session_picker
        .as_ref()
        .and_then(|picker| picker.rename.as_ref())
        .expect("Ctrl+R opens the rename editor");
    assert_eq!(rename.session_id, beta);
    assert_eq!(rename.name, "beta notes");
}

#[test]
fn session_picker_sort_toggle_cycles_threaded_recent_and_name() {
    assert_eq!(SessionSort::Threaded.label(), "Threaded");
    assert_eq!(SessionSort::Threaded.toggle(), SessionSort::Recent);
    assert_eq!(SessionSort::Recent.toggle(), SessionSort::Name);
    assert_eq!(SessionSort::Name.toggle(), SessionSort::Fuzzy);
    assert_eq!(SessionSort::Fuzzy.toggle(), SessionSort::Threaded);
    assert_eq!(SessionSort::Fuzzy.label(), "Fuzzy");
}

#[test]
fn session_picker_threaded_puts_each_parent_before_its_subtree() {
    let parent = SessionId::new();
    let child = SessionId::new();
    let sibling = SessionId::new();
    let grandchild = SessionId::new();
    let other_root = SessionId::new();
    let items = vec![
        threaded_item(child, "child", Some(parent)),
        threaded_item(other_root, "other root", None),
        threaded_item(sibling, "sibling", Some(parent)),
        threaded_item(grandchild, "grandchild", Some(child)),
        threaded_item(parent, "parent", None),
    ];
    let filtered = filtered_session_picker_indices(
        &items,
        "",
        SessionScope::All,
        None,
        SessionSort::Threaded,
        false,
    );
    assert_eq!(
        filtered
            .iter()
            .map(|index| items[*index].id)
            .collect::<Vec<_>>(),
        [other_root, parent, child, grandchild, sibling],
        "roots stay newest first and each parent opens its subtree depth first"
    );
}

#[test]
fn session_picker_threaded_emits_a_cycle_once() {
    let first = SessionId::new();
    let second = SessionId::new();
    let third = SessionId::new();
    let items = vec![
        threaded_item(first, "first", Some(third)),
        threaded_item(second, "second", Some(first)),
        threaded_item(third, "third", Some(second)),
    ];
    let filtered = filtered_session_picker_indices(
        &items,
        "",
        SessionScope::All,
        None,
        SessionSort::Threaded,
        false,
    );
    let mut seen = filtered.clone();
    seen.sort_unstable();
    assert_eq!(
        seen,
        [0, 1, 2],
        "a parent cycle lists every session exactly once"
    );
}

#[test]
fn session_picker_threaded_prefixes_indent_each_depth() {
    let parent = SessionId::new();
    let first_child = SessionId::new();
    let last_child = SessionId::new();
    let grandchild = SessionId::new();
    let items = vec![
        threaded_item(first_child, "first child", Some(parent)),
        threaded_item(grandchild, "grandchild", Some(first_child)),
        threaded_item(last_child, "last child", Some(parent)),
        threaded_item(parent, "parent", None),
    ];
    let filtered = filtered_session_picker_indices(
        &items,
        "",
        SessionScope::All,
        None,
        SessionSort::Threaded,
        false,
    );
    assert_eq!(filtered, [3, 0, 1, 2]);
    assert_eq!(
        session_picker_tree_prefixes(&items, &filtered, SessionSort::Threaded),
        ["", "   ├─ ", "   │  └─ ", "   └─ "],
        "roots stay flush and every depth adds its ancestor line and branch"
    );
    assert!(
        session_picker_tree_prefixes(&items, &filtered, SessionSort::Recent)
            .iter()
            .all(String::is_empty),
        "the other sorts stay flat"
    );
}

#[test]
fn session_picker_threaded_roots_a_child_whose_parent_the_filter_hides() {
    let parent = SessionId::new();
    let child = SessionId::new();
    let items = vec![
        threaded_item(parent, "parent", None),
        threaded_item(child, "child note", Some(parent)),
    ];
    let filtered = filtered_session_picker_indices(
        &items,
        "child",
        SessionScope::All,
        None,
        SessionSort::Threaded,
        false,
    );
    assert_eq!(filtered, [1], "the child is the only match");
    assert_eq!(
        session_picker_tree_prefixes(&items, &filtered, SessionSort::Threaded),
        [""],
        "a child whose parent the query hides starts a root"
    );
}

#[test]
fn session_picker_sorts_threaded_recent_or_name() {
    let zeta = SessionId::new();
    let alpha = SessionId::new();
    let beta = SessionId::new();
    let mut app = test_app();
    app.session_picker = Some(session_picker_with(
        vec![
            session_item(zeta, "zeta", None),
            session_item(alpha, "alpha", None),
            session_item(beta, "Beta", None),
        ],
        None,
    ));
    let picker = app.session_picker.as_ref().unwrap();
    assert_eq!(picker.sort, SessionSort::Threaded);
    assert_eq!(
        filtered_session_picker_items(
            &picker.items,
            &picker.query,
            picker.scope,
            picker.current_dir.as_deref(),
            picker.sort,
            picker.named_only,
        )
        .iter()
        .map(|item| item.id)
        .collect::<Vec<_>>(),
        [zeta, alpha, beta],
        "Threaded keeps the roots in store order"
    );

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    let picker = app.session_picker.as_ref().unwrap();
    assert_eq!(picker.sort, SessionSort::Recent);
    assert_eq!(app.status, "Sorting sessions by Recent");
    assert_eq!(picker.selected, 0, "the sort change resets the selection");
    assert_eq!(
        filtered_session_picker_items(
            &picker.items,
            &picker.query,
            picker.scope,
            picker.current_dir.as_deref(),
            picker.sort,
            picker.named_only,
        )
        .iter()
        .map(|item| item.id)
        .collect::<Vec<_>>(),
        [zeta, alpha, beta],
        "Recent keeps the store order"
    );

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    let picker = app.session_picker.as_ref().unwrap();
    assert_eq!(picker.sort, SessionSort::Name);
    assert_eq!(
        filtered_session_picker_items(
            &picker.items,
            &picker.query,
            picker.scope,
            picker.current_dir.as_deref(),
            picker.sort,
            picker.named_only,
        )
        .iter()
        .map(|item| item.id)
        .collect::<Vec<_>>(),
        [alpha, beta, zeta],
        "Name sorts case-insensitively"
    );
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) {
        Action::ResumeTab(id) => assert_eq!(id, alpha),
        _ => panic!("Enter resumes the first session in name order"),
    }
}

#[test]
fn session_picker_delete_requires_confirmation() {
    let alpha = SessionId::new();
    let beta = SessionId::new();
    let mut app = test_app();
    app.session_picker = Some(session_picker_with(
        vec![
            session_item(alpha, "alpha", None),
            session_item(beta, "beta", None),
        ],
        None,
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            80,
        ),
        Action::None
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    let picker = app.session_picker.as_ref().unwrap();
    assert_eq!(picker.pending_delete, Some(beta));
    assert_eq!(picker.query, "", "Ctrl+D is not typed into the query");

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            80,
        ),
        Action::None
    ));
    let picker = app.session_picker.as_ref().unwrap();
    assert_eq!(picker.pending_delete, Some(beta));
    assert_eq!(
        picker.query, "",
        "other keys do not edit the query while confirming"
    );

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80,
        ),
        Action::None
    ));
    assert_eq!(
        app.session_picker.as_ref().unwrap().pending_delete,
        None,
        "Esc cancels the deletion"
    );

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) {
        Action::DeleteSession(id) => assert_eq!(id, beta),
        _ => panic!("Enter confirms the pending deletion"),
    }
    let picker = app
        .session_picker
        .as_ref()
        .expect("the picker stays open for the delete result");
    assert_eq!(picker.pending_delete, None);
}

#[test]
fn session_picker_flags_follow_the_keymap_and_ctrl_backspace_deletes() {
    let alpha = SessionId::new();
    let beta = SessionId::new();
    let mut app = test_app();
    app.session_picker = Some(session_picker_with(
        vec![
            session_item(alpha, "alpha", None),
            session_item(beta, "beta", None),
        ],
        None,
    ));
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    for (code, check) in [
        (
            'p',
            (|picker: &SessionPicker| picker.show_path) as fn(&SessionPicker) -> bool,
        ),
        ('n', |picker: &SessionPicker| picker.named_only),
    ] {
        assert!(matches!(
            handle_key(
                &mut app,
                key(KeyCode::Char(code), KeyModifiers::CONTROL),
                80
            ),
            Action::None
        ));
        assert!(check(app.session_picker.as_ref().unwrap()), "{code}");
    }

    // The loop above left the named filter on; the delete checks use unnamed fixtures.
    app.session_picker.as_mut().unwrap().named_only = false;
    app.session_picker.as_mut().unwrap().refilter();

    // Ctrl+Backspace is the non-invasive delete: a query with text keeps it as a backspace.
    handle_key(&mut app, key(KeyCode::Char('a'), KeyModifiers::NONE), 80);
    assert_eq!(app.session_picker.as_ref().unwrap().query, "a");
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Backspace, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    let picker = app.session_picker.as_ref().unwrap();
    assert_eq!(picker.query, "");
    assert_eq!(picker.pending_delete, None);

    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Backspace, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert_eq!(
        app.session_picker.as_ref().unwrap().pending_delete,
        Some(alpha),
        "an empty query starts the delete confirmation"
    );
}

#[test]
fn session_picker_sort_follows_a_keymap_override() {
    let path = std::env::temp_dir().join(format!(
        "vanora-tui-session-keys-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, r#"{"app.session.toggleSort": "f3"}"#).unwrap();
    let mut app = test_app();
    app.keymap = keymap::KeymapCell::new(Some(path.clone()));
    app.session_picker = Some(session_picker_with(
        vec![session_item(SessionId::new(), "alpha", None)],
        None,
    ));

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    assert_eq!(
        app.session_picker.as_ref().unwrap().sort,
        SessionSort::Threaded,
        "the overridden default key no longer sorts"
    );

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert_eq!(
        app.session_picker.as_ref().unwrap().sort,
        SessionSort::Recent,
        "the bound key still cycles the sort"
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn session_picker_age_labels_use_the_elapsed_time() {
    let now = 1_700_000_000_000;
    assert_eq!(session_picker_age_label(Some(now), now), "now");
    assert_eq!(
        session_picker_age_label(Some(now - 59_000), now),
        "now",
        "under a minute reads now"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 60_000), now),
        "1m",
        "a minute is the first minute age"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 3_599_000), now),
        "59m",
        "under an hour counts minutes"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 3_600_000), now),
        "1h",
        "an hour is the first hour age"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 23 * 3_600_000), now),
        "23h",
        "under a day counts hours"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 24 * 3_600_000), now),
        "1d",
        "a day is the first day age"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 6 * 24 * 3_600_000), now),
        "6d",
        "under a week counts days"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 7 * 24 * 3_600_000), now),
        "1w",
        "a week is the first week age"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 29 * 24 * 3_600_000), now),
        "4w",
        "under a month counts weeks"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 30 * 24 * 3_600_000), now),
        "1mo",
        "a month is the first month age"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 364 * 24 * 3_600_000), now),
        "12mo",
        "under a year counts months"
    );
    assert_eq!(
        session_picker_age_label(Some(now - 365 * 24 * 3_600_000), now),
        "1y",
        "a year is the first year age"
    );
    assert_eq!(
        session_picker_age_label(Some(now + 60_000), now),
        "now",
        "a future timestamp never reports a negative age"
    );
    assert_eq!(
        session_picker_age_label(None, now),
        "-",
        "a session without a message has no age"
    );
}

#[test]
fn session_picker_stats_show_the_entries_and_the_age() {
    let now = 1_700_000_000_000;
    let mut item = session_item(SessionId::new(), "alpha", None);
    item.entries = 4;
    item.last_message_at_ms = Some(now - 120_000);
    assert_eq!(
        session_picker_item_stats(&item, now),
        "4 2m",
        "the stats column shows the entry count and the age"
    );
    item.last_message_at_ms = None;
    assert_eq!(
        session_picker_item_stats(&item, now),
        "4 -",
        "a session without a message keeps the entry count"
    );
}

#[test]
fn session_picker_labels_keep_the_name_free_of_state_markers() {
    let item = session_item(SessionId::new(), "alpha\u{1b}[31m red", None);
    assert_eq!(
        session_picker_item_label(&item),
        "alpha [31m red",
        "the label is the flattened name, without a current-session marker"
    );
}

#[test]
fn session_picker_ctrl_n_keeps_only_the_named_sessions() {
    let named = SessionId::new();
    let unnamed = SessionId::new();
    let mut named_item = session_item(named, "named session", None);
    named_item.display_name = Some("named session".to_owned());
    let mut app = test_app();
    app.session_picker = Some(session_picker_with(
        vec![named_item, session_item(unnamed, "first message", None)],
        None,
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    let picker = app.session_picker.as_ref().unwrap();
    assert!(picker.named_only);
    assert_eq!(app.status, "Showing 1 named session");
    assert_eq!(
        filtered_session_picker_items(
            &picker.items,
            &picker.query,
            picker.scope,
            picker.current_dir.as_deref(),
            picker.sort,
            picker.named_only,
        )
        .iter()
        .map(|item| item.id)
        .collect::<Vec<_>>(),
        [named],
        "the session without a display name is filtered out"
    );
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) {
        Action::ResumeTab(id) => assert_eq!(id, named),
        _ => panic!("Enter resumes the only named session"),
    }
}

#[test]
fn session_picker_ctrl_n_reports_when_no_session_is_named() {
    let mut app = test_app();
    app.session_picker = Some(session_picker_with(
        vec![session_item(SessionId::new(), "first message", None)],
        None,
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    let picker = app.session_picker.as_ref().unwrap();
    assert!(picker.named_only);
    assert_eq!(app.status, "No named sessions");
    assert!(
        filtered_session_picker_items(
            &picker.items,
            &picker.query,
            picker.scope,
            picker.current_dir.as_deref(),
            picker.sort,
            picker.named_only,
        )
        .is_empty(),
        "the named filter hides the unnamed session"
    );

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    assert!(!app.session_picker.as_ref().unwrap().named_only);
    assert_eq!(app.status, "Showing every session");
}

#[test]
fn session_picker_ctrl_p_toggles_the_path_column() {
    let mut app = test_app();
    app.session_picker = Some(session_picker_with(
        vec![session_item(SessionId::new(), "alpha", None)],
        None,
    ));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    let picker = app.session_picker.as_ref().unwrap();
    assert!(picker.show_path);
    assert_eq!(app.status, "Showing session paths");
    assert_eq!(picker.query, "", "Ctrl+P is not typed into the query");

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            80,
        ),
        Action::None
    ));
    assert!(!app.session_picker.as_ref().unwrap().show_path);
    assert_eq!(app.status, "Showing session ages");
}

#[test]
fn session_picker_toggles_only_apply_while_the_picker_is_open() {
    let mut app = test_app();
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            80,
        ),
        Action::CycleModel(ModelCycleDirection::Forward)
    ));
    assert!(
        app.session_picker.is_none(),
        "Ctrl+P keeps cycling models when no session picker is open"
    );
}

#[test]
fn remote_tree_command_requests_get_tree_through_the_session_task() {
    let mut app = test_app();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    assert!(handle_tui_tree_command(
        &mut app,
        1,
        None,
        None,
        true,
        &setting_tx,
        &event_tx,
        "/tree"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::LoadTree)
    ));
    assert!(app.status.contains("Loading remote session tree"));
}

/// A stored session with one user message, plus the read handle `/tree`, `/fork`, `/copy`
/// and `/export` use. Nothing here may run on the event loop.
fn stored_session_reader(directory: &Path) -> (SessionReadHandle, SessionId, SessionStore) {
    let store = SessionStore::project(directory);
    let metadata = vanora_core::SessionMetadata::new(json!({
        "provider": "openai",
        "api": "openai-responses",
        "model": "gpt-4o-mini",
        "cwd": directory,
    }));
    let created = store.create(metadata).unwrap();
    store
        .append(
            created.id,
            "message",
            json!({"type": "user", "payload": "first"}),
        )
        .unwrap();
    let config = vanora_core::RunConfig {
        provider: "openai".parse().unwrap(),
        api: Some(vanora_core::ProviderApi::OpenAiResponses),
        model: "gpt-4o-mini".into(),
        api_key: "test-key".into(),
        api_key_override: None,
        base_url_override: None,
        base_url: None,
        google_cloud_project: None,
        google_cloud_location: None,
        tool_dir: directory.to_path_buf(),
        no_context_files: true,
        system_prompt: None,
        append_system_prompt: Vec::new(),
        agent_user_dir: directory.join("user-agents"),
        agent_project_dir: directory.join("project-agents"),
        request_options: Default::default(),
        thinking_selection: ThinkingSelection::Unspecified,
        permission_mode: Default::default(),
        permission_preset: None,
        tool_execution_mode: Default::default(),
        mcp: Default::default(),
        scoped_models: Vec::new(),
        auto_resize_images: true,
    };
    let session = AgentSession::resume(config, store.clone(), created.id).unwrap();
    let reader = session.session_read_handle().expect("persistent session");
    (reader, created.id, store)
}

fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn local_tree_command_loads_the_session_off_the_event_loop() {
    let directory = tempfile::tempdir().unwrap();
    let (reader, session_id, _store) = stored_session_reader(directory.path());
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    let runtime = test_runtime();
    assert!(runtime.block_on(async {
        handle_tui_tree_command(
            &mut app,
            2,
            Some(&reader),
            Some(session_id),
            false,
            &setting_tx,
            &event_tx,
            "/tree",
        )
    }));
    assert_eq!(app.status, "Loading session tree…");
    assert!(
        app.branch_picker.is_none(),
        "the picker waits for the reply, so the loop never parses the file"
    );

    let (tab_id, event) = runtime
        .block_on(async { time::timeout(Duration::from_secs(5), event_rx.recv()).await })
        .expect("the session tree is delivered")
        .expect("the channel is open");
    assert_eq!(tab_id, 2);
    app.handle_worker_event(event);

    let picker = app.branch_picker.as_ref().expect("the picker opens");
    assert!(matches!(picker.kind, BranchPickerKind::Tree));
    assert_eq!(picker.session_id, session_id);
    assert!(picker.tree.is_some());
    assert!(!picker.items.is_empty());
    assert_eq!(app.status, "Session tree");
}

#[test]
fn a_failed_session_read_leaves_the_tree_closed() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::LocalTreeLoaded {
        session_id: SessionId::new(),
        snapshot: Err("Could not load session: gone".to_owned()),
    });
    assert_eq!(app.status, "Could not load session: gone");
    assert!(app.branch_picker.is_none());
}

#[test]
fn fork_targets_install_from_the_snapshot_the_reader_loaded() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::project(directory.path());
    let metadata = vanora_core::SessionMetadata::new(json!({
        "provider": "openai",
        "api": "openai-responses",
        "model": "gpt-4o-mini",
        "cwd": directory.path(),
    }));
    let created = store.create(metadata).unwrap();
    store
        .append(
            created.id,
            "message",
            json!({"type": "user", "payload": "first"}),
        )
        .unwrap();
    let snapshot = store.load(created.id).unwrap();

    let mut app = test_app();
    install_fork_targets(&mut app, created.id, Ok(snapshot));

    let picker = app.branch_picker.as_ref().expect("the fork picker opens");
    assert!(matches!(picker.kind, BranchPickerKind::Fork));
    assert_eq!(picker.items.len(), 1);
    assert!(matches!(
        &picker.items[0].row,
        BranchPickerRow::Fork(text) if text == "first"
    ));
    assert_eq!(app.status, "Fork session");
}

#[test]
fn export_writes_the_session_off_the_event_loop() {
    let directory = tempfile::tempdir().unwrap();
    let (reader, _session_id, _store) = stored_session_reader(directory.path());
    let target = directory.path().join("export.html");
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.prompt = format!("/export {}", target.display());
    let runtime = test_runtime();
    assert!(runtime.block_on(async {
        handle_tui_export_command(
            &mut app,
            3,
            Some(&reader),
            &event_tx,
            &format!("/export {}", target.display()),
        )
    }));
    assert_eq!(app.status, "Exporting session…");
    assert!(app.prompt.is_empty(), "the command leaves the editor");
    assert!(!target.exists(), "the write waits for the blocking pool");

    let (tab_id, event) = runtime
        .block_on(async { time::timeout(Duration::from_secs(5), event_rx.recv()).await })
        .expect("the export finishes")
        .expect("the channel is open");
    assert_eq!(tab_id, 3);
    app.handle_worker_event(event);

    assert!(target.exists());
    assert_eq!(
        app.status,
        format!("Exported session to {}", target.display())
    );
    assert!(
        app.transcript
            .text
            .contains(&format!("[session exported: {}]", target.display()))
    );
}

#[test]
fn copying_without_an_assistant_message_reports_it_after_the_read() {
    let directory = tempfile::tempdir().unwrap();
    let (reader, _session_id, _store) = stored_session_reader(directory.path());
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    let runtime = test_runtime();
    assert!(runtime.block_on(async {
        handle_tui_copy_command(&mut app, Some(&reader), "/copy", 4, &event_tx)
    }));
    assert_eq!(app.status, "Reading the last assistant message…");

    let (tab_id, event) = runtime
        .block_on(async { time::timeout(Duration::from_secs(5), event_rx.recv()).await })
        .expect("the read reports back")
        .expect("the channel is open");
    assert_eq!(tab_id, 4);
    app.handle_worker_event(event);

    assert_eq!(app.status, "No assistant message to copy");
}

#[test]
fn a_failed_last_message_read_reports_the_reason() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::AssistantCopyUnavailable {
        error: Some("no such file".to_owned()),
    });
    assert_eq!(app.status, "Could not read the last message: no such file");
}

#[test]
fn a_failed_export_reports_the_reason() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::ExportFinished {
        result: Err("disk full".to_owned()),
    });
    assert_eq!(app.status, "Could not export session: disk full");
}

#[test]
fn a_superseded_transcript_refresh_keeps_the_newer_history() {
    let mut app = test_app();
    app.transcript.push_str("current");
    let superseded = app.transcript_refresh_id;
    let current = app.begin_transcript_refresh();

    let mut stale = Transcript::default();
    stale.push_str("stale");
    app.handle_worker_event(UiEvent::TranscriptRefreshed {
        id: superseded,
        result: Ok(stale),
    });
    assert_eq!(app.transcript.text, "current");

    let mut fresh = Transcript::default();
    fresh.push_str("fresh");
    app.handle_worker_event(UiEvent::TranscriptRefreshed {
        id: current,
        result: Ok(fresh),
    });
    assert_eq!(app.transcript.text, "fresh");
}

#[test]
fn worker_events_are_applied_in_bounded_batches() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    for id in 0..crate::run::WORKER_EVENT_BATCH + 5 {
        assert!(
            event_tx
                .send((id, UiEvent::CommandRefreshFailed(format!("event {id}"))))
                .is_ok()
        );
    }
    let mut deferred = VecDeque::new();
    let mut applied = Vec::new();
    let more = crate::run::drain_worker_events(&mut deferred, &mut event_rx, |id, _| {
        applied.push(id);
    });
    assert_eq!(applied.len(), crate::run::WORKER_EVENT_BATCH);
    assert!(more, "the backlog is reported instead of sleeping on it");

    let more = crate::run::drain_worker_events(&mut deferred, &mut event_rx, |id, _| {
        applied.push(id);
    });
    assert_eq!(applied.len(), crate::run::WORKER_EVENT_BATCH + 5);
    assert!(!more);
    assert_eq!(
        applied,
        (0..crate::run::WORKER_EVENT_BATCH + 5).collect::<Vec<_>>()
    );
}

#[test]
fn deferred_worker_events_are_applied_before_new_ones() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    event_tx
        .send((2, UiEvent::CommandRefreshFailed("new".to_owned())))
        .unwrap();
    let mut deferred = VecDeque::from([(1, UiEvent::CommandRefreshFailed("deferred".to_owned()))]);
    let mut applied = Vec::new();
    crate::run::drain_worker_events(&mut deferred, &mut event_rx, |id, _| applied.push(id));
    assert_eq!(applied, vec![1, 2]);
}

#[test]
fn reload_refuses_active_runs_and_compaction() {
    let mut app = test_app();
    assert_eq!(reload_block_reason(&app), None);

    app.state = RunState::Running;
    assert_eq!(
        reload_block_reason(&app),
        Some("Reload is unavailable while a run is active")
    );

    app.state = RunState::Editing;
    app.manual_compaction_pending = true;
    assert_eq!(
        reload_block_reason(&app),
        Some("Reload is unavailable while compaction is active")
    );

    app.manual_compaction_pending = false;
    app.bash_running = true;
    assert_eq!(
        reload_block_reason(&app),
        Some("Reload is unavailable while a bash command is running")
    );
    app.bash_running = false;

    assert_eq!(reload_warning_summary(&[]), "");
    assert_eq!(
        reload_warning_summary(&["theme bad".to_owned(), "key bad".to_owned()]),
        " · 2 warning(s): theme bad; key bad"
    );
}

#[test]
fn pi_editor_actions_dispatch_through_keymap_overrides() {
    let path = std::env::temp_dir().join(format!(
        "vanora-tui-pi-actions-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(
        &path,
        r#"{
                "app.clear": "f2",
                "app.exit": "f3",
                "app.interrupt": "f7",
                "tui.input.submit": "f5",
                "tui.editor.deleteWordBackward": "f6",
                "tui.editor.undo": "f8",
                "tui.editor.redo": "f9"
            }"#,
    )
    .unwrap();
    let mut app = test_app();
    app.keymap = keymap::KeymapCell::new(Some(path.clone()));
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    app.prompt = "draft".to_owned();
    app.cursor = 5;
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::F(2), KeyModifiers::NONE), 80),
        Action::None
    ));
    assert!(app.prompt.is_empty());

    app.prompt = "alpha beta".to_owned();
    app.cursor = app.prompt.graphemes(true).count();
    handle_key(&mut app, key(KeyCode::F(6), KeyModifiers::NONE), 80);
    assert_eq!(app.prompt, "alpha ");

    handle_key(&mut app, key(KeyCode::Char('x'), KeyModifiers::NONE), 80);
    assert_eq!(app.prompt, "alpha x");
    handle_key(&mut app, key(KeyCode::F(8), KeyModifiers::NONE), 80);
    assert_eq!(app.prompt, "alpha ");
    handle_key(&mut app, key(KeyCode::F(9), KeyModifiers::NONE), 80);
    assert_eq!(app.prompt, "alpha x");

    app.prompt.clear();
    app.cursor = 0;
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::F(3), KeyModifiers::NONE), 80),
        Action::Quit
    ));

    app.state = RunState::Running;
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::F(7), KeyModifiers::NONE), 80),
        Action::Cancel
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE), 80),
        Action::None
    ));

    app.state = RunState::Editing;
    app.prompt = "hello".to_owned();
    app.cursor = 5;
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::F(5), KeyModifiers::NONE), 80),
        Action::Submit(prompt) if prompt == "hello"
    ));
    let _ = std::fs::remove_file(path);
}

// Frozen ANSI copies of the panel and preview producers, kept beside the line oracles that
// compare against them. The cleanup slice deletes them together with the string path.
fn legacy_render_image_preview(image: &Value) -> String {
    use std::fmt::Write as _;

    let Some(mime_type) = image
        .get("mimeType")
        .or_else(|| image.get("mime_type"))
        .and_then(Value::as_str)
    else {
        return "[Image preview unavailable: missing MIME type.]".to_owned();
    };
    let safe_mime_type = sanitize_single_line(mime_type);
    let Some(format) = tool_image_format(mime_type) else {
        return format!("[Image preview unavailable: unsupported {safe_mime_type} format.]\n");
    };
    let Some(encoded) = image.get("data").and_then(Value::as_str) else {
        return format!("[Image preview unavailable: invalid {safe_mime_type} data.]\n");
    };
    if encoded.len() > MAX_IMAGE_BASE64_BYTES {
        return format!("[Image preview skipped: {safe_mime_type} payload is too large.]\n");
    }
    let Ok(bytes) = STANDARD.decode(encoded) else {
        return format!("[Image preview unavailable: invalid {safe_mime_type} data.]\n");
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODED_BYTES);
    reader.limits(limits);
    let Ok(decoded) = reader.decode() else {
        return format!("[Image preview unavailable: could not decode {safe_mime_type}.]\n");
    };
    let (source_width, source_height) = decoded.dimensions();
    let thumbnail = decoded.thumbnail(TOOL_IMAGE_THUMBNAIL_WIDTH, TOOL_IMAGE_THUMBNAIL_HEIGHT);
    let mut preview =
        format!("Image preview · {safe_mime_type} · {source_width}×{source_height}\n");
    for y in (0..thumbnail.height()).step_by(2) {
        for x in 0..thumbnail.width() {
            let top = blend_preview_pixel(thumbnail.get_pixel(x, y).0);
            let bottom = (y + 1 < thumbnail.height())
                .then(|| blend_preview_pixel(thumbnail.get_pixel(x, y + 1).0));
            let _ = match bottom {
                Some(bottom) => write!(
                    preview,
                    "\x1b[38;2;{};{};{};48;2;{};{};{}m▀",
                    top[0], top[1], top[2], bottom[0], bottom[1], bottom[2]
                ),
                None => write!(preview, "\x1b[38;2;{};{};{};49m▀", top[0], top[1], top[2]),
            };
        }
        preview.push_str("\x1b[0m\n");
    }
    preview
}

fn legacy_render_durable_panel(panel: &DurablePanel) -> String {
    let mut text = String::new();
    if let Some(detail) = &panel.detail {
        text.push_str(&theme::foreground(
            "accent",
            "\n── Durable task detail ──\n",
        ));
        for (label, value) in durable_detail_fields(detail) {
            text.push_str(&format!("  {label}: {}\n", sanitize_terminal_text(&value)));
        }
        text.push_str(&theme::foreground("accent", "\n── Durable transcript ──\n"));
        if detail.entries.is_empty() {
            text.push_str(&theme::foreground(
                "muted",
                if detail.loading {
                    "  Loading transcript…\n"
                } else {
                    "  No transcript entries on this page.\n"
                },
            ));
        } else {
            for entry in &detail.entries {
                text.push_str(&format!("  {}\n", durable_entry_row(entry)));
            }
        }
        if detail.loading && !detail.entries.is_empty() {
            text.push_str(&theme::foreground("muted", "  Loading next page…\n"));
        } else if detail.next_after.is_some() {
            text.push_str(&theme::foreground(
                "muted",
                "  n load next transcript page\n",
            ));
        } else {
            text.push_str(&theme::foreground("muted", "  End of transcript\n"));
        }
        text.push_str(&theme::foreground(
            "muted",
            "  Read-only · no submit, abort, or signal actions\n",
        ));
        return text;
    }

    text.push_str(&theme::foreground("accent", "\n── Durable tasks ──\n"));
    if panel.tasks.is_empty() {
        text.push_str(&theme::foreground(
            "muted",
            if panel.loading {
                "  Loading Durable tasks…\n"
            } else {
                "  No Durable tasks.\n"
            },
        ));
    } else {
        const VISIBLE_TASKS: usize = 10;
        let start = panel
            .selected
            .saturating_sub(VISIBLE_TASKS / 2)
            .min(panel.tasks.len().saturating_sub(VISIBLE_TASKS));
        for (index, task) in panel
            .tasks
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_TASKS)
        {
            let marker = if index == panel.selected { "›" } else { " " };
            let line = format!("{marker} {}", durable_task_row(task));
            if index == panel.selected {
                text.push_str(&theme::foreground("text", &line));
            } else {
                text.push_str(&theme::foreground("muted", &line));
            }
            text.push('\n');
        }
        if panel.tasks.len() > VISIBLE_TASKS {
            text.push_str(&theme::foreground(
                "muted",
                &format!("  ({}/{})\n", panel.selected + 1, panel.tasks.len()),
            ));
        }
    }
    if panel.loading && !panel.tasks.is_empty() {
        text.push_str(&theme::foreground("muted", "  Refreshing…\n"));
    }
    text.push_str(&theme::foreground(
        "muted",
        "  Read-only · no submit, abort, or signal actions\n",
    ));
    text
}

fn legacy_render_goal_panel(app: &App) -> String {
    goal_panel_lines(app).join("\n")
}

fn legacy_render_todos_panel(app: &App) -> String {
    let items = app.todo_state.items();
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let mut lines = vec![format!(
        "{} {}  {completed}/{} completed",
        theme::foreground("dim", "•"),
        theme::foreground("text", "Plan"),
        items.len()
    )];
    if items.is_empty() {
        lines.push(format!(
            "  {} (no steps provided)",
            theme::foreground("dim", "└")
        ));
    } else {
        for (index, item) in items.iter().enumerate() {
            lines.push(plan_step_line(index == 0, item));
        }
    }
    lines.join("\n")
}

fn legacy_render_access_panel(panel: &AccessPanel) -> String {
    let mut text = format!(
        "── Server access and sharing ──\nSession: {}\n\n",
        sanitize_terminal_text(&panel.session_id)
    );
    match &panel.identity {
        RemoteAccess::Owner => {
            text.push_str("Identity: server owner\n\nActive sharing grants:\n");
            if panel.grants.is_empty() {
                text.push_str("  (none)\n");
            } else {
                for (index, grant) in panel.grants.iter().enumerate() {
                    let marker = if index == panel.selected { "›" } else { " " };
                    let expires_at = grant.expires_at_ms.map_or_else(
                        || "never".to_owned(),
                        |expires| format!("{expires} ms since Unix epoch"),
                    );
                    text.push_str(&format!(
                        "{marker} {} · grant {} · created {} ms · expires {expires_at}\n",
                        grant.permission,
                        sanitize_terminal_text(&grant.grant_id),
                        grant.created_at_ms
                    ));
                }
            }
            text.push_str("\nView grants can read this session. Full grants can send prompts and control it.\n");
        }
        RemoteAccess::Grant {
            grant_id,
            session_id,
            permission,
            expires_at_ms,
        } => {
            text.push_str("Identity: guest bearer grant\n");
            text.push_str(&format!("Permission: {permission}\n"));
            text.push_str(&format!(
                "Grant ID: {}\nSession: {}\n",
                sanitize_terminal_text(grant_id),
                sanitize_terminal_text(session_id)
            ));
            if let Some(expires_at_ms) = expires_at_ms {
                text.push_str(&format!(
                    "Expires at: {expires_at_ms} ms since Unix epoch\n"
                ));
            } else {
                text.push_str("Expires: never\n");
            }
            text.push_str("This token applies to this session only.\n");
        }
    }
    if let Some(created) = &panel.created_token {
        text.push_str(&format!(
                "\n── New {} bearer token · shown once ──\n{}\n\nCopy or record it now; the server cannot retrieve it later.\n",
                created.grant.permission,
                sanitize_terminal_text(&created.bearer_token)
            ));
    }
    if let Some(grant_id) = &panel.revoke_confirmation {
        text.push_str(&format!(
            "\nConfirm revocation of grant {}? Press y to revoke or n to cancel.\n",
            sanitize_terminal_text(grant_id)
        ));
    }
    text
}

/// The widths every panel oracle compares at.
const PANEL_WIDTHS: [usize; 3] = [40, 80, 120];

/// The rows a panel, preview or login body hands to the transcript: the body wrapped the way
/// `draw` wraps it before the overlay is appended.
fn panel_rows(lines: &[Line<'static>], width: usize) -> Vec<Line<'static>> {
    text::wrap_ansi(&text::to_ansi(lines), width)
}

fn durable_detail(
    entries: Vec<RemoteDurableEntry>,
    next_after: Option<i64>,
    loading: bool,
) -> DurableTaskDetail {
    DurableTaskDetail {
        task: durable_task(7),
        entries,
        next_after,
        loading,
    }
}

fn durable_panel_fixtures() -> Vec<(&'static str, DurablePanel)> {
    let list = |tasks: Vec<RemoteDurableTask>, selected: usize, loading: bool| DurablePanel {
        tasks,
        selected,
        loading,
        detail: None,
    };
    let detail =
        |entries: Vec<RemoteDurableEntry>, next_after: Option<i64>, loading: bool| DurablePanel {
            tasks: Vec::new(),
            selected: 0,
            loading: false,
            detail: Some(durable_detail(entries, next_after, loading)),
        };
    vec![
        ("loading list", list(Vec::new(), 0, true)),
        ("empty list", list(Vec::new(), 0, false)),
        (
            "task list",
            list((1..=3).map(durable_task).collect(), 1, false),
        ),
        (
            "paged list while refreshing",
            list((1..=14).map(durable_task).collect(), 12, true),
        ),
        (
            "detail loading its first page",
            detail(Vec::new(), None, true),
        ),
        (
            "detail with a next page",
            detail(vec![durable_entry(11), durable_entry(12)], Some(12), false),
        ),
        (
            "detail at the end of the transcript",
            detail(vec![durable_entry(11)], None, false),
        ),
        (
            "detail loading the next page",
            detail(vec![durable_entry(11), durable_entry(12)], Some(12), true),
        ),
    ]
}

fn access_panel_for(identity: RemoteAccess) -> AccessPanel {
    AccessPanel {
        identity,
        session_id: "session-1".to_owned(),
        grants: Vec::new(),
        selected: 0,
        created_token: None,
        revoke_confirmation: None,
        status: "access".to_owned(),
    }
}

fn session_grant(
    grant_id: &str,
    permission: RemoteGrantPermission,
    expires_at_ms: Option<u64>,
) -> RemoteSessionGrant {
    RemoteSessionGrant {
        grant_id: grant_id.to_owned(),
        session_id: "session-1".to_owned(),
        permission,
        created_at_ms: 1_700_000_000_000,
        revoked_at_ms: None,
        expires_at_ms,
    }
}

fn guest_access(expires_at_ms: Option<u64>) -> RemoteAccess {
    RemoteAccess::Grant {
        grant_id: "grant-1".to_owned(),
        session_id: "session-1".to_owned(),
        permission: RemoteGrantPermission::View,
        expires_at_ms,
    }
}

fn access_panel_fixtures() -> Vec<(&'static str, AccessPanel)> {
    let mut with_grants = access_panel_for(RemoteAccess::Owner);
    with_grants.grants = vec![
        session_grant("grant-1", RemoteGrantPermission::View, None),
        session_grant(
            "grant-2",
            RemoteGrantPermission::Full,
            Some(1_700_003_600_000),
        ),
    ];
    with_grants.selected = 1;

    let mut created = access_panel_for(RemoteAccess::Owner);
    created.grants = with_grants.grants.clone();
    created.created_token = Some(RemoteCreatedGrant {
        grant: session_grant(
            "grant-3",
            RemoteGrantPermission::View,
            Some(1_700_007_200_000),
        ),
        bearer_token: "vanora-grant-token-3".to_owned(),
    });

    let mut revoking = access_panel_for(guest_access(None));
    revoking.revoke_confirmation = Some("grant-1".to_owned());

    vec![
        (
            "owner without grants",
            access_panel_for(RemoteAccess::Owner),
        ),
        ("owner with grants", with_grants),
        ("owner with a new token", created),
        ("guest without expiry", access_panel_for(guest_access(None))),
        (
            "guest with expiry",
            access_panel_for(guest_access(Some(1_700_003_600_000))),
        ),
        ("guest revoking a grant", revoking),
    ]
}

fn goal_panel_fixtures() -> Vec<(&'static str, App)> {
    let mut paused = test_app_with_active_goal();
    paused
        .goal_state
        .execute(&json!({"action": "pause"}))
        .expect("pause the goal");
    let mut completed = test_app_with_active_goal();
    completed
        .goal_state
        .execute(&json!({
            "action": "complete",
            "summary": "Panels converted",
            "evidence": "cargo test -p vanora-tui passes",
        }))
        .expect("complete the goal");
    vec![
        ("without a goal", test_app()),
        ("active goal", test_app_with_active_goal()),
        ("paused goal", paused),
        ("completed goal", completed),
    ]
}

fn app_with_todos(count: usize) -> App {
    let statuses = ["pending", "in_progress", "completed", "blocked"];
    let mut app = test_app();
    for index in 0..count {
        app.todo_state
            .execute(&json!({"action": "add", "title": format!("plan step {index}")}))
            .expect("add a plan step");
        app.todo_state
            .execute(&json!({
                "action": "update",
                "id": index + 1,
                "status": statuses[index % statuses.len()],
            }))
            .expect("set the plan step status");
    }
    if count > 1 {
        app.todo_state
            .execute(&json!({"action": "update", "id": 2, "details": "needs a review"}))
            .expect("add plan step details");
    }
    app
}

fn todos_panel_fixtures() -> Vec<(&'static str, App)> {
    let mut scrolled = app_with_todos(12);
    scrolled.todos_scroll_from_bottom = 4;
    vec![
        ("no steps", test_app()),
        ("one step", app_with_todos(1)),
        ("many steps", app_with_todos(12)),
        ("many steps scrolled", scrolled),
    ]
}

fn preview_png_base64(width: u32, height: u32) -> String {
    use image::ImageEncoder;
    let mut buffer = image::RgbaImage::new(width, height);
    for (x, y, pixel) in buffer.enumerate_pixels_mut() {
        *pixel = image::Rgba([(x * 7) as u8, (y * 11) as u8, 128, 255]);
    }
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            buffer.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )
        .expect("encode test png");
    STANDARD.encode(bytes)
}

fn image_preview_fixtures() -> Vec<(&'static str, Value)> {
    vec![
        (
            "single pixel",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(1, 1)}),
        ),
        (
            "small thumbnail",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(6, 4)}),
        ),
        (
            "odd thumbnail height",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(12, 5)}),
        ),
        (
            "wide source",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(120, 9)}),
        ),
        (
            "tall source",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(12, 40)}),
        ),
        (
            "thumbnail sized source",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(36, 18)}),
        ),
        (
            "snake case mime type",
            json!({"type": "image", "mime_type": "image/png", "data": preview_png_base64(9, 7)}),
        ),
    ]
}

fn image_preview_notice_fixtures() -> Vec<(&'static str, Value)> {
    vec![
        (
            "missing mime type",
            json!({"type": "image", "data": "AAAA"}),
        ),
        (
            "unsupported format",
            json!({"type": "image", "mimeType": "image/tiff", "data": "AAAA"}),
        ),
        (
            "missing data",
            json!({"type": "image", "mimeType": "image/png"}),
        ),
        (
            "invalid base64",
            json!({"type": "image", "mimeType": "image/png", "data": "not base64!"}),
        ),
        (
            "undecodable png",
            json!({
                "type": "image",
                "mimeType": "image/png",
                "data": STANDARD.encode("not a png"),
            }),
        ),
    ]
}

#[test]
fn durable_panel_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, panel) in durable_panel_fixtures() {
        let legacy = legacy_render_durable_panel(&panel);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("durable {label} width {width}"),
                &panel_rows(&render_durable_panel(&panel), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 8 * PANEL_WIDTHS.len());
}

#[test]
fn access_panel_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, panel) in access_panel_fixtures() {
        let legacy = legacy_render_access_panel(&panel);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("access {label} width {width}"),
                &panel_rows(&render_access_panel(&panel), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 6 * PANEL_WIDTHS.len());
}

#[test]
fn goal_panel_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, app) in goal_panel_fixtures() {
        let legacy = legacy_render_goal_panel(&app);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("goal {label} width {width}"),
                &panel_rows(&render_goal_panel(&app), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 4 * PANEL_WIDTHS.len());
}

#[test]
fn todos_panel_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, app) in todos_panel_fixtures() {
        let legacy = legacy_render_todos_panel(&app);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("todos {label} width {width}"),
                &panel_rows(&render_todos_panel(&app), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 4 * PANEL_WIDTHS.len());
}

#[test]
fn image_preview_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, image) in image_preview_fixtures() {
        let legacy = legacy_render_image_preview(&image);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("preview {label} width {width}"),
                &panel_rows(&render_image_preview(&image), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 7 * PANEL_WIDTHS.len());
}

#[test]
fn image_preview_notices_paint_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, image) in image_preview_notice_fixtures() {
        let legacy = legacy_render_image_preview(&image);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("preview notice {label} width {width}"),
                &panel_rows(&render_image_preview(&image), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 5 * PANEL_WIDTHS.len());
}

#[test]
fn panel_bodies_join_the_overlay_like_the_ansi_concatenation() {
    init_test_theme();
    // The overlay opens on the separator blank row and continues with an accent header, the
    // shape every picker block has.
    let legacy_overlay = format!(
        "\n{}  low\n",
        theme::foreground("accent", "── Thinking level ──")
    );
    let overlay = text::from_ansi(&legacy_overlay);
    let detail = DurablePanel {
        tasks: Vec::new(),
        selected: 0,
        loading: false,
        detail: Some(durable_detail(
            vec![durable_entry(11), durable_entry(12)],
            Some(12),
            false,
        )),
    };
    let mut access = access_panel_for(RemoteAccess::Owner);
    access.grants = vec![session_grant("grant-1", RemoteGrantPermission::View, None)];
    access.created_token = Some(RemoteCreatedGrant {
        grant: session_grant("grant-2", RemoteGrantPermission::Full, None),
        bearer_token: "token-2".to_owned(),
    });
    let cases = [
        (
            "durable detail",
            legacy_render_durable_panel(&detail),
            render_durable_panel(&detail),
        ),
        (
            "access owner with a new token",
            legacy_render_access_panel(&access),
            render_access_panel(&access),
        ),
    ];
    let mut cases_run = 0;
    for (label, legacy_body, body) in cases {
        for width in PANEL_WIDTHS {
            let expected = wrap_text(&format!("{legacy_body}{legacy_overlay}"), width);
            let joined = format!("{}{}", text::to_ansi(&body), text::to_ansi(&overlay));
            widgets::equivalence::assert_same_rows(
                &format!("{label} with overlay width {width}"),
                &text::wrap_ansi(&joined, width),
                &expected,
                width as u16,
            );
            cases_run += 1;
        }
    }
    assert_eq!(cases_run, 2 * PANEL_WIDTHS.len());
}

/// Paints one transcript window the way the fullscreen body does: `output_pad` columns of
/// padding on each side, rows wrapped to the width between them.
fn draw_transcript_window(
    app: &App,
    body: &[Line<'static>],
    width: u16,
    height: u16,
    output_rows: usize,
    output_pad: usize,
) -> ratatui::buffer::Buffer {
    draw_transcript_window_with(
        app,
        body,
        width,
        height,
        output_rows,
        output_pad,
        false,
        ImageProtocol::Off,
    )
    .0
}

/// `draw_transcript_window` with a drag-selection flag and one image protocol, with the hit
/// rows the paint reported beside the buffer.
#[allow(clippy::too_many_arguments)] // Mirrors the paint inputs; test-only helper.
fn draw_transcript_window_with(
    app: &App,
    body: &[Line<'static>],
    width: u16,
    height: u16,
    output_rows: usize,
    output_pad: usize,
    selectable: bool,
    image_protocol: ImageProtocol,
) -> (ratatui::buffer::Buffer, TranscriptHitRows) {
    let lines = TranscriptLines::from_text(
        Vec::new(),
        text::wrap_lines(
            body,
            transcript_output_width(usize::from(width), output_pad, app.scrollbar_mode),
        ),
    );
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, height)).expect("test terminal");
    let mut frame = terminal.get_frame();
    let hits = draw_transcript_lines(
        &mut frame,
        app,
        &lines,
        None,
        TranscriptWindow {
            start_row: 0,
            rows: output_rows,
            left_pad: output_pad,
            image_protocol,
            selectable,
        },
    );
    (frame.buffer_mut().clone(), hits)
}

/// Paints a document whose opening rows are `opening` and whose body is `body`, in a window of
/// `rows` rows that starts on screen row 1 below a pinned row 0, with the hit rows it reported.
fn draw_document_opening(
    app: &App,
    opening: Vec<Line<'static>>,
    body: &[Line<'static>],
    width: u16,
    rows: usize,
) -> (ratatui::buffer::Buffer, TranscriptHitRows) {
    let lines = TranscriptLines::from_text(opening, text::wrap_lines(body, usize::from(width)));
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, 6)).expect("test terminal");
    let mut frame = terminal.get_frame();
    let hits = draw_transcript_lines(
        &mut frame,
        app,
        &lines,
        None,
        TranscriptWindow {
            start_row: 1,
            rows,
            left_pad: 0,
            image_protocol: ImageProtocol::Off,
            selectable: true,
        },
    );
    (frame.buffer_mut().clone(), hits)
}

#[test]
fn the_document_opening_scrolls_away_with_the_transcript() {
    init_test_theme();
    let width = 20u16;
    let opening = text::wrap_lines(
        &[
            text::line(vec![text::plain(" Vanora header")]),
            text::line(vec![text::plain(" Plan 0/0")]),
        ],
        usize::from(width),
    );
    // Four body rows under two opening rows: a window of four rows bottom-anchors on the body
    // and leaves the opening above the window, so scrolling up is what shows it.
    let body = text::wrap_lines(
        &[
            text::line(vec![text::plain(" row a")]),
            text::line(vec![text::plain(" row b")]),
            text::line(vec![text::plain(" row c")]),
            text::line(vec![text::plain(" row d")]),
        ],
        usize::from(width),
    );
    let mut app = test_app();
    let (bottom, hits) = draw_document_opening(&app, opening.clone(), &body, width, 4);

    assert_eq!(row_symbols(&bottom, 1), format!("{:<20}", " row a"));
    assert_eq!(row_symbols(&bottom, 4), format!("{:<20}", " row d"));
    assert_eq!(
        hits.transcript.first_row, 1,
        "the document starts under the pinned row"
    );

    app.scroll_from_bottom = 2;
    let (scrolled, _) = draw_document_opening(&app, opening, &body, width, 4);

    assert_eq!(
        row_symbols(&scrolled, 1),
        format!("{:<20}", " Vanora header"),
        "the opening rows count as document rows, so scrolling up brings them back"
    );
    assert_eq!(row_symbols(&scrolled, 2), format!("{:<20}", " Plan 0/0"));
    assert_eq!(row_symbols(&scrolled, 3), format!("{:<20}", " row a"));
}

fn mouse_event(kind: MouseEventKind, row: u16, column: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn left_drag(row: u16, column: u16) -> MouseEvent {
    mouse_event(MouseEventKind::Drag(MouseButton::Left), row, column)
}

fn drag_selection(anchor: (usize, u16), cursor: (usize, u16)) -> TranscriptSelection {
    TranscriptSelection {
        anchor: TranscriptCell {
            document_row: anchor.0,
            column: anchor.1,
        },
        cursor: TranscriptCell {
            document_row: cursor.0,
            column: cursor.1,
        },
        dragged: true,
    }
}

#[test]
fn a_drag_across_rows_copies_them_with_trailing_spaces_stripped() {
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 6,
        rows: vec![" one   ".to_owned(), " two   ".to_owned()],
        ..Default::default()
    };

    let forward = rows.selected_text(&drag_selection((4, 1), (5, 3)));
    let backward = rows.selected_text(&drag_selection((5, 3), (4, 1)));

    assert_eq!(forward.as_deref(), Some("one\ntwo"));
    assert_eq!(backward, forward, "the drag direction does not matter");
}

#[test]
fn a_drag_past_the_window_clamps_to_the_edge_rows_and_columns() {
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 5,
        rows: vec![" abc ".to_owned(), " def ".to_owned()],
        ..Default::default()
    };

    assert_eq!(
        rows.clamped_cell(0, 0),
        Some(TranscriptCell {
            document_row: 4,
            column: 1
        })
    );
    assert_eq!(
        rows.clamped_cell(99, 99),
        Some(TranscriptCell {
            document_row: 5,
            column: 5
        })
    );
    assert_eq!(
        rows.cell(6, 2),
        None,
        "a press below the painted rows does not start a selection"
    );
}

#[test]
fn the_selection_highlight_uses_the_selected_background_only_on_covered_cells() {
    init_test_theme();
    let line = text::line(vec![
        text::plain("ab"),
        text::span(theme::fg("text"), "cde"),
    ]);

    let highlighted = highlight_selection_columns(line, 2, 3);
    let selected = theme::bg("selectedBg").bg;
    let visible: Vec<&str> = highlighted
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();

    assert_eq!(visible, ["ab", "cd", "e"]);
    assert_ne!(highlighted.spans[0].style.bg, selected);
    assert_eq!(highlighted.spans[1].style.bg, selected);
    assert_ne!(highlighted.spans[2].style.bg, selected);
}

#[test]
fn selection_row_text_drops_embedded_terminal_sequences() {
    init_test_theme();
    let linked = text::line(vec![text::span(
        theme::fg("mdLink"),
        "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\!",
    )]);

    assert_eq!(line_text(&linked), "link!");
}

#[test]
fn a_drawn_link_reports_the_screen_columns_of_its_label() {
    init_test_theme();
    let app = test_app();
    let body = [text::line(vec![
        text::plain("go "),
        text::plain("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"),
    ])];

    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert_eq!(
        hits.hyperlinks,
        [HyperlinkHit {
            row: 0,
            start_col: 4,
            end_col: 7,
            url: "https://example.com".to_owned(),
        }]
    );
}

#[test]
fn a_window_that_blocks_selection_reports_no_clickable_links() {
    init_test_theme();
    let app = test_app();
    let body = [text::line(vec![text::plain(
        "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\",
    )])];

    let (_, hits) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);

    assert!(hits.hyperlinks.is_empty());
}

#[test]
fn a_drag_selection_keeps_its_highlight_across_frames() {
    init_test_theme();
    let mut app = test_app();
    let selection = drag_selection((0, 1), (1, 4));
    app.transcript_selection = Some(selection);

    let (first, hits) = draw_transcript_window_with(
        &app,
        &text::raw_rows("one\ntwo\nthree\n"),
        20,
        6,
        6,
        1,
        true,
        ImageProtocol::Off,
    );
    let (second, _) = draw_transcript_window_with(
        &app,
        &text::raw_rows("one\ntwo\nthree\n"),
        20,
        6,
        6,
        1,
        true,
        ImageProtocol::Off,
    );

    assert!(!hits.selection_expired);
    assert_eq!(
        hits.transcript.rows.len(),
        4,
        "three rows plus the phantom tail"
    );
    assert_eq!(
        hits.transcript.selected_text(&selection).as_deref(),
        Some("one\ntwo")
    );
    let selected = theme::bg("selectedBg")
        .bg
        .expect("the selectedBg token has a background");
    assert_eq!(first[(1, 0)].bg, selected);
    assert_ne!(first[(0, 0)].bg, selected);
    assert_eq!(first, second, "the highlight survives the next frame");
}

#[test]
fn a_non_selectable_window_expires_the_selection() {
    init_test_theme();
    let mut app = test_app();
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    let (_, panel) = draw_transcript_window_with(
        &app,
        &text::raw_rows("one\ntwo\nthree\n"),
        20,
        6,
        6,
        1,
        false,
        ImageProtocol::Off,
    );

    assert!(panel.selection_expired);
    assert!(panel.transcript.rows.is_empty());
}

#[test]
fn scrolling_the_window_keeps_the_selection_after_a_cached_frame() {
    init_test_theme();
    let rows: String = (0..20).map(|row| format!("row {row}\n")).collect();
    let body = text::raw_rows(&rows);
    let mut app = test_app();
    let (_, first) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let selection = TranscriptSelection {
        anchor: TranscriptCell {
            document_row: first.transcript.first_line + 1,
            column: 1,
        },
        cursor: TranscriptCell {
            document_row: first.transcript.first_line + 2,
            column: 2,
        },
        dragged: true,
    };
    app.transcript_selection = Some(selection);
    let (_, selected) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let copied = selected.transcript.selected_text(&selection);
    assert!(copied.as_deref().is_some_and(|text| !text.is_empty()));

    app.scroll_from_bottom = 4;
    let (_, scrolled) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert!(!scrolled.selection_expired, "a scroll keeps the selection");
    assert_ne!(scrolled.transcript.first_line, first.transcript.first_line);
    assert_ne!(
        scrolled.transcript.rows, first.transcript.rows,
        "the rows are still cut from the window the frame paints"
    );
    assert_eq!(
        scrolled.transcript.selected_text(&selection),
        copied,
        "the same document cells still copy the same text"
    );
}

/// A key press the input handlers apply, for the terminal-event batch tests.
fn key_press(character: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE))
}

#[test]
fn terminal_events_apply_a_key_burst_in_one_batch() {
    let mut pending_input = VecDeque::new();
    let mut deferred: VecDeque<Event> = ['a', 'b', 'c'].into_iter().map(key_press).collect();
    let mouse = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 3,
        row: 4,
        modifiers: KeyModifiers::NONE,
    });
    deferred.push_back(mouse.clone());
    let (_terminal_tx, terminal_rx) = std::sync::mpsc::channel();
    let batch = drain_terminal_events(&mut deferred, &mut pending_input, &terminal_rx)
        .expect("a queued event needs no terminal");
    assert_eq!(
        batch,
        [key_press('a'), key_press('b'), key_press('c'), mouse],
        "the keys and the non-key event that ends the burst reach one iteration"
    );
    assert!(deferred.is_empty(), "the whole burst is drained in order");
}

#[test]
fn terminal_events_apply_a_long_key_burst_up_to_the_batch_bound() {
    let mut pending_input = VecDeque::new();
    let mut deferred: VecDeque<Event> = (0..100)
        .map(|index| key_press(char::from(b'a' + (index % 26) as u8)))
        .collect();
    let (_terminal_tx, terminal_rx) = std::sync::mpsc::channel();
    let batch = drain_terminal_events(&mut deferred, &mut pending_input, &terminal_rx)
        .expect("a queued event needs no terminal");
    assert_eq!(batch.len(), MAX_DRAINED_KEY_EVENTS);
    assert_eq!(deferred.len(), 100 - MAX_DRAINED_KEY_EVENTS);
    assert_eq!(
        deferred.front(),
        Some(&key_press(char::from(
            b'a' + (MAX_DRAINED_KEY_EVENTS % 26) as u8
        ))),
        "the keys past the bound stay queued in order"
    );
}

#[test]
fn terminal_events_read_a_key_burst_from_the_terminal_channel() {
    let mut pending_input = VecDeque::new();
    let mut deferred = VecDeque::new();
    let (terminal_tx, terminal_rx) = std::sync::mpsc::channel();
    for character in ['x', 'y', 'z'] {
        terminal_tx.send(key_press(character)).unwrap();
    }
    let batch = drain_terminal_events(&mut deferred, &mut pending_input, &terminal_rx)
        .expect("a queued event needs no terminal");
    assert_eq!(batch, [key_press('x'), key_press('y'), key_press('z')]);
}

#[test]
fn terminal_events_fold_a_run_of_resizes_into_the_last_size() {
    let mut pending_input = VecDeque::new();
    let mut deferred = VecDeque::new();
    let (terminal_tx, terminal_rx) = std::sync::mpsc::channel();
    let pointer_move = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: 7,
        row: 2,
        modifiers: KeyModifiers::NONE,
    });
    for event in [
        key_press('a'),
        Event::Resize(80, 24),
        Event::Resize(100, 30),
        Event::Resize(120, 40),
        pointer_move.clone(),
    ] {
        terminal_tx.send(event).unwrap();
    }
    let batch = drain_terminal_events(&mut deferred, &mut pending_input, &terminal_rx)
        .expect("a queued event needs no terminal");
    assert_eq!(
        batch,
        [key_press('a'), Event::Resize(120, 40)],
        "the keys before the run still batch, and the run applies only the size it ends on"
    );
    assert_eq!(
        deferred,
        [pointer_move],
        "the event that ended the run waits for the next iteration"
    );
}

#[test]
fn a_drag_that_repeats_the_selection_cell_repaints_nothing() {
    let mut app = test_app();
    let selection = drag_selection((4, 1), (5, 3));
    app.transcript_selection = Some(selection);
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 5,
        rows: vec![" abc ".to_owned(), " def ".to_owned()],
        ..Default::default()
    };

    let repeat = left_drag(5, 3);

    assert!(
        repeats_transcript_drag(&Event::Mouse(repeat), &app, &rows),
        "a drag that stays on the selection cell paints the selection already on screen"
    );
    assert!(!apply_transcript_mouse_drag(&mut app, &rows, repeat));
    assert_eq!(
        app.transcript_selection,
        Some(selection),
        "the repeated cell leaves the selection alone"
    );
}

#[test]
fn copy_on_select_keeps_the_drag_selection_highlighted() {
    let mut app = test_app();
    app.copy_on_select = true;
    let selection = drag_selection((4, 1), (5, 3));
    app.transcript_selection = Some(selection);
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 6,
        rows: vec![" one   ".to_owned(), " two   ".to_owned()],
        ..Default::default()
    };

    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[], &[], &[]).as_deref(),
        Some("one\ntwo")
    );
    assert_eq!(
        app.transcript_selection,
        Some(selection),
        "the copy leaves the selection highlighted"
    );
    assert!(app.expanded_tool_details.is_empty());

    app.copy_on_select = false;
    assert!(
        apply_transcript_release(&mut app, &rows, &[], &[], &[]).is_none(),
        "copy-on-select off copies nothing on release"
    );
    assert_eq!(
        app.transcript_selection,
        Some(selection),
        "the selection stays for Ctrl+X to copy"
    );
}

#[test]
fn a_release_without_a_drag_toggles_its_row_and_ends_the_selection() {
    let mut app = test_app();
    app.copy_on_select = true;
    let selection = TranscriptSelection {
        dragged: false,
        ..drag_selection((4, 1), (4, 1))
    };
    app.transcript_selection = Some(selection);
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 6,
        rows: vec![" one   ".to_owned()],
        ..Default::default()
    };

    assert!(apply_transcript_release(&mut app, &rows, &[], &[(3, 4)], &[]).is_none());
    assert_eq!(app.transcript_selection, None);
    assert!(
        app.toggled_thinking_runs.contains(&3),
        "a click still toggles the thinking run it landed on"
    );
}

/// Selectable transcript rows whose text already carries the window's left pad, the way a
/// painted transcript reports them.
fn selection_rows(rows: &[&str], left_pad: u16, width: u16) -> TranscriptRows {
    TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad,
        width,
        rows: rows.iter().map(|row| (*row).to_owned()).collect(),
        ..Default::default()
    }
}

/// Presses `cell` `clicks` times inside the multi-click interval, replacing the selection on
/// every press the way the event loop does.
fn click_transcript(app: &mut App, rows: &TranscriptRows, cell: TranscriptCell, clicks: u8) {
    let start = Instant::now();
    for click in 0..clicks {
        let selection = transcript_press_selection(
            app,
            rows,
            cell,
            start + Duration::from_millis(u64::from(click) * 100),
        );
        app.transcript_selection = Some(selection);
    }
}

#[test]
fn a_double_click_selects_the_word_under_the_cell() {
    let rows = selection_rows(&[" foo-bar_baz qux"], 1, 30);

    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 6
        }),
        Some((1, 11)),
        "the joiner characters keep one word"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 14
        }),
        Some((13, 15)),
        "whitespace ends the word"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 20
        }),
        None,
        "a cell past the row text selects no word"
    );
}

#[test]
fn a_double_click_joins_paths_addresses_and_contractions() {
    let rows = selection_rows(
        &[
            " src/lib.rs:12 user@example.com it's ",
            " C:\\Users\\me +1 ~2",
        ],
        1,
        40,
    );

    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 5
        }),
        Some((1, 13)),
        "a path, its extension and a line number select whole"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 20
        }),
        Some((15, 30)),
        "an address selects whole"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 4,
            column: 34
        }),
        Some((32, 35)),
        "an apostrophe joins a contraction"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 5,
            column: 6
        }),
        Some((1, 11)),
        "a Windows path selects whole"
    );
    assert_eq!(
        rows.word_bounds(TranscriptCell {
            document_row: 5,
            column: 14
        }),
        Some((13, 14)),
        "a plus joins a sign and its number"
    );
}

#[test]
fn a_double_click_needs_the_same_cell() {
    let rows = selection_rows(&[" alpha beta"], 1, 20);
    let mut app = test_app();
    let start = Instant::now();

    let first = transcript_press_selection(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 2,
        },
        start,
    );
    assert!(!first.dragged);
    let adjacent = transcript_press_selection(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 3,
        },
        start + Duration::from_millis(100),
    );
    assert!(
        !adjacent.dragged,
        "another cell in the same word starts a new click sequence"
    );
    let same = transcript_press_selection(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 3,
        },
        start + Duration::from_millis(200),
    );
    assert!(
        same.dragged,
        "the second press on that cell is a double click"
    );
    assert_eq!(
        (same.anchor, same.cursor),
        (
            TranscriptCell {
                document_row: 4,
                column: 1
            },
            TranscriptCell {
                document_row: 4,
                column: 5
            }
        )
    );
}

#[test]
fn a_press_after_the_multi_click_interval_starts_a_new_click_sequence() {
    let rows = selection_rows(&[" alpha beta"], 1, 20);
    let mut app = test_app();
    let start = Instant::now();
    let cell = TranscriptCell {
        document_row: 4,
        column: 2,
    };

    assert!(!transcript_press_selection(&mut app, &rows, cell, start).dragged);
    assert!(
        transcript_press_selection(&mut app, &rows, cell, start + Duration::from_millis(100))
            .dragged
    );
    let late = transcript_press_selection(
        &mut app,
        &rows,
        cell,
        start
            + Duration::from_millis(100)
            + TRANSCRIPT_MULTI_CLICK_INTERVAL
            + Duration::from_millis(1),
    );
    assert!(
        !late.dragged,
        "a press past the double-click interval is a single click again"
    );
}

#[test]
fn a_fourth_click_on_the_same_cell_is_a_plain_click_again() {
    let rows = selection_rows(&[" alpha beta"], 1, 20);
    let mut app = test_app();

    click_transcript(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 2,
        },
        4,
    );
    let selection = app
        .transcript_selection
        .expect("the fourth press keeps a selection");
    assert!(!selection.dragged, "the count wraps back to a plain click");
    assert_eq!(
        selection.anchor,
        TranscriptCell {
            document_row: 4,
            column: 2
        }
    );
}

#[test]
fn a_triple_click_selects_the_whole_painted_row() {
    let rows = selection_rows(&[" one two ", " three "], 1, 8);
    let mut app = test_app();
    app.copy_on_select = true;

    click_transcript(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 5,
            column: 2,
        },
        3,
    );
    assert_eq!(rows.line_bounds(5), Some((1, 8)));
    let selection = app
        .transcript_selection
        .expect("the triple click keeps its selection");
    assert_eq!(
        (selection.anchor, selection.cursor, selection.dragged),
        (
            TranscriptCell {
                document_row: 5,
                column: 1
            },
            TranscriptCell {
                document_row: 5,
                column: 8
            },
            true
        )
    );
    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[], &[], &[]).as_deref(),
        Some("three")
    );
}

#[test]
fn a_double_click_release_copies_its_word_and_skips_the_row_toggle() {
    let rows = selection_rows(&[" one two"], 1, 12);
    let mut app = test_app();
    app.copy_on_select = true;

    click_transcript(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 6,
        },
        2,
    );
    let selection = app
        .transcript_selection
        .expect("the double click keeps its selection");
    assert_eq!((selection.anchor.column, selection.cursor.column), (5, 7));
    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[(9, 4)], &[(3, 4)], &[]).as_deref(),
        Some("two")
    );
    assert!(
        app.expanded_tool_details.is_empty(),
        "the double click does not toggle the tool row"
    );
    assert!(
        app.toggled_thinking_runs.is_empty(),
        "the double click does not toggle the thinking row"
    );
    assert_eq!(
        app.transcript_selection,
        Some(selection),
        "the copied word stays highlighted"
    );
}

#[test]
fn a_single_click_still_toggles_the_tool_detail_it_landed_on() {
    let rows = selection_rows(&[" one two"], 1, 12);
    let mut app = test_app();
    app.copy_on_select = true;
    push_tool_call(&mut app.transcript, "call-1", "echo one", "one");
    let id = app.transcript.tool_detail_ids_in_order()[0];

    click_transcript(
        &mut app,
        &rows,
        TranscriptCell {
            document_row: 4,
            column: 2,
        },
        1,
    );
    assert!(
        !app.transcript_selection
            .expect("the press starts a selection")
            .dragged
    );
    assert_eq!(
        apply_transcript_release(&mut app, &rows, &[(id, 4)], &[], &[]),
        None
    );
    assert!(
        app.expanded_tool_details.contains(&id),
        "a single click still toggles the tool detail"
    );
    assert_eq!(
        app.transcript_selection, None,
        "the click ends the empty selection"
    );
}

#[test]
fn a_drag_onto_a_new_cell_repaints_the_selection_once() {
    let mut app = test_app();
    app.transcript_selection = Some(drag_selection((4, 1), (5, 3)));
    let rows = TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad: 1,
        width: 5,
        rows: vec![" abc ".to_owned(), " def ".to_owned()],
        ..Default::default()
    };
    let moved = left_drag(5, 4);

    assert!(!repeats_transcript_drag(&Event::Mouse(moved), &app, &rows));
    assert!(apply_transcript_mouse_drag(&mut app, &rows, moved));
    let selection = app
        .transcript_selection
        .expect("the drag keeps the selection");
    assert_eq!(
        selection.cursor,
        TranscriptCell {
            document_row: 5,
            column: 4
        }
    );
    assert!(selection.dragged);
    assert!(
        !apply_transcript_mouse_drag(&mut app, &rows, moved),
        "the cell the pointer already covers is not repainted again"
    );
}

#[test]
fn the_selection_highlight_covers_only_the_rows_it_reaches() {
    init_test_theme();
    let body = text::raw_rows("one\ntwo\nthree\nfour\n");
    let plain_app = test_app();
    let (plain, _) =
        draw_transcript_window_with(&plain_app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let mut app = test_app();
    app.transcript_selection = Some(drag_selection((1, 1), (2, 2)));
    let (selected, _) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let selected_bg = theme::bg("selectedBg")
        .bg
        .expect("the selectedBg token has a background");

    for row in 1..=2u16 {
        assert_eq!(selected[(1, row)].bg, selected_bg, "row {row} is covered");
    }
    assert_eq!(
        selected[(10, 1)],
        plain[(10, 1)],
        "the covered row keeps the cells past its last selected column"
    );
    for row in [0u16, 3] {
        for column in 0..20u16 {
            assert_eq!(
                selected[(column, row)],
                plain[(column, row)],
                "row {row} lies outside the selection"
            );
        }
    }
}

#[test]
fn a_released_drag_copies_the_same_text_after_a_cached_frame() {
    init_test_theme();
    let body = text::raw_rows("one\ntwo\nthree\n");
    let mut app = test_app();
    // The first frame fills the row cache with no selection, so the frame that paints the drag
    // reuses the rows instead of cutting them from the document again.
    draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let selection = drag_selection((0, 1), (2, 3));
    app.transcript_selection = Some(selection);
    let (_, cached) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let mut fresh_app = test_app();
    fresh_app.transcript_selection = Some(selection);
    let (_, fresh) =
        draw_transcript_window_with(&fresh_app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert_eq!(
        cached.transcript.selected_text(&selection),
        fresh.transcript.selected_text(&selection),
        "the cached rows copy the text the cold frame copied"
    );
    assert_eq!(
        cached.transcript.selected_text(&selection).as_deref(),
        Some("one\ntwo\nthr")
    );
}

#[test]
fn scrolling_the_window_keeps_the_selection() {
    init_test_theme();
    let rows: String = (0..20).map(|row| format!("row {row}\n")).collect();
    let body = text::raw_rows(&rows);
    let mut app = test_app();
    let (_, first) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let selection = TranscriptSelection {
        anchor: TranscriptCell {
            document_row: first.transcript.first_line + 1,
            column: 1,
        },
        cursor: TranscriptCell {
            document_row: first.transcript.first_line + 2,
            column: 2,
        },
        dragged: true,
    };
    app.transcript_selection = Some(selection);
    let (_, selected) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(!selected.selection_expired);
    assert_eq!(selected.transcript.rows, first.transcript.rows);

    app.scroll_from_bottom = 4;
    let (_, scrolled) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert!(!scrolled.selection_expired, "a scroll keeps the selection");
    assert_ne!(scrolled.transcript.first_line, first.transcript.first_line);
    assert_ne!(
        scrolled.transcript.rows, first.transcript.rows,
        "the rows are still cut from the window the frame paints"
    );
    assert_eq!(
        scrolled.transcript.selected_text(&selection),
        selected.transcript.selected_text(&selection)
    );
}

#[test]
fn streamed_rows_keep_the_selection_and_its_text() {
    init_test_theme();
    let mut app = test_app();
    let before: String = (0..10).map(|row| format!("row {row}\n")).collect();
    let (_, first) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&before),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );
    let selection = TranscriptSelection {
        anchor: TranscriptCell {
            document_row: first.transcript.first_line + 1,
            column: 1,
        },
        cursor: TranscriptCell {
            document_row: first.transcript.first_line + 2,
            column: 2,
        },
        dragged: true,
    };
    app.transcript_selection = Some(selection);
    let (_, selected) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&before),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );
    let copied = selected
        .transcript
        .selected_text(&selection)
        .expect("the selection copies from the document");

    let after = format!("{before}row 10\nrow 11\nrow 12\n");
    let (_, appended) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&after),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );

    assert!(
        !appended.selection_expired,
        "streamed output never clears the selection"
    );
    assert_ne!(
        appended.transcript.first_line, first.transcript.first_line,
        "the follow-bottom window moved with the appended rows"
    );
    assert_eq!(
        appended.transcript.selected_text(&selection).as_deref(),
        Some(copied.as_str()),
        "the selection still covers the rows it was dragged over"
    );
}

#[test]
fn a_selection_copies_document_rows_outside_the_window() {
    init_test_theme();
    let mut app = test_app();
    let rows: String = (0..20).map(|row| format!("row {row}\n")).collect();
    let (_, first) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&rows),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );
    assert!(
        first.transcript.first_line > 5,
        "the window sits below the rows the selection covers"
    );
    let selection = drag_selection((1, 1), (5, 2));
    app.transcript_selection = Some(selection);
    let (_, hits) = draw_transcript_window_with(
        &app,
        &text::raw_rows(&rows),
        20,
        6,
        4,
        1,
        true,
        ImageProtocol::Off,
    );

    assert_eq!(
        hits.transcript.selected_text(&selection).as_deref(),
        Some("row 1\nrow 2\nrow 3\nrow 4\nro"),
        "the copy reads the full document, not only the painted window"
    );
}

#[test]
fn selection_columns_follow_each_document_rows_padding() {
    let selection = drag_selection((0, 0), (2, 3));

    assert_eq!(
        selection_columns(&selection, 0, 0, 10),
        Some((0, 9)),
        "an opening row with no left pad is covered from its first column"
    );
    assert_eq!(
        selection_columns(&selection, 1, 1, 10),
        Some((1, 10)),
        "a body row starts at its own left pad"
    );
    assert_eq!(selection_columns(&selection, 2, 1, 10), Some((1, 3)));
    assert_eq!(selection_columns(&selection, 3, 1, 10), None);
}

#[test]
fn a_selection_across_opening_and_body_rows_copies_each_rows_padding() {
    let rows = TranscriptRows {
        first_row: 0,
        first_line: 0,
        prefix_rows: 1,
        left_pad: 1,
        width: 10,
        rows: vec!["header".to_owned(), " body".to_owned(), " next".to_owned()],
        document: Some(TranscriptText::from_rows(vec![
            "header".to_owned(),
            "body".to_owned(),
            "next".to_owned(),
        ])),
        ..Default::default()
    };
    let selection = drag_selection((0, 0), (1, 2));

    assert_eq!(
        rows.selected_text(&selection).as_deref(),
        Some("header\nbo"),
        "the opening row keeps no pad while the body row starts at the window pad"
    );
}

#[test]
fn a_drag_past_the_window_edge_scrolls_one_row_per_interval() {
    init_test_theme();
    let mut app = test_app();
    app.scroll_from_bottom = 5;
    let body = text::raw_rows(&"row\n".repeat(20));
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let start = Instant::now();
    let selection = drag_selection(
        (hits.transcript.first_line + 1, 1),
        (hits.transcript.first_line + 2, 2),
    );
    app.transcript_selection = Some(selection);

    let below = mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        hits.transcript
            .last_screen_row()
            .expect("the window paints rows")
            .saturating_add(1),
        3,
    );
    update_transcript_autoscroll(&mut app, &hits.transcript, below, start);
    assert!(app.transcript_autoscroll.is_some());

    assert!(
        !advance_transcript_autoscroll(
            &mut app,
            &hits.transcript,
            hits.document_rows,
            start + TRANSCRIPT_AUTOSCROLL_INTERVAL - Duration::from_millis(1),
        ),
        "the edge scroll waits for the interval"
    );
    assert_eq!(app.scroll_from_bottom, 5);

    assert!(advance_transcript_autoscroll(
        &mut app,
        &hits.transcript,
        hits.document_rows,
        start + TRANSCRIPT_AUTOSCROLL_INTERVAL,
    ));
    assert_eq!(app.scroll_from_bottom, 4, "one row scrolled down");
    assert_eq!(
        app.transcript_selection
            .expect("the drag keeps its selection")
            .cursor
            .document_row,
        hits.document_rows - app.scroll_from_bottom - 1,
        "the selection edge follows the new bottom row"
    );

    let inside = mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        hits.transcript.first_row + 1,
        3,
    );
    update_transcript_autoscroll(&mut app, &hits.transcript, inside, start);
    assert!(
        app.transcript_autoscroll.is_none(),
        "the pointer back inside the window stops the edge scroll"
    );
}

#[test]
fn a_release_stops_the_edge_scroll() {
    let mut app = test_app();
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    app.transcript_autoscroll = Some(TranscriptAutoScroll {
        direction: -1,
        column: 1,
        at: Instant::now(),
    });
    let rows = selection_rows(&[" one ", " two "], 1, 6);

    apply_transcript_release(&mut app, &rows, &[], &[], &[]);

    assert!(app.transcript_autoscroll.is_none());
}

#[test]
fn a_repaint_without_a_search_does_not_report_the_document_text() {
    init_test_theme();
    let mut app = test_app();
    let body = text::raw_rows("one\ntwo\nthree\n");
    let (_, first) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert!(
        first.transcript_text.is_none(),
        "no search reads the document text"
    );
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    let (_, repaint) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    assert!(repaint.transcript_text.is_none());
    assert_eq!(repaint.transcript.rows, first.transcript.rows);
}

#[test]
fn an_open_search_reports_the_text_of_every_painted_row() {
    init_test_theme();
    let mut app = test_app();
    app.search = Some(TranscriptSearch::new());
    let body = text::raw_rows("one\ntwo\nthree\n");
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);

    let text = hits
        .transcript_text
        .expect("an open search reports the document text");
    assert_eq!(text.rows(), ["one", "two", "three", ""]);

    let (_, changed) = draw_transcript_window_with(
        &app,
        &text::raw_rows("one\ntwo\nfour\n"),
        20,
        6,
        6,
        1,
        true,
        ImageProtocol::Off,
    );
    assert_eq!(
        changed
            .transcript_text
            .expect("the changed document is reported again")
            .rows(),
        ["one", "two", "four", ""]
    );
}

#[test]
fn a_press_on_the_scrollbar_column_grabs_the_track_instead_of_selecting_text() {
    init_test_theme();
    let mut app = test_app();
    app.transcript_scroll_activity = Some(Instant::now());
    let body = text::raw_rows(&"row\n".repeat(20));
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let scrollbar = hits
        .transcript
        .scrollbar
        .expect("a document that overflows draws a track");

    assert_eq!(scrollbar.column, 19, "the track takes the right margin");
    assert_eq!(scrollbar.first_row, 0);
    assert_eq!(scrollbar.rows, 6);
    assert_eq!(
        transcript_press(
            &hits.transcript,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 19)
        ),
        TranscriptPress::Scrollbar,
        "the track column grabs the bar instead of starting a selection"
    );
    assert_eq!(
        transcript_press(
            &hits.transcript,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 5)
        ),
        TranscriptPress::Selection(TranscriptCell {
            document_row: 18,
            column: 5
        })
    );
    assert_eq!(
        transcript_press(
            &hits.transcript,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 9, 19)
        ),
        TranscriptPress::Nothing,
        "a press below the track reaches no row"
    );
}

#[test]
fn dragging_the_scrollbar_scrolls_the_window_to_its_ends() {
    init_test_theme();
    let body = text::raw_rows(&"row\n".repeat(40));
    let mut app = test_app();
    app.scroll_from_bottom = 10;
    app.transcript_scroll_activity = Some(Instant::now());
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let scrollbar = hits
        .transcript
        .scrollbar
        .expect("the overflow draws a track");
    app.transcript_scrollbar_drag = true;

    assert!(apply_transcript_mouse_drag(
        &mut app,
        &hits.transcript,
        left_drag(scrollbar.first_row, 19)
    ));
    assert_eq!(
        app.scroll_from_bottom, scrollbar.max_offset,
        "the track's first row scrolls to the top of the document"
    );
    assert!(
        app.transcript_selection.is_none(),
        "a scrollbar drag never starts a text selection"
    );
    assert!(
        !apply_transcript_mouse_drag(
            &mut app,
            &hits.transcript,
            left_drag(scrollbar.first_row, 19)
        ),
        "the track row the window is already dragged to repaints nothing"
    );
    assert!(apply_transcript_mouse_drag(
        &mut app,
        &hits.transcript,
        left_drag(scrollbar.first_row + scrollbar.rows - 1, 19)
    ));
    assert_eq!(
        app.scroll_from_bottom, 0,
        "the track's last row scrolls to the bottom of the document"
    );
}

#[test]
fn a_press_inside_the_thumb_keeps_the_grab_offset_while_dragging() {
    init_test_theme();
    let body = text::raw_rows(&"row\n".repeat(40));
    let mut app = test_app();
    app.scroll_from_bottom = 20;
    app.transcript_scroll_activity = Some(Instant::now());
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let scrollbar = hits
        .transcript
        .scrollbar
        .expect("the overflow draws a track");
    assert_eq!((scrollbar.thumb_start, scrollbar.thumb_rows), (2, 2));
    let press_row = scrollbar.first_row + scrollbar.thumb_start + 1;

    assert!(
        !begin_transcript_scrollbar_drag(
            &mut app,
            &hits.transcript,
            mouse_event(MouseEventKind::Down(MouseButton::Left), press_row, 19)
        ),
        "grabbing the thumb does not move it"
    );
    assert_eq!(app.scroll_from_bottom, 20);
    assert_eq!(
        app.transcript_scrollbar_grab, 1,
        "the press held the second thumb row"
    );

    assert!(apply_transcript_mouse_drag(
        &mut app,
        &hits.transcript,
        left_drag(press_row + 1, 19)
    ));
    assert_eq!(
        app.scroll_from_bottom, 9,
        "the thumb keeps its grip while the pointer moves one track row"
    );
    let (_, moved) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let moved_bar = moved
        .transcript
        .scrollbar
        .expect("the drag keeps the track");
    assert_eq!((moved_bar.thumb_start, moved_bar.thumb_rows), (3, 2));
}

#[test]
fn a_track_click_centres_the_thumb_under_the_pointer() {
    init_test_theme();
    let body = text::raw_rows(&"row\n".repeat(40));
    let mut app = test_app();
    app.scroll_from_bottom = 20;
    app.transcript_scroll_activity = Some(Instant::now());
    let (_, hits) = draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let scrollbar = hits
        .transcript
        .scrollbar
        .expect("the overflow draws a track");
    let click_row = scrollbar.first_row + scrollbar.rows - 1;

    assert!(begin_transcript_scrollbar_drag(
        &mut app,
        &hits.transcript,
        mouse_event(MouseEventKind::Down(MouseButton::Left), click_row, 19)
    ));
    assert_eq!(
        app.transcript_scrollbar_grab, 1,
        "bare track grabs the middle of the thumb"
    );

    let (_, after) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, true, ImageProtocol::Off);
    let after = after
        .transcript
        .scrollbar
        .expect("the click keeps the track");
    assert_eq!(
        after.thumb_start + after.thumb_rows / 2,
        click_row - after.first_row,
        "the thumb centre lands on the clicked track row"
    );
}

#[test]
fn only_the_scrollbar_modes_that_draw_a_track_grab_the_margin() {
    init_test_theme();
    let overflow = text::raw_rows(&"row\n".repeat(20));
    let fitting = text::raw_rows("one\ntwo\nthree\n");
    let press = mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 19);
    let mut app = test_app();
    app.transcript_scroll_activity = Some(Instant::now());

    let (_, auto) =
        draw_transcript_window_with(&app, &overflow, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(auto.transcript.scrollbar.is_some());
    let (_, auto_fitting) =
        draw_transcript_window_with(&app, &fitting, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(
        auto_fitting.transcript.scrollbar.is_none(),
        "auto hides a track with nothing to scroll"
    );
    assert_ne!(
        transcript_press(&auto_fitting.transcript, press),
        TranscriptPress::Scrollbar
    );

    app.scrollbar_mode = preferences::ScrollbarMode::Always;
    let (_, always) =
        draw_transcript_window_with(&app, &fitting, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(
        always.transcript.scrollbar.is_some(),
        "always keeps the track when the rows fit"
    );
    assert_eq!(
        transcript_press(&always.transcript, press),
        TranscriptPress::Scrollbar
    );

    app.scrollbar_mode = preferences::ScrollbarMode::Hidden;
    let (_, hidden) =
        draw_transcript_window_with(&app, &overflow, 20, 6, 6, 1, true, ImageProtocol::Off);
    assert!(
        hidden.transcript.scrollbar.is_none(),
        "hidden draws no track to grab"
    );
    assert_eq!(
        transcript_press(&hidden.transcript, press),
        TranscriptPress::Selection(TranscriptCell {
            document_row: 18,
            column: 18
        }),
        "without a track the margin stays part of the transcript"
    );
}

#[test]
fn ctrl_shift_f_opens_a_search_that_owns_every_key() {
    let mut app = test_app();
    app.set_prompt("draft".to_owned());
    app.last_transcript_text =
        TranscriptText::from_rows(vec!["alpha".to_owned(), "beta".to_owned()]);
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    let opened = handle_key(
        &mut app,
        key(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        80,
    );
    assert!(matches!(opened, Action::None));
    let search = app.search.as_ref().expect("ctrl+shift+f opens the search");
    assert!(search.query.is_empty());
    assert!(search.matches.is_empty());
    assert_eq!(search.current, 0);

    handle_key(&mut app, key(KeyCode::Char('b'), KeyModifiers::NONE), 80);
    assert_eq!(app.prompt, "draft", "the query never types into the prompt");
    assert_eq!(app.search.as_ref().unwrap().query, "b");
    assert_eq!(match_rows(app.search.as_ref().unwrap()), [1]);
    assert!(
        !prompt_editor_active(&app),
        "the search takes the editor's keys"
    );

    handle_key(&mut app, key(KeyCode::Backspace, KeyModifiers::NONE), 80);
    assert_eq!(app.search.as_ref().unwrap().query, "");
    assert!(app.search.as_ref().unwrap().matches.is_empty());

    handle_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE), 80);
    assert!(app.search.is_none(), "Esc closes the search");
    assert_eq!(app.prompt, "draft", "the draft survives the search");
    assert!(prompt_editor_active(&app));
}

#[test]
fn the_search_opens_from_the_editor_and_its_panels_but_not_from_a_picker() {
    fn show_todos(app: &mut App) {
        app.show_todos = true;
    }
    fn show_goal(app: &mut App) {
        app.show_goal = true;
    }
    fn focus_tool_detail(app: &mut App) {
        app.tool_detail_focus = Some(0);
    }
    fn open_theme_picker(app: &mut App) {
        app.theme_picker = Some(ThemePicker {
            items: Vec::new(),
            selected: 0,
        });
    }
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    let search_key = || {
        key(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )
    };
    for prepare in [show_todos as fn(&mut App), show_goal] {
        let mut app = test_app();
        prepare(&mut app);
        handle_key(&mut app, search_key(), 80);
        assert!(
            app.search.is_some(),
            "the transcript panels hand the search key to the search"
        );
    }
    for prepare in [focus_tool_detail as fn(&mut App), open_theme_picker] {
        let mut app = test_app();
        prepare(&mut app);
        handle_key(&mut app, search_key(), 80);
        assert!(
            app.search.is_none(),
            "a panel that owns the keys keeps them"
        );
    }
}

#[test]
fn the_search_matches_rows_ignoring_case_and_wraps_through_them() {
    let mut app = test_app();
    // Four rows in a three-row window put the last row above the window, so a match scrolls
    // the transcript to its middle.
    app.last_transcript_text = TranscriptText::from_rows(vec![
        "Alpha".to_owned(),
        "beta".to_owned(),
        "alphabet".to_owned(),
        "gamma".to_owned(),
    ]);
    app.document_rows = 4;
    app.transcript_rows = 3;
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    handle_key(
        &mut app,
        key(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        80,
    );
    for character in ['A', 'L', 'P'] {
        handle_key(
            &mut app,
            key(KeyCode::Char(character), KeyModifiers::SHIFT),
            80,
        );
    }

    let search = app.search.as_ref().unwrap();
    assert_eq!(search.query, "ALP");
    assert_eq!(
        match_rows(search),
        [0, 2],
        "matches keep document row order"
    );
    assert_eq!(search.current, 0);
    assert_eq!(
        app.scroll_from_bottom, 2,
        "the first match moves to the middle"
    );

    handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE), 80);
    assert_eq!(app.search.as_ref().unwrap().current, 1);
    assert_eq!(app.scroll_from_bottom, 0);

    handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE), 80);
    assert_eq!(app.search.as_ref().unwrap().current, 0, "next wraps");
    assert_eq!(app.scroll_from_bottom, 2);

    handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::SHIFT), 80);
    assert_eq!(
        app.search.as_ref().unwrap().current,
        1,
        "previous wraps backwards"
    );
    assert_eq!(app.scroll_from_bottom, 0);
}

#[test]
fn streaming_does_not_yank_a_scrolled_reader() {
    let mut app = test_app();
    app.scroll_from_bottom = 6;
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "token".to_owned(),
    });
    assert_eq!(
        app.scroll_from_bottom, 6,
        "a delta must not pull a reader who scrolled up back to the bottom"
    );

    app.scroll_from_bottom = 0;
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "token".to_owned(),
    });
    assert_eq!(
        app.scroll_from_bottom, 0,
        "a reader already at the bottom keeps following output"
    );
}

#[test]
fn a_query_without_matches_reports_none_and_keeps_the_window() {
    let mut app = test_app();
    app.last_transcript_text =
        TranscriptText::from_rows(vec!["alpha".to_owned(), "beta".to_owned()]);
    app.transcript_rows = 2;
    app.scroll_from_bottom = 1;
    app.search = Some(TranscriptSearch::new());
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    handle_key(&mut app, key(KeyCode::Char('z'), KeyModifiers::NONE), 80);
    assert!(app.search.as_ref().unwrap().matches.is_empty());
    assert_eq!(
        app.scroll_from_bottom, 1,
        "a query without a match leaves the window where it was"
    );

    handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE), 80);
    assert_eq!(
        app.search.as_ref().unwrap().current,
        0,
        "Enter with no matches keeps the current match"
    );
}

#[test]
fn the_search_counts_occurrences_on_one_row_and_walks_them() {
    init_test_theme();
    let mut app = test_app();
    app.last_transcript_text = TranscriptText::from_rows(vec!["aba".to_owned()]);
    app.transcript_rows = 2;
    open_search(&mut app);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        80,
    );

    let opened = search(&app);
    assert_eq!(opened.matches.len(), 2, "each occurrence is its own match");
    assert_eq!(
        opened.matches[0].segments,
        [SearchSegment {
            row: 0,
            start: 0,
            end: 1
        }]
    );
    assert_eq!(
        opened.matches[1].segments,
        [SearchSegment {
            row: 0,
            start: 2,
            end: 3
        }]
    );
    assert!(
        search_rows(opened, 80)[1].ends_with(" 1/2 │"),
        "the counter counts occurrences, not rows: {:?}",
        search_rows(opened, 80)
    );

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    let current = search(&app);
    assert_eq!(current.current, 1, "Enter walks to the second occurrence");
    assert!(
        search_rows(current, 80)[1].ends_with(" 2/2 │"),
        "the counter follows the current occurrence: {:?}",
        search_rows(current, 80)
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
        80,
    );
    assert_eq!(
        search(&app).current,
        0,
        "Shift+Enter walks back to the first occurrence"
    );
}

#[test]
fn the_search_matches_across_rows_with_collapsed_whitespace() {
    let lines = TranscriptText::from_rows(vec!["foo   bar".to_owned(), "baz qux".to_owned()]);

    let same_row = transcript_search_matches("foo bar", &lines);
    assert_eq!(same_row.len(), 1, "the collapsed space still matches");
    assert_eq!(
        same_row[0].segments,
        [
            SearchSegment {
                row: 0,
                start: 0,
                end: 3
            },
            SearchSegment {
                row: 0,
                start: 6,
                end: 9
            }
        ],
        "the run of spaces is skipped and the original columns are kept"
    );

    let across_rows = transcript_search_matches(" bar\nbaz ", &lines);
    assert_eq!(across_rows.len(), 1, "a query with a line break matches");
    assert_eq!(
        across_rows[0].segments,
        [
            SearchSegment {
                row: 0,
                start: 6,
                end: 9
            },
            SearchSegment {
                row: 1,
                start: 0,
                end: 3
            }
        ],
        "a match across the line break covers a segment on each row"
    );

    assert!(
        transcript_search_matches("", &lines).is_empty(),
        "an empty query matches nothing"
    );
    assert!(
        transcript_search_matches("   ", &lines).is_empty(),
        "a whitespace-only query normalises to an empty one"
    );
}

#[test]
fn the_search_box_frames_the_query_counter_and_the_keys() {
    init_test_theme();
    let searching = TranscriptSearch {
        editor: LineEditor::at("a", 1),
        matches: vec![search_match_on_row(0), search_match_on_row(1)],
        current: 0,
        ..TranscriptSearch::new()
    };
    let rows = search_box_at(&searching, 80).rows;
    assert_eq!(rows.len(), 3, "the box is three rows tall");
    let top = rows[0].to_string();
    assert!(top.starts_with('┌') && top.ends_with('┐'), "{top:?}");
    let content = rows[1].to_string();
    assert!(
        content.starts_with("│ a▏"),
        "the query follows the opening border and ends in the cursor: {content:?}"
    );
    assert!(
        content.ends_with(" 1/2 │"),
        "the counter follows the query before the closing border: {content:?}"
    );
    let keys = rows[2].to_string();
    assert!(keys.starts_with('└') && keys.ends_with('┘'), "{keys:?}");
    assert!(
        keys.contains("Enter next · Shift+Enter prev · Esc close"),
        "the bottom rule names the keys that walk the matches: {keys:?}"
    );
    assert!(
        rows[1]
            .spans
            .iter()
            .any(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
        "the query ends in a reverse-video block cursor"
    );

    let later = TranscriptSearch {
        editor: LineEditor::at("a", 1),
        matches: vec![
            search_match_on_row(0),
            search_match_on_row(1),
            search_match_on_row(2),
        ],
        current: 1,
        ..TranscriptSearch::new()
    };
    let content = search_box_at(&later, 80).rows[1].to_string();
    assert!(
        content.ends_with(" 2/3 │"),
        "the counter follows the current match: {content:?}"
    );

    let none = TranscriptSearch {
        editor: LineEditor::at("zzz", 3),
        matches: Vec::new(),
        current: 0,
        ..TranscriptSearch::new()
    };
    let content = search_box_at(&none, 80).rows[1].to_string();
    assert!(
        content.ends_with(" no matches │"),
        "a query without a match says so: {content:?}"
    );
}

#[test]
fn the_search_box_fills_the_width_it_is_given_and_drops_what_does_not_fit() {
    init_test_theme();
    let searching = TranscriptSearch {
        editor: LineEditor::at("alpha beta gamma", 16),
        matches: vec![search_match_on_row(0), search_match_on_row(2)],
        current: 1,
        ..TranscriptSearch::new()
    };
    for width in [10usize, 40, 80] {
        for (row, line) in search_box_at(&searching, width).rows.iter().enumerate() {
            assert_eq!(
                text::line_width(line),
                width,
                "box row {row} fills exactly {width} columns"
            );
        }
    }
    let narrow = search_box_at(&searching, 40);
    let content = narrow.rows[1].to_string();
    assert!(
        content.contains(" alpha beta gamma▏") && content.ends_with(" 2/2 │"),
        "the query and the counter survive a box too narrow for the keys: {content:?}"
    );
    assert!(
        !narrow.rows[2].to_string().contains("Esc close"),
        "{:?}",
        narrow.rows
    );
    let wide = search_box_at(&searching, 80);
    assert!(
        wide.rows[2].to_string().contains("Esc close"),
        "{:?}",
        wide.rows
    );
}

#[test]
fn the_pointer_highlights_the_search_button_the_frame_painted() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("history", 7),
        matches: vec![search_match_on_row(0)],
        current: 0,
        ..TranscriptSearch::new()
    });
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let hits = drawn.search_buttons;
    let previous = hits.previous.expect("the box paints the previous button");
    let next = hits.next.expect("the box paints the next button");
    let selected = theme::bg("selectedBg")
        .bg
        .expect("the selectedBg token has a background");

    let idle = draw_frame_buffer(&app, &tabs, 80, 24);
    assert_ne!(
        idle[(previous.start, hits.row)].bg,
        selected,
        "a pointer off the box leaves the buttons plain"
    );

    app.pointer = Some((previous.start, hits.row));
    let hovered = draw_frame_buffer(&app, &tabs, 80, 24);
    assert_eq!(
        hovered[(previous.start, hits.row)].bg,
        selected,
        "the button under the pointer is painted on selectedBg"
    );
    assert_ne!(
        hovered[(next.start, hits.row)].bg,
        selected,
        "the button the pointer left keeps its own style"
    );

    app.pointer = Some((0, hits.row));
    let left = draw_frame_buffer(&app, &tabs, 80, 24);
    assert_ne!(
        left[(previous.start, hits.row)].bg,
        selected,
        "leaving the button restores it"
    );
}

#[test]
fn a_left_press_on_a_search_button_steps_the_matches() {
    let mut app = test_app();
    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("x", 1),
        matches: vec![
            search_match_on_row(0),
            search_match_on_row(2),
            search_match_on_row(4),
        ],
        current: 0,
        ..TranscriptSearch::new()
    });
    let hits = SearchButtonHits {
        row: 3,
        previous: Some(10..18),
        next: Some(21..30),
    };

    let on_next = mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 24);
    assert!(run::search_button_press(&mut app, &hits, on_next));
    assert_eq!(search(&app).current, 1, "the press steps to the next match");

    let on_previous = mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 12);
    assert!(run::search_button_press(&mut app, &hits, on_previous));
    assert_eq!(
        search(&app).current,
        0,
        "the press wraps back to the previous match"
    );

    for beside in [
        // The rule between the two buttons, the rule beside them, and the box's query row.
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 20),
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 5),
        mouse_event(MouseEventKind::Down(MouseButton::Left), 2, 12),
    ] {
        assert!(
            !run::search_button_press(&mut app, &hits, beside),
            "{beside:?} is no button, so the press belongs to the transcript"
        );
    }
    assert_eq!(search(&app).current, 0);

    app.search = None;
    assert!(
        !run::search_button_press(&mut app, &hits, on_next),
        "a closed search leaves the press to whatever replaced the box"
    );
}

/// The search box at `width`, one row per line.
fn search_rows(search: &TranscriptSearch, width: usize) -> Vec<String> {
    search_box_at(search, width)
        .rows
        .iter()
        .map(|line| line.to_string())
        .collect()
}

/// The search box `search` at `width`, laid out with the default navigation keys and no button
/// under the pointer.
fn search_box_at(search: &TranscriptSearch, width: usize) -> widgets::status::SearchBox {
    widgets::status::search_box(search, width, &search_button_labels(None))
}

/// The labels the navigation buttons name, with `hovered` under the pointer.
fn search_button_labels(hovered: Option<SearchButton>) -> widgets::status::SearchButtons<'static> {
    widgets::status::SearchButtons {
        previous: "Shift+Enter",
        next: "Enter",
        hovered,
    }
}

/// The text a `line` paints over the display `columns` `span`.
fn line_columns(line: &Line<'_>, span: &std::ops::Range<usize>) -> String {
    let mut column = 0usize;
    let mut painted = String::new();
    for content in line.spans.iter().map(|span| span.content.as_ref()) {
        for character in content.chars() {
            if span.contains(&column) {
                painted.push(character);
            }
            column += display_width(&character.to_string());
        }
    }
    painted
}

#[test]
fn the_search_box_puts_a_button_per_direction_on_its_bottom_rule() {
    init_test_theme();
    let searching = TranscriptSearch {
        editor: LineEditor::at("a", 1),
        matches: vec![search_match_on_row(0), search_match_on_row(1)],
        current: 0,
        ..TranscriptSearch::new()
    };
    let laid_out = search_box_at(&searching, 80);
    let bottom = &laid_out.rows[2];
    let previous = laid_out
        .previous
        .clone()
        .expect("a wide box names the previous key");
    let next = laid_out
        .next
        .clone()
        .expect("a wide box names the next key");
    assert!(
        previous.end < next.start,
        "the arrows sit side by side on the rule: {previous:?} {next:?}"
    );
    assert_eq!(line_columns(bottom, &previous), "↑ Shift+Enter");
    assert_eq!(line_columns(bottom, &next), "↓ Enter");
    assert_eq!(
        laid_out.button_at(previous.start),
        Some(SearchButton::Previous)
    );
    assert_eq!(laid_out.button_at(next.start), Some(SearchButton::Next));
    for beside in [0, previous.end, next.end, 79] {
        assert_eq!(
            laid_out.button_at(beside),
            None,
            "column {beside} carries no button"
        );
    }
}

#[test]
fn the_search_box_drops_the_button_labels_and_then_the_buttons_themselves() {
    init_test_theme();
    let searching = TranscriptSearch {
        editor: LineEditor::at("a", 1),
        matches: vec![search_match_on_row(0)],
        current: 0,
        ..TranscriptSearch::new()
    };
    let labelled = search_box_at(&searching, 80);
    assert!(labelled.previous.is_some() && labelled.next.is_some());

    let narrow = search_box_at(&searching, 24);
    let bottom = &narrow.rows[2];
    let previous = narrow
        .previous
        .expect("a narrow box still paints the arrows");
    let next = narrow.next.expect("a narrow box still paints the arrows");
    assert_eq!(line_columns(bottom, &previous), "↑", "the label is dropped");
    assert_eq!(line_columns(bottom, &next), "↓", "the label is dropped");
    assert_eq!(text::line_width(bottom), 24, "the rule still fills the box");

    let narrowest = search_box_at(&searching, 7);
    assert!(
        narrowest.previous.is_none() && narrowest.next.is_none(),
        "a box too narrow for the arrows carries the plain rule"
    );
    assert_eq!(narrowest.rows[2].to_string(), "└─────┘");
}

#[test]
fn the_search_box_keeps_its_buttons_without_a_query_or_a_match() {
    init_test_theme();
    let empty = TranscriptSearch {
        editor: LineEditor::at("", 0),
        matches: Vec::new(),
        current: 0,
        ..TranscriptSearch::new()
    };
    let unmatched = TranscriptSearch {
        editor: LineEditor::at("zzz", 3),
        matches: Vec::new(),
        current: 0,
        ..TranscriptSearch::new()
    };
    for search in [&empty, &unmatched] {
        let laid_out = search_box_at(search, 80);
        assert!(
            laid_out.previous.is_some() && laid_out.next.is_some(),
            "the buttons step whatever matches exist, like pi's: {:?}",
            laid_out.rows
        );
    }
}

#[test]
fn the_search_box_highlights_only_the_button_under_the_pointer() {
    init_test_theme();
    let searching = TranscriptSearch {
        editor: LineEditor::at("a", 1),
        matches: vec![search_match_on_row(0)],
        current: 0,
        ..TranscriptSearch::new()
    };
    let idle = search_box_at(&searching, 80);
    let selected = theme::bg("selectedBg").bg;
    assert!(
        idle.rows[2]
            .spans
            .iter()
            .all(|span| span.style.bg != selected),
        "no button is highlighted without a pointer on it"
    );

    for (button, label) in [
        (SearchButton::Previous, "↑ Shift+Enter"),
        (SearchButton::Next, "↓ Enter"),
    ] {
        let hovered =
            widgets::status::search_box(&searching, 80, &search_button_labels(Some(button)));
        let highlighted = hovered.rows[2]
            .spans
            .iter()
            .filter(|span| span.style.bg == selected)
            .map(|span| span.content.to_string())
            .collect::<Vec<_>>();
        assert_eq!(highlighted, [label], "{button:?} takes the highlight alone");
    }
}

/// The text of the search box's reverse-video cursor span.
fn search_cursor_text(search: &TranscriptSearch, width: usize) -> String {
    search_box_at(search, width).rows[1]
        .spans
        .iter()
        .find(|span| span.style.add_modifier.contains(Modifier::REVERSED))
        .map(|span| span.content.to_string())
        .expect("the search box paints a reverse-video cursor")
}

/// The open transcript search.
fn search(app: &App) -> &TranscriptSearch {
    app.search.as_ref().expect("the search stays open")
}

/// One search occurrence covering columns `start..end` of `row`.
fn search_match(row: usize, start: usize, end: usize) -> TranscriptSearchMatch {
    TranscriptSearchMatch {
        segments: vec![SearchSegment { row, start, end }],
    }
}

/// One search occurrence starting at column 0 of `row`.
fn search_match_on_row(row: usize) -> TranscriptSearchMatch {
    search_match(row, 0, 1)
}

/// The document row every search occurrence starts on.
fn match_rows(search: &TranscriptSearch) -> Vec<usize> {
    search
        .matches
        .iter()
        .map(|search_match| search_match.segments[0].row)
        .collect()
}

/// Opens the transcript search with its default key.
fn open_search(app: &mut App) {
    handle_key(
        app,
        KeyEvent::new(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        80,
    );
    assert!(app.search.is_some(), "the search key opens the search");
}

#[test]
fn the_search_query_moves_and_edits_at_its_cursor() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    open_search(&mut app);
    for character in ['a', 'b'] {
        handle_key(
            &mut app,
            key(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    assert_eq!(search(&app).query, "ab");
    assert_eq!(
        search(&app).cursor,
        2,
        "typing leaves the cursor at the end"
    );

    handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);
    assert_eq!(search(&app).cursor, 1);
    handle_key(&mut app, key(KeyCode::Char('x'), KeyModifiers::NONE), 80);
    assert_eq!(search(&app).query, "axb");
    assert_eq!(search(&app).cursor, 2, "typing inserts at the cursor");

    handle_key(&mut app, key(KeyCode::Home, KeyModifiers::NONE), 80);
    assert_eq!(search(&app).cursor, 0);
    handle_key(&mut app, key(KeyCode::End, KeyModifiers::NONE), 80);
    assert_eq!(search(&app).cursor, 3);
    handle_key(&mut app, key(KeyCode::Char('a'), KeyModifiers::CONTROL), 80);
    assert_eq!(search(&app).cursor, 0, "ctrl+a is the line start");
    handle_key(&mut app, key(KeyCode::Char('e'), KeyModifiers::CONTROL), 80);
    assert_eq!(search(&app).cursor, 3, "ctrl+e is the line end");

    handle_key(&mut app, key(KeyCode::Delete, KeyModifiers::NONE), 80);
    assert_eq!(
        search(&app).query,
        "axb",
        "delete at the end removes nothing"
    );
    handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);
    handle_key(&mut app, key(KeyCode::Delete, KeyModifiers::NONE), 80);
    assert_eq!(
        search(&app).query,
        "ax",
        "delete removes the grapheme after the cursor"
    );
    assert_eq!(search(&app).cursor, 2);
}

#[test]
fn the_search_query_walks_and_kills_words() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    open_search(&mut app);
    for character in "alpha beta".chars() {
        handle_key(
            &mut app,
            key(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    handle_key(&mut app, key(KeyCode::Left, KeyModifiers::ALT), 80);
    assert_eq!(
        search(&app).cursor,
        6,
        "alt+left stops at the start of beta"
    );
    handle_key(&mut app, key(KeyCode::Right, KeyModifiers::ALT), 80);
    assert_eq!(search(&app).cursor, 10, "alt+right reaches the end");

    handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80);
    assert_eq!(search(&app).query, "alpha ");
    assert_eq!(
        search(&app).cursor,
        6,
        "ctrl+w kills the word before the cursor"
    );
    assert_eq!(app.prompt_kill_ring.newest(), Some("beta"));

    // A cursor move ends the kill run, so alt+d starts a new ring entry.
    handle_key(&mut app, key(KeyCode::Char('a'), KeyModifiers::CONTROL), 80);
    handle_key(&mut app, key(KeyCode::Char('d'), KeyModifiers::ALT), 80);
    assert_eq!(search(&app).query, " ");
    assert_eq!(
        search(&app).cursor,
        0,
        "alt+d kills the word after the cursor"
    );
    assert_eq!(app.prompt_kill_ring.newest(), Some("alpha"));
    // ctrl+k keeps the kill run going and appends to the same entry.
    handle_key(&mut app, key(KeyCode::Char('k'), KeyModifiers::CONTROL), 80);
    assert_eq!(search(&app).query, "");
    assert_eq!(app.prompt_kill_ring.newest(), Some("alpha "));
}

#[test]
fn the_search_query_shares_the_prompt_kill_ring() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    open_search(&mut app);
    for character in "alpha beta".chars() {
        handle_key(
            &mut app,
            key(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80);
    assert_eq!(search(&app).query, "alpha ");
    // Moving the cursor ends the kill run, so ctrl+u starts a second ring entry.
    handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);
    handle_key(&mut app, key(KeyCode::Char('u'), KeyModifiers::CONTROL), 80);
    assert_eq!(search(&app).query, " ");
    assert_eq!(search(&app).cursor, 0);

    handle_key(&mut app, key(KeyCode::Char('y'), KeyModifiers::CONTROL), 80);
    assert_eq!(search(&app).query, "alpha ", "ctrl+y yanks the newest kill");
    assert_eq!(search(&app).cursor, 5);
    handle_key(&mut app, key(KeyCode::Char('y'), KeyModifiers::ALT), 80);
    assert_eq!(search(&app).query, "beta ", "alt+y replaces the yank");
}

#[test]
fn the_search_query_deletes_whole_graphemes() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    open_search(&mut app);
    for character in ['a', '\u{1f44d}', '\u{1f3fd}', 'b'] {
        handle_key(
            &mut app,
            key(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    assert_eq!(search(&app).query, "a\u{1f44d}\u{1f3fd}b");
    assert_eq!(
        search(&app).cursor,
        3,
        "the emoji and its skin tone are one grapheme"
    );

    handle_key(&mut app, key(KeyCode::Backspace, KeyModifiers::NONE), 80);
    assert_eq!(search(&app).query, "a\u{1f44d}\u{1f3fd}");
    assert_eq!(search(&app).cursor, 2);
    handle_key(&mut app, key(KeyCode::Backspace, KeyModifiers::NONE), 80);
    assert_eq!(
        search(&app).query,
        "a",
        "backspace removes the whole emoji grapheme"
    );
    assert_eq!(search(&app).cursor, 1);
}

#[test]
fn a_bracketed_paste_lands_at_the_search_cursor() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    open_search(&mut app);
    for character in ['a', 'c'] {
        handle_key(
            &mut app,
            key(KeyCode::Char(character), KeyModifiers::NONE),
            80,
        );
    }
    handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);

    assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Search);
    assert!(!route_bracketed_paste(&mut app, "b\n"));
    let search = app.search.as_ref().expect("the search stays open");
    assert_eq!(search.query, "ab c", "the paste's newline becomes a space");
    assert_eq!(search.cursor, 3);
    assert!(app.prompt.is_empty(), "the paste never reaches the prompt");
}

#[test]
fn the_search_key_closes_the_search_it_opened() {
    let mut app = test_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    open_search(&mut app);
    handle_key(&mut app, key(KeyCode::Char('a'), KeyModifiers::NONE), 80);
    handle_key(
        &mut app,
        key(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        80,
    );
    assert!(app.search.is_none(), "the search key toggles the search");
    assert!(prompt_editor_active(&app));
}

#[test]
fn the_search_box_paints_the_cursor_where_the_query_cursor_is() {
    init_test_theme();
    let search = |cursor: usize| TranscriptSearch {
        editor: LineEditor::at("abc", cursor),
        ..TranscriptSearch::default()
    };
    assert_eq!(search_cursor_text(&search(0), 40), "a");
    assert_eq!(search_cursor_text(&search(1), 40), "b");
    assert_eq!(
        search_cursor_text(&search(3), 40),
        "\u{258f}",
        "past the query's end the cursor is the bar"
    );
    assert!(
        search_rows(&search(1), 40)[1].contains("abc"),
        "the cursor splits the query instead of moving it"
    );
}

#[test]
fn the_search_box_pans_a_long_query_so_the_cursor_stays_visible() {
    init_test_theme();
    let query = "0123456789abcdefghijklmnopqrst".to_owned();
    let search = |cursor: usize| TranscriptSearch {
        editor: LineEditor::at(query.clone(), cursor),
        matches: vec![search_match_on_row(0)],
        current: 0,
        ..TranscriptSearch::new()
    };

    let end = search(query.chars().count());
    let rows = search_rows(&end, 30);
    assert_eq!(text::line_width(&search_box_at(&end, 30).rows[1]), 30);
    assert!(
        !rows[1].contains('0'),
        "the head of the query scrolls out: {:?}",
        rows[1]
    );
    assert!(
        rows[1].contains("9abcdefghijklmnopqrst"),
        "the window ends at the cursor: {:?}",
        rows[1]
    );

    let middle = search(10);
    assert_eq!(search_cursor_text(&middle, 30), "a");
    let rows = search_rows(&middle, 30);
    assert!(
        rows[1].starts_with("\u{2502} 0123456789"),
        "the window keeps the text before the cursor: {:?}",
        rows[1]
    );
    assert!(
        rows[1].contains("bcdefghijkl"),
        "the window fills the columns after the cursor: {:?}",
        rows[1]
    );
}

/// A frame of `height` rows at 80 columns, as one string per row, with what `draw` reported.
fn draw_rows(app: &App, tabs: &[Tab], width: u16, height: u16) -> (Vec<String>, DrawnRows) {
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, height)).expect("test terminal");
    let mut frame = terminal.get_frame();
    let drawn = draw(app, tabs, 0, &mut frame, ImageProtocol::Off);
    (frame_rows(frame.buffer_mut(), width, height), drawn)
}

/// The cells `draw` paints for `app`, so a test can assert the style of a composited row.
fn draw_frame_buffer(app: &App, tabs: &[Tab], width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, height)).expect("test terminal");
    let mut frame = terminal.get_frame();
    draw(app, tabs, 0, &mut frame, ImageProtocol::Off);
    frame.buffer_mut().clone()
}

/// An app whose transcript is long enough to scroll a 24-row window.
fn scrollable_app() -> App {
    let mut app = test_app();
    app.state = RunState::Editing;
    let history = (0..40)
        .map(|index| format!("history row {index}\n"))
        .collect::<String>();
    app.transcript.push_str(&history);
    app
}

#[test]
fn the_jump_to_latest_label_is_centered_on_the_last_transcript_row() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(drawn.jump_to_latest.is_none(), "the end needs no label");
    assert!(!rows.iter().any(|row| row.contains("Jump to latest")));

    app.scroll_from_bottom = 5;
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let hit = drawn
        .jump_to_latest
        .expect("a transcript scrolled away from the end shows the label");
    let label = " ↓ Jump to latest message · Ctrl+End ";
    let label_width = display_width(label);
    let output_width = transcript_output_width(80, app.output_pad, app.scrollbar_mode);

    assert_eq!(
        usize::from(hit.row),
        18,
        "the label sits on the transcript's last row"
    );
    assert_eq!(usize::from(hit.width), label_width);
    assert_eq!(
        usize::from(hit.column),
        app.output_pad + (output_width - label_width) / 2,
        "the label is centered in the transcript's text width"
    );
    assert!(
        rows[usize::from(hit.row)].contains(label.trim()),
        "the row paints the label: {:?}",
        rows[usize::from(hit.row)]
    );
}

#[test]
fn the_jump_to_latest_label_hides_with_a_search_or_a_picker_open() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.scroll_from_bottom = 5;

    app.search = Some(TranscriptSearch::new());
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        drawn.jump_to_latest.is_none(),
        "an open search owns the keyboard, so the label stays off"
    );

    app.search = None;
    app.model_picker = Some(model_picker_state(3));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        drawn.jump_to_latest.is_none(),
        "a picker overlay takes the label's row"
    );
}

#[test]
fn the_jump_to_latest_label_stops_short_of_the_scrollbar_column() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.scroll_from_bottom = 5;
    app.scrollbar_mode = preferences::ScrollbarMode::Always;

    let (rows, drawn) = draw_rows(&app, &tabs, 30, 24);
    let hit = drawn
        .jump_to_latest
        .expect("the label still shows beside the track");
    let bar_column = 29usize;
    assert!(
        usize::from(hit.column) + usize::from(hit.width) <= bar_column,
        "the label ends before the scrollbar column: {hit:?}"
    );
    let glyph = rows[usize::from(hit.row)]
        .chars()
        .nth(bar_column)
        .expect("the row keeps its scrollbar column");
    assert!(
        matches!(glyph, '│' | '┃' | '█'),
        "the scrollbar keeps its cell: {glyph:?}"
    );
}

#[test]
fn a_left_press_on_the_jump_to_latest_label_scrolls_to_the_end() {
    let hit = Some(JumpToLatestHit {
        row: 18,
        column: 10,
        width: 9,
    });
    let mut app = scrollable_app();
    app.scroll_from_bottom = 5;

    let on_label = mouse_event(MouseEventKind::Down(MouseButton::Left), 18, 12);
    assert!(jump_to_latest_press(&mut app, hit, on_label));
    assert_eq!(
        app.scroll_from_bottom, 0,
        "the press follows the newest output"
    );

    app.scroll_from_bottom = 5;
    let beside = mouse_event(MouseEventKind::Down(MouseButton::Left), 18, 20);
    assert!(
        !jump_to_latest_press(&mut app, hit, beside),
        "a press beside the label falls through to the transcript"
    );
    assert_eq!(app.scroll_from_bottom, 5);
    assert!(!jump_to_latest_press(&mut app, None, on_label));
}

#[test]
fn a_copy_confirmation_flashes_between_the_tab_strip_and_the_document() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    let plain = frame_rows(&draw_frame_buffer(&app, &tabs, 80, 24), 80, 24);

    app.handle_worker_event(UiEvent::ClipboardCopyFinished {
        text: "draft".to_owned(),
        truncated: false,
        system_error: None,
        source: ClipboardCopySource::TranscriptSelection,
    });
    assert_eq!(
        app.flash.as_ref().expect("the copy flashes").message,
        "Copied!"
    );

    let buffer = draw_frame_buffer(&app, &tabs, 80, 24);
    let rows = frame_rows(&buffer, 80, 24);
    let label = " Copied! ";
    let column = 80 - display_width(label);
    assert!(
        !rows[0].contains("Copied!"),
        "the pinned tab strip keeps row 0"
    );
    assert!(
        rows[1].ends_with(label),
        "the flash takes row 1: {:?}",
        rows[1]
    );
    assert_eq!(
        plain[1].chars().take(column).collect::<String>(),
        rows[1].chars().take(column).collect::<String>(),
        "the cells left of the flash keep the document they painted"
    );
    assert!(
        buffer[(column as u16, 1)]
            .modifier
            .contains(Modifier::REVERSED),
        "the flash is reverse video"
    );
}

#[test]
fn a_failed_copy_flashes_copy_failed_and_the_flash_expires() {
    let mut app = test_app();
    app.report_clipboard_copy("Could not copy the selection".to_owned(), false);
    assert_eq!(app.status, "Could not copy the selection");
    assert_eq!(
        app.flash.as_ref().expect("the failure flashes").message,
        "Copy failed"
    );

    let now = Instant::now();
    assert!(
        !app.expire_flash(now),
        "a fresh flash stays for its full second"
    );
    assert!(app.expire_flash(now + CLIPBOARD_FLASH_DURATION + Duration::from_millis(1)));
    assert!(app.flash.is_none(), "the expired flash is dropped");
}

#[test]
fn the_copy_flash_stays_on_top_of_an_open_overlay() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.show_todos = true;
    app.set_flash(CLIPBOARD_COPIED_FLASH, CLIPBOARD_FLASH_DURATION);

    let rows = frame_rows(&draw_frame_buffer(&app, &tabs, 80, 24), 80, 24);
    assert!(
        rows[1].ends_with(" Copied! "),
        "the flash is the last layer over the TODO panel: {:?}",
        rows[1]
    );
}

fn model_picker_state(count: usize) -> ModelPicker {
    let items = (0..count)
        .map(|index| PromptAutocompleteItem {
            value: format!("test-provider/model-{index}"),
            label: format!("model {index}"),
            description: format!("Model {index}"),
            is_directory: false,
        })
        .collect::<Vec<_>>();
    // An empty query orders every model by the provider and the lowercased value.
    let mut filtered = (0..items.len()).collect::<Vec<_>>();
    filtered.sort_by_key(|index| items[*index].value.to_lowercase());
    ModelPicker {
        items,
        query: LineEditor::default(),
        filtered,
        selected: 0,
    }
}

fn session_picker_state() -> SessionPicker {
    SessionPicker::new(Vec::new(), None, None)
}

fn settings_picker_state() -> SettingsPicker {
    SettingsPicker {
        items: Vec::new(),
        selected: 0,
    }
}

/// The screen row the first row containing `marker` paints on.
fn picker_row(rows: &[String], marker: &str) -> usize {
    rows.iter()
        .position(|row| row.contains(marker))
        .unwrap_or_else(|| panic!("the row {marker:?} is painted: {rows:?}"))
}

/// The rows the editor box draws, in row order: its top border, its input rows and its bottom
/// border.
fn editor_box_rows(rows: &[String]) -> (usize, usize) {
    let rule = "─".repeat(80);
    let bottom = rows
        .iter()
        .rposition(|row| row.trim_end() == rule)
        .expect("the editor draws a rule for its bottom border");
    let top = rows[..bottom]
        .iter()
        .rposition(|row| row.trim_end() == rule)
        .expect("the editor draws a rule for its top border");
    (top, bottom)
}

#[test]
fn the_open_search_floats_in_the_top_right_without_moving_the_dock() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    let (closed_rows, closed) = draw_rows(&app, &tabs, 80, 24);

    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("alpha", 5),
        matches: vec![search_match_on_row(0)],
        current: 0,
        ..TranscriptSearch::new()
    });
    let (open_rows, open) = draw_rows(&app, &tabs, 80, 24);

    assert_eq!(
        open.painted_rows, closed.painted_rows,
        "the box floats, so it takes no dock row"
    );
    // 40% of 80 columns is under the 32-column floor, and the box sits one column in from the
    // right edge: columns 47..=78 of rows 1..=3.
    assert_eq!(
        open_rows[1].chars().nth(47),
        Some('┌'),
        "{:?}",
        open_rows[1]
    );
    assert_eq!(
        open_rows[1].chars().nth(78),
        Some('┐'),
        "{:?}",
        open_rows[1]
    );
    assert_eq!(
        open_rows[2].chars().nth(47),
        Some('│'),
        "{:?}",
        open_rows[2]
    );
    assert!(
        open_rows[2].contains("alpha") && open_rows[2].contains("1/1"),
        "the box carries the query and the counter: {:?}",
        open_rows[2]
    );
    assert_eq!(
        open_rows[3].chars().nth(47),
        Some('└'),
        "{:?}",
        open_rows[3]
    );
    for row in 1..=3 {
        assert_eq!(
            open_rows[row].chars().take(47).collect::<String>(),
            closed_rows[row].chars().take(47).collect::<String>(),
            "the document beside the box keeps row {row}"
        );
    }
    assert!(
        !closed_rows.iter().any(|row| row.contains('┌')),
        "no box while the search is closed"
    );
    assert_eq!(
        open_rows[4..],
        closed_rows[4..],
        "neither the editor nor the footer moves for the box"
    );
}

#[test]
fn the_transcript_owns_the_row_the_bottom_rule_used_to_hold() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let (editor_top, _) = editor_box_rows(&rows);

    assert_eq!(
        drawn.painted_rows + 1,
        editor_top,
        "the transcript runs down to the row above the editor's top border"
    );
    assert!(
        !rows[1..editor_top]
            .iter()
            .any(|row| row.trim_end() == "─".repeat(80)),
        "no constant rule sits between the transcript and the editor: {rows:?}"
    );
}

/// Asserts one picker case opens inside the dock and keeps its rows while the history scrolls.
fn assert_picker_is_docked(tabs: &[Tab], label: &str, marker: &str, open: fn(&mut App)) {
    let mut app = scrollable_app();
    let (closed_rows, closed) = draw_rows(&app, tabs, 80, 24);

    open(&mut app);
    assert!(
        app.transcript_overlay_blocks_selection(),
        "{label}: the docked panel keeps the transcript unselectable"
    );
    let (rows, drawn) = draw_rows(&app, tabs, 80, 24);
    let dock_rows = closed.painted_rows - drawn.painted_rows;
    let dock_start = drawn.painted_rows + 1;
    assert!(
        dock_rows > 1,
        "{label}: the picker rows come out of the transcript window: {dock_rows}"
    );
    let border = rows[dock_start].trim();
    assert_eq!(
        border.chars().count(),
        78,
        "{label}: the picker opens on a content-width top border: {rows:?}"
    );
    assert!(
        border.chars().all(|ch| ch == '─'),
        "{label}: the first dock row is the top border: {rows:?}"
    );
    assert_eq!(
        picker_row(&rows, marker),
        dock_start + 1,
        "{label}: the title follows the top border: {rows:?}"
    );
    assert_eq!(
        editor_box_rows(&rows).0,
        dock_start + dock_rows,
        "{label}: the picker ends on the row above the editor: {rows:?}"
    );
    assert!(
        drawn.transcript.rows.is_empty(),
        "{label}: the panel rows are not selectable transcript rows"
    );
    assert_eq!(
        transcript_press(
            &drawn.transcript,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                dock_start.min(usize::from(u16::MAX)) as u16,
                0
            )
        ),
        TranscriptPress::Nothing,
        "{label}: a press on the panel starts no transcript selection"
    );

    let scrolled_by = 4;
    app.scroll_from_bottom = scrolled_by;
    let (scrolled_rows, scrolled) = draw_rows(&app, tabs, 80, 24);
    assert_eq!(
        scrolled.painted_rows, drawn.painted_rows,
        "{label}: the window keeps its rows while the history scrolls"
    );
    assert_eq!(
        picker_row(&scrolled_rows, marker),
        dock_start + 1,
        "{label}: the panel keeps its screen row: {scrolled_rows:?}"
    );
    for offset in 0..dock_rows {
        assert_eq!(
            scrolled_rows[dock_start + offset],
            rows[dock_start + offset],
            "{label}: docked row {offset} does not move with the history"
        );
    }
    assert_eq!(
        scrolled_rows[1 + scrolled_by],
        rows[1],
        "{label}: the history scrolled under the fixed panel"
    );

    app.scroll_from_bottom = 0;
    app.model_picker = None;
    app.session_picker = None;
    app.settings_picker = None;
    let (restored_rows, restored) = draw_rows(&app, tabs, 80, 24);
    assert_eq!(
        restored.painted_rows, closed.painted_rows,
        "{label}: closing the picker gives its rows back to the transcript"
    );
    assert_eq!(
        restored_rows, closed_rows,
        "{label}: closing the picker restores the layout"
    );
}

#[test]
fn an_open_picker_docks_above_the_editor_and_ignores_the_history_scroll() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    assert_picker_is_docked(&tabs, "model", "Select model", |app| {
        app.model_picker = Some(model_picker_state(0));
    });
    assert_picker_is_docked(&tabs, "session", "Resume Session (All)", |app| {
        app.session_picker = Some(session_picker_state());
    });
    assert_picker_is_docked(&tabs, "settings", "Settings", |app| {
        app.settings_picker = Some(settings_picker_state());
    });
}

#[test]
fn a_tall_picker_clips_to_the_rows_above_the_editor() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(10));
    let footer = widgets::footer::footer_lines(&app, &tabs, 0, 80);
    let (pwd, stats) = (footer[0].to_string(), footer[1].to_string());
    let rule = "─".repeat(80);

    // 24 rows hold the whole picker: the top border, the header, the scope warning, the filter,
    // ten items, the model name row, the hint row and the bottom border; the dock clips the
    // trailing blank row.
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let (editor_top, _) = editor_box_rows(&rows);
    assert_eq!(picker_row(&rows, "Select model"), drawn.painted_rows + 2);
    assert_eq!(
        editor_top - (drawn.painted_rows + 1),
        17,
        "the whole picker takes its content rows and both borders: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("type filter")),
        "the picker keeps its hint row: {rows:?}"
    );

    // 12 rows hold five dock rows: the top border, the title, the scope warning, the filter and
    // the first item, clipped from the bottom above the editor.
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 12);
    assert_eq!(drawn.painted_rows, 1, "the history keeps one row");
    assert_eq!(picker_row(&rows, "Select model"), 3);
    assert_eq!(
        editor_box_rows(&rows).0,
        7,
        "the editor's top border: {rows:?}"
    );
    assert_eq!(rows[7].trim_end(), rule);
    assert!(
        !rows.iter().any(|row| row.contains("type filter")),
        "the clipped rows never reach the hint or the footer: {rows:?}"
    );
    assert_eq!(rows[10].trim_end(), pwd.trim_end());
    assert_eq!(rows[11].trim_end(), stats.trim_end());

    // 8 rows hold the top border alone.
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 8);
    assert_eq!(drawn.painted_rows, 1);
    assert_eq!(
        rows[2].trim(),
        "─".repeat(78),
        "the top border is the only picker row: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("Select model")),
        "only the top border fits: {rows:?}"
    );
    assert_eq!(rows[6].trim_end(), pwd.trim_end());
    assert_eq!(rows[7].trim_end(), stats.trim_end());
}

#[test]
fn a_picker_yields_the_dock_when_no_row_is_left_above_the_editor() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(10));

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 6);

    assert_eq!(
        drawn.painted_rows, 1,
        "the transcript keeps its one row above the editor"
    );
    assert!(
        !rows.iter().any(|row| row.contains("Select model")),
        "the docked picker leaves the screen rather than covering the editor: {rows:?}"
    );
}

/// The action a mouse event at `row` produces once the picker hit test and then the key path
/// have seen it, `None` when no picker took the event.
fn picker_mouse_action(
    app: &mut App,
    drawn: &DrawnRows,
    kind: MouseEventKind,
    row: u16,
) -> Option<Action> {
    match handle_picker_mouse(app, &drawn.picker, mouse_event(kind, row, 0)) {
        PickerMouseEvent::Ignored => None,
        PickerMouseEvent::Handled => Some(Action::None),
        PickerMouseEvent::Key(key) => Some(handle_key(app, key, 80)),
    }
}

/// The screen row of the picker row that selects `item`.
fn picker_item_row(drawn: &DrawnRows, item: usize) -> u16 {
    drawn
        .picker
        .items
        .iter()
        .find(|(_, row)| row.item == item)
        .map(|(row, _)| *row)
        .unwrap_or_else(|| panic!("no picker row selects item {item}"))
}

#[test]
fn the_wheel_over_a_picker_moves_its_selection_and_not_the_transcript() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(4));
    app.scroll_from_bottom = 2;
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let panel = drawn.picker.panels[0];
    assert_eq!(panel.target, PickerMouseTarget::Model);

    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, MouseEventKind::ScrollDown, panel.first),
        Some(Action::None)
    ));
    let picker = app
        .model_picker
        .as_ref()
        .expect("the wheel keeps the picker open");
    assert_eq!(
        picker.selected, 1,
        "a wheel tick moves the selection one row"
    );
    assert_eq!(
        app.scroll_from_bottom, 2,
        "the wheel over the picker leaves the transcript where it was"
    );
    assert!(
        app.transcript_selection.is_none(),
        "the picker wheel starts no transcript selection"
    );

    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, MouseEventKind::ScrollUp, panel.last),
        Some(Action::None)
    ));
    assert_eq!(
        app.model_picker.as_ref().expect("open").selected,
        0,
        "the wheel walks the selection back up"
    );
    assert_eq!(
        app.scroll_from_bottom, 2,
        "no wheel tick reached the transcript"
    );

    assert!(
        picker_mouse_action(
            &mut app,
            &drawn,
            MouseEventKind::ScrollDown,
            panel.first - 1
        )
        .is_none(),
        "a wheel off the picker panel keeps the transcript scrolling"
    );
    assert_eq!(app.model_picker.as_ref().expect("open").selected, 0);
}

#[test]
fn a_press_on_a_picker_row_selects_it() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(5));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);

    assert!(matches!(
        picker_mouse_action(
            &mut app,
            &drawn,
            MouseEventKind::Down(MouseButton::Left),
            picker_item_row(&drawn, 3)
        ),
        Some(Action::None)
    ));
    let picker = app
        .model_picker
        .as_ref()
        .expect("the press keeps the picker open");
    assert_eq!(picker.selected, 3, "the press selects the row it lands on");
    assert!(
        app.transcript_selection.is_none(),
        "a press on a picker row selects no transcript text"
    );
}

#[test]
fn a_second_press_on_the_selected_row_activates_the_picker() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let press = MouseEventKind::Down(MouseButton::Left);

    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(3));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let row = picker_item_row(&drawn, 2);
    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, press, row),
        Some(Action::None)
    ));
    assert!(
        matches!(
            picker_mouse_action(&mut app, &drawn, press, row),
            Some(Action::SelectModel(value)) if value == "test-provider/model-2"
        ),
        "the second press runs the confirm key of the selected model row"
    );

    let alpha = SessionId::new();
    let beta = SessionId::new();
    let mut app = scrollable_app();
    app.session_picker = Some(session_picker_with(
        vec![
            session_item(alpha, "alpha notes", None),
            session_item(beta, "beta notes", None),
        ],
        None,
    ));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let row = picker_item_row(&drawn, 1);
    let resumed = {
        let picker = app.session_picker.as_ref().expect("open");
        filtered_session_picker_items(
            &picker.items,
            &picker.query,
            picker.scope,
            picker.current_dir.as_deref(),
            picker.sort,
            picker.named_only,
        )[1]
        .id
    };
    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, press, row),
        Some(Action::None)
    ));
    assert!(
        matches!(
            picker_mouse_action(&mut app, &drawn, press, row),
            Some(Action::ResumeTab(session)) if session == resumed
        ),
        "the second press resumes the selected session"
    );

    let mut app = scrollable_app();
    app.settings_picker = Some(SettingsPicker {
        items: vec![SettingsRow::ThinkingLevel, SettingsRow::TuiMode],
        selected: 0,
    });
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let row = picker_item_row(&drawn, 1);
    assert!(matches!(
        picker_mouse_action(&mut app, &drawn, press, row),
        Some(Action::None)
    ));
    assert!(
        matches!(
            picker_mouse_action(&mut app, &drawn, press, row),
            Some(Action::Settings(SettingsRow::TuiMode))
        ),
        "the second press changes the selected setting"
    );
}

#[test]
fn a_press_off_the_picker_rows_keeps_the_transcript_path() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    // A closed picker leaves no hits, so every press reaches the transcript as before.
    let app = scrollable_app();
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        drawn.picker.panels.is_empty(),
        "no panel hit without a picker"
    );
    assert!(drawn.picker.items.is_empty(), "no row hit without a picker");
    let row = drawn.transcript.first_row;
    assert!(
        matches!(
            transcript_press(
                &drawn.transcript,
                mouse_event(MouseEventKind::Down(MouseButton::Left), row, 1)
            ),
            TranscriptPress::Selection(_)
        ),
        "a transcript press still starts a selection"
    );

    // A picker only takes the presses on its item rows: the bottom border keeps the transcript
    // path, and a press there changes no selection.
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(3));
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let panel = drawn.picker.panels[0];
    assert!(matches!(
        handle_picker_mouse(
            &mut app,
            &drawn.picker,
            mouse_event(MouseEventKind::Down(MouseButton::Left), panel.last, 0)
        ),
        PickerMouseEvent::Ignored
    ));
    assert_eq!(app.model_picker.as_ref().expect("open").selected, 0);
    assert!(
        !drawn.picker.items.iter().any(|(row, _)| *row == panel.last),
        "the bottom border is not an item row"
    );
}

#[test]
fn a_press_does_not_confirm_a_session_delete() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let alpha = SessionId::new();
    let mut picker = session_picker_with(vec![session_item(alpha, "alpha notes", None)], None);
    // The delete confirmation's Enter deletes the session, so the press keeps away from it.
    picker.pending_delete = Some(alpha);
    let mut app = scrollable_app();
    app.session_picker = Some(picker);
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);

    assert!(
        picker_mouse_action(
            &mut app,
            &drawn,
            MouseEventKind::Down(MouseButton::Left),
            picker_item_row(&drawn, 0)
        )
        .is_none(),
        "a press while the delete is confirmed is not the picker's"
    );
    assert_eq!(
        app.session_picker
            .as_ref()
            .expect("the picker stays open")
            .pending_delete,
        Some(alpha)
    );
}

#[test]
fn the_picker_hits_record_what_a_second_press_does() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let activate = |app: &mut App| {
        let (_, drawn) = draw_rows(app, &tabs, 80, 24);
        drawn.picker.items[0].1.activate
    };

    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(2));
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Select,
        "the model row applies its model"
    );

    let mut app = scrollable_app();
    app.settings_picker = Some(SettingsPicker {
        items: vec![SettingsRow::ThinkingLevel],
        selected: 0,
    });
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Toggle,
        "a settings row flips its value"
    );

    let mut app = scrollable_app();
    app.scoped_models_editor = Some(ScopedModelsEditor {
        items: vec![ScopedModelsEditorItem {
            provider: "test".to_owned(),
            model_id: "model-1".to_owned(),
            key: scoped_model_key("test", "model-1"),
            name: String::new(),
            current: false,
        }],
        selected: 0,
        enabled_ids: None,
        dirty: false,
    });
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Toggle,
        "a model scope row toggles its model"
    );

    let mut app = scrollable_app();
    app.thinking_picker = Some(ThinkingPicker {
        items: vec![PromptAutocompleteItem {
            value: "off".to_owned(),
            label: "off".to_owned(),
            description: "No reasoning".to_owned(),
            is_directory: false,
        }],
        selected: 0,
    });
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Select,
        "a thinking row applies its level"
    );

    let mut app = scrollable_app();
    app.theme_picker = Some(ThemePicker {
        items: vec![theme::active_setting()],
        selected: 0,
    });
    assert_eq!(
        activate(&mut app),
        PickerMouseActivate::Select,
        "a theme row saves its theme"
    );
}

#[test]
fn the_picker_hits_follow_the_rows_the_frame_paints() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = scrollable_app();
    app.model_picker = Some(model_picker_state(20));

    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let panel = drawn.picker.panels[0];
    assert_eq!(
        drawn
            .picker
            .items
            .iter()
            .map(|(_, row)| row.item)
            .collect::<Vec<_>>(),
        (0..10).collect::<Vec<_>>(),
        "the frame records the ten rows its window shows"
    );
    assert_picker_rows_paint_their_items(&app, &rows, &drawn, panel);

    // A selection at the end of the list scrolls the window, and the hits move with it.
    app.model_picker.as_mut().expect("open").selected = 19;
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(
        drawn
            .picker
            .items
            .iter()
            .map(|(_, row)| row.item)
            .collect::<Vec<_>>(),
        (10..20).collect::<Vec<_>>(),
        "the hits follow the scrolled window"
    );
    assert_picker_rows_paint_their_items(&app, &rows, &drawn, panel);
}

/// Asserts every model picker hit row paints the model its item index stands for.
fn assert_picker_rows_paint_their_items(
    app: &App,
    rows: &[String],
    drawn: &DrawnRows,
    panel: PickerMousePanel,
) {
    let picker = app.model_picker.as_ref().expect("the model picker is open");
    let filtered = filtered_model_picker_items(
        &picker.items,
        &picker.query,
        app.model_picker_scope,
        &app.scoped_models,
        app.current_model_value.as_deref(),
        app.default_model_value.as_deref(),
    );
    for (row, picker_row) in &drawn.picker.items {
        assert!(
            (panel.first..=panel.last).contains(row),
            "row {row} is inside the panel"
        );
        let (_, model_id) = model_picker_identity(&filtered[picker_row.item].value);
        assert!(
            rows[usize::from(*row)].contains(&format!("{model_id} ")),
            "row {row} paints {model_id}: {:?}",
            rows[usize::from(*row)]
        );
    }
}

#[test]
fn the_footer_keeps_two_rows_until_the_terminal_has_room_for_one() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    let footer = widgets::footer::footer_lines(&app, &tabs, 0, 80);
    let pwd = footer[0].to_string();
    let stats = footer[1].to_string();

    for height in [24u16, 12, 8, 6] {
        let (rows, _) = draw_rows(&app, &tabs, 80, height);
        let last = usize::from(height) - 1;
        assert_eq!(
            rows[last - 1].trim_end(),
            pwd.trim_end(),
            "a {height}-row terminal keeps the pwd row above the last row"
        );
        assert_eq!(
            rows[last].trim_end(),
            stats.trim_end(),
            "a {height}-row terminal keeps the stats row on the last row"
        );
    }

    let (rows, _) = draw_rows(&app, &tabs, 80, 5);
    assert_eq!(
        rows[4].trim_end(),
        pwd.trim_end(),
        "a five-row terminal keeps the pwd row and drops the stats row: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains(&stats)),
        "the stats row is the one the footer shrinks away: {rows:?}"
    );

    let (rows, _) = draw_rows(&app, &tabs, 80, 4);
    assert!(
        !rows.iter().any(|row| row.contains(&pwd)),
        "under five rows the footer is gone: {rows:?}"
    );
}

#[test]
fn the_input_keeps_five_rows_and_grows_to_a_third_of_the_terminal() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.prompt = (0..30)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.cursor = app.prompt.len();

    for (height, expected) in [(24u16, 8usize), (12, 5)] {
        let (rows, _) = draw_rows(&app, &tabs, 80, height);
        let visible = rows.iter().filter(|row| row.contains("line ")).count();
        assert_eq!(
            visible, expected,
            "a {height}-row terminal shows {expected} input rows: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("line 29")),
            "the cursor row stays visible in a {height}-row terminal"
        );
    }
}

#[test]
fn a_click_on_the_prompt_places_the_cursor_at_its_cell() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("one\ntwo".to_owned());
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let editor = drawn
        .editor_input
        .expect("the editing frame reports its input rows");
    assert!(
        !editor.contains(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            editor.first_row.saturating_sub(1),
            u16::try_from(editor.padding + 2).expect("a narrow padding"),
        )),
        "a press on the row above the input is not an input cell"
    );

    let first_line = mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        editor.first_row,
        u16::try_from(editor.padding + 2).expect("a narrow padding"),
    );
    app.place_prompt_cursor(editor, first_line);
    assert_eq!(app.cursor, 2, "the click maps to the first line's column");

    let second_line = mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        editor.first_row + 1,
        u16::try_from(editor.padding + 2).expect("a narrow padding"),
    );
    app.place_prompt_cursor(editor, second_line);
    assert_eq!(
        app.cursor, 6,
        "the click maps through the newline to the second line"
    );
}

#[test]
fn editor_mouse_press_and_drag_selects_prompt_text() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.copy_on_select = true;
    app.set_prompt("hello world".to_owned());
    let (_, drawn) = draw_rows(&app, &tabs, 80, 24);
    let editor = drawn
        .editor_input
        .expect("the editing frame reports its input rows");

    let press = mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        editor.first_row,
        u16::try_from(editor.padding).expect("the padding fits a column"),
    );
    app.begin_prompt_selection(editor, press);
    assert_eq!(app.cursor, 0, "the press places the cursor at its cell");
    assert_eq!(
        app.prompt_selection,
        Some(PromptSelection {
            anchor: 0,
            cursor: 0,
            dragged: false,
        })
    );

    let drag = mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        editor.first_row,
        u16::try_from(editor.padding + 5).expect("the column fits"),
    );
    assert!(app.apply_prompt_selection_drag(editor, drag));
    assert_eq!(
        app.prompt_selection,
        Some(PromptSelection {
            anchor: 0,
            cursor: 5,
            dragged: true,
        })
    );
    assert_eq!(app.selected_prompt_text().as_deref(), Some("hello"));
    assert_eq!(
        app.apply_prompt_selection_release().as_deref(),
        Some("hello")
    );
    assert_eq!(
        app.prompt_selection,
        Some(PromptSelection {
            anchor: 0,
            cursor: 5,
            dragged: true,
        }),
        "the copy leaves the selection highlighted"
    );
}

#[test]
fn prompt_selection_highlights_the_dragged_range_with_selected_bg() {
    init_test_theme();
    let layout = layout_prompt_input("hello world", 0, 80);
    let selection = PromptSelection {
        anchor: 0,
        cursor: 5,
        dragged: true,
    };
    let rows =
        crate::widgets::composer::prompt_rows(&layout, 1, 80, Some(("hello world", &selection)));
    let selected = theme::bg("selectedBg").bg;
    let mut column = 0usize;
    for span in &rows[0].spans {
        for _ in 0..display_width(&span.content) {
            if column < 5 {
                assert_eq!(span.style.bg, selected, "column {column} is selected");
            } else {
                assert_ne!(span.style.bg, selected, "column {column} is not selected");
            }
            column += 1;
        }
    }
}

#[test]
fn prompt_selection_click_without_drag_ends_the_selection() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("hello".to_owned());
    app.prompt_selection = Some(PromptSelection {
        anchor: 2,
        cursor: 2,
        dragged: false,
    });

    assert_eq!(
        app.apply_prompt_selection_release(),
        None,
        "a press and release without motion copies nothing"
    );
    assert_eq!(
        app.prompt_selection, None,
        "the plain click that placed the cursor leaves no selection"
    );
}

#[test]
fn prompt_selection_is_cleared_by_keyboard_editing() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.set_prompt("hello".to_owned());
    let selection = PromptSelection {
        anchor: 0,
        cursor: 3,
        dragged: true,
    };
    app.prompt_selection = Some(selection);

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.prompt_selection, None, "an edit drops the highlight");

    app.prompt_selection = Some(selection);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.prompt_selection, None, "Esc drops the highlight");
}

#[test]
fn prompt_selection_stays_highlighted_when_copy_on_select_is_off() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.copy_on_select = false;
    app.set_prompt("hello world".to_owned());
    let selection = PromptSelection {
        anchor: 0,
        cursor: 5,
        dragged: true,
    };
    app.prompt_selection = Some(selection);

    assert_eq!(
        app.apply_prompt_selection_release(),
        None,
        "copy-on-select off copies nothing on release"
    );
    assert_eq!(
        app.prompt_selection,
        Some(selection),
        "the selection stays for Ctrl+X to copy"
    );
}

#[test]
fn ctrl_x_copies_the_prompt_selection_when_copy_on_select_is_off() {
    let mut app = test_app();
    app.state = RunState::Editing;
    app.copy_on_select = false;
    app.set_prompt("hello world".to_owned());
    let selection = PromptSelection {
        anchor: 0,
        cursor: 5,
        dragged: true,
    };
    app.prompt_selection = Some(selection);

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            80
        ),
        Action::CopyPromptSelection
    ));
    assert_eq!(app.selected_prompt_text().as_deref(), Some("hello"));
    assert_eq!(
        app.prompt_selection,
        Some(selection),
        "the copy key leaves the highlight for another copy"
    );
}

#[test]
fn the_autocomplete_menu_paints_below_the_editor_box() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    let (closed_rows, _) = draw_rows(&app, &tabs, 80, 24);
    let (_, closed_bottom) = editor_box_rows(&closed_rows);

    let mut menu = crate::PromptAutocompleteMenu {
        items: Vec::new(),
        selected: 0,
    };
    for index in 0..3 {
        menu.items.push(crate::PromptAutocompleteItem {
            value: format!("value-{index}"),
            label: format!("label-{index}"),
            description: format!("description {index}"),
            is_directory: false,
        });
    }
    app.prompt_autocomplete_menu = Some(menu);
    let (rows, drawn) = draw_rows(&app, &tabs, 80, 24);
    let (top, bottom) = editor_box_rows(&rows);

    // The menu reserves its tallest size while open, so the box offset follows the
    // reservation rather than the number of candidates.
    let reserved = app.autocomplete_max_visible.max(1) + 1;
    assert_eq!(
        bottom + reserved,
        closed_bottom,
        "the box moves up by the rows the menu reserves"
    );
    assert_eq!(
        drawn.painted_rows + 1,
        top,
        "the transcript still ends on the row above the box"
    );
    // Shrinking the list must not move the box: that resize is what made the dock flicker.
    app.prompt_autocomplete_menu
        .as_mut()
        .expect("menu open")
        .items
        .truncate(1);
    let (one_row, _) = draw_rows(&app, &tabs, 80, 24);
    assert_eq!(
        editor_box_rows(&one_row).1,
        bottom,
        "one candidate reserves the same rows as three"
    );

    for index in 0..3 {
        assert!(
            rows[bottom + 1 + index].contains(&format!("label-{index}")),
            "menu item {index} paints under the bottom border: {:?}",
            rows[bottom + 1 + index]
        );
    }
    assert!(
        !rows[top + 1..bottom]
            .iter()
            .any(|row| row.contains("label-")),
        "the menu never paints inside the box: {rows:?}"
    );
}

#[test]
fn the_open_search_highlights_only_the_matched_columns_and_the_current_one_stronger() {
    init_test_theme();
    let mut app = test_app();
    app.last_transcript_text = TranscriptText::from_rows(vec![
        "alpha".to_owned(),
        "beta".to_owned(),
        "alphabet".to_owned(),
    ]);
    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("alp", 3),
        matches: vec![search_match(0, 0, 3), search_match(2, 0, 3)],
        current: 1,
        ..TranscriptSearch::new()
    });
    let (buffer, hits) = draw_transcript_window_with(
        &app,
        &text::raw_rows("alpha\nbeta\nalphabet"),
        20,
        6,
        6,
        1,
        false,
        ImageProtocol::Off,
    );

    assert_eq!(
        hits.transcript_text
            .expect("an open search reports the document text")
            .rows(),
        ["alpha", "beta", "alphabet"]
    );
    let match_bg = theme::bg("searchMatchBg")
        .bg
        .expect("the searchMatchBg token has a background");
    assert_eq!(
        buffer[(1, 0)].bg,
        match_bg,
        "the first matched column is highlighted"
    );
    assert_eq!(
        buffer[(3, 0)].bg,
        match_bg,
        "the last matched column is highlighted"
    );
    assert!(
        buffer[(1, 0)].modifier.contains(Modifier::UNDERLINED)
            && !buffer[(1, 0)].modifier.contains(Modifier::BOLD),
        "a non-current match is underlined but not bold"
    );
    assert_ne!(
        buffer[(4, 0)].bg,
        match_bg,
        "a column past the match keeps its own style"
    );
    assert!(
        !buffer[(4, 0)].modifier.contains(Modifier::UNDERLINED),
        "a column past the match is not underlined"
    );
    assert_ne!(
        buffer[(0, 0)].bg,
        match_bg,
        "the row's left pad is not part of the match"
    );
    assert_eq!(
        buffer[(1, 2)].bg,
        match_bg,
        "the current match is highlighted"
    );
    assert!(
        buffer[(1, 2)]
            .modifier
            .contains(Modifier::BOLD | Modifier::REVERSED)
            && !buffer[(1, 2)].modifier.contains(Modifier::UNDERLINED),
        "the current match is bold and inverse"
    );
    assert_ne!(
        buffer[(1, 1)].bg,
        match_bg,
        "an unmatched row keeps its own style"
    );

    app.search = Some(TranscriptSearch {
        editor: LineEditor::at("zzz", 3),
        matches: Vec::new(),
        current: 0,
        ..TranscriptSearch::new()
    });
    let (plain, _) = draw_transcript_window_with(
        &app,
        &text::raw_rows("alpha\nbeta\nalphabet"),
        20,
        6,
        6,
        1,
        false,
        ImageProtocol::Off,
    );
    assert_ne!(
        plain[(1, 0)].bg,
        match_bg,
        "a search without matches highlights nothing"
    );
}

fn column_symbols(buffer: &ratatui::buffer::Buffer, column: u16) -> String {
    (0..buffer.area.height)
        .map(|row| buffer[(column, row)].symbol())
        .collect()
}

#[test]
fn an_overflowing_transcript_draws_the_scrollbar_in_the_right_margin_after_a_scroll() {
    init_test_theme();
    let mut app = test_app();
    app.transcript_scroll_activity = Some(Instant::now());

    let bottom = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 1);
    assert_eq!(column_symbols(&bottom, 19), "││││┃┃");
    assert_eq!(bottom[(0, 0)].symbol(), " ", "the left output padding");
    assert_eq!(bottom[(1, 0)].symbol(), "l");
    assert_eq!(bottom[(18, 0)].symbol(), " ", "the right output padding");

    app.scroll_from_bottom = 14;
    let top = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 1);
    assert_eq!(column_symbols(&top, 19), "┃┃││││");
    assert_eq!(top[(1, 0)].symbol(), "l");
}

#[test]
fn a_dragged_scrollbar_thumb_uses_the_active_glyph() {
    init_test_theme();
    let mut app = test_app();
    app.transcript_scroll_activity = Some(Instant::now());
    app.transcript_scrollbar_drag = true;

    let buffer = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 1);

    assert_eq!(column_symbols(&buffer, 19), "││││██");
}

#[test]
fn a_transcript_that_fits_leaves_the_right_margin_blank() {
    init_test_theme();
    let app = test_app();

    let buffer = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(3)), 20, 6, 6, 1);

    assert_eq!(column_symbols(&buffer, 19), "      ");
    assert_eq!(buffer[(1, 0)].symbol(), "l");
}

#[test]
fn always_draws_the_scrollbar_at_the_right_edge_without_output_padding() {
    init_test_theme();
    let mut app = test_app();
    app.scrollbar_mode = preferences::ScrollbarMode::Always;

    let buffer = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 0);

    assert_eq!(
        column_symbols(&buffer, 19),
        "││││┃┃",
        "always keeps its column even when the output padding leaves no margin"
    );
}

#[test]
fn auto_covers_the_last_content_column_without_output_padding() {
    init_test_theme();
    let body = text::raw_rows(&"x".repeat(200));
    let mut app = test_app();

    let hidden = draw_transcript_window(&app, &body, 20, 6, 6, 0);
    assert_eq!(
        column_symbols(&hidden, 19),
        "xxxxxx",
        "without recent activity the rows own the last column"
    );

    app.transcript_scroll_activity = Some(Instant::now());
    let shown = draw_transcript_window(&app, &body, 20, 6, 6, 0);
    assert_eq!(
        column_symbols(&shown, 19),
        "│││┃┃┃",
        "the auto track paints over the last content column instead of reserving one"
    );
    assert_eq!(
        shown[(18, 0)].symbol(),
        "x",
        "the text keeps the column beside it"
    );
}

#[test]
fn always_reserves_one_wrap_column_and_auto_does_not() {
    assert_eq!(
        transcript_output_width(80, 1, preferences::ScrollbarMode::Auto),
        78
    );
    assert_eq!(
        transcript_output_width(80, 1, preferences::ScrollbarMode::Always),
        77,
        "always takes its column out of the wrap width"
    );
    assert_eq!(
        transcript_output_width(80, 0, preferences::ScrollbarMode::Always),
        79
    );
    assert_eq!(
        transcript_output_width(80, 0, preferences::ScrollbarMode::Auto),
        80
    );
    assert_eq!(
        transcript_output_width(1, 0, preferences::ScrollbarMode::Always),
        1,
        "a one-column area keeps a usable wrap width"
    );
}

#[test]
fn the_auto_scrollbar_activity_expires_after_the_hide_delay() {
    let mut app = test_app();
    let now = Instant::now();
    app.mark_transcript_scroll(now);

    assert!(!app.expire_transcript_scroll_activity(now + Duration::from_millis(999)));
    assert!(app.transcript_scroll_activity.is_some());
    assert!(app.expire_transcript_scroll_activity(now + widgets::scrollbar::AUTO_HIDE_DELAY));
    assert!(app.transcript_scroll_activity.is_none());
    assert!(!app.expire_transcript_scroll_activity(now + Duration::from_secs(2)));
}

#[test]
fn mouse_tracking_reports_every_pointer_move_outside_a_multiplexer() {
    assert_eq!(
        mouse_tracking_sequence(false, false, false, "xterm-256color"),
        "\x1b[?1003h\x1b[?1002h",
        "all-motion tracking turns on so the hover sees every cell"
    );
}

#[test]
fn mouse_tracking_turns_all_motion_off_on_exit() {
    assert_eq!(MOUSE_TRACKING_OFF, "\x1b[?1003l");
}

#[test]
fn a_terminal_multiplexer_keeps_button_mouse_tracking() {
    for (tmux, zellij, sty, term) in [
        (true, false, false, "xterm-256color"),
        (false, true, false, "xterm-256color"),
        (false, false, true, "xterm-256color"),
        (false, false, false, "tmux-256color"),
        (false, false, false, "screen-256color"),
    ] {
        assert_eq!(
            mouse_tracking_sequence(tmux, zellij, sty, term),
            "\x1b[?1003l\x1b[?1002h",
            "{term} forwards every motion report to its own panes, so 1003 stays off"
        );
    }
}

fn hover_test_rows() -> TranscriptRows {
    TranscriptRows {
        first_row: 0,
        first_line: 0,
        left_pad: 0,
        width: 10,
        rows: vec![" row ".to_owned()],
        scrollbar: Some(TranscriptScrollbar {
            column: 9,
            first_row: 0,
            rows: 6,
            thumb_start: 0,
            thumb_rows: 2,
            max_offset: 30,
            scroll: TranscriptScroll::Transcript,
        }),
        ..Default::default()
    }
}

#[test]
fn a_mouse_move_only_updates_the_hover_cell() {
    let mut app = test_app();
    app.scroll_from_bottom = 3;
    let rows = hover_test_rows();

    set_pointer(&mut app, &rows, Some((4, 2)));

    assert_eq!(app.pointer, Some((4, 2)));
    assert!(
        app.transcript_selection.is_none(),
        "a pointer move starts no selection"
    );
    assert!(
        !app.transcript_scrollbar_drag,
        "a pointer move grabs nothing"
    );
    assert_eq!(
        app.scroll_from_bottom, 3,
        "a pointer move leaves the scroll offset alone"
    );
    assert!(
        app.transcript_scroll_activity.is_none(),
        "moving over the rows starts no hide delay"
    );
}

#[test]
fn a_mouse_move_that_stays_in_its_cell_repaints_nothing() {
    let mut app = test_app();
    app.pointer = Some((4, 2));

    assert!(repeats_pointer_cell(
        &Event::Mouse(mouse_event(MouseEventKind::Moved, 2, 4)),
        &app
    ));
    assert!(!repeats_pointer_cell(
        &Event::Mouse(mouse_event(MouseEventKind::Moved, 3, 4)),
        &app
    ));
    assert!(
        !repeats_pointer_cell(&Event::Mouse(left_drag(2, 4)), &app),
        "a drag repeats through its own check"
    );
}

#[test]
fn hovering_the_scrollbar_shows_auto_without_a_scroll() {
    init_test_theme();
    let mut app = test_app();
    let body = text::raw_rows(&"line\n".repeat(20));

    let (_, hidden) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert!(
        hidden.transcript.scrollbar.is_none(),
        "without a scroll or a hover no track is drawn"
    );

    app.pointer = Some((19, 2));
    let (hovered, hits) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert_eq!(
        column_symbols(&hovered, 19),
        "││││┃┃",
        "the pointer on the track holds the auto track on screen"
    );
    assert!(
        hits.transcript.scrollbar.is_some(),
        "the hovered track reports the cells a press can grab"
    );

    app.pointer = Some((5, 2));
    let (_, left) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert!(
        left.transcript.scrollbar.is_none(),
        "off the track and past the activity window nothing is drawn"
    );
}

#[test]
fn leaving_a_hovered_scrollbar_keeps_auto_visible_for_the_hide_delay() {
    init_test_theme();
    let mut app = test_app();
    app.pointer = Some((19, 2));
    let body = text::raw_rows(&"line\n".repeat(20));
    let (_, hovered) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);

    set_pointer(&mut app, &hovered.transcript, Some((5, 2)));
    assert!(
        app.transcript_scroll_activity.is_some(),
        "leaving the track starts the hide delay a scroll gets"
    );
    let (_, lingering) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert!(
        lingering.transcript.scrollbar.is_some(),
        "the track stays for the delay after the pointer leaves"
    );

    let left = app
        .transcript_scroll_activity
        .expect("leaving the track marked activity");
    assert!(!app.expire_transcript_scroll_activity(left + Duration::from_millis(999)));
    assert!(app.expire_transcript_scroll_activity(left + widgets::scrollbar::AUTO_HIDE_DELAY));
    let (_, gone) =
        draw_transcript_window_with(&app, &body, 20, 6, 6, 1, false, ImageProtocol::Off);
    assert!(
        gone.transcript.scrollbar.is_none(),
        "once the delay expires the auto track fades"
    );
}

#[test]
fn program_status_reports_a_run_with_the_session_name() {
    let mut app = test_app();
    app.session_name = Some("Fix login".to_owned());
    assert_eq!(app.program_status(), ProgramStatus::idle());

    for state in [RunState::Running, RunState::Cancelling, RunState::Uncertain] {
        app.state = state;
        assert_eq!(
            app.program_status(),
            ProgramStatus::working(Some("Fix login"))
        );
    }
}

#[test]
fn program_status_reports_a_waiting_dialog_and_returns_to_the_run() {
    let mut app = test_app();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions.push_back(question_interaction());
    assert_eq!(
        app.program_status(),
        ProgramStatus::blocked(BlockedKind::Question, Some("Continue?"))
    );

    app.pending_interactions.clear();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions
        .push_back(UiInteractionRequest::Remote {
            id: 3,
            kind: InteractionKind::Permission {
                tool_name: "bash".to_owned(),
                input: json!({ "command": "ls" }),
            },
        });
    assert_eq!(
        app.program_status(),
        ProgramStatus::blocked(BlockedKind::Permission, Some("Permission required: bash"))
    );

    app.pending_interactions.clear();
    app.state = RunState::Running;
    assert_eq!(app.program_status(), ProgramStatus::working(None));
}

#[test]
fn program_status_reports_a_manual_compaction_and_its_result() {
    let mut app = test_app();
    app.manual_compaction_pending = true;
    assert_eq!(
        app.program_status(),
        ProgramStatus::working(Some("Compacting context"))
    );

    app.handle_worker_event(UiEvent::ManualCompactionFinished {
        command: "/compact".to_owned(),
        result: None,
        error: Some("No model configured\n{stack}".to_owned()),
        uncertain: false,
    });
    assert_eq!(
        app.program_status(),
        ProgramStatus::error(Some("No model configured"))
    );
}

#[test]
fn a_finished_prompt_reports_its_outcome_until_the_next_run() {
    let mut app = test_app();
    app.session_name = Some("Session".to_owned());
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::PromptFinished { error: None });
    assert_eq!(app.program_status(), ProgramStatus::done(Some("Session")));

    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::PromptFinished {
        error: Some("provider overloaded\n{stack}".to_owned()),
    });
    assert_eq!(
        app.program_status(),
        ProgramStatus::error(Some("provider overloaded"))
    );

    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::Interrupted);
    assert_eq!(app.program_status(), ProgramStatus::idle());
}

/// A 40x10 RGBA PNG: the thumbnail fills 36 columns and 9 pixel rows, so the preview paints
/// five rows of 36 half-block cells.
const PREVIEW_PNG: &[u8] = include_bytes!("../tests/fixtures/preview.png");

/// The ANSI an image tool result records for its thumbnail, around the fixture PNG.
fn preview_body() -> Vec<Line<'static>> {
    render_image_preview(&json!({
        "mimeType": "image/png",
        "data": STANDARD.encode(PREVIEW_PNG),
    }))
}

/// Every row of `buffer` as text, one entry per screen row.
fn frame_rows(buffer: &ratatui::buffer::Buffer, width: u16, height: u16) -> Vec<String> {
    (0..height)
        .map(|row| {
            (0..width)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
        })
        .collect()
}

fn row_symbols(buffer: &ratatui::buffer::Buffer, row: u16) -> String {
    (0..buffer.area.width)
        .map(|column| buffer[(column, row)].symbol())
        .collect()
}

#[test]
fn a_capable_terminal_gets_the_thumbnail_rectangle_as_an_image_placement() {
    init_test_theme();
    let app = test_app();
    let body = preview_body();
    let (buffer, hits) =
        draw_transcript_window_with(&app, &body, 40, 10, 10, 1, false, ImageProtocol::Kitty);
    let images = hits.images;

    assert_eq!(
        row_symbols(&buffer, 0),
        format!("{:<40}", " Image preview · image/png · 40×10")
    );
    assert_eq!(images.len(), 1, "one preview is one placement");
    let area = images[0].area;
    assert_eq!(
        area,
        Rect {
            x: 1,
            y: 1,
            width: 36,
            height: 5
        },
        "the placement covers the rows and columns the thumbnail painted"
    );
    assert_eq!(images[0].cells.len(), 36 * 5);
    for row in area.y..area.y + area.height {
        assert_eq!(
            row_symbols(&buffer, row),
            " ".repeat(usize::from(buffer.area.width)),
            "every thumbnail cell is blanked under the image"
        );
    }
}

#[test]
fn an_off_terminal_keeps_the_thumbnail_cells() {
    init_test_theme();
    let app = test_app();
    let body = preview_body();
    let (buffer, hits) =
        draw_transcript_window_with(&app, &body, 40, 10, 10, 1, false, ImageProtocol::Off);
    let images = hits.images;

    assert!(images.is_empty(), "no protocol means no placement");
    for row in 1..6u16 {
        assert_eq!(
            row_symbols(&buffer, row).trim_end(),
            format!(" {}", "▀".repeat(36)),
            "row {row} keeps the half blocks it always painted"
        );
        assert!(
            matches!(buffer[(1, row)].fg, Color::Rgb(..)),
            "the cells keep the pixel colours"
        );
    }
}

#[test]
fn a_preview_cut_by_the_window_keeps_its_thumbnail() {
    init_test_theme();
    let app = test_app();
    let body = preview_body();
    // Three rows show the last two thumbnail rows and the empty row after them, so the
    // preview's first three rows are scrolled out of the window.
    let (buffer, hits) =
        draw_transcript_window_with(&app, &body, 40, 6, 3, 1, false, ImageProtocol::Kitty);
    let images = hits.images;

    assert!(
        images.is_empty(),
        "a placement needs the whole preview: the missing rows are unknown"
    );
    assert!(
        row_symbols(&buffer, 0).starts_with(&format!(" {}", "▀".repeat(36))),
        "the cut preview keeps the thumbnail cells it painted"
    );
}

#[test]
fn a_tool_card_preview_paints_thumbnail_cells_the_placement_can_read() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.begin_markdown();
    transcript.push_str("showing an image\n");
    transcript.end_markdown();
    push_tool_call(&mut transcript, "call", "screenshot", "saved\n");
    transcript.record_tool_result_images(
        "call",
        &[json!({
            "type": "image",
            "mimeType": "image/png",
            "data": test_png_base64(),
        })],
    );
    let detail_id = transcript.call_detail_ids["call"];
    // The card's own rows carry the thumbnail cells; the graphics protocol reads them from the
    // frame the production pipeline paints.
    let rows = transcript
        .with_rendered(
            &TranscriptRenderRequest {
                expanded: &HashSet::from([detail_id]),
                all_tool_details_expanded: false,
                focused: None,
                width: 38,
                workspace_root: None,
                hide_thinking: false,
                toggled_thinking: &HashSet::new(),
                summary_cards_expanded: false,
                toggled_summary_cards: &HashSet::new(),
                tool_details_key: "ctrl+o",
            },
            |rendered| {
                (0..rendered.line_count())
                    .map(|index| rendered.line(index).clone())
                    .collect::<Vec<_>>()
            },
        )
        .iter()
        .filter_map(preview_row_cells)
        .collect::<Vec<_>>();

    assert!(!rows.is_empty(), "the expanded card paints the preview");
    assert!(
        rows.iter()
            .all(|row| row.column == 1 && row.cells.len() == 27),
        "every thumbnail row paints 27 half-block cells from the card's inset column"
    );
}

#[test]
fn an_inline_message_preview_paints_rows_the_placement_can_read() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.record_inline_image_blocks(std::iter::once(&json!({
        "type": "image",
        "mimeType": "image/png",
        "data": STANDARD.encode(PREVIEW_PNG),
    })));
    let body = transcript.with_rendered(
        &TranscriptRenderRequest {
            expanded: &HashSet::new(),
            all_tool_details_expanded: false,
            focused: None,
            width: 40,
            workspace_root: None,
            hide_thinking: false,
            toggled_thinking: &HashSet::new(),
            summary_cards_expanded: false,
            toggled_summary_cards: &HashSet::new(),
            tool_details_key: "ctrl+o",
        },
        |rendered| {
            (0..rendered.line_count())
                .map(|index| rendered.line(index).clone())
                .collect::<Vec<_>>()
        },
    );

    let rows = body
        .iter()
        .filter_map(preview_row_cells)
        .collect::<Vec<_>>();

    assert_eq!(
        rows.len(),
        5,
        "the inline marker paints the five thumbnail rows"
    );
    assert!(
        rows.iter()
            .all(|row| row.column == 0 && row.cells.len() == 36),
        "the inline preview paints 36 half-block cells from the first column"
    );
}

#[test]
fn disabled_image_previews_are_not_recorded() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.record_tool_start("call".to_owned(), "read".to_owned(), json!({}));
    transcript.image_previews_enabled = false;
    transcript.record_tool_result_images(
        "call",
        &[json!({
            "type": "image",
            "mimeType": "image/png",
            "data": test_png_base64(),
        })],
    );
    let detail_id = transcript.call_detail_ids["call"];
    assert!(
        transcript.tool_details[&detail_id]
            .image_previews
            .is_empty()
    );

    transcript.record_inline_image_blocks(std::iter::once(&json!({
        "type": "image",
        "mimeType": "image/png",
        "data": test_png_base64(),
    })));
    assert!(transcript.inline_previews.is_empty());
    assert!(!transcript.text.contains("vanora-image"));
}

/// The four sequential rewrites [`Transcript::escape_reserved_markers`] replaced, kept as the
/// oracle the one-pass scan must match byte for byte.
fn escape_reserved_markers_reference(value: &str) -> String {
    value
        .replace(TOOL_DETAIL_MARKER_PREFIX, "\u{e000}vanora-text:")
        .replace(TRANSCRIPT_IMAGE_MARKER_PREFIX, "\u{e000}vanora-text:")
        .replace(MARKDOWN_MARKER_PREFIX, "\u{e000}vanora-text:")
        .replace(TRANSCRIPT_THEME_STYLE_MARKER_PREFIX, "\u{e000}vanora-text:")
}

#[test]
fn escape_reserved_markers_matches_the_four_rewrites() {
    let lead = TRANSCRIPT_MARKER_LEAD;
    let cases = [
        String::new(),
        "plain text".to_owned(),
        format!("{lead}vanora-text:already escaped"),
        format!("{TOOL_DETAIL_MARKER_PREFIX}1{TOOL_DETAIL_MARKER_SUFFIX}"),
        format!("a{TRANSCRIPT_IMAGE_MARKER_PREFIX}0 b"),
        format!("{MARKDOWN_MARKER_PREFIX}0{MARKDOWN_START_MARKER}{MARKDOWN_END_MARKER}"),
        format!("{TRANSCRIPT_THEME_STYLE_MARKER_PREFIX}accent\u{e001}x"),
        format!(
            "{TOOL_DETAIL_MARKER_PREFIX}1{TRANSCRIPT_IMAGE_MARKER_PREFIX}2{MARKDOWN_MARKER_PREFIX}3{TRANSCRIPT_THEME_STYLE_MARKER_PREFIX}4"
        ),
        format!("{lead}vanora-unknown:{lead}vanora-text:{lead}"),
        format!("mid {MARKDOWN_MARKER_PREFIX}0 and {TRANSCRIPT_IMAGE_MARKER_PREFIX}1 end"),
    ];
    for case in cases {
        assert_eq!(
            Transcript::escape_reserved_markers(&case),
            escape_reserved_markers_reference(&case),
            "the one-pass escape matches the four rewrites for {case:?}"
        );
    }
}

/// The trim rewritten to recount the whole output every time, kept as the oracle the
/// incrementally counted trim must match.
fn trim_tool_output_tail_reference(output: &mut String) -> bool {
    let mut removed_output = false;
    if output.len() > MAX_TOOL_OUTPUT_UPDATE_BYTES {
        let mut start = output.len() - MAX_TOOL_OUTPUT_UPDATE_BYTES;
        while !output.is_char_boundary(start) {
            start += 1;
        }
        if let Some(newline) = output[start..].find('\n') {
            start += newline + 1;
        }
        output.drain(..start);
        removed_output = true;
    }
    let excess_lines = output
        .lines()
        .count()
        .saturating_sub(MAX_TOOL_OUTPUT_UPDATE_LINES);
    if excess_lines > 0 {
        let mut start = 0;
        for _ in 0..excess_lines {
            let Some(newline) = output[start..].find('\n') else {
                break;
            };
            start += newline + 1;
        }
        if start > 0 {
            output.drain(..start);
            removed_output = true;
        }
    }
    removed_output
}

#[test]
fn trim_tool_output_tail_matches_the_recount_and_tracks_newlines() {
    let mut counted = String::new();
    let mut counted_newlines = 0usize;
    let mut reference = String::new();
    let long_line = "x".repeat(4_000);
    let long_block = (0..40)
        .map(|line| format!("line {line} {long_line}\n"))
        .collect::<String>();
    let deltas = [
        "",
        "one\n",
        "two without a newline",
        "\nthree\n\n",
        &long_block,
        "tail\n",
        &long_block,
        "no newline at the end",
    ];
    for delta in deltas {
        counted.push_str(delta);
        counted_newlines += count_output_newlines(delta);
        reference.push_str(delta);
        let trimmed = trim_tool_output_tail(&mut counted, &mut counted_newlines);
        let expected = trim_tool_output_tail_reference(&mut reference);
        assert_eq!(trimmed, expected, "the same trim decision");
        assert_eq!(counted, reference, "the same trimmed bytes");
        assert_eq!(
            counted_newlines,
            count_output_newlines(&counted),
            "the tracked newline count stays exact"
        );
        assert!(
            counted.lines().count() <= MAX_TOOL_OUTPUT_UPDATE_LINES,
            "the line cap holds"
        );
    }
}

#[test]
fn half_block_text_is_not_mistaken_for_a_thumbnail() {
    init_test_theme();
    let app = test_app();
    let (buffer, hits) = draw_transcript_window_with(
        &app,
        &text::raw_rows("▀▀▀▀\n"),
        20,
        6,
        6,
        1,
        false,
        ImageProtocol::Kitty,
    );
    let images = hits.images;

    assert!(images.is_empty(), "the cells carry no pixel colours");
    assert_eq!(row_symbols(&buffer, 0), " ▀▀▀▀               ");
}

#[test]
fn remote_history_pages_are_reassembled_oldest_first_and_only_messages() {
    let older = remote_page_messages(&[
        json!({"kind": "message", "data": {"type": "user", "payload": "one"}}),
        json!({"kind": "todo_state", "data": {"items": []}}),
        json!({"kind": "message", "data": {"type": "assistant", "payload": "two"}}),
    ]);
    assert_eq!(older.len(), 2);
    assert_eq!(older[0]["payload"], "one");
    assert_eq!(older[1]["payload"], "two");

    let recent = [json!({"type": "user", "payload": "three"})];
    let ordered = order_remote_history(vec![older], &recent);
    assert_eq!(
        ordered
            .iter()
            .map(|message| message["payload"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["one", "two", "three"]
    );
}

#[test]
fn debug_log_lists_rendered_rows_with_widths_and_the_session_state() {
    let mut app = test_app();
    app.last_transcript_text =
        TranscriptText::from_rows(vec!["hello".to_owned(), "世界".to_owned()]);
    app.current_model_value = Some("openai/gpt-5".to_owned());
    let log = commands::debug_log_contents(&app, 80, 24);

    assert!(log.contains("Terminal: 80x24"), "{log}");
    assert!(log.contains("Total lines: 2"), "{log}");
    assert!(log.contains("[0] (w=5) \"hello\""), "{log}");
    assert!(log.contains("[1] (w=4) \"世界\""), "{log}");
    assert!(log.contains("Model: openai/gpt-5"), "{log}");
}

#[test]
fn auto_wheel_accelerates_a_fast_spin_and_resets_on_a_new_gesture() {
    let mut wheel = WheelScrollAccelerator::default();
    let start = Instant::now();
    assert_eq!(wheel.next(-1, start), 1);
    assert_eq!(
        wheel.next(-1, start + Duration::from_millis(50)),
        2,
        "two notches 50 ms apart move two lines"
    );
    assert_eq!(
        wheel.next(-1, start + Duration::from_millis(70)),
        2,
        "the average gap stays around 50 ms"
    );
    assert_eq!(
        wheel.next(1, start + Duration::from_millis(80)),
        1,
        "the first notch of the other direction starts a new gesture"
    );
}

#[test]
fn wheel_scrolls_the_visible_panel_at_the_configured_rate_and_keeps_a_selection() {
    let mut app = test_app();
    app.wheel_scroll_lines = Some(2);
    app.scroll_from_bottom = 10;
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    app.scroll_with_wheel(1, false);
    assert_eq!(app.scroll_from_bottom, 8, "one notch scrolls two lines");
    assert!(
        app.transcript_selection.is_some(),
        "the wheel keeps the live selection"
    );

    app.scroll_with_wheel(-1, true);
    assert_eq!(
        app.scroll_from_bottom, 18,
        "alt+wheel multiplies the notch by five"
    );

    app.show_todos = true;
    app.todos_scroll_from_bottom = 5;
    app.scroll_with_wheel(-1, false);
    assert_eq!(
        app.todos_scroll_from_bottom, 7,
        "the wheel follows the visible TODO panel"
    );
    assert_eq!(
        app.scroll_from_bottom, 18,
        "the transcript offset stays put while the TODO panel is visible"
    );
}

#[test]
fn session_query_regex_filters_names_and_ids_and_rejects_invalid_patterns() {
    let alpha = SessionId::new();
    let beta = SessionId::new();
    let items = vec![
        session_item(alpha, "alpha-notes", None),
        session_item(beta, "beta-notes", None),
    ];
    let filtered = |query: &str| {
        filtered_session_picker_indices(
            &items,
            query,
            SessionScope::All,
            None,
            SessionSort::Recent,
            false,
        )
    };
    assert_eq!(filtered("re:^alpha"), [0]);
    assert_eq!(filtered(&format!("re:{}", &beta.to_string()[..8])), [1]);
    assert!(
        filtered("re:[").is_empty(),
        "an invalid regular expression matches nothing"
    );
}

#[test]
fn session_query_quotes_keep_a_phrase_together() {
    let alpha = SessionId::new();
    let beta = SessionId::new();
    let items = vec![
        session_item(alpha, "alpha beta notes", None),
        session_item(beta, "beta alpha notes", None),
    ];
    let filtered = filtered_session_picker_indices(
        &items,
        "\"alpha beta\"",
        SessionScope::All,
        None,
        SessionSort::Recent,
        false,
    );
    assert_eq!(filtered, [0], "the quoted phrase keeps its word order");
}

#[test]
fn windows_keys_dispatch_through_the_keymap() {
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    let windows_app = || {
        let mut app = test_app();
        app.keymap = keymap::KeymapCell::on_platform(keymap::KeybindingPlatform::Windows, None);
        app
    };

    let mut app = windows_app();
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('p'), KeyModifiers::CONTROL), 80),
        Action::CycleModel(ModelCycleDirection::Forward)
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('p'), KeyModifiers::ALT), 80),
        Action::CycleModel(ModelCycleDirection::Backward)
    ));

    // Ctrl+F also moves the cursor right, but in the editor it opens the search, and the
    // search closes on it again.
    app.set_prompt("draft".to_owned());
    handle_key(&mut app, key(KeyCode::Char('f'), KeyModifiers::CONTROL), 80);
    assert!(app.search.is_some(), "ctrl+f opens the search");
    handle_key(&mut app, key(KeyCode::Char('f'), KeyModifiers::CONTROL), 80);
    assert!(app.search.is_none(), "ctrl+f closes the search");
    assert_eq!(app.prompt, "draft");

    let mut app = windows_app();
    app.state = RunState::Running;
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('q'), KeyModifiers::CONTROL), 80),
        Action::QueueFollowUp
    ));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('q'), KeyModifiers::ALT), 80),
        Action::Dequeue
    ));
}
fn open_warnings_from_settings(app: &mut App) {
    open_settings_picker(app);
    let row = available_settings_rows(app)
        .iter()
        .position(|row| *row == SettingsRow::Warnings)
        .expect("the settings list offers the warnings submenu");
    app.settings_picker
        .as_mut()
        .expect("settings open")
        .selected = row;
    handle_key(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 80);
}

#[test]
fn settings_lists_the_warnings_row_after_the_tree_filter() {
    let mut app = test_app();
    let rows = available_settings_rows(&app);
    let row = rows
        .iter()
        .position(|row| *row == SettingsRow::Warnings)
        .expect("the settings list offers the warnings submenu");
    assert_eq!(rows[row - 1], SettingsRow::TreeFilter);
    assert_eq!(rows[row + 1], SettingsRow::SkillCommands);
    assert_eq!(SettingsRow::Warnings.label(), "Warnings");
    assert_eq!(
        SettingsRow::Warnings.description(),
        "Enable or disable individual warnings"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::Warnings), "1 enabled");
    app.anthropic_extra_usage_warning = false;
    assert_eq!(settings_row_value(&app, SettingsRow::Warnings), "off");
}

#[test]
fn settings_enter_opens_the_warnings_submenu_over_settings() {
    init_test_theme();
    let mut app = test_app();
    open_warnings_from_settings(&mut app);
    assert!(app.settings_picker.is_some(), "settings stays underneath");
    assert!(app.warnings_picker.is_some());
    assert_eq!(app.status, "Warnings");
}

#[test]
fn warnings_picker_enter_toggles_and_persists() {
    init_test_theme();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = test_app();
    open_settings_picker(&mut app);
    open_warnings_picker_at(&mut app, path.clone());
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert!(!app.anthropic_extra_usage_warning);
    assert_eq!(
        vanora_core::read_anthropic_extra_usage_warning_at(&path).unwrap(),
        Some(false)
    );
    assert_eq!(settings_row_value(&app, SettingsRow::Warnings), "off");
    assert!(app.warnings_picker.is_some());
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert!(app.anthropic_extra_usage_warning);
    assert_eq!(
        vanora_core::read_anthropic_extra_usage_warning_at(&path).unwrap(),
        Some(true)
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains(r#""theme":"dark""#)
    );
}

#[test]
fn warnings_picker_escape_returns_to_settings() {
    init_test_theme();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let mut app = test_app();
    open_settings_picker(&mut app);
    open_warnings_picker_at(&mut app, path);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(app.warnings_picker.is_none());
    assert!(app.settings_picker.is_some(), "Escape returns to settings");
    assert_eq!(app.status, "Settings");
}

#[test]
fn warnings_picker_save_failure_keeps_the_setting() {
    init_test_theme();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::create_dir(&path).unwrap();
    let mut app = test_app();
    open_warnings_picker_at(&mut app, path);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert!(app.anthropic_extra_usage_warning);
    assert!(app.warnings_picker.is_some());
    assert!(
        app.status
            .starts_with("Anthropic extra usage warning: could not save: "),
        "{}",
        app.status
    );
}

#[test]
fn anthropic_subscription_warnings_show_once_per_app() {
    let mut app = test_app();
    app.update_model_info(&json!({
        "provider": "anthropic",
        "id": "claude",
        "credentialType": "oauth"
    }));
    let warning_count = app
        .transcript
        .text
        .matches(ANTHROPIC_SUBSCRIPTION_AUTH_WARNING)
        .count();
    assert_eq!(warning_count, 1);
    assert!(app.anthropic_warning_shown);

    app.update_model_info(&json!({
        "provider": "anthropic",
        "id": "claude-other",
        "credentialType": "oauth"
    }));
    assert_eq!(
        app.transcript
            .text
            .matches(ANTHROPIC_SUBSCRIPTION_AUTH_WARNING)
            .count(),
        1,
        "the same app does not repeat the warning"
    );
}

#[test]
fn anthropic_subscription_warnings_respect_the_disabled_switch() {
    let mut app = test_app();
    app.anthropic_extra_usage_warning = false;
    app.update_model_info(&json!({
        "provider": "anthropic",
        "id": "claude",
        "credentialType": "oauth"
    }));
    assert!(
        !app.transcript
            .text
            .contains(ANTHROPIC_SUBSCRIPTION_AUTH_WARNING)
    );
    assert!(!app.anthropic_warning_shown);

    app.anthropic_extra_usage_warning = true;
    app.update_model_info(&json!({
        "provider": "anthropic",
        "id": "claude",
        "credentialType": "oauth"
    }));
    assert!(
        app.transcript
            .text
            .contains(ANTHROPIC_SUBSCRIPTION_AUTH_WARNING),
        "enabling the switch lets a later model show it"
    );
}

#[test]
fn streamed_output_holds_a_reader_scrolled_away_from_the_end_still() {
    let mut app = test_app();
    app.wheel_scroll_lines = Some(3);
    app.transcript_rows = 10;
    app.document_rows = 40;

    app.scroll_with_wheel(-1, false);
    assert_eq!(app.scroll_from_bottom, 3);
    assert_eq!(app.transcript_frozen_scroll, Some(3));

    // The streamed text grows the document by four rows. A frozen reader keeps the rows they
    // were looking at instead of being pulled down with the end of the transcript.
    app.document_rows = 40;
    app.hold_frozen_transcript_scroll(44);
    assert_eq!(
        app.scroll_from_bottom, 7,
        "the offset gains every row the document grew below the window"
    );

    app.follow_stream_output();
    assert_eq!(
        app.scroll_from_bottom, 7,
        "a delta never pulls a frozen reader back to the end"
    );

    // A frame that keeps the same document length leaves the frozen offset alone.
    app.hold_frozen_transcript_scroll(44);
    assert_eq!(app.scroll_from_bottom, 7);

    // The document getting shorter above the window keeps the window where it is, too.
    app.hold_frozen_transcript_scroll(41);
    assert_eq!(
        app.scroll_from_bottom, 4,
        "rows that left above the window are given back"
    );
}

#[test]
fn a_reader_back_at_the_end_follows_the_output_again() {
    let mut app = test_app();
    app.wheel_scroll_lines = Some(3);
    app.transcript_rows = 10;
    app.document_rows = 40;

    app.scroll_with_wheel(-1, false);
    assert_eq!(app.transcript_frozen_scroll, Some(3));

    app.scroll_with_wheel(1, false);
    assert_eq!(app.scroll_from_bottom, 0);
    assert_eq!(
        app.transcript_frozen_scroll, None,
        "a wheel back to the end releases the frozen window"
    );

    app.document_rows = 40;
    app.hold_frozen_transcript_scroll(44);
    assert_eq!(app.scroll_from_bottom, 0, "a follower stays at the end");

    // New rows keep a follower at the end: the next delta follows at once.
    app.follow_stream_output();
    assert_eq!(app.scroll_from_bottom, 0);
}

#[test]
fn a_frozen_window_stays_put_across_model_and_tool_output() {
    let mut app = test_app();
    app.transcript_rows = 10;
    app.document_rows = 30;
    app.scroll_from_bottom = 6;
    app.freeze_transcript_scroll();

    // Tool output reaches the same helper as text deltas.
    app.handle_agent_event(AgentEvent::ToolCallOutput {
        id: "call-1".to_owned(),
        delta: "line\n".to_owned(),
        truncated: false,
    });
    assert_eq!(app.scroll_from_bottom, 6, "tool output keeps the window");

    app.handle_agent_event(AgentEvent::Warning {
        message: "a provider warning".to_owned(),
    });
    assert_eq!(
        app.scroll_from_bottom, 6,
        "a warning is output below the window, so it does not pull the reader down"
    );

    app.hold_frozen_transcript_scroll(34);
    assert_eq!(app.scroll_from_bottom, 10);
    assert_eq!(app.transcript_frozen_scroll, Some(10));

    let _ = &mut app;
}

#[test]
fn tree_picker_enter_navigates_instead_of_forking_a_session() {
    let (tree, _root, _assistant, sibling) = sample_session_tree();
    let mut app = test_app();
    let items = flatten_session_tree(&tree);
    let selected = items
        .iter()
        .position(|item| item.entry_id == Some(sibling))
        .unwrap();
    app.branch_picker = Some(BranchPicker {
        session_id: SessionId::new(),
        kind: BranchPickerKind::Tree,
        items,
        selected,
        last_selected: None,
        tree: Some(tree),
    });

    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) {
        Action::NavigateTree {
            target,
            summarize,
            custom_instructions,
        } => {
            assert_eq!(
                target, sibling,
                "the selected entry is the navigation target"
            );
            assert!(!summarize, "a plain Enter navigates without a summary");
            assert!(custom_instructions.is_none());
        }
        _ => panic!("a tree entry navigates the session, not forks it"),
    }
    assert!(
        app.pending_branch.is_none(),
        "navigating the tree writes no branched session, so the resume list stays flat"
    );
}

#[test]
fn fork_picker_enter_still_opens_a_branched_tab() {
    let (tree, root, _assistant, _sibling) = sample_session_tree();
    let mut app = test_app();
    let items = flatten_session_tree(&tree);
    let selected = items
        .iter()
        .position(|item| item.entry_id == Some(root))
        .unwrap();
    app.branch_picker = Some(BranchPicker {
        session_id: SessionId::new(),
        kind: BranchPickerKind::Fork,
        items,
        selected,
        last_selected: None,
        tree: Some(tree),
    });

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(
        app.pending_branch.is_some(),
        "the fork picker still copies the session into a new tab"
    );
}

/// The editor gets the prompt file as one argument, without quotes in its
/// name, even when the path has a space; `findstr` exits with 0 only when it
/// opens the file and finds the text.
#[cfg(windows)]
#[test]
fn the_external_editor_gets_the_prompt_path_as_one_argument() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path().join("with space");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("prompt.md");
    std::fs::write(&path, "hello editor\n").unwrap();
    let status = external_editor_status("findstr /c:editor", &path).unwrap();
    assert!(status.success(), "{status}");
}
