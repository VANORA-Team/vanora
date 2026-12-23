//! Key dispatch: keymap overrides, prompt editing keys, queue keys, paste routing and
//! double-key timers.

use super::*;

#[test]
fn default_shortcuts_dispatch_through_the_keymap() {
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
    app.transcript_rows = 12;
    app.document_rows = 30;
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
fn ctrl_shift_c_has_no_app_copy_binding() {
    let mut app = test_app();
    let ctrl_shift_c = KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert!(
        matches!(handle_key(&mut app, ctrl_shift_c, 80), Action::None),
        "Pi has no Ctrl+Shift+C input-copy action"
    );
}

#[test]
fn ctrl_x_copies_the_selection_only_when_copy_on_select_is_off() {
    let mut app = test_app();
    let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);

    app.copy_on_select = false;
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    assert!(matches!(
        handle_key(&mut app, ctrl_x, 80),
        Action::CopyTranscriptSelection
    ));
    app.transcript_selection = None;
    assert!(matches!(
        handle_key(&mut app, ctrl_x, 80),
        Action::CopyLastMessage
    ));

    app.copy_on_select = true;
    app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
    assert!(matches!(
        handle_key(&mut app, ctrl_x, 80),
        Action::CopyLastMessage
    ));
}

#[test]
fn alt_screen_scroll_actions_step_by_the_painted_transcript_rows() {
    let mut app = test_app();
    app.transcript_rows = 12;
    app.document_rows = 22;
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
    assert_eq!(app.scroll_from_bottom, 10);
    handle_key(&mut app, key(KeyCode::PageUp, KeyModifiers::NONE), 80);
    assert_eq!(app.scroll_from_bottom, 10, "PageUp stops at the top");
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::End, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert_eq!(app.scroll_from_bottom, 0);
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
        app.scroll_from_bottom, 30,
        "row 2 cannot be centred, so the window stops at the document start"
    );
    handle_key(&mut app, up(), 80);
    assert_eq!(
        app.scroll_from_bottom, 30,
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

    let mut todos = test_app();
    todos.transcript_rows = 12;
    todos.show_todos = true;
    handle_key(
        &mut todos,
        KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        80,
    );
    assert_eq!(todos.scroll_from_bottom, 0, "the TODO panel owns PageUp");
    assert_eq!(todos.todos_scroll_from_bottom, 5);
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
    app.document_rows = 30;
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
        Action::Submit(submission) if submission.text == "/model"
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
}

fn access_panel_for_test() -> AccessPanel {
    AccessPanel {
        identity: RemoteAccess::Grant {
            grant_id: "grant".to_owned(),
            session_id: "session".to_owned(),
            permission: RemoteGrantPermission::View,
            expires_at_ms: None,
            participant_name: None,
        },
        session_id: "session".to_owned(),
        grants: Vec::new(),
        participants: Vec::new(),
        selected: 0,
        created_token: None,
        naming: None,
        confirmation: None,
        status: "access".to_owned(),
    }
}

