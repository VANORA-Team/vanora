//! Sessions: the session picker and tree, resume and fork, tab shutdown, and remote history.

use super::*;

#[test]
fn remote_copy_reads_the_core_even_when_a_reply_is_cached() {
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.last_assistant_text = Some("A reply from the previous branch".to_owned());
    assert!(handle_tui_copy_command(
        &mut app,
        None,
        Some(&setting_tx),
        "/copy",
        4,
        &event_tx,
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::CopyLastAssistant)
    ));
    assert!(event_rx.try_recv().is_err());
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
        session_name_control: None,
        local_resources: None,
        session_store: None,
        session_id: None,
        bash_control: BashControlHandle::default(),
        queue_control: None,
        host: None,
        remote_session_id: None,
        remote_workspace: None,
        prompt_tx: Some(prompt_tx),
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
        session_name_control: None,
        local_resources: None,
        session_store: None,
        session_id: None,
        bash_control: BashControlHandle::default(),
        queue_control: None,
        host: None,
        remote_session_id: None,
        remote_workspace: None,
        prompt_tx: Some(prompt_tx),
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
    detach_tab(tab, None, &mut event_rx, &mut deferred_events);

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
fn tree_only_dispatches_navigation_after_confirmation_while_streaming() {
    let (tree, _root, _assistant, sibling) = sample_session_tree();
    let mut app = test_app();
    app.state = RunState::Running;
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
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert_eq!(app.state, RunState::Running);
    assert!(app.branch_picker.is_some(), "the tree waits underneath");
    let picker = app
        .branch_summary_picker
        .as_ref()
        .expect("summary selector");
    assert_eq!(picker.selected, 0);
    assert_eq!(picker.target, sibling);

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
            assert_eq!(target, sibling);
            assert!(!summarize);
            assert!(custom_instructions.is_none());
        }
        _ => panic!("No summary should dispatch a tree jump without a summary"),
    }
    assert!(app.branch_picker.is_none());
    assert!(app.branch_summary_picker.is_none());
}

#[test]
fn tree_summary_selector_dispatches_summarize_and_custom_answers() {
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
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        80,
    );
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
            assert_eq!(target, sibling);
            assert!(summarize);
            assert!(custom_instructions.is_none());
        }
        _ => panic!("Summarize should dispatch a summarizing tree jump"),
    }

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
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        80,
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        80,
    );
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.branch_summary_editor.is_some());
    for character in "focus tests".chars() {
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
        Action::NavigateTree {
            target,
            summarize,
            custom_instructions,
        } => {
            assert_eq!(target, sibling);
            assert!(summarize);
            assert_eq!(custom_instructions.as_deref(), Some("focus tests"));
        }
        _ => panic!("custom instructions should travel with the tree jump"),
    }
}

#[test]
fn tree_summary_selector_cancels_back_to_the_tree() {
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
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert!(app.branch_summary_picker.is_some());
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.branch_summary_picker.is_none());
    assert!(app.branch_picker.is_some());
    assert_eq!(app.status, "Session tree");
}

#[test]
fn tree_skip_prompt_jumps_without_a_summary_selector() {
    let (tree, _root, _assistant, sibling) = sample_session_tree();
    let mut app = test_app();
    app.branch_summary_skip_prompt = true;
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
            assert_eq!(target, sibling);
            assert!(!summarize);
            assert!(custom_instructions.is_none());
        }
        _ => panic!("skipPrompt should jump directly"),
    }
    assert!(app.branch_summary_picker.is_none());
    assert!(app.branch_picker.is_none());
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
        .map(crate::tui::line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Steering   first steer"), "{text}");
    assert!(text.contains("Follow-up  second follow"), "{text}");
    assert!(text.contains("Queued · 3 messages"), "{text}");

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
    assert_eq!(app.prompt, "/rename ");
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
    assert!(
        app.session_picker
            .as_ref()
            .unwrap()
            .rename_editor()
            .is_some()
    );
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(!route_bracketed_paste(&mut app, "中文\r\n#"));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            80
        ),
        Action::PasteClipboard
    ));
    let target = clipboard_paste_target(&app).unwrap();
    assert!(!apply_clipboard_paste(
        &mut app,
        target,
        ClipboardPayload::Text(" done".to_owned()),
    ));
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) {
        Action::RenameSession { session_id, name } => {
            assert_eq!(session_id, id);
            assert_eq!(name, "oldx中文 # done");
        }
        _ => panic!("session picker rename should dispatch RenameSession"),
    }
}

