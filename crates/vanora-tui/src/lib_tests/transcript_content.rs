//! Transcript content: tool summaries, bash blocks, summary and skill cards, image
//! thumbnails and reserved-marker escaping.

use super::*;

#[test]
fn text_end_after_tool_preparation_does_not_repeat_streamed_prose() {
    let mut app = test_app();
    let prose = "Assistant before the tool.";
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextStart { content_index: 0 },
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: prose.to_owned(),
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ToolCallStart {
            content_index: 1,
            id: "call-1".to_owned(),
            name: "read".to_owned(),
            arguments: String::new(),
        },
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextEnd {
            content_index: 0,
            content: prose.to_owned(),
        },
    });
    assert_eq!(app.transcript.text.matches(prose).count(), 1);
}

fn bash_detail(command: &str) -> ToolCallDetails {
    ToolCallDetails {
        name: "bash".to_owned(),
        input: json!({ "command": command }),
        session_command: None,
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
fn bash_call_summary_uses_dollar_prompt() {
    let detail = bash_detail("printf 'hello'");

    assert_eq!(tool_call_summary(&detail, None), "$ printf 'hello'");
}

fn tool_detail(name: &str, input: Value) -> ToolCallDetails {
    ToolCallDetails {
        name: name.to_owned(),
        input,
        session_command: None,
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
fn finished_bash_block_paints_pis_box_and_status() {
    init_test_theme();
    let block = BashBlock {
        command: "printf hi".to_owned(),
        output: "hi\n".to_owned(),
        is_error: true,
        cancelled: false,
        exit_code: Some(1),
        full_output_path: None,
        full_output_error: None,
        exclude_from_context: false,
        truncated: false,
    };
    let rows = bash_block_rows(&block, 40, false, "ctrl+o");
    let text = strip_ansi(&crate::widgets::text::to_ansi(&rows));
    assert!(text.contains("$ printf hi"), "{text}");
    assert!(text.contains("hi"), "{text}");
    assert!(text.contains("(exit 1)"), "{text}");
    let rows_text = text.lines().collect::<Vec<_>>();
    assert!(
        rows_text[0].starts_with("╭─ $ printf hi") && rows_text[0].ends_with('╮'),
        "the command heads the frame: {text}"
    );
    assert!(
        rows_text[2].starts_with('╰') && rows_text[2].contains("(exit 1)"),
        "the exit code rides on the bottom border: {text}"
    );
    assert_eq!(rows[0].spans[0].style.fg, theme::fg("bashMode").fg);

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

    let truncated_without_file = BashBlock {
        truncated: true,
        full_output_path: None,
        full_output_error: Some("disk full".to_owned()),
        ..long
    };
    let truncated_text = strip_ansi(&crate::widgets::text::to_ansi(&bash_block_rows(
        &truncated_without_file,
        80,
        false,
        "ctrl+o",
    )));
    assert!(
        truncated_text.contains("Output truncated. Full output unavailable: disk full"),
        "{truncated_text}"
    );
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
            full_output_error: None,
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
    run::append_submitted_prompt(&mut app.transcript, "/skill:review check the diff", "");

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
    run::append_submitted_prompt(&mut app.transcript, "a plain prompt", "");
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

/// A 40x10 RGBA PNG: the thumbnail fills 36 columns and 9 pixel rows, so the preview paints
/// five rows of 36 half-block cells.
const PREVIEW_PNG: &[u8] = include_bytes!("../../tests/fixtures/preview.png");

/// The ANSI an image tool result records for its thumbnail, around the fixture PNG.
fn preview_body() -> Vec<Line<'static>> {
    render_image_preview(&json!({
        "mimeType": "image/png",
        "data": STANDARD.encode(PREVIEW_PNG),
    }))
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
    assert!(matches!(
        &images[0].pixels,
        crate::image_protocol::ImagePixels::Cells(cells) if cells.len() == 36 * 5
    ));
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
            .all(|row| row.column == 2 && row.cells.len() == 27),
        "every thumbnail row paints 27 half-block cells inside the card's frame"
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
fn assistant_text_trims_trailing_blank_rows_before_a_tool_card() {
    init_test_theme();
    let mut app = test_app();
    app.append_streaming_text("先看 pi.\n\n\n\n");
    app.handle_agent_event(AgentEvent::ToolCallStart {
        id: "c1".to_owned(),
        name: "bash".to_owned(),
        input: json!({"command": "echo hi"}),
        arguments_error: None,
    });
    app.handle_agent_event(AgentEvent::ToolCallEnd {
        id: "c1".to_owned(),
        name: "bash".to_owned(),
        content: "hi\n".to_owned(),
        is_error: false,
        details: None,
        duration_ms: Some(10),
    });

    let expanded = HashSet::new();
    let toggled = HashSet::new();
    let request = TranscriptRenderRequest {
        expanded: &expanded,
        all_tool_details_expanded: false,
        focused: None,
        width: 60,
        workspace_root: None,
        hide_thinking: false,
        toggled_thinking: &toggled,
        summary_cards_expanded: false,
        toggled_summary_cards: &HashSet::new(),
        tool_details_key: "Ctrl+O",
    };
    let rows = app.transcript.with_rendered(&request, |rendered| {
        (0..rendered.line_count())
            .map(|index| line_text(rendered.line(index)))
            .collect::<Vec<_>>()
    });
    let text_index = rows
        .iter()
        .position(|row| row.contains("先看 pi."))
        .expect("the assistant text is painted");
    let title_index = rows
        .iter()
        .position(|row| row.contains("$ echo hi"))
        .expect("the tool card is painted");
    assert_eq!(
        title_index,
        text_index + 2,
        "one blank row separates assistant text from the card: {rows:?}"
    );
    assert!(
        rows[text_index + 1..title_index]
            .iter()
            .all(|row| row.trim().is_empty())
    );
}

#[test]
fn replay_keeps_one_margin_and_one_spacer_between_message_and_tool_blocks() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.output_pad = 1;
    app.scrollbar_mode = preferences::ScrollbarMode::Hidden;
    let transcript = &mut app.transcript;
    append_user_transcript_message(transcript, "User prompt", "");
    append_assistant_content(transcript, &json!({ "text": "\nBefore tools.\n\n\n" }));
    for id in ["first", "second"] {
        transcript.record_tool_start(id.to_owned(), "read".to_owned(), json!({ "path": id }));
        transcript.record_tool_end(id, "data".to_owned(), false, None, None);
    }
    append_assistant_content(transcript, &json!({ "text": "After tools.\n\n" }));

    let width = 60;
    let height = 24;
    let buffer = draw_frame_buffer(&app, &tabs, width, height);
    let rows = frame_rows(&buffer, width, height);
    let row = |needle| {
        rows.iter()
            .position(|text| text.contains(needle))
            .expect("fixture text is visible")
    };
    let user = row("User prompt");
    let before = row("Before tools.");
    let first_tool = row("read first");
    let second_tool = row("read second");
    let after = row("After tools.");
    // Each block follows the one above it after exactly one blank row. A user message's band
    // keeps its own padding row below its text, and a card's title sits in its top border.
    for (above, below) in [
        (user, before),
        (before, first_tool),
        (first_tool, second_tool),
        (second_tool, after),
    ] {
        let bottom = rows[..below]
            .iter()
            .rposition(|text| !strip_ansi(text).trim().is_empty())
            .expect("the block above is visible");
        assert!(bottom >= above, "{rows:?}");
        assert_eq!(
            below,
            bottom + 2,
            "one blank row above row {below}: {rows:?}"
        );
    }
    let viewport = frame_viewport(Rect::new(0, 0, width, height));
    let left_pad = " ".repeat(usize::from(viewport.x) + app.output_pad);
    for (row, text) in [(before, "Before tools."), (after, "After tools.")] {
        assert_eq!(
            strip_ansi(&rows[row]).trim_end(),
            format!("{left_pad}{text}")
        );
    }
    for column in [viewport.x, viewport.right() - 1] {
        assert_eq!(
            buffer[(column, user as u16)].bg,
            theme::color("userMessageBg").expect("fixture background")
        );
    }
}

#[test]
fn a_replayed_run_of_tool_calls_keeps_one_blank_row_between_cards() {
    init_test_theme();
    // Each tool call is its own assistant message with no text, the way a session records a run
    // of calls; one carries an empty text part.
    let mut entries: Vec<vanora_core::SessionEntry> = Vec::new();
    let mut push = |data: serde_json::Value| {
        let entry = vanora_core::SessionEntry {
            id: vanora_core::EntryId::new(),
            parent_id: entries.last().map(|entry| entry.id),
            created_at_ms: entries.len() as _,
            kind: "message".to_owned(),
            data,
        };
        entries.push(entry);
    };
    push(json!({"type": "user", "payload": "run the checks"}));
    for (id, command, content) in [
        ("call-1", "make lint", json!([])),
        ("call-2", "make test", json!([{"type": "text", "text": ""}])),
        ("call-3", "make docs", json!([])),
    ] {
        push(json!({
            "type": "assistant",
            "payload": {
                "content": content,
                "tool_calls": [{"id": id, "name": "bash", "input": {"command": command}}]
            }
        }));
        push(json!({
            "type": "tool_result",
            "payload": {"id": id, "content": "ok", "is_error": false}
        }));
    }
    push(json!({
        "type": "assistant",
        "payload": {"content": [{"type": "text", "text": "All green."}]}
    }));
    let snapshot = vanora_core::SessionSnapshot {
        id: vanora_core::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::SessionMetadata::empty(),
        active_leaf: entries.last().map(|entry| entry.id),
        entries,
    };
    let transcript = transcript_from_snapshot(&snapshot).unwrap();

    let expanded = HashSet::new();
    let toggled = HashSet::new();
    let request = TranscriptRenderRequest {
        expanded: &expanded,
        all_tool_details_expanded: false,
        focused: None,
        width: 60,
        workspace_root: None,
        hide_thinking: false,
        toggled_thinking: &toggled,
        summary_cards_expanded: false,
        toggled_summary_cards: &HashSet::new(),
        tool_details_key: "Ctrl+O",
    };
    let rows = transcript.with_rendered(&request, |rendered| {
        (0..rendered.line_count())
            .map(|index| line_text(rendered.line(index)))
            .collect::<Vec<_>>()
    });
    let titles = ["$ make lint", "$ make test", "$ make docs", "All green."].map(|title| {
        rows.iter()
            .position(|row| row.contains(title))
            .unwrap_or_else(|| panic!("{title} is painted: {rows:?}"))
    });
    for pair in titles.windows(2) {
        let bottom = rows[..pair[1]]
            .iter()
            .rposition(|row| !row.trim().is_empty())
            .expect("the earlier card is painted");
        assert_eq!(
            pair[1],
            bottom + 2,
            "one blank row separates consecutive cards: {rows:?}"
        );
    }
}

#[test]
fn runtime_notifications_suppress_internal_wakeups_and_dedup_interrupted_notice() {
    let mut transcript = crate::Transcript::default();
    assert!(!crate::append_runtime_notification(
        &mut transcript,
        "Background process finished:\n{\"sessionId\":\"cmd-1\",\"exitCode\":0}"
    ));
    assert!(!crate::append_runtime_notification(
        &mut transcript,
        "Background subagent task 1234 is completed. Use task_get to collect its result."
    ));
    assert!(!crate::append_runtime_notification(
        &mut transcript,
        "Workflow wf-1234 finished."
    ));
    assert!(transcript.text.is_empty());

    assert!(crate::append_runtime_notification(
        &mut transcript,
        "[Team message from reviewer (550e8400-e29b-41d4-a716-446655440000)]\nLooks good!"
    ));
    assert!(
        !transcript.text.contains("[runtime]"),
        "{}",
        transcript.text
    );
    assert!(
        !transcript
            .text
            .contains("550e8400-e29b-41d4-a716-446655440000"),
        "{}",
        transcript.text
    );
    assert!(
        transcript.text.contains("Team message from reviewer")
            && transcript.text.contains("Looks good!"),
        "{}",
        transcript.text
    );

    assert!(crate::append_interrupted_notice(
        &mut transcript,
        Some("Operation aborted")
    ));
    assert!(!crate::append_interrupted_notice(&mut transcript, None));
    assert_eq!(transcript.text.matches("■ Interrupted").count(), 1);
}