#[test]
fn sharing_personal_desktop_history_requires_explicit_confirmation() {
    let mut app = test_app();
    let mut panel = access_panel_for_test();
    panel.identity = RemoteAccess::Owner;
    panel.confirmation = Some(AccessConfirmation::SharePersonalDesktopHistory(
        RemoteGrantPermission::View,
        None,
    ));
    app.access_panel = Some(panel);

    let mut press = |code| handle_key(&mut app, KeyEvent::new(code, KeyModifiers::NONE), 80);
    assert!(matches!(press(KeyCode::Enter), Action::None));
    assert!(matches!(press(KeyCode::Char('v')), Action::None));
    assert!(matches!(
        press(KeyCode::Char('y')),
        Action::Access(AccessAction::Confirm)
    ));
    assert!(matches!(
        press(KeyCode::Char('n')),
        Action::Access(AccessAction::CancelConfirmation)
    ));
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
fn quoted_paste_markers_and_killed_blocks_survive_new_drafts() {
    let mut app = test_app();
    let quoted = "For example, [paste #2]";
    let long = "z".repeat(1001);
    app.insert_prompt_paste(quoted);
    app.insert_prompt_paste(&long);
    let original = format!("{quoted}{long}");
    assert_eq!(app.expanded_prompt(), original);

    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    // Ctrl+U kills the whole draft; Ctrl+- restores the folded paste markers with the edit.
    handle_key(&mut app, key(KeyCode::Char('u'), KeyModifiers::CONTROL), 80);
    assert_eq!(app.expanded_prompt(), "");
    handle_key(&mut app, key(KeyCode::Char('-'), KeyModifiers::CONTROL), 80);
    assert_eq!(app.expanded_prompt(), original);

    // Ctrl+Y yanks the newest killed block and Alt+Y cycles back through the older one.
    app.set_prompt("prior".to_owned());
    handle_key(&mut app, key(KeyCode::Char('u'), KeyModifiers::CONTROL), 80);
    handle_key(&mut app, key(KeyCode::Char('y'), KeyModifiers::CONTROL), 80);
    assert_eq!(app.expanded_prompt(), "prior");
    handle_key(&mut app, key(KeyCode::Char('y'), KeyModifiers::ALT), 80);
    assert_eq!(app.expanded_prompt(), original);
    handle_key(&mut app, key(KeyCode::Char('y'), KeyModifiers::ALT), 80);
    assert_eq!(app.expanded_prompt(), "prior");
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
    app.theme_picker = Some(ThemePicker::new(Vec::new(), 0));
    assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

    let mut app = test_app();
    app.session_picker = Some(SessionPicker::new(Vec::new(), None, None));
    assert!(matches!(
        bracketed_paste_target(&app),
        BracketedPasteTarget::SessionQuery(_)
    ));
    assert!(!route_bracketed_paste(&mut app, "beta\r\ngamma"));
    assert_eq!(
        app.session_picker.as_ref().unwrap().query,
        "beta gamma",
        "the session query takes the paste's line break as a space"
    );

    let mut app = test_app();
    open_settings_picker(&mut app);
    assert!(!route_bracketed_paste(&mut app, "width\r\nimg"));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::Settings(SettingsRow::ImageWidth)
    ));
    app.frame_margins_draft = Some(preferences::FrameMargins { size: 1 });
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
    let target = clipboard_paste_target(&app).unwrap();
    assert!(!apply_clipboard_paste(
        &mut app,
        target,
        ClipboardPayload::Image(vec![1])
    ));
    assert!(app.prompt.is_empty());
    assert!(app.pending_images.is_empty());

    let mut app = test_app();
    app.block_images = true;
    assert!(!apply_clipboard_paste(
        &mut app,
        ClipboardPasteTarget::Prompt,
        ClipboardPayload::Image(vec![1])
    ));
    assert!(app.prompt.is_empty());
    assert!(app.pending_images.is_empty());

    let mut app = test_app();
    assert!(!apply_clipboard_paste(
        &mut app,
        ClipboardPasteTarget::Prompt,
        ClipboardPayload::Error("clipboard exploded".to_owned())
    ));
    assert!(app.prompt.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn clipboard_paste_reads_the_current_linux_session() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    const TEXT: &str = "plain clipboard text";
    const FILES: &str = "/tmp/clipboard first.txt\n/tmp/clipboard second.txt";
    const PNG: &[u8] = include_bytes!("../../tests/fixtures/preview.png");

    // Run the real shortcut and paste completion with an isolated clipboard on each display.
    if let Ok(prompt) = env::var("VANORA_TEST_PASTE_PROMPT") {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let mut tab = test_tab(1);
                let (tx, mut rx) = mpsc::unbounded_channel();
                let paste = Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
                assert_eq!(
                    handle_clipboard_event(&mut tab, &paste, &DrawnRows::default(), &tx),
                    Some(false)
                );
                drop(tx);
                let (_, event) = rx.recv().await.expect("clipboard paste completion");
                tab.app.handle_worker_event(event);
                assert_eq!(tab.app.prompt, prompt);
                let images: usize = env::var("VANORA_TEST_PASTE_IMAGES")
                    .unwrap()
                    .parse()
                    .unwrap();
                assert_eq!(tab.app.pending_images.len(), images);
            });
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for (name, script) in [
        (
            "wl-paste",
            r#"case "$*" in
                '--list-types') /bin/cat wayland-types ;;
                '--no-newline --type text') /bin/cat wayland-text ;;
                '--type image/png --no-newline') /bin/cat wayland-image ;;
                '--type text/uri-list --no-newline') /bin/cat wayland-files ;;
                *) exit 1 ;;
            esac"#,
        ),
        (
            "xclip",
            r#"case "$*" in
                '-selection clipboard -t TARGETS -o') /bin/cat x11-types ;;
                '-selection clipboard -t image/png -o') /bin/cat x11-image ;;
                '-selection clipboard -out') /bin/cat x11-text ;;
                *) exit 1 ;;
            esac"#,
        ),
    ] {
        let path = root.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    for (name, wayland, types, prompt, images) in [
        ("wayland-text", true, Some("text/plain\n"), TEXT, 0),
        ("wayland-image", true, Some("image/png\n"), "", 1),
        (
            "wayland-files",
            true,
            Some("text/uri-list\nimage/png\n"),
            FILES,
            0,
        ),
        ("wayland-unavailable", true, None, "", 0),
        ("x11-image", false, Some("text/plain\n"), "", 1),
    ] {
        let case = root.join(name);
        fs::create_dir(&case).unwrap();
        if let Some(types) = types {
            fs::write(case.join("wayland-types"), types).unwrap();
            if types.contains("text/plain") {
                fs::write(case.join("wayland-text"), TEXT).unwrap();
            }
            if types.contains("image/png") {
                fs::write(case.join("wayland-image"), PNG).unwrap();
            }
            if types.contains("text/uri-list") {
                fs::write(
                    case.join("wayland-files"),
                    "file:///tmp/clipboard%20first.txt\r\nfile:///tmp/clipboard%20second.txt\r\n",
                )
                .unwrap();
            }
        }
        if name == "wayland-image" {
            fs::write(case.join("x11-types"), "UTF8_STRING\n").unwrap();
            fs::write(case.join("x11-text"), "text on the X display").unwrap();
        } else {
            fs::write(case.join("x11-types"), "image/png\n").unwrap();
            fs::write(case.join("x11-image"), PNG).unwrap();
        }
        let mut child = Command::new(env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "tests::key_dispatch::clipboard_paste_reads_the_current_linux_session",
            ])
            .current_dir(&case)
            .env_clear()
            .env("VANORA_TEST_PASTE_PROMPT", prompt)
            .env("VANORA_TEST_PASTE_IMAGES", images.to_string())
            .env("PATH", root)
            .env("XDG_RUNTIME_DIR", &case)
            .env("DISPLAY", ":clipboard-test")
            .env("XDG_SESSION_TYPE", if wayland { "wayland" } else { "x11" });
        if wayland && types.is_some() {
            child.env("WAYLAND_DISPLAY", "wayland-test");
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success() && output.stdout.starts_with(b"\nrunning 1 test\n"),
            "{name}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn clipboard_dispatch_keeps_the_scope_editors_clear_shortcut() {
    let mut tab = test_tab(1);
    tab.app.scoped_models_editor = Some(ScopedModelsEditor {
        items: Vec::new(),
        selected: 0,
        enabled_ids: None,
        dirty: false,
    });
    let key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let (events, _receiver) = mpsc::unbounded_channel();
    assert_eq!(
        handle_clipboard_event(&mut tab, &Event::Key(key), &DrawnRows::default(), &events),
        None
    );
    assert!(matches!(
        handle_key(&mut tab.app, key, 80),
        Action::ApplyScopedModels(_)
    ));
}

#[test]
fn clipboard_completion_expires_when_the_original_tab_loses_focus() {
    let mut tabs = [test_tab(1), test_tab(2)];
    tabs[0].app.clipboard_paste_focus = Some(ClipboardPasteTarget::Prompt);
    let old_version = tabs[0].app.clipboard_focus_version;
    let mut focused = 1;
    sync_clipboard_tab(&mut tabs, 1, &mut focused);
    sync_clipboard_tab(&mut tabs, 0, &mut focused);
    tabs[0]
        .app
        .handle_worker_event(UiEvent::ClipboardPasteFinished {
            target: ClipboardPasteTarget::Prompt,
            focus_version: old_version,
            payload: ClipboardPayload::Text("late paste".to_owned()),
        });
    assert!(tabs[0].app.prompt.is_empty());
}

#[test]
fn focused_feedback_is_a_read_only_clipboard_target() {
    crate::widgets::init_test_theme();
    let mut tab = test_tab(1);
    let (events, _receiver) = mpsc::unbounded_channel();
    tab.app.clipboard_paste_focus = Some(ClipboardPasteTarget::Prompt);
    let mut rows = DrawnRows {
        agent_diagnostics: "Could not save".to_owned(),
        ..Default::default()
    };
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(50, 12)).unwrap();
    terminal
        .draw(|frame| rows.feedback = feedback::draw(frame, &tab.app, tab.id, &rows))
        .unwrap();
    let area = rows.feedback.as_ref().unwrap().area;
    let focus = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT));
    let mut other = test_tab(2);
    assert_eq!(
        handle_clipboard_event(&mut other, &focus, &rows, &events),
        None
    );
    assert_eq!(
        handle_clipboard_event(&mut tab, &focus, &rows, &events),
        Some(false)
    );
    assert!(tab.app.feedback_focused);
    assert!(tab.app.clipboard_paste_focus.is_none());
    let paste = Event::Paste("do not insert".to_owned());
    assert_eq!(
        handle_clipboard_event(&mut tab, &paste, &rows, &events),
        Some(false)
    );
    assert!(tab.app.prompt.is_empty());
    let escape = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        handle_clipboard_event(&mut tab, &escape, &rows, &events),
        Some(false)
    );
    assert!(!tab.app.feedback_focused);
    assert_eq!(
        handle_clipboard_event(&mut tab, &paste, &rows, &events),
        Some(true)
    );
    assert_eq!(tab.app.prompt, "do not insert");

    // A copied diagnostic would try to spawn a task without a runtime.
    for button in [MouseButton::Left, MouseButton::Right] {
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(button),
            column: area.x,
            row: area.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            handle_clipboard_event(&mut tab, &click, &rows, &events),
            Some(false)
        );
        assert!(tab.app.feedback_focused);
    }
}

