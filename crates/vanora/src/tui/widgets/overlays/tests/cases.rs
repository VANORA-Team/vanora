//! Overlay states used to verify dock layout across terminal widths.

use std::path::PathBuf;

use super::fixtures::{
    SELECTIONS, app_with, fork_items, model_item, model_items, partial_call, scoped_items,
    scoped_models, session_items, session_picker_state, session_tree, streaming_call,
    thinking_picker_state, tree_items,
};
use crate::tui::{
    App, BranchPicker, BranchPickerKind, EntryId, InteractionKind, LineEditor, ModelScope,
    RunState, ScopedModelsEditor, SessionId, SessionPickerMode, SessionRenameEditor, SessionScope,
    SessionTreeFilter, SettingsPicker, SettingsRow, ThemePicker, ThinkingLevel, ThinkingPicker,
    ThinkingSelection, TreeLabelEditor, UiInteractionRequest, login,
};

/// Every overlay state the oracle covers, one app per state.
pub(super) fn overlay_cases() -> Vec<(String, App)> {
    let mut cases: Vec<(String, App)> = Vec::new();
    let mut push = |label: String, app: App| cases.push((label, app));

    let streamed = |expanded: bool| {
        app_with(|app| {
            app.show_streaming_tool_details = expanded;
            app.streaming_tool_calls.insert(
                0,
                streaming_call("call-1", "write_file", "{\n  \"path\": \"src/main.rs\"\n}"),
            );
            app.streaming_tool_calls.insert(
                1,
                streaming_call(
                    "call-2",
                    "bash",
                    "{\n  \"command\": \"cargo test --locked\"\n}",
                ),
            );
        })
    };
    push("streamed tool call collapsed".to_owned(), streamed(false));
    push("streamed tool call expanded".to_owned(), streamed(true));
    push(
        "tool call being written".to_owned(),
        app_with(|app| {
            app.streaming_tool_calls.insert(
                0,
                partial_call("call-1", "write_file", "{\"path\":\"src/main.rs\",\"con"),
            );
        }),
    );

    for (label, selected) in SELECTIONS {
        push(
            format!("thinking picker selected {label}"),
            app_with(|app| {
                app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Medium);
                app.thinking_picker = Some(ThinkingPicker {
                    selected,
                    ..thinking_picker_state()
                });
            }),
        );
    }
    push(
        "thinking picker with no items".to_owned(),
        app_with(|app| {
            app.thinking_picker = Some(ThinkingPicker {
                items: Vec::new(),
                selected: 0,
            })
        }),
    );

    for (label, selected) in SELECTIONS {
        push(
            format!("theme picker selected {label}"),
            app_with(|app| {
                app.theme_picker = Some(ThemePicker::new(
                    vec!["dark".to_owned(), "light".to_owned(), "custom".to_owned()],
                    selected,
                ));
            }),
        );
    }
    push(
        "theme picker with no items".to_owned(),
        app_with(|app| app.theme_picker = Some(ThemePicker::new(Vec::new(), 0))),
    );

    for (label, selected) in SELECTIONS {
        push(
            format!("session picker selected {label}"),
            app_with(|app| {
                app.session_picker = Some(session_picker_state(session_items(3), selected, None));
            }),
        );
    }
    push(
        "session picker scrolled".to_owned(),
        app_with(|app| {
            app.session_picker = Some(session_picker_state(session_items(11), 10, None));
        }),
    );
    push(
        "session picker with no items".to_owned(),
        app_with(|app| {
            app.session_picker = Some(session_picker_state(Vec::new(), 0, None));
        }),
    );
    push(
        "session picker filtered and scoped".to_owned(),
        app_with(|app| {
            let mut items = session_items(12);
            for (index, item) in items.iter_mut().enumerate() {
                item.cwd = Some(PathBuf::from(if index == 0 {
                    "/work/other"
                } else {
                    "/work/project"
                }));
            }
            let mut picker = session_picker_state(items, 10, None);
            picker.query = LineEditor::at_end("session");
            picker.refilter();
            picker.scope = SessionScope::Current;
            picker.refilter();
            picker.current_dir = Some(PathBuf::from("/work/project"));
            picker.refilter();
            app.session_picker = Some(picker);
        }),
    );
    push(
        "session picker rename editor".to_owned(),
        app_with(|app| {
            app.session_picker = Some(session_picker_state(
                session_items(3),
                1,
                Some(SessionRenameEditor {
                    session_id: SessionId::new(),
                    name: LineEditor::at("release notes", 7),
                }),
            ));
        }),
    );
    push(
        "session picker with paths and folders".to_owned(),
        app_with(|app| {
            let mut items = session_items(3);
            for item in &mut items {
                item.cwd = Some(PathBuf::from("/work/project"));
                item.path = Some(PathBuf::from("/work/.vanora/sessions/session.jsonl"));
            }
            let mut picker = session_picker_state(items, 1, None);
            picker.show_path = true;
            app.session_picker = Some(picker);
        }),
    );
    push(
        "session picker with no named sessions".to_owned(),
        app_with(|app| {
            let mut picker = session_picker_state(session_items(2), 0, None);
            picker.named_only = true;
            picker.refilter();
            app.session_picker = Some(picker);
        }),
    );
    push(
        "session picker with no sessions in the folder".to_owned(),
        app_with(|app| {
            let mut items = session_items(2);
            for item in &mut items {
                item.cwd = Some(PathBuf::from("/work/other"));
            }
            let mut picker = session_picker_state(items, 0, None);
            picker.scope = SessionScope::Current;
            picker.refilter();
            picker.current_dir = Some(PathBuf::from("/work/project"));
            picker.refilter();
            app.session_picker = Some(picker);
        }),
    );
    push(
        "session picker with the open session".to_owned(),
        app_with(|app| {
            let mut items = session_items(2);
            items[1].display_name = Some("session 1".to_owned());
            let current = items[0].id;
            let mut picker = session_picker_state(items, 1, None);
            picker.current_session = Some(current);
            app.session_picker = Some(picker);
        }),
    );
    push(
        "session picker confirming a delete".to_owned(),
        app_with(|app| {
            let items = session_items(2);
            let deleted = items[1].id;
            let mut picker = session_picker_state(items, 1, None);
            picker.mode = SessionPickerMode::ConfirmDelete(deleted);
            app.session_picker = Some(picker);
        }),
    );

    for (label, selected) in SELECTIONS {
        push(
            format!("tree picker selected {label}"),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    last_selected: None,
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: tree_items(3),
                    selected,
                    tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
                });
            }),
        );
    }
    push(
        "tree picker filtered with no items".to_owned(),
        app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items: Vec::new(),
                selected: 0,
                tree: Some(session_tree(SessionTreeFilter::UserOnly, "fix", true)),
            });
        }),
    );
    push(
        "tree picker scrolled".to_owned(),
        app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items: tree_items(13),
                selected: 12,
                tree: Some(session_tree(SessionTreeFilter::All, "", false)),
            });
        }),
    );
    push(
        "tree picker label editor".to_owned(),
        app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items: tree_items(3),
                selected: 2,
                tree: Some(session_tree(SessionTreeFilter::LabeledOnly, "", false)),
            });
            app.tree_label_edit = Some(TreeLabelEditor {
                target: EntryId::new(),
                text: "checkpoint".to_owned(),
                cursor: 4,
            });
        }),
    );
    push(
        "fork picker".to_owned(),
        app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Fork,
                items: fork_items(3),
                selected: 1,
                tree: None,
            });
        }),
    );

    for (label, selected) in [("first", 0usize), ("middle", 3), ("last", 6)] {
        push(
            format!("settings picker selected {label}"),
            app_with(|app| {
                app.settings_picker = Some(SettingsPicker {
                    items: vec![
                        SettingsRow::Model,
                        SettingsRow::ThinkingLevel,
                        SettingsRow::Theme,
                        SettingsRow::AutoCompaction,
                        SettingsRow::AutoRetry,
                        SettingsRow::SteeringMode,
                        SettingsRow::FollowUpMode,
                    ],
                    selected,
                });
            }),
        );
    }
    push(
        "settings picker with no items".to_owned(),
        app_with(|app| {
            app.settings_picker = Some(SettingsPicker {
                items: Vec::new(),
                selected: 0,
            })
        }),
    );
    push(
        "settings picker hidden behind the theme picker".to_owned(),
        app_with(|app| {
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::Model, SettingsRow::Theme],
                selected: 1,
            });
            app.theme_picker = Some(ThemePicker::new(
                vec!["dark".to_owned(), "light".to_owned()],
                0,
            ));
        }),
    );

    for (label, selected) in SELECTIONS {
        push(
            format!("model picker selected {label}"),
            app_with(|app| {
                app.current_model_value = Some("test-provider/model-1".to_owned());
                app.model_picker =
                    Some(app.model_picker_with(model_items(3), LineEditor::default(), selected));
            }),
        );
    }
    push(
        "model picker with no matches".to_owned(),
        app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::at_end("zzzz"), 0));
        }),
    );
    push(
        "model picker scrolled".to_owned(),
        app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(11), LineEditor::default(), 10));
        }),
    );
    push(
        "model picker without descriptions".to_owned(),
        app_with(|app| {
            app.model_picker = Some(app.model_picker_with(
                vec![model_item("test-provider/model-0", "")],
                LineEditor::default(),
                0,
            ));
        }),
    );
    push(
        "model picker scoped".to_owned(),
        app_with(|app| {
            app.scoped_models = scoped_models(&["test-provider/model-0", "test-provider/model-2"]);
            app.model_picker_scope = ModelScope::Scoped;
            app.model_picker =
                Some(app.model_picker_with(model_items(4), LineEditor::default(), 1));
        }),
    );
    push(
        "model picker all beside a scope".to_owned(),
        app_with(|app| {
            app.scoped_models = scoped_models(&["test-provider/model-1"]);
            app.model_picker =
                Some(app.model_picker_with(model_items(4), LineEditor::at_end("model"), 2));
        }),
    );
    push(
        "model picker with a long filter".to_owned(),
        app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::at_end("x".repeat(100)), 0));
        }),
    );

    for (label, selected) in SELECTIONS {
        push(
            format!("scoped models editor selected {label}"),
            app_with(|app| {
                let items = scoped_items(3);
                let enabled = items
                    .iter()
                    .filter(|item| item.key.ends_with("model-1"))
                    .map(|item| item.key.clone())
                    .collect();
                app.scoped_models_editor = Some(ScopedModelsEditor {
                    items,
                    selected,
                    enabled_ids: Some(enabled),
                    dirty: false,
                });
            }),
        );
    }
    push(
        "scoped models editor with no items".to_owned(),
        app_with(|app| {
            app.scoped_models_editor = Some(ScopedModelsEditor {
                items: Vec::new(),
                selected: 0,
                enabled_ids: None,
                dirty: false,
            });
        }),
    );
    push(
        "scoped models editor scrolled".to_owned(),
        app_with(|app| {
            app.scoped_models_editor = Some(ScopedModelsEditor {
                items: scoped_items(11),
                selected: 10,
                enabled_ids: None,
                dirty: true,
            });
        }),
    );

    push(
        "question interaction".to_owned(),
        app_with(|app| {
            app.state = RunState::AwaitingInteraction;
            app.interaction_choice = 1;
            app.interaction_input = "a custom answer\nwith a second line".to_owned();
            app.pending_interactions
                .push_back(UiInteractionRequest::Remote {
                    deferred: false,
                    id: 1,
                    kind: InteractionKind::Question {
                        question: "Which file should I edit?\nIt has two candidates.".to_owned(),
                        choices: vec!["src/main.rs".to_owned(), "src/lib.rs".to_owned()],
                        questions: Vec::new(),
                        target: None,
                    },
                });
        }),
    );
    push(
        "question interaction without choices".to_owned(),
        app_with(|app| {
            app.state = RunState::AwaitingInteraction;
            app.pending_interactions
                .push_back(UiInteractionRequest::Remote {
                    deferred: false,
                    id: 2,
                    kind: InteractionKind::Question {
                        question: "What next?".to_owned(),
                        choices: Vec::new(),
                        questions: Vec::new(),
                        target: None,
                    },
                });
        }),
    );
    push(
        "permission interaction".to_owned(),
        app_with(|app| {
            app.state = RunState::AwaitingInteraction;
            app.interaction_choice = 2;
            app.pending_interactions
                .push_back(UiInteractionRequest::Remote {
                    deferred: false,
                    id: 3,
                    kind: InteractionKind::Permission {
                        reason: None,
                        prefix_rule: None,
                        tool_name: "write_file".to_owned(),
                        input: serde_json::json!({
                            "path": "src/main.rs",
                            "content": "fn main() {}\n"
                        }),
                        requested_by: None,
                        owner_only: false,
                    },
                });
        }),
    );

    push(
        "login panel".to_owned(),
        app_with(login::open_test_auth_type_panel),
    );

    push(
        "every block at once".to_owned(),
        app_with(|app| {
            app.show_streaming_tool_details = true;
            app.streaming_tool_calls.insert(
                0,
                streaming_call("call-1", "write_file", "{ \"path\": \"a\" }"),
            );
            app.state = RunState::AwaitingInteraction;
            app.pending_interactions
                .push_back(UiInteractionRequest::Remote {
                    deferred: false,
                    id: 4,
                    kind: InteractionKind::Question {
                        question: "Continue?".to_owned(),
                        choices: vec!["yes".to_owned(), "no".to_owned()],
                        questions: Vec::new(),
                        target: None,
                    },
                });
            app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
            app.thinking_picker = Some(thinking_picker_state());
            app.theme_picker = Some(ThemePicker::new(
                vec!["dark".to_owned(), "light".to_owned(), "custom".to_owned()],
                2,
            ));
            app.session_picker = Some(session_picker_state(
                session_items(12),
                11,
                Some(SessionRenameEditor {
                    session_id: SessionId::new(),
                    name: LineEditor::at("renamed", 3),
                }),
            ));
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items: tree_items(12),
                selected: 11,
                tree: Some(session_tree(SessionTreeFilter::NoTools, "refactor", true)),
            });
            app.tree_label_edit = Some(TreeLabelEditor {
                target: EntryId::new(),
                text: "label".to_owned(),
                cursor: 5,
            });
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::Model, SettingsRow::Theme],
                selected: 0,
            });
            app.current_model_value = Some("test-provider/model-1".to_owned());
            app.model_picker =
                Some(app.model_picker_with(model_items(4), LineEditor::at_end("model"), 3));
            app.scoped_models_editor = Some(ScopedModelsEditor {
                items: scoped_items(12),
                selected: 11,
                enabled_ids: Some(Vec::new()),
                dirty: false,
            });
            login::open_test_auth_type_panel(app);
        }),
    );
    push(
        "settings picker beside the other blocks".to_owned(),
        app_with(|app| {
            app.streaming_tool_calls
                .insert(0, streaming_call("call-1", "bash", "{}"));
            app.state = RunState::AwaitingInteraction;
            app.pending_interactions
                .push_back(UiInteractionRequest::Remote {
                    deferred: false,
                    id: 5,
                    kind: InteractionKind::Permission {
                        reason: None,
                        prefix_rule: None,
                        tool_name: "bash".to_owned(),
                        input: serde_json::json!({ "command": "cargo test" }),
                        requested_by: None,
                        owner_only: false,
                    },
                });
            app.settings_picker = Some(SettingsPicker {
                items: vec![
                    SettingsRow::Theme,
                    SettingsRow::AutoRetry,
                    SettingsRow::FollowUpMode,
                ],
                selected: 2,
            });
            app.session_picker = Some(session_picker_state(session_items(2), 0, None));
            login::open_test_auth_type_panel(app);
        }),
    );

    cases
}