#[test]
fn session_picker_keeps_failed_rename_and_refilters_after_retry() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::project(directory.path());
    let id = SessionId::new();
    let mut tabs = [test_tab(1)];
    let mut picker = SessionPicker::new(vec![session_item(id, "old", None)], None, None);
    picker.query = LineEditor::at_end("old");
    picker.refilter();
    picker.mode = SessionPickerMode::Rename(SessionRenameEditor {
        session_id: id,
        name: LineEditor::at("renamed", 3),
    });
    tabs[0].app.session_picker = Some(picker);

    rename_picked_session(&mut tabs, 0, &store, id, "renamed");
    let app = &tabs[0].app;
    let picker = app.session_picker.as_ref().unwrap();
    assert!(app.status.contains("Could not rename session"));
    let draft = &picker.rename_editor().unwrap().name;
    assert_eq!(draft.as_str(), "renamed");
    assert_eq!(draft.cursor, 3);
    assert_eq!(picker.query.as_str(), "old");

    store
        .create_with_id(id, crate::runtime::SessionMetadata::default(), None)
        .unwrap();
    rename_picked_session(&mut tabs, 0, &store, id, "renamed");
    let picker = tabs[0].app.session_picker.as_ref().unwrap();
    assert!(picker.rename_editor().is_none());
    assert!(picker.filtered.is_empty());
    assert_eq!(picker.items[0].display_name.as_deref(), Some("renamed"));
    assert_eq!(store.load(id).unwrap().display_name(), Some("renamed"));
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
        let metadata = crate::runtime::SessionMetadata::new(json!({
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
                json!({"type": "user", "payload": name}),
            )
            .unwrap();
        store.set_display_name(session.id, name).unwrap();
        created.push(session.id);
    }
    let empty = store
        .create(crate::runtime::SessionMetadata::default())
        .unwrap();
    let setup_only = store
        .create_with_id(
            SessionId::new(),
            crate::runtime::SessionMetadata::new(json!({"name": "Named but empty"})),
            Some(("model_change".into(), json!({"modelId": "gpt-4o-mini"}))),
        )
        .unwrap();

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.prompt = "/resume".to_owned();
    app.cursor = app.prompt.graphemes(true).count();
    runtime.block_on(async {
        assert!(handle_tui_resume_command(
            &mut app,
            3,
            ResumeListSource::Local(&store),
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
    assert_eq!(picker.items.len(), created.len());
    assert!(
        picker
            .items
            .iter()
            .all(|item| item.id != empty.id && item.id != setup_only.id)
    );
    for summary in summaries
        .iter()
        .filter(|summary| created.contains(&summary.id))
    {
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

#[test]
fn resume_passes_explicit_uuids_and_prefixes_to_the_loader() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::project(directory.path());
    let (event_tx, _) = mpsc::unbounded_channel();
    let id = SessionId::new();
    for (argument, expected) in [
        (id.to_string(), SessionResumeTarget::Id(id)),
        (
            "AABBCCDD".to_owned(),
            SessionResumeTarget::Prefix("AABBCCDD".to_owned()),
        ),
    ] {
        let mut app = test_app();
        let command = format!("/resume {argument}");
        app.prompt = command.clone();
        assert!(handle_tui_resume_command(
            &mut app,
            3,
            ResumeListSource::Local(&store),
            None,
            None,
            &event_tx,
            &command,
        ));
        assert_eq!(app.pending_resume_session, Some(expected));
        assert!(app.prompt.is_empty());
        assert!(app.session_picker.is_none());
    }
}

#[test]
fn resume_prefix_must_match_exactly_one_available_session() {
    let first = "abcd1234-0000-0000-0000-000000000001"
        .parse::<SessionId>()
        .unwrap();
    let second = "abcd5678-0000-0000-0000-000000000002"
        .parse::<SessionId>()
        .unwrap();
    let ids = [first, second];
    assert_eq!(resolve_session_prefix("ABCD1", ids).unwrap(), first);
    assert!(
        resolve_session_prefix("abcd", ids)
            .unwrap_err()
            .to_string()
            .contains("ambiguous")
    );
    assert!(
        resolve_session_prefix("ffff", ids)
            .unwrap_err()
            .to_string()
            .contains("no session matches")
    );
}

#[test]
fn an_empty_or_failed_resume_listing_flashes_on_the_requesting_tab() {
    for (result, expected) in [
        (Ok(Vec::new()), "No saved sessions found"),
        (
            Err("disconnected".to_owned()),
            "Could not list sessions: disconnected",
        ),
    ] {
        let mut app = test_app();
        app.session_picker_request_id = 1;
        app.handle_worker_event(UiEvent::SessionsLoaded {
            request_id: 1,
            current_dir: None,
            current_session: None,
            result,
        });
        assert!(app.session_picker.is_none());
        assert_eq!(app.flash.as_ref().unwrap().message, expected);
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

#[tokio::test]
async fn resume_uses_saved_model_and_workdir_and_reuses_the_open_tab() {
    widgets::init_test_theme();
    let workspace = tempfile::tempdir().unwrap();
    let previous = tempfile::tempdir().unwrap();
    let store = SessionStore::project(workspace.path());
    let session = store
        .create(crate::runtime::SessionMetadata::new(json!({
            "provider": "openai",
            "api": "openai-responses",
            "model": "gpt-4o-mini",
            "cwd": previous.path(),
        })))
        .unwrap();
    let template_dir = previous.path().join(".vanora/prompts");
    std::fs::create_dir_all(&template_dir).unwrap();
    std::fs::write(
        template_dir.join("resumed-project.md"),
        "Use the old project",
    )
    .unwrap();
    let provider = "openai".parse::<ProviderKind>().unwrap();
    let mode = SessionMode::Local(Box::new(LocalSessionMode {
        provider: provider.clone(),
        api: Some(ProviderApi::OpenAiResponses),
        model: "gpt-4.1-mini".to_owned(),
        model_autocomplete_items: Vec::new(),
        thinking_autocomplete_items: Vec::new(),
        scoped_model_options: Vec::new(),
        keymap: keymap::KeymapCell::new(None),
        signed_out: false,
        cli_plugins: None,
        closing_sessions: Arc::default(),
        pending_sessions: Arc::default(),
        settings: SessionSettings {
            workspace_trusted: false,
            plugins: Arc::new(PluginManager::empty()),
            provider,
            api: Some(ProviderApi::OpenAiResponses),
            model: "gpt-4.1-mini".to_owned(),
            api_key: "test-key".to_owned(),
            api_key_override: Some("test-key".to_owned()),
            base_url_override: Some("http://127.0.0.1:1".to_owned()),
            request_options: Default::default(),
            thinking_selection: ThinkingSelection::Unspecified,
            base_url: Some("http://127.0.0.1:1".to_owned()),
            google_cloud_project: None,
            google_cloud_location: None,
            tool_dir: workspace.path().to_path_buf(),
            agent_user_dir: workspace.path().join("user-agents"),
            agent_project_dir: workspace.path().join(".vanora/agents"),
            settings_skill_paths: Vec::new(),
            settings_prompt_paths: Vec::new(),
            store: store.clone(),
            permission_mode: PermissionModeArg::default(),
            permission_preset: None,
            sandbox_mode: None,
            approval_policy: None,
            auto_review: None,
            mcp: Default::default(),
            prompt_templates: Arc::new(PromptTemplates::default()),
            skills: Arc::new(SkillCatalog::default()),
            scoped_models: Vec::new(),
            session_defaults: SessionDefaults::default(),
            task_completion_notification_mode: TaskCompletionNotificationMode::default(),
            settings: Arc::new(VanoraSettings::default()),
        },
    }));
    let restricted = mode
        .load_resumed_session(SessionResumeTarget::Id(session.id), None)
        .await
        .unwrap();
    assert!(!restricted.settings.workspace_trusted);
    assert!(
        restricted
            .settings
            .prompt_templates
            .commands()
            .next()
            .is_none()
    );

    crate::runtime::workspace_trust::WorkspaceTrustStore::new(workspace.path())
        .set(previous.path(), true)
        .unwrap();
    let loaded = mode
        .load_resumed_session(SessionResumeTarget::Id(session.id), None)
        .await
        .unwrap();
    assert_eq!(loaded.session.model_info().unwrap()["id"], "gpt-4o-mini");
    assert_eq!(
        loaded.settings.tool_dir,
        crate::runtime::workspace_trust::resolve_workspace(previous.path()).unwrap()
    );
    assert!(
        loaded
            .settings
            .prompt_templates
            .commands()
            .any(|command| command.name == "resumed-project")
    );

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut tabs = vec![test_tab(1)];
    let (mut active, mut next) = (0, 2);
    place_loaded_resume(
        &mut tabs,
        &mut active,
        &mut next,
        &mode,
        &event_tx,
        1,
        Ok(loaded),
    );
    // The tab resolves its root, so it names the saved directory by its canonical path: Windows
    // adds the `\\?\` prefix and macOS resolves the temporary directory's symlink.
    assert_eq!(
        tabs[active].autocomplete_root.as_deref(),
        Some(previous.path().canonicalize().unwrap().as_path())
    );
    assert_eq!(tabs[active].app.model_label, "gpt-4o-mini");

    // A working session is renamed through its own handle on its name, which keeps the change in
    // order with what the run saves: from its own tab as from another.
    tabs[active].app.state = RunState::Running;
    rename_picked_session(
        &mut tabs,
        active,
        &store,
        session.id,
        "renamed while running",
    );
    assert_eq!(
        store.load(session.id).unwrap().display_name(),
        Some("renamed while running")
    );
    rename_picked_session(&mut tabs, 0, &store, session.id, "renamed from another tab");
    assert_eq!(
        tabs[active].app.session_name.as_deref(),
        Some("renamed from another tab")
    );
    assert_eq!(
        store.load(session.id).unwrap().display_name(),
        Some("renamed from another tab")
    );
    tabs[active].app.state = RunState::Editing;

    let loaded_again = mode
        .load_resumed_session(SessionResumeTarget::Id(session.id), None)
        .await
        .unwrap();
    active = 0;
    place_loaded_resume(
        &mut tabs,
        &mut active,
        &mut next,
        &mode,
        &event_tx,
        1,
        Ok(loaded_again),
    );
    assert_eq!(tabs.len(), 2);
    assert_eq!(active, 1);
    assert_eq!(next, 3);

    active = 0;
    mode.request_resume(
        &mut tabs,
        &mut active,
        SessionResumeTarget::Id(session.id),
        &mut next,
        &event_tx,
    );
    assert_eq!(active, 1);
    assert_eq!(next, 3);

    let SessionMode::Local(local) = &mode else {
        unreachable!();
    };
    assert!(local.delete_session(&tabs, session.id).is_err());
    assert!(store.load(session.id).is_ok());

    let mut closing = tabs.pop().unwrap();
    let (finish_worker, worker_shutdown) = tokio::sync::oneshot::channel();
    closing.worker = Some(tokio::spawn(async move {
        worker_shutdown.await?;
        Ok(())
    }));
    let worker = closing.worker.as_ref().unwrap().abort_handle();
    detach_tab(
        closing,
        mode.closing_local_sessions(),
        &mut event_rx,
        &mut VecDeque::new(),
    );
    let error = mode
        .load_resumed_session(SessionResumeTarget::Id(session.id), None)
        .await
        .err()
        .expect("a detached worker still owns the session");
    assert!(error.to_string().contains("still closing"));
    assert!(local.delete_session(&tabs, session.id).is_err());

    finish_worker.send(()).unwrap();
    time::timeout(Duration::from_secs(1), async {
        while !worker.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let prefix = session.id.to_string()[..8].to_ascii_uppercase();
    active = 0;
    mode.request_resume(
        &mut tabs,
        &mut active,
        SessionResumeTarget::Prefix(prefix),
        &mut next,
        &event_tx,
    );
    assert!(local.delete_session(&tabs, session.id).is_err());
    let (_, response) = time::timeout(Duration::from_secs(2), async {
        loop {
            let event = event_rx.recv().await.unwrap();
            if matches!(event.1, UiEvent::TabResumed { .. }) {
                return event;
            }
        }
    })
    .await
    .unwrap();
    assert!(local.delete_session(&tabs, session.id).is_err());
    let UiEvent::TabResumed {
        result,
        _reservation: reservation,
    } = response
    else {
        unreachable!("waited for a resume reply");
    };
    place_loaded_resume(
        &mut tabs,
        &mut active,
        &mut next,
        &mode,
        &event_tx,
        1,
        *result,
    );
    drop(reservation);

    open_new_tab(&mut tabs, &mut active, &mode, &event_tx, &mut next).await;
    assert_eq!(tabs.len(), 3);
    let expected_workspace =
        crate::runtime::workspace_trust::resolve_workspace(previous.path()).unwrap();
    let draft = tabs.pop().unwrap();
    assert_eq!(
        draft.local_resources.as_ref().unwrap().directory,
        expected_workspace
    );

    let mut last_tab = vec![draft];
    let mut deferred = VecDeque::new();
    assert!(
        !close_tab_at(
            0,
            &mut last_tab,
            &mut active,
            &mode,
            &event_tx,
            &mut event_rx,
            &mut deferred,
            &mut next,
        )
        .await
        .unwrap()
    );
    let replacement = last_tab.pop().unwrap();
    assert_eq!(
        replacement.local_resources.as_ref().unwrap().directory,
        expected_workspace
    );
    shutdown_tab(replacement, &mut event_rx, &mut deferred).await;

    let closing = tabs.pop().unwrap();
    let worker = closing.worker.as_ref().unwrap().abort_handle();
    detach_tab(
        closing,
        mode.closing_local_sessions(),
        &mut event_rx,
        &mut VecDeque::new(),
    );
    time::timeout(Duration::from_secs(1), async {
        while !worker.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the actual idle worker stops after detaching");
    local.delete_session(&tabs, session.id).unwrap();
    assert!(store.load(session.id).is_err());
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
    assert_eq!(
        tabs[1].app.flash.as_ref().unwrap().message,
        "Could not resume session: session file is unreadable",
    );
    assert_eq!(active_tab, 0, "the frame stays on the tab that asked");
    assert_eq!(next_tab_id, 8, "a failed load does not use a tab id");
}

#[test]
fn a_failed_remote_resume_flashes_without_opening_a_tab() {
    let mut tabs = vec![test_tab(7)];
    let mut active_tab = 0;
    let (event_tx, _) = mpsc::unbounded_channel();
    place_remote_tab(
        &mut tabs,
        &mut active_tab,
        7,
        Err("not found".to_owned()),
        &event_tx,
    );
    assert_eq!(tabs.len(), 1);
    assert_eq!(active_tab, 0);
    assert_eq!(
        tabs[0].app.flash.as_ref().unwrap().message,
        "Could not open remote session · not found",
    );
}

#[test]
fn remote_updates_only_reach_tabs_on_the_same_host_and_session() {
    let mut tabs = vec![test_tab(1), test_tab(2), test_tab(3)];
    for (tab, host) in tabs.iter_mut().zip(["build", "build", "dev"]) {
        tab.host = Some(Arc::from(host));
        tab.remote_session_id = Some("same-session-id".to_owned());
    }
    let (event_tx, _) = mpsc::unbounded_channel();
    dispatch_worker_event_with_notification(
        &mut tabs,
        1,
        UiEvent::SessionNameInfo(Some("Build result".to_owned())),
        false,
        &event_tx,
    );
    assert_eq!(tabs[0].app.session_name.as_deref(), Some("Build result"));
    assert_eq!(tabs[1].app.session_name.as_deref(), Some("Build result"));
    assert_eq!(tabs[2].app.session_name, None);
    assert!(tabs[1].title.starts_with("build · "));
}

#[test]
fn an_automatic_title_names_the_tab_and_its_tokens_are_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let mut session = test_local_session(directory.path());
    let control = session.session_name_control_handle();
    let source = session.session_title_source().unwrap();
    let mut tabs = vec![test_tab(1)];
    tabs[0].session_name_control = Some(control.clone());
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    tabs[0].setting_tx = setting_tx;
    let (event_tx, _) = mpsc::unbounded_channel();
    let title = crate::runtime::SessionTitle {
        title: "Fix the flaky retry test".to_owned(),
        usage: None,
        provider: "openai".to_owned(),
        model: "gpt-5".to_owned(),
    };
    let usage = Arc::new(source.pending_usage(title.clone()));
    control.set(&title.title).unwrap();
    dispatch_worker_event_with_notification(
        &mut tabs,
        1,
        UiEvent::SessionTitled(Arc::clone(&usage)),
        false,
        &event_tx,
    );
    assert_eq!(
        tabs[0].app.session_name.as_deref(),
        Some("Fix the flaky retry test")
    );
    // The tab strip shows the start of it.
    assert!(
        tabs[0].title.starts_with("Fix the flaky"),
        "{}",
        tabs[0].title
    );
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::RecordSessionTitle(recorded)) if Arc::ptr_eq(&usage, &recorded)
    ));

    // A manual rename between generation and UI dispatch takes precedence.
    control.set("Mine").unwrap();
    dispatch_worker_event_with_notification(
        &mut tabs,
        1,
        UiEvent::SessionTitled(Arc::clone(&usage)),
        false,
        &event_tx,
    );
    assert_eq!(tabs[0].app.session_name.as_deref(), Some("Mine"));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::RecordSessionTitle(_))
    ));
    session.new_session(None).unwrap();
    dispatch_worker_event_with_notification(
        &mut tabs,
        1,
        UiEvent::SessionTitled(usage),
        false,
        &event_tx,
    );
    assert!(
        setting_rx.try_recv().is_err(),
        "a stale title is not billed to the current session"
    );
    assert_eq!(tabs[0].app.session_name.as_deref(), Some("Mine"));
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
        .and_then(SessionPicker::rename_editor)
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
    assert_eq!(picker.pending_delete(), Some(beta));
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
    assert_eq!(picker.pending_delete(), Some(beta));
    assert_eq!(
        picker.query, "",
        "other keys do not edit the query while confirming"
    );
    assert!(clipboard_paste_target(&app).is_none());
    assert!(focused_clipboard_text(&app).is_none());
    assert!(!route_bracketed_paste(&mut app, "alpha"));
    let picker = app.session_picker.as_ref().unwrap();
    assert!(picker.query.is_empty());
    assert_eq!(picker.selected, 1);
    assert_eq!(picker.pending_delete(), Some(beta));

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80,
        ),
        Action::None
    ));
    assert_eq!(
        app.session_picker.as_ref().unwrap().pending_delete(),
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
    assert_eq!(picker.pending_delete(), None);
}

#[test]
fn session_picker_drops_a_clipboard_read_from_a_previous_mount() {
    let mut app = test_app();
    app.session_picker = Some(SessionPicker::new(Vec::new(), None, None));
    let target = clipboard_paste_target(&app).unwrap();
    app.clipboard_paste_focus = Some(target.clone());
    let focus_version = app.clipboard_focus_version;

    app.session_picker = Some(SessionPicker::new(Vec::new(), None, None));
    app.handle_worker_event(UiEvent::ClipboardPasteFinished {
        target,
        focus_version,
        payload: ClipboardPayload::Text("old search".to_owned()),
    });

    assert!(app.session_picker.as_ref().unwrap().query.is_empty());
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
    assert_eq!(picker.pending_delete(), None);

    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Backspace, KeyModifiers::CONTROL), 80),
        Action::None
    ));
    assert_eq!(
        app.session_picker.as_ref().unwrap().pending_delete(),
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
    let metadata = crate::runtime::SessionMetadata::new(json!({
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
    let config = crate::runtime::RunConfig {
        provider: "openai".parse().unwrap(),
        api: Some(crate::runtime::ProviderApi::OpenAiResponses),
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
        thinking_selection: ThinkingSelection::Unspecified,
        permission_mode: Default::default(),
        permission_preset: None,
        sandbox_mode: None,
        approval_policy: None,
        auto_review: None,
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
fn fork_targets_install_from_core_choices() {
    let id = SessionId::new();
    let entry_id = EntryId::new();
    let mut app = test_app();
    install_fork_targets(
        &mut app,
        id,
        Ok(vec![crate::protocol::ForkMessage {
            entry_id: entry_id.to_string(),
            text: "first".to_owned(),
            images: Vec::new(),
        }]),
    );

    let picker = app.branch_picker.as_ref().expect("the fork picker opens");
    assert!(matches!(picker.kind, BranchPickerKind::Fork));
    assert_eq!(picker.items.len(), 1);
    assert_eq!(picker.session_id, id);
    assert_eq!(picker.items[0].entry_id, Some(entry_id));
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
    let target = directory.path().join("export #1.html");
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.prompt = format!("/export {}", target.display());
    let runtime = test_runtime();
    assert!(runtime.block_on(async {
        handle_tui_export_command(
            &mut app,
            3,
            Some(SessionExportSource::Local(reader)),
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
    let target = widgets::status_line::strip_verbatim_prefix(&target.canonicalize().unwrap());
    assert_eq!(
        app.status,
        format!("Exported session to {}", target.display())
    );
    let (_, rows) = draw_rows(&app, &[], 26, 24);
    assert!(rows.hyperlinks.len() > 1, "the path wraps across rows");
    for hit in rows.hyperlinks {
        assert!(hit.url.ends_with("/export%20%231.html"));
        assert!(app.transcript.export_links.contains(&hit.url));
        assert_eq!(
            url::Url::parse(&hit.url).unwrap().to_file_path().unwrap(),
            target
        );
    }
}

#[test]
fn jsonl_export_shows_the_path_as_text() {
    let mut app = test_app();
    let path = std::env::current_dir().unwrap().join("export.jsonl");
    app.handle_worker_event(UiEvent::ExportFinished {
        format: crate::runtime::SessionExportFormat::Jsonl,
        result: Ok(path.clone()),
    });

    let (_, rows) = draw_rows(&app, &[], 80, 24);
    assert!(rows.hyperlinks.is_empty());
    assert!(
        app.transcript
            .text
            .contains(&format!("[session exported: {}]", path.display()))
    );
}

#[tokio::test]
async fn remote_export_replaces_the_destination_only_after_a_complete_download() {
    use crate::runtime::SessionExportFormat;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let directory = tempfile::tempdir().expect("export directory");
    let destination = directory.path().join("remote.html");
    let id = SessionId::new();
    std::fs::write(&destination, b"existing export").expect("write existing destination");

    for (length, body, success) in [
        (40, "<!doctype html>", false),
        (15, "<!doctype html>", true),
    ] {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("listen for the download");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let server = tokio::spawn(async move {
            let (connection, _) = listener.accept().await.expect("accept export request");
            let mut stream = BufReader::new(connection);
            let mut line = String::new();
            stream.read_line(&mut line).await.expect("read request");
            assert!(line.starts_with(&format!("GET /v2/sessions/{id}/export.html ")));
            loop {
                line.clear();
                assert!(stream.read_line(&mut line).await.expect("read header") > 0);
                if line == "\r\n" {
                    break;
                }
            }
            stream
                .get_mut()
                .write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Disposition: attachment\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}")
                        .as_bytes(),
                )
                .await
                .expect("send export response");
        });
        let client = RemoteServerClient::new(&url, "test-token").expect("remote client");
        let result = time::timeout(
            Duration::from_secs(5),
            export_remote_session(
                client,
                id,
                Some(destination.to_string_lossy().into_owned()),
                SessionExportFormat::Html,
            ),
        )
        .await
        .expect("download finished before timeout");
        assert_eq!(result.is_ok(), success);
        let expected = if success { body } else { "existing export" };
        assert_eq!(
            std::fs::read_to_string(&destination).expect("read export destination"),
            expected
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        server.await.expect("finish export response");
    }
}

#[test]
fn copying_without_an_assistant_message_reports_it_after_the_read() {
    let directory = tempfile::tempdir().unwrap();
    let (reader, _session_id, _store) = stored_session_reader(directory.path());
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    let runtime = test_runtime();
    assert!(runtime.block_on(async {
        handle_tui_copy_command(&mut app, Some(&reader), None, "/copy", 4, &event_tx)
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
        format: crate::runtime::SessionExportFormat::Html,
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

    app.append_streaming_text("<thinking>Pending before navigation");
    let mut fresh = Transcript::default();
    fresh.push_str("fresh");
    app.handle_worker_event(UiEvent::TranscriptRefreshed {
        id: current,
        result: Ok(fresh),
    });
    app.finish_assistant_markdown();
    assert_eq!(app.transcript.text, "fresh");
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

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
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
            assert!(!summarize, "the default answer navigates without a summary");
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

#[test]
fn remote_shell_submissions_preserve_context_mode_and_require_write_access() {
    let mut app = test_app();
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    for access in [None, Some(RemoteAccess::Owner)] {
        app.remote_access = access;
        for (draft, excluded) in [("!echo hello", false), ("!!echo hello", true)] {
            app.set_prompt(draft.to_owned());
            assert!(matches!(
                handle_key(&mut app, enter, 80),
                Action::SubmitBash { command, exclude_from_context }
                    if command == "echo hello" && exclude_from_context == excluded
            ));
        }
    }
    app.remote_access = Some(RemoteAccess::Grant {
        grant_id: "grant".to_owned(),
        session_id: SessionId::new().to_string(),
        permission: RemoteGrantPermission::View,
        expires_at_ms: None,
        participant_name: None,
    });
    assert!(matches!(handle_key(&mut app, enter, 80), Action::None));
    assert_eq!(app.status, "View-only guest · prompts are disabled");
}

#[test]
fn two_steering_submissions_are_accepted_before_the_first_is_acknowledged() {
    let (queue_tx, mut queue_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.state = RunState::Running;
    app.set_prompt("first".to_owned());
    assert!(queue_steer_prompt(&mut app, &queue_tx, false));
    app.set_prompt("second".to_owned());
    assert!(queue_steer_prompt(&mut app, &queue_tx, false));

    assert_eq!(app.pending_queue_inputs.len(), 2);
    assert_eq!(app.status, "Queueing Steering input…");
    assert!(app.prompt.is_empty(), "both submissions leave the editor");
    let first = queue_rx.try_recv().expect("the first request is sent");
    let second = queue_rx.try_recv().expect("the second request is sent");
    assert_eq!(first.message, "first");
    assert_eq!(second.message, "second");
}

#[test]
fn only_the_acknowledged_request_leaves_the_pending_list() {
    let (queue_tx, _queue_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.state = RunState::Running;
    app.set_prompt("first".to_owned());
    assert!(queue_steer_prompt(&mut app, &queue_tx, false));
    app.set_prompt("second".to_owned());
    assert!(queue_steer_prompt(&mut app, &queue_tx, false));
    let acknowledged = app.pending_queue_inputs[0].clone();

    app.handle_worker_event(UiEvent::QueueInputFinished {
        request: acknowledged,
        error: None,
        uncertain: false,
    });

    assert_eq!(app.pending_queue_inputs.len(), 1);
    assert_eq!(app.pending_queue_inputs[0].message, "second");
}

#[test]
fn queued_steering_and_follow_up_render_in_transcript_without_duplicating_submitted_prompt() {
    let (queue_tx, _queue_rx) = mpsc::unbounded_channel();
    let mut app = test_app();

    crate::tui::run::append_submitted_prompt(&mut app.transcript, "first prompt", "");
    app.painted_submitted_prompt = true;
    app.state = RunState::Running;

    app.set_prompt("steer message".to_owned());
    assert!(queue_steer_prompt(&mut app, &queue_tx, false));
    app.set_prompt("follow-up message".to_owned());
    assert!(queue_follow_up_prompt(&mut app, &queue_tx, false));
    assert!(
        !app.transcript.text.contains("steer message")
            && !app.transcript.text.contains("follow-up message"),
        "queued inputs stay out of the transcript while waiting in the queue"
    );

    let turn_end = |turn| AgentEvent::TurnEnd {
        turn,
        tool_calls: 0,
        usage: None,
        stop_reason: Some("stop".to_owned()),
        response_id: None,
        error_message: None,
        message: None,
        tool_results: Vec::new(),
    };

    // Turn 1 consumes the initial prompt: it was already painted on submit, so it appears once.
    app.handle_agent_event(AgentEvent::AgentStart);
    app.handle_agent_event(AgentEvent::TurnStart { turn: 1 });
    let initial_user = json!({"role": "user", "content": "first prompt"});
    app.handle_agent_event(AgentEvent::MessageStart {
        message: initial_user.clone(),
    });
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: initial_user,
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "working on first".to_owned(),
    });
    app.handle_agent_event(turn_end(1));
    assert_eq!(
        app.transcript.text.matches("first prompt").count(),
        1,
        "{}",
        app.transcript.text
    );

    // Turn 2 drains the queued steer: leaving the queue paints it before the turn's reply.
    app.handle_agent_event(AgentEvent::TurnStart { turn: 2 });
    let steer_user = json!({"role": "user", "content": "steer message"});
    app.handle_agent_event(AgentEvent::MessageStart {
        message: steer_user.clone(),
    });
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: steer_user,
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "applied steer".to_owned(),
    });
    app.handle_agent_event(turn_end(2));
    app.handle_agent_event(AgentEvent::AgentEnd);

    // Next pass drains the queued follow-up (with an attached image).
    app.handle_agent_event(AgentEvent::AgentStart);
    app.handle_agent_event(AgentEvent::TurnStart { turn: 1 });
    let follow_up_user = json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "follow-up message"},
            {"type": "image", "data": "", "mimeType": "image/png"}
        ]
    });
    app.handle_agent_event(AgentEvent::MessageStart {
        message: follow_up_user.clone(),
    });
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: follow_up_user,
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "applied follow-up".to_owned(),
    });

    let text = &app.transcript.text;
    let first_at = text.find("working on first").expect("first reply");
    let steer_at = text.find("steer message").expect("steer user message");
    let steer_reply_at = text.find("applied steer").expect("steer reply");
    let follow_at = text
        .find("follow-up message [1 image(s) attached]")
        .expect("follow-up user message");
    let follow_reply_at = text.find("applied follow-up").expect("follow-up reply");
    assert!(first_at < steer_at && steer_at < steer_reply_at, "{text}");
    assert!(
        steer_reply_at < follow_at && follow_at < follow_reply_at,
        "{text}"
    );
}

#[test]
fn queued_skill_invocation_renders_as_skill_card_when_consumed() {
    let mut app = test_app();
    app.state = RunState::Running;
    app.handle_agent_event(AgentEvent::AgentStart);
    app.handle_agent_event(AgentEvent::TurnStart { turn: 1 });
    let skill_user = json!({
        "role": "user",
        "content": "<skill name=\"review\" location=\"/tmp/SKILL.md\">\nCheck edge cases.\n</skill>\n\ninspectagent_events.rs"
    });
    app.handle_agent_event(AgentEvent::MessageStart {
        message: skill_user.clone(),
    });
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: skill_user,
    });

    assert!(
        !app.transcript.text.contains("<skill "),
        "{}",
        app.transcript.text
    );
    assert!(
        app.transcript.text.contains("Check edge cases."),
        "{}",
        app.transcript.text
    );
    assert!(
        app.transcript.text.contains("inspectagent_events.rs"),
        "{}",
        app.transcript.text
    );
}

#[test]
fn remote_queue_changed_event_clears_empty_queue_without_protocol_error() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut active_prompt = ActiveRemotePrompt::default();
    let mut ignored = HashSet::new();
    let mut settlements = HashMap::new();
    let mut decoder = crate::tui::remote_events::RemoteEventDecoder::default();

    crate::tui::workers::handle_remote_record(
        1,
        RpcOutputRecord::Event(json!({
            "type": "session_queue_changed",
            "steeringCount": 1,
            "followUpCount": 0,
            "isBusy": true,
        })),
        &mut active_prompt,
        &event_tx,
        &mut ignored,
        &mut settlements,
        &mut decoder,
    )
    .expect("non-empty queue notification succeeds");
    assert!(event_rx.try_recv().is_err());

    crate::tui::workers::handle_remote_record(
        1,
        RpcOutputRecord::Event(json!({
            "type": "session_queue_changed",
            "steeringCount": 0,
            "followUpCount": 0,
            "isBusy": true,
        })),
        &mut active_prompt,
        &event_tx,
        &mut ignored,
        &mut settlements,
        &mut decoder,
    )
    .expect("empty queue notification succeeds");
    assert!(matches!(
        event_rx.try_recv(),
        Ok((1, UiEvent::RemoteQueueTexts { steering, follow_up }))
            if steering.is_empty() && follow_up.is_empty()
    ));
}

#[test]
fn a_local_prompt_takes_the_settings_channel_and_a_remote_prompt_does_not() {
    let mut tab = test_tab(3);
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    tab.setting_tx = setting_tx;
    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
    tab.prompt_tx = Some(prompt_tx);

    assert!(crate::tui::run::send_prompt(
        &tab,
        false,
        TuiPrompt {
            text: "local".to_owned(),
            images: Vec::new(),
        },
    ));
    let submitted = setting_rx
        .try_recv()
        .expect("a local prompt arrives on the ordered submission channel");
    assert!(matches!(
        submitted,
        SessionSettingRequest::Prompt(TuiPrompt { ref text, .. }) if text == "local"
    ));
    assert!(
        prompt_rx.try_recv().is_err(),
        "the local tab has no prompt channel"
    );

    assert!(crate::tui::run::send_prompt(
        &tab,
        true,
        TuiPrompt {
            text: "remote".to_owned(),
            images: Vec::new(),
        },
    ));
    assert_eq!(
        prompt_rx
            .try_recv()
            .expect("the remote prompt is sent")
            .text,
        "remote"
    );
    assert!(
        setting_rx.try_recv().is_err(),
        "a remote prompt does not use the settings channel"
    );
}

#[test]
fn combining_marks_in_branch_summary_and_tree_label_editors_do_not_wipe_line_on_backspace() {
    let target = EntryId::new();
    let type_and_backspace = |app: &mut App| {
        for ch in ['a', 'b', 'e', '\u{0301}'] {
            handle_key(
                app,
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                80,
            );
        }
    };

    // branch_summary_editor
    let mut app = test_app();
    app.branch_summary_editor = Some(BranchSummaryEditor {
        target,
        text: String::new(),
        cursor: 0,
    });
    type_and_backspace(&mut app);
    {
        let editor = app.branch_summary_editor.as_ref().expect("summary editor");
        assert_eq!(editor.text, "abe\u{0301}");
        assert_eq!(editor.cursor, 3, "combining mark merges into 'e'");
    }
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        80,
    );
    {
        let editor = app.branch_summary_editor.as_ref().expect("summary editor");
        assert_eq!(
            editor.text, "ab",
            "backspace removes only the combining cluster, never the whole line"
        );
        assert_eq!(editor.cursor, 2);
    }

    // tree_label_edit
    let mut app = test_app();
    app.tree_label_edit = Some(TreeLabelEditor {
        target,
        text: String::new(),
        cursor: 0,
    });
    type_and_backspace(&mut app);
    {
        let editor = app.tree_label_edit.as_ref().expect("tree label editor");
        assert_eq!(editor.text, "abe\u{0301}");
        assert_eq!(editor.cursor, 3);
    }
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        80,
    );
    {
        let editor = app.tree_label_edit.as_ref().expect("tree label editor");
        assert_eq!(editor.text, "ab");
        assert_eq!(editor.cursor, 2);
    }

    // Single combining cluster deleted cleanly with Backspace.
    let mut app = test_app();
    app.tree_label_edit = Some(TreeLabelEditor {
        target,
        text: String::new(),
        cursor: 0,
    });
    for ch in ['e', '\u{0301}'] {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            80,
        );
    }
    assert_eq!(app.tree_label_edit.as_ref().unwrap().cursor, 1);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        80,
    );
    let editor = app.tree_label_edit.as_ref().unwrap();
    assert!(editor.text.is_empty());
    assert_eq!(editor.cursor, 0);
}