#[test]
fn remote_paired_devices_opens_on_one_click() {
    crate::widgets::init_test_theme();
    for (height, selected) in [(20, 0), (11, hosts::REMOTE_ADVANCED)] {
        let mut app = test_app();
        app.host_picker = Some(hosts::HostPicker::RemoteMenu {
            selected,
            switches: Default::default(),
        });
        let (rows, menu) = draw_rows(&app, &[], 80, height);
        let row = rows
            .iter()
            .position(|line| line.contains("My devices"))
            .expect("My devices should be visible");
        let click = mouse_event(MouseEventKind::Down(MouseButton::Left), row as u16, 4);
        let PickerMouseEvent::Key(key) = handle_picker_mouse(&mut app, &menu.picker, click) else {
            panic!("My devices should activate on the first click at height {height}");
        };
        assert!(matches!(
            hosts::handle_picker_key(&mut app, key),
            Some(Action::OpenPairedDevices)
        ));
    }
}

#[test]
fn remote_advanced_field_click_focuses_and_interface_click_applies() {
    crate::widgets::init_test_theme();
    let mut tab = test_tab(1);
    tab.app.host_picker = Some(hosts::HostPicker::Advanced(Box::new(
        hosts::Advanced::open(),
    )));
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
    let mut frame = terminal.get_frame();
    let click = |row| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 4,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let form = draw(&tab.app, &[], 0, &mut frame, ImageProtocol::Off);
    let hostname_row = form
        .picker
        .items
        .iter()
        .find(|(_, item)| item.target == PickerMouseTarget::RemoteAdvanced && item.item == 1)
        .unwrap()
        .0;
    for _ in 0..2 {
        assert!(matches!(
            handle_picker_mouse(&mut tab.app, &form.picker, click(hostname_row)),
            PickerMouseEvent::Handled
        ));
    }
    assert!(
        matches!(&tab.app.host_picker, Some(hosts::HostPicker::Advanced(form)) if form.selected == 1 && form.interface_picker.is_none()),
        "a field click only moves focus"
    );

    let interface_row = form
        .picker
        .items
        .iter()
        .find(|(_, item)| {
            item.target == PickerMouseTarget::RemoteAdvanced
                && item.item == hosts::Advanced::INTERFACE
        })
        .unwrap()
        .0;
    let PickerMouseEvent::Key(key) =
        handle_picker_mouse(&mut tab.app, &form.picker, click(interface_row))
    else {
        panic!("The interface chooser should open on the first click");
    };
    hosts::handle_picker_key(&mut tab.app, key);
    let interfaces = draw(&tab.app, &[], 0, &mut frame, ImageProtocol::Off);
    let all_lan = interfaces
        .picker
        .items
        .iter()
        .find(|(_, item)| item.target == PickerMouseTarget::RemoteInterfaces && item.item == 0)
        .unwrap()
        .0;
    let PickerMouseEvent::Key(key) =
        handle_picker_mouse(&mut tab.app, &interfaces.picker, click(all_lan))
    else {
        panic!("An interface choice should apply on the first click");
    };
    hosts::handle_picker_key(&mut tab.app, key);
    assert!(
        matches!(&tab.app.host_picker, Some(hosts::HostPicker::Advanced(form)) if form.interface_picker.is_none() && form.listen_label() == "All LAN interfaces")
    );

    hosts::handle_picker_key(
        &mut tab.app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    );
    assert!(matches!(
        tab.app.host_picker,
        Some(hosts::HostPicker::RemoteMenu {
            selected: hosts::REMOTE_ADVANCED,
            ..
        })
    ));
}

