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
        streaming: false,
        arguments_pending: false,
        output_truncated: false,
        image_previews: Vec::new(),
        is_error: false,
        duration_ms: None,
        awaiting_call_header: false,
        cold_payload: None,
    }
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
        streaming: false,
        arguments_pending: false,
        output_truncated: false,
        image_previews: Vec::new(),
        is_error: false,
        duration_ms: None,
        awaiting_call_header: false,
        cold_payload: None,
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

    // A command that colours a row keeps that colour, and the sequence itself stays out of the
    // cells instead of leaving its parameter bytes behind.
    let coloured = BashBlock {
        output: "\u{1b}[32m+added\u{1b}[m plain\n".to_owned(),
        ..truncated_without_file
    };
    let rows = bash_block_rows(&coloured, 40, false, "ctrl+o");
    let painted = strip_ansi(&crate::widgets::text::to_ansi(&rows));
    assert!(painted.contains("+added plain"), "{painted}");
    assert!(
        rows.iter().flat_map(|line| &line.spans).any(|span| {
            span.content == "+added" && span.style.fg == Some(ratatui::style::Color::Indexed(2))
        }),
        "the row keeps the colour the command asked for"
    );
}

#[test]
fn resumed_rpc_bash_message_replays_as_a_bash_block() {
    let command = "printf hi";
    let output = "hi\n";
    let text = format!("Ran `{command}`\n```\n{output}\n```");
    let user = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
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
    let snapshot = vanora_core::runtime::SessionSnapshot {
        id: vanora_core::runtime::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::runtime::SessionMetadata::empty(),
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

// Live events already have the target name. A saved provider call has only the
// envelope, so restoring a transcript must recover the target and arguments.
#[test]
fn restored_deferred_calls_show_the_target_card() {
    let input = json!({"query":"rust async"});
    let entry = vanora_core::runtime::SessionEntry {
        id: EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".into(),
        data: json!({"type":"assistant","payload":{"tool_calls":[
            {"id":"call-1","name":"tool_call","input":{"name":"web_search","arguments":input.to_string()}}
        ]}}),
    };
    let (transcript, _) = transcript_from_entries([&entry], None);
    let card = &transcript.tool_details[&transcript.call_detail_ids["call-1"]];
    assert_eq!(card.name, "web_search");
    assert_eq!(card.input, input);
}

#[test]
fn legacy_rpc_bash_text_still_replays_as_a_bash_block() {
    let text = "Ran `echo hi`\n```\nhi\n\n[Full output: /tmp/out]\n```";
    let user = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({
            "type": "user",
            "payload": text,
            "vanoraRpcBash": true
        }),
    };
    let snapshot = vanora_core::runtime::SessionSnapshot {
        id: vanora_core::runtime::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::runtime::SessionMetadata::empty(),
        active_leaf: Some(user.id),
        entries: vec![user],
    };
    let transcript = transcript_from_snapshot(&snapshot).unwrap();
    let block = transcript.bash_blocks.values().next().unwrap();
    assert_eq!(block.command, "echo hi");
    assert_eq!(block.output, "hi");
    assert_eq!(block.full_output_path.as_deref(), Some("/tmp/out"));
}

fn rendered_transcript_text(app: &App, width: usize) -> String {
    let key = app.keymap.current().display_keys(keymap::TOOLS_EXPAND);
    let request = conversation_request(app, width, &key);
    app.transcript.with_rendered(&request, |rendered| {
        (0..rendered.line_count())
            .map(|index| line_text(&rendered.line(index)))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

#[test]
fn partial_tool_input_reads_the_fields_that_have_closed() {
    init_test_theme();
    let mut app = test_app();
    let mut paint = |name: &str, arguments: &str| {
        app.transcript.clear_streaming_tool_calls();
        app.transcript.start_streaming_tool_call(
            0,
            "call-1".to_owned(),
            name.to_owned(),
            String::new(),
        );
        app.transcript.finish_streaming_tool_call_raw(
            0,
            "call-1".to_owned(),
            name.to_owned(),
            arguments,
        );
        rendered_transcript_text(&app, 60)
    };

    let partial = paint("read", r#"{"path":"src/lib.rs","offset":12"#);
    assert!(
        partial.contains("read src/lib.rs:12"),
        "the card paints the fields that have closed: {partial}"
    );
    assert!(!partial.contains("offset"), "{partial}");

    let unfinished = paint("bash", r#"{"command":"ls"#);
    assert!(
        !unfinished.contains("ls"),
        "an unfinished string is not painted as if it were the command: {unfinished}"
    );
}

#[test]
fn live_bash_streams_the_command_and_its_output() {
    init_test_theme();
    let mut app = test_app();
    app.transcript.push_str("Before the command.\n");
    app.handle_worker_event(UiEvent::BashStarted {
        command: "printf hi".to_owned(),
        exclude_from_context: false,
    });
    let text = rendered_transcript_text(&app, 60);
    assert!(text.contains("$ printf hi"), "{text}");
    assert!(text.contains("Running..."), "{text}");
    assert!(text.contains("esc to cancel"), "{text}");

    app.handle_worker_event(UiEvent::BashOutput {
        chunk: "hi\n".to_owned(),
    });
    app.transcript.push_str("\nAfter the command.\n");
    let text = rendered_transcript_text(&app, 60);
    assert!(
        text.contains("hi"),
        "the streamed output is painted: {text}"
    );
    let command = text.find("$ printf hi").expect("live command");
    let after = text
        .find("After the command.")
        .expect("later transcript text");
    assert!(
        command < after,
        "the live command streams in place instead of at the tail: {text}"
    );

    app.handle_worker_event(UiEvent::BashFinished {
        command: "printf hi".to_owned(),
        result: Some(vanora_core::runtime::BashExecutionResult {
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
        app.transcript.live_bash.is_none(),
        "the finished block leaves the live slot"
    );
    let text = rendered_transcript_text(&app, 60);
    assert!(!text.contains("Running..."), "{text}");
    let command = text.find("$ printf hi").expect("finished command");
    let after = text
        .find("After the command.")
        .expect("later transcript text");
    assert!(
        command < after,
        "the finished block stays where the command started: {text}"
    );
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
    assert_eq!(
        shorten_display_path(r"\\?\D:\Code\vanora", None, None),
        r"D:\Code\vanora"
    );
    let long_windows = format!(r"\\?\C:\{}", "segment\\".repeat(40));
    assert_eq!(
        shorten_display_path(&long_windows, None, None),
        long_windows.strip_prefix(r"\\?\").unwrap()
    );
    assert_eq!(
        shorten_display_path(r"\\?\UNC\server\share\file.rs", None, None),
        r"\\server\share\file.rs"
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
    vanora_core::runtime::SessionSnapshot,
    vanora_core::runtime::EntryId,
    vanora_core::runtime::EntryId,
) {
    let user = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: None,
        created_at_ms: 0,
        kind: "message".to_owned(),
        data: json!({"type": "user", "payload": "earlier prompt"}),
    };
    let assistant = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: Some(user.id),
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({
            "type": "assistant",
            "payload": {"content": [{"type": "text", "text": "earlier reply"}]}
        }),
    };
    let branch_summary = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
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
    let compaction = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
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
    let snapshot = vanora_core::runtime::SessionSnapshot {
        id: vanora_core::runtime::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::runtime::SessionMetadata::empty(),
        active_leaf: Some(compaction_id),
        entries: vec![user, assistant, branch_summary, compaction],
    };
    (snapshot, branch_id, compaction_id)
}

#[test]
fn developer_turns_stay_out_of_the_transcript() {
    init_test_theme();
    let user = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({"type": "user_at", "payload": {"text": "start the migration", "timestamp": 1}}),
    };
    let continuation = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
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
    let snapshot = vanora_core::runtime::SessionSnapshot {
        id: vanora_core::runtime::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::runtime::SessionMetadata::empty(),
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
    assert!(!text.contains("total_tokens"));
}

/// The live path: an automatic compaction inside a turn is named while it runs and leaves the
/// checkpoint a resumed session shows, instead of only moving the context percentage.
#[test]
fn automatic_compaction_reports_in_the_live_transcript() {
    init_test_theme();
    let mut app = test_app();
    app.handle_agent_event(AgentEvent::AgentStart);
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextStart { content_index: 0 },
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextEnd {
            content_index: 0,
            content: "earlier reply".to_owned(),
        },
    });

    app.handle_agent_event(AgentEvent::CompactionStart {
        reason: CompactionReason::Threshold,
    });
    assert_eq!(
        crate::widgets::status_line::working_label(&app),
        Some("Compacting context…")
    );

    app.handle_agent_event(AgentEvent::CompactionEnd {
        reason: CompactionReason::Threshold,
        result: Some(vanora_core::runtime::ManualCompactionResult {
            summary: Some("checkpoint summary text".to_owned()),
            tokens_before: 12_345,
            estimated_tokens_after: 2_000,
            first_kept_entry_id: None,
            retained_messages: 2,
            usage: None,
        }),
        aborted: false,
        will_retry: false,
        error_message: None,
    });
    assert_eq!(
        crate::widgets::status_line::working_label(&app),
        Some("Working…")
    );

    let (rows, _, _) = render_summary_cards(&app);
    let collapsed = rows.join("\n");
    assert!(collapsed.contains("[compaction]"), "{collapsed}");
    assert!(
        collapsed.contains("Compacted from 12345 tokens (ctrl+o to expand)"),
        "{collapsed}"
    );
    assert!(
        !collapsed.contains("checkpoint summary text"),
        "{collapsed}"
    );

    app.toggle_all_tool_details();
    let (rows, _, _) = render_summary_cards(&app);
    let expanded = rows.join("\n");
    assert!(expanded.contains("checkpoint summary text"), "{expanded}");

    app.handle_agent_event(AgentEvent::CompactionStart {
        reason: CompactionReason::Threshold,
    });
    app.handle_agent_event(AgentEvent::CompactionEnd {
        reason: CompactionReason::Threshold,
        result: None,
        aborted: false,
        will_retry: false,
        error_message: Some("Auto-compaction failed: provider error".to_owned()),
    });
    assert!(
        app.transcript
            .text
            .contains("[warning] Auto-compaction failed: provider error"),
        "{}",
        app.transcript.text
    );
}

#[test]
fn empty_summary_cards_render_only_their_labels() {
    init_test_theme();
    let branch_summary = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: None,
        created_at_ms: 0,
        kind: BRANCH_SUMMARY_ENTRY_KIND.to_owned(),
        data: json!({"fromId": "root", "summary": "   "}),
    };
    let compaction = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: Some(branch_summary.id),
        created_at_ms: 1,
        kind: COMPACTION_ENTRY_KIND.to_owned(),
        data: json!({"summary": "", "tokensBefore": 0}),
    };
    let snapshot = vanora_core::runtime::SessionSnapshot {
        id: vanora_core::runtime::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::runtime::SessionMetadata::empty(),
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

    app.toggle_all_tool_details();
    let (rows, _, _) = render_summary_cards(&app);
    let expanded = rows.join("\n");
    assert!(expanded.contains("[branch]"));
    assert!(expanded.contains("Branch Summary"));
    assert!(expanded.contains("[compaction]"));
    assert!(expanded.contains("Compacted"));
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
        source: [None, None],
        dragged: false,
        ..drag_selection((4, 1), (4, 1))
    });
    let rows = selection_rows(&[" [compaction]"], 1, 20);

    assert!(apply_transcript_release(&mut app, &rows, &[], &[], &[(compaction_id, 4)]).is_none());
    assert!(app.toggled_summary_cards.contains(&compaction_id));
    assert!(!app.toggled_summary_cards.contains(&branch_id));

    app.transcript_selection = Some(TranscriptSelection {
        source: [None, None],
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
    let entry = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: None,
        created_at_ms: 0,
        kind: "message".to_owned(),
        data: json!({
            "type": "user",
            "payload": "<skill name=\"review\" location=\"/tmp/review/SKILL.md\">\nReferences are relative to /tmp/review.\n\nReview the diff carefully.\n</skill>\n\nfocus on tests"
        }),
    };
    let entry_id = entry.id;
    let snapshot = vanora_core::runtime::SessionSnapshot {
        id: vanora_core::runtime::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::runtime::SessionMetadata::empty(),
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

    let unterminated = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: None,
        created_at_ms: 0,
        kind: "message".to_owned(),
        data: json!({"type": "user", "payload": "<skill name=\"review\">\nunterminated"}),
    };
    let snapshot = vanora_core::runtime::SessionSnapshot {
        id: vanora_core::runtime::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::runtime::SessionMetadata::empty(),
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
    let user = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: json!({"type": "user", "payload": "first question"}),
    };
    let assistant = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: Some(user.id),
        created_at_ms: 2,
        kind: "message".to_owned(),
        data: json!({"type": "assistant", "payload": {"text": "answer"}}),
    };
    let user_at = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: Some(assistant.id),
        created_at_ms: 3,
        kind: "message".to_owned(),
        data: json!({"type": "user_at", "payload": {"text": "second question"}}),
    };
    let skill = vanora_core::runtime::SessionEntry {
        id: vanora_core::runtime::EntryId::new(),
        parent_id: Some(user_at.id),
        created_at_ms: 4,
        kind: "message".to_owned(),
        data: json!({"type": "user", "payload": "<skill name=\"demo\">body</skill>"}),
    };
    let snapshot = vanora_core::runtime::SessionSnapshot {
        id: vanora_core::runtime::SessionId::new(),
        created_at_ms: 0,
        metadata: vanora_core::runtime::SessionMetadata::empty(),
        active_leaf: Some(skill.id),
        entries: vec![user, assistant, user_at, skill],
    };

    assert_eq!(
        crate::session_transcript::user_prompts_from_messages(
            snapshot
                .active_branch()
                .unwrap()
                .into_iter()
                .map(|entry| &entry.data)
        ),
        ["first question", "second question"],
        "only the messages the user typed seed the history, oldest first"
    );
}

/// A 40×10 RGBA PNG with varying colors and transparency.
const PREVIEW_PNG: &[u8] = include_bytes!("../../tests/fixtures/preview.png");

fn preview_block() -> Value {
    json!({
        "type": "image",
        "mimeType": "image/png",
        "data": STANDARD.encode(PREVIEW_PNG),
    })
}

#[test]
fn a_capable_terminal_places_the_png_at_the_preview_size() {
    init_test_theme();
    let mut app = test_app();
    let preview = ImagePreview::from_block(&preview_block(), 36, &mut app.transcript.image_rasters);
    let body = preview.rows(38, Some(ImageCellSize::default()));
    let (buffer, hits) =
        draw_transcript_window_with(&app, &body, 40, 10, 10, 1, false, ImageProtocol::Kitty);
    assert_eq!(
        row_symbols(&buffer, 0),
        format!("{:<40}", " 🖼 Image · 40×10")
    );
    assert_eq!(hits.images.len(), 1);
    let image = &hits.images[0];
    assert_eq!(image.area, Rect::new(1, 1, 36, 5));
    assert_eq!(image.raster.png.as_ref(), PREVIEW_PNG);
    for row in image.area.y..image.area.bottom() {
        assert_eq!(row_symbols(&buffer, row), " ".repeat(40));
    }
}

#[test]
fn local_markdown_images_render_in_the_conversation() {
    let mut app = test_app();
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let path = directory.path().join("settings.png");
    std::fs::write(&path, PREVIEW_PNG).unwrap();
    app.workspace_root = Some(workspace);

    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
    let mut frame = terminal.get_frame();
    app.append_streaming_text("Settings panel\n\n![设置面板](");
    let partial = draw(&app, &[], 0, &mut frame, ImageProtocol::Kitty);
    assert!(partial.images.is_empty());

    app.append_streaming_text(&format!("{})\n\nAfter the image", path.display()));
    app.finish_assistant_markdown();
    let drawn = draw(&app, &[], 0, &mut frame, ImageProtocol::Kitty);
    assert_eq!(drawn.images.len(), 1, "the Markdown image must be placed");
    let image = &drawn.images[0];
    assert_eq!(image.raster.png.as_ref(), PREVIEW_PNG);
    let buffer = frame.buffer_mut();
    let after = (image.area.bottom()..buffer.area.bottom())
        .find(|&row| row_symbols(buffer, row).contains("After the image"))
        .expect("the text following the image is painted");
    let rows = &drawn.transcript;
    let document_row = |row| rows.first_line + usize::from(row - rows.first_row);
    let selection = drag_selection(
        (document_row(image.area.y - 1), image.area.x),
        (
            document_row(after),
            image.area.x + "After the image".len() as u16 - 1,
        ),
    );
    assert_eq!(
        rows.selected_text(&selection).as_deref(),
        Some("设置面板\n\nAfter the image"),
        "preview rows must keep the selection's row geometry"
    );
}

#[test]
fn reopened_markdown_previews_resolve_relative_paths_and_keep_literal_examples() {
    let mut app = test_app();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("settings panel.png"), PREVIEW_PNG).unwrap();
    let workers_path = directory.path().join("workers.png");
    image::RgbaImage::from_pixel(16, 8, image::Rgba([255, 0, 0, 255]))
        .save(&workers_path)
        .unwrap();
    let workers_png = std::fs::read(&workers_path).unwrap();
    app.workspace_root = Some(directory.path().to_path_buf());

    let link = "![Settings](<settings panel.png>)";
    let workers = format!(
        "![Workers]({})",
        url::Url::from_file_path(&workers_path).unwrap()
    );
    let code = "![Example](<settings panel.png>)";
    let html = "![HTML](<settings panel.png>)";
    let missing = "![Unavailable](missing.png)";
    let remote = "![Remote](https://example.com/image.png)";
    let source = format!(
        "{link}\n\n{workers}\n\n```markdown\n{code}\n```\n\n<div>\n{html}\n</div>\n\n{missing}\n\n{remote}"
    );
    let entry = vanora_core::runtime::SessionEntry {
        id: EntryId::new(),
        parent_id: None,
        created_at_ms: 0,
        kind: "message".into(),
        data: json!({"type": "assistant", "payload": {"text": source}}),
    };
    let (history, _) = transcript_from_entries([&entry], None);
    app.transcript.prepend_history(history);

    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 56)).unwrap();
    let mut frame = terminal.get_frame();
    let drawn = draw(&app, &[], 0, &mut frame, ImageProtocol::Kitty);
    assert_eq!(drawn.images.len(), 2);
    assert_eq!(drawn.images[0].raster.png.as_ref(), PREVIEW_PNG);
    assert_eq!(drawn.images[1].raster.png.as_ref(), workers_png);
    assert!(drawn.images[0].area.bottom() < drawn.images[1].area.y);
    for fallback in [code, html, missing, remote] {
        assert!(
            drawn
                .transcript
                .rows
                .iter()
                .any(|row| row.contains(fallback))
        );
    }

    let drawn = draw(&app, &[], 0, &mut frame, ImageProtocol::Off);
    assert!(drawn.images.is_empty());
    assert!(drawn.transcript.rows.iter().any(|row| row.contains(link)));

    app.show_images = false;
    app.sync_image_preview_settings();
    let drawn = draw(&app, &[], 0, &mut frame, ImageProtocol::Kitty);
    assert!(drawn.images.is_empty());
    assert!(drawn.transcript.rows.iter().any(|row| row.contains(link)));
}