#[test]
fn branch_summary_picker_honors_custom_selection_keymap_without_locking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("keybindings.json");
    std::fs::write(
        &path,
        r#"{
            "tui.select.up": "f2",
            "tui.select.down": "f3",
            "tui.select.confirm": "f4",
            "tui.select.cancel": "f5"
        }"#,
    )
    .expect("write keymap");

    let target = EntryId::new();
    let mut app = test_app();
    app.keymap = keymap::KeymapCell::new(Some(path.clone()));
    app.branch_summary_picker = Some(BranchSummaryPicker {
        target,
        selected: 0,
    });

    // Remapped-away default keys must not confirm or cancel.
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.branch_summary_picker.is_some());

    // Custom down (F3) moves selection to "Summarize" (1), custom confirm (F4) dispatches.
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.branch_summary_picker.as_ref().unwrap().selected, 1);
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE), 80),
        Action::NavigateTree {
            target: chosen,
            summarize: true,
            custom_instructions: None,
        } if chosen == target
    ));
    assert!(app.branch_summary_picker.is_none());

    // Custom cancel (F5) closes the picker cleanly.
    app.branch_summary_picker = Some(BranchSummaryPicker {
        target,
        selected: 1,
    });
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.branch_summary_picker.as_ref().unwrap().selected, 0);
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.branch_summary_picker.is_none());
    assert_eq!(app.status, "Session tree");
}