#[test]
fn relay_diagnostic_must_be_selected_before_copying() {
    crate::widgets::init_test_theme();
    let mut tab = test_tab(1);
    let message = format!(
        "Set VANORA_RELAY_URL to the service root. {}End of full diagnostic.",
        "More diagnostic details. ".repeat(40)
    );
    hosts::finish_hosting(
        &mut tab.app,
        hosts::HostTransport::Relay,
        Err(message.clone()),
        None,
    );
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(58, 16)).unwrap();
    let mut frame = terminal.get_frame();
    let mut rows = draw(&tab.app, &[], 0, &mut frame, ImageProtocol::Off);
    rows.feedback = feedback::draw(&mut frame, &tab.app, tab.id, &rows);
    let hit = rows
        .feedback
        .as_ref()
        .expect("the painted diagnostic is selectable");
    assert_eq!(hit.text, message);

    // Enter a runtime without running clipboard tasks against the test machine's clipboard.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let (events, _receiver) = mpsc::unbounded_channel();
    let copy = Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(!tab.app.feedback_focused);
    assert_eq!(
        handle_clipboard_event(&mut tab, &copy, &rows, &events),
        None
    );
    for button in [MouseButton::Left, MouseButton::Right] {
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(button),
            column: hit.area.x,
            row: hit.area.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            handle_clipboard_event(&mut tab, &click, &rows, &events),
            Some(false)
        );
        assert!(tab.app.feedback_focused);
        assert_eq!(runtime.metrics().num_alive_tasks(), 0);
    }

    let mut selected = draw(&tab.app, &[], 0, &mut frame, ImageProtocol::Off);
    selected.feedback = feedback::draw(&mut frame, &tab.app, tab.id, &selected);
    let hit = selected.feedback.as_ref().unwrap();
    assert_eq!(hit.text, message);
    assert!(
        frame.buffer_mut()[(hit.area.x, hit.area.y)]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED)
    );
    let visible = frame_rows(frame.buffer_mut(), 58, 16);
    assert!(visible.iter().any(|line| line.contains("copy error")));
    assert_eq!(
        handle_clipboard_event(&mut tab, &copy, &selected, &events),
        Some(false)
    );
    assert_eq!(runtime.metrics().num_alive_tasks(), 1);
}