#[test]
fn an_off_terminal_shows_only_the_preview_label() {
    init_test_theme();
    let mut app = test_app();
    let preview = ImagePreview::from_block(&preview_block(), 36, &mut app.transcript.image_rasters);
    let body = preview.rows(38, None);
    let (buffer, hits) =
        draw_transcript_window_with(&app, &body, 40, 10, 10, 1, false, ImageProtocol::Off);
    assert!(hits.images.is_empty());
    assert_eq!(body.len(), 2, "only a label and its trailing newline");
    assert_eq!(row_symbols(&buffer, 0).trim(), "🖼 Image · 40×10");
    assert_eq!(row_symbols(&buffer, 1), " ".repeat(40));
}

#[test]
fn a_preview_cut_by_the_window_does_not_cover_other_rows() {
    init_test_theme();
    let mut app = test_app();
    let preview = ImagePreview::from_block(&preview_block(), 36, &mut app.transcript.image_rasters);
    let body = preview.rows(38, Some(ImageCellSize::default()));
    let (buffer, hits) =
        draw_transcript_window_with(&app, &body, 40, 6, 3, 1, false, ImageProtocol::Kitty);
    assert!(hits.images.is_empty());
    assert_eq!(row_symbols(&buffer, 0), " ".repeat(40));
}