#[test]
fn session_tree_no_tools_filter_hides_real_formatted_tool_entries() {
    let user_id = EntryId::new();
    let model_id = EntryId::new();
    let call_id = EntryId::new();
    let read_result_id = EntryId::new();
    let bash_result_id = EntryId::new();
    let unknown_tool_id = EntryId::new();
    let assistant_id = EntryId::new();

    let entries = vec![
        json!({
            "id": user_id.to_string(),
            "parent_id": null,
            "kind": "message",
            "data": { "type": "user", "payload": "inspect lib.rs" }
        }),
        json!({
            "id": model_id.to_string(),
            "parent_id": user_id.to_string(),
            "kind": "model_change",
            "data": { "model_id": "claude-sonnet-4-5" }
        }),
        json!({
            "id": call_id.to_string(),
            "parent_id": model_id.to_string(),
            "kind": "message",
            "data": {
                "type": "assistant",
                "payload": {
                    "text": "checking files",
                    "tool_calls": [
                        { "id": "tc-read", "name": "read", "input": { "path": "src/lib.rs" } },
                        { "id": "tc-bash", "name": "bash", "input": { "command": "cargo test" } }
                    ]
                }
            }
        }),
        json!({
            "id": read_result_id.to_string(),
            "parent_id": call_id.to_string(),
            "kind": "message",
            "data": { "type": "tool_result", "payload": { "id": "tc-read", "content": "fn main() {}" } }
        }),
        json!({
            "id": bash_result_id.to_string(),
            "parent_id": read_result_id.to_string(),
            "kind": "message",
            "data": { "type": "tool_result", "payload": { "id": "tc-bash", "content": "ok" } }
        }),
        json!({
            "id": unknown_tool_id.to_string(),
            "parent_id": bash_result_id.to_string(),
            "kind": "message",
            "data": { "type": "tool_result", "payload": { "id": "tc-missing", "content": "ok" } }
        }),
        json!({
            "id": assistant_id.to_string(),
            "parent_id": unknown_tool_id.to_string(),
            "kind": "message",
            "data": { "type": "assistant", "payload": "all checks passed" }
        }),
    ];

    let mut state =
        session_tree_state_from_entries(&entries, &HashMap::new(), Some(&assistant_id.to_string()))
            .expect("build tree state");

    assert_eq!(state.nodes[&read_result_id].text, "[read: src/lib.rs]");
    assert_eq!(state.nodes[&bash_result_id].text, "[bash: cargo test]");
    assert_eq!(state.nodes[&unknown_tool_id].text, "[tool]");

    let ids = |items: &[BranchPickerItem]| {
        items
            .iter()
            .filter_map(|item| item.entry_id)
            .collect::<Vec<_>>()
    };

    // Default filter shows user, assistant, and tool results, but hides bookkeeping.
    let default_ids = ids(&flatten_session_tree(&state));
    assert!(default_ids.contains(&user_id));
    assert!(default_ids.contains(&call_id));
    assert!(default_ids.contains(&read_result_id));
    assert!(default_ids.contains(&bash_result_id));
    assert!(default_ids.contains(&unknown_tool_id));
    assert!(default_ids.contains(&assistant_id));
    assert!(!default_ids.contains(&model_id));

    // NoTools filter hides all formatted tool entries while keeping user and assistant entries.
    state.filter = SessionTreeFilter::NoTools;
    let no_tools_ids = ids(&flatten_session_tree(&state));
    assert_eq!(no_tools_ids, vec![user_id, call_id, assistant_id]);
}