#[test]
fn the_paste_request_a_right_click_runs_matches_ctrl_v_and_keeps_the_selection() {
    let selection = TranscriptSelection {
        source: [None, None],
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
        Action::SelectModel { value, speed: ModelSpeed::Standard } if value == "openai/gpt-5"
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
        Action::Submit(submission) if submission.text == "hello"
    ));
    let _ = std::fs::remove_file(path);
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

#[test]
fn alt_enter_follow_up_is_ignored_while_prompt_autocomplete_is_open() {
    let mut app = test_app();
    app.state = RunState::Running;
    app.set_prompt("/he".to_owned());
    app.prompt_autocomplete_menu = Some(PromptAutocompleteMenu {
        items: vec![PromptAutocompleteItem {
            label: "/help".to_owned(),
            description: "Show help".to_owned(),
            value: "/help".to_owned(),
            ..Default::default()
        }],
        selected: 0,
    });

    let action = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
        80,
    );
    assert!(
        matches!(action, Action::None),
        "Alt+Enter must not queue half-typed text while autocomplete is open"
    );
    assert_eq!(app.prompt, "/he");
    assert!(app.prompt_autocomplete_menu.is_some());
}

#[test]
fn prompt_autocomplete_preserves_following_folded_paste_marker() {
    let mut app = test_app();
    let long_paste = (1..=12)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.set_prompt("/mo".to_owned());
    app.cursor = 3;
    app.insert_prompt_paste(&long_paste);
    assert!(
        app.prompt.starts_with("/mo[paste #1 +12 lines]"),
        "{}",
        app.prompt
    );
    app.cursor = 3;
    let key = PromptAutocompleteKey {
        context: PromptAutocompleteContext::SlashCommand,
        replacement_start: 0,
        cursor_byte: 3,
        prefix: "/mo".to_owned(),
    };
    let item = PromptAutocompleteItem {
        label: "/model".to_owned(),
        description: "Select model".to_owned(),
        value: "/model".to_owned(),
        ..Default::default()
    };
    apply_prompt_autocomplete(&mut app, &key, &item);
    assert_eq!(app.prompt, "/model [paste #1 +12 lines]");
    assert_eq!(app.prompt_pastes.len(), 1);
    assert_eq!(app.expanded_prompt(), format!("/model {long_paste}"));
}