#[test]
fn a_tool_card_preview_fits_the_card_and_retains_its_raster() {
    init_test_theme();
    let mut transcript = Transcript::default();
    transcript.begin_markdown();
    transcript.push_str("showing an image\n");
    transcript.end_markdown();
    push_tool_call(&mut transcript, "call", "screenshot", "saved\n");
    transcript.record_tool_result_images("call", &[preview_block()]);
    let detail_id = transcript.call_detail_ids["call"];
    transcript.with_rendered_images(
        &TranscriptRenderRequest {
            expanded: &HashSet::from([detail_id]),
            all_tool_details_expanded: false,
            focused: None,
            width: 24,
            workspace_root: None,
            hide_thinking: false,
            toggled_thinking: &HashSet::new(),
            summary_cards_expanded: false,
            toggled_summary_cards: &HashSet::new(),
            tool_details_key: "ctrl+o",
        },
        Some(ImageCellSize::default()),
        |rendered| {
            let rows = (0..rendered.line_count())
                .filter_map(|index| image_preview_row(&rendered.line(index)))
                .collect::<Vec<_>>();
            assert_eq!(rows.len(), 3);
            for (offset, row) in rows.into_iter().enumerate() {
                assert_eq!(row.offset, offset);
                assert_eq!(row.column, 2);
                assert_eq!(row.columns, 20);
                assert_eq!(
                    transcript.image_rasters[row.raster_index].png.as_ref(),
                    PREVIEW_PNG
                );
            }
        },
    );
}