#[test]
fn higher_priority_modals_and_interactions_preempt_open_transcript_search() {
    let mut app = test_app();
    input::open_transcript_search(&mut app, "needle");
    assert!(input::search_owns_input(&app));

    // The local workspace trust manager receives Esc instead of transcript search.
    let trust_dir = tempfile::tempdir().unwrap();
    app.local_workspace_trust = Some(trust_prompt::WorkspaceTrustPrompt::Manage(Box::new(
        trust_prompt::manager::Manager::new(
            vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(trust_dir.path()),
            trust_dir.path(),
        )
        .unwrap(),
    )));
    assert!(!input::search_owns_input(&app));
    let action = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(matches!(action, Action::None));
    assert!(app.local_workspace_trust.is_none());
    assert!(
        app.search.is_some(),
        "search stayed underneath while trust prompt handled Esc"
    );

    // Compact confirmation receives Esc instead of transcript search.
    app.compact_confirm = Some(0);
    assert!(!input::search_owns_input(&app));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(app.compact_confirm.is_none());
    assert!(app.search.is_some());

    // Pending interaction preempts transcript search for both keys and paste.
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions.push_back(question_interaction());
    assert!(!input::search_owns_input(&app));
    assert_eq!(
        paste::bracketed_paste_target(&app),
        paste::BracketedPasteTarget::Interaction
    );
}

fn permission_request(id: u64) -> UiEvent {
    UiEvent::Interaction(UiInteractionRequest::Remote {
        id,
        kind: InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: json!({ "command": "cargo test" }),
            reason: None,
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
            once_only: false,
        },
        deferred: false,
    })
}