#[test]
fn an_inline_message_preview_keeps_its_image_when_history_is_merged() {
    init_test_theme();
    let mut app = test_app();
    let mut history = Transcript::default();
    history.record_inline_image_blocks(std::iter::once(&preview_block()));
    app.transcript
        .record_inline_image_blocks(std::iter::once(&preview_block()));
    app.transcript.prepend_history(history);

    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 40)).unwrap();
    let mut frame = terminal.get_frame();
    let drawn = draw(&app, &[], 0, &mut frame, ImageProtocol::Kitty);
    assert_eq!(drawn.images.len(), 2);
    assert!(Arc::ptr_eq(
        &drawn.images[0].raster,
        &app.transcript.image_rasters[1]
    ));
    assert!(Arc::ptr_eq(
        &drawn.images[1].raster,
        &app.transcript.image_rasters[0]
    ));
    assert!(drawn.images[0].area.bottom() <= drawn.images[1].area.y);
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
            .map(|index| line_text(&rendered.line(index)))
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
    for (above, below) in [(user, before), (before, first_tool), (second_tool, after)] {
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
    let viewport = frame_viewport(&app, Rect::new(0, 0, width, height));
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

// Reopening a session has no live executor for its old commands. The exit notice is the only
// record that distinguishes their final state from the status at handoff.
#[test]
fn background_exit_notices_settle_the_matching_cards_on_resume() {
    init_test_theme();
    let entry = |kind: &str, data| vanora_core::runtime::SessionEntry {
        id: EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: kind.to_owned(),
        data,
    };
    let result = |id: &str, session: &str| {
        entry(
            "message",
            json!({
                "type":"tool_result", "payload": {"id": id, "content":"(no output yet)",
                    "replay":{"details":{"sessionId":session, "status":"running"}}}
            }),
        )
    };
    let entries = [
        entry(
            "message",
            json!({"type":"assistant","payload":{"tool_calls":[
                {"id":"build","name":"bash","input":{"command":"make"}},
                {"id":"serve","name":"bash","input":{"command":"serve"}}
            ]}}),
        ),
        result("build", "cmd-1"),
        result("serve", "cmd-2"),
        entry(
            "custom_message",
            json!({
                "customType":vanora_core::runtime::RUNTIME_NOTIFICATION_TYPE, "display":true,
                "content":format!("Background process finished:\n{}", json!({
                    "sessionId":"cmd-1", "status":"exited", "exitCode":7, "timedOut":false,
                    "output":"build failed", "outputTruncated":false
                }))
            }),
        ),
    ];
    let (transcript, _) = transcript_from_entries(&entries, None);
    let (text, _, _) = transcript.render(
        &HashSet::new(),
        None,
        80,
        None,
        false,
        &HashSet::new(),
        "Ctrl+O",
    );
    assert!(
        text.contains("✗ $ make") && text.contains("build failed"),
        "{text}"
    );
    assert!(text.contains("● $ serve"), "{text}");
    assert!(!text.contains("cmd-1"), "{text}");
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