#[test]
fn typing_goes_on_in_the_draft_when_a_request_appears_between_two_keys() {
    let start = Instant::now();
    let at = |millis| start + Duration::from_millis(millis);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut guard = input::RequestGuard::default();
    let mut app = test_app();
    app.state = RunState::Running;
    assert!(!guard.holds_back(1, &mut app, &key(KeyCode::Char('l')), at(0)));
    app.insert_char('l');

    // The first key after the request comes before a frame shows it, the others while the typing
    // goes on: letters that would answer, and the Enter that was to send the message.
    app.handle_worker_event(permission_request(7));
    assert!(guard.holds_back(1, &mut app, &key(KeyCode::Char('a')), at(200)));
    let (_, drawn) = draw_rows(&app, &[], 80, 24);
    assert_eq!(drawn.request, Some(7));
    guard.painted(drawn.request.map(|id| (1, id)), at(210));
    for (code, millis) in [
        (KeyCode::Char('s'), 900),
        (KeyCode::Char('t'), 1_700),
        (KeyCode::Enter, 2_500),
    ] {
        assert!(guard.holds_back(1, &mut app, &key(code), at(millis)));
    }
    assert_eq!(app.prompt, "last");
    assert_eq!(app.pending_interactions.len(), 1);

    // After a pause the same letter answers, and the draft is still there.
    let answer = key(KeyCode::Char('a'));
    assert!(!guard.holds_back(1, &mut app, &answer, at(3_600)));
    assert!(matches!(
        handle_key(&mut app, answer, 80),
        Action::Respond(InteractionResponse::Permission(
            PermissionDecision::AllowOnce
        ))
    ));
    assert_eq!(app.prompt, "last");
}

#[test]
fn a_key_answers_only_the_request_it_was_pressed_for() {
    let start = Instant::now();
    let at = |millis| start + Duration::from_millis(millis);
    let answer = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
    let mut guard = input::RequestGuard::default();
    let mut app = test_app();
    app.state = RunState::Running;
    app.handle_worker_event(permission_request(1));
    app.handle_worker_event(permission_request(2));

    // A reader who looks at a request and presses one key is not held up. The second half of a
    // double press is neither an answer to the next request nor text.
    guard.painted(Some((1, 1)), at(0));
    assert!(!guard.holds_back(1, &mut app, &answer, at(400)));
    app.respond_to_interaction(InteractionResponse::Permission(
        PermissionDecision::AllowOnce,
    ));
    guard.painted(Some((1, 2)), at(420));
    assert!(guard.holds_back(1, &mut app, &answer, at(500)));
    assert!(!guard.holds_back(1, &mut app, &answer, at(900)));
    assert_eq!(app.prompt, "");

    // A request that puts a question aside does not take the words typed for the question.
    let mut app = test_app();
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::Interaction(UiInteractionRequest::Remote {
        deferred: true,
        id: 3,
        kind: InteractionKind::Question {
            question: "Which label?".to_owned(),
            choices: Vec::new(),
            questions: Vec::new(),
            target: None,
        },
    }));
    guard.painted(Some((1, 3)), at(5_000));
    assert!(!guard.holds_back(1, &mut app, &answer, at(5_500)));
    app.handle_worker_event(permission_request(4));
    guard.painted(Some((1, 4)), at(5_600));
    assert!(guard.holds_back(1, &mut app, &answer, at(6_100)));
    assert_eq!(app.prompt, "");
}

#[test]
fn queue_draft_restores_record_undo_and_exit_history_browsing() {
    let mut app = test_app();
    app.add_prompt_history("older command");
    app.set_prompt("typed draft".to_owned());
    app.navigate_prompt_history(-1);
    assert!(app.prompt_history_index.is_some());
    assert_eq!(app.prompt, "older command");

    app.handle_worker_event(UiEvent::QueueDraftRestored(QueueDraftRestore {
        messages: vec!["queued follow-up".to_owned()],
        images: Vec::new(),
        image_source_bytes: 0,
        matched_requests: Vec::new(),
        unmatched_messages: 0,
        reason: QueueRestoreReason::Dequeue,
    }));
    assert!(app.prompt_history_index.is_none());
    assert_eq!(app.prompt, "queued follow-up\n\nolder command");

    app.undo_prompt();
    assert_eq!(app.prompt, "older command");

    // Failed queue input restoring onto an empty prompt also records undo and exits history.
    app.set_prompt(String::new());
    app.prompt_history_index = Some(0);
    app.handle_worker_event(UiEvent::QueueInputFinished {
        request: QueuedInputRequest {
            mode: QueueInputMode::FollowUp,
            command: "failed queued cmd".to_owned(),
            message: "failed queued cmd".to_owned(),
            images: Vec::new(),
            image_source_bytes: 0,
        },
        error: Some("disconnected".to_owned()),
        uncertain: false,
    });
    assert!(app.prompt_history_index.is_none());
    assert_eq!(app.prompt, "failed queued cmd");
    app.undo_prompt();
    assert_eq!(app.prompt, "");
}
