//! Model, scoped-model and thinking pickers, and the model catalog refresh.

use super::*;

#[test]
fn responses_model_picker_requires_an_explicit_fast_choice() {
    init_test_theme();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut app = test_app();
    let host = remote_model_catalog([serde_json::from_value(json!({
        "provider": "openai-codex", "id": "gpt-new", "name": "GPT", "api": "openai-codex-responses",
        "reasoning": true, "input": ["text"], "contextWindow": 8192, "maxTokens": 4096,
        "supportsFast": true
    }))
    .unwrap()]);
    app.model_autocomplete_items = host.items;
    open_model_picker(&mut app);
    let enter = key(KeyCode::Enter);
    assert!(matches!(handle_key(&mut app, enter, 80), Action::None));
    handle_key(&mut app, key(KeyCode::Down), 80);
    handle_key(&mut app, key(KeyCode::Esc), 80);
    assert!(app.model_picker.as_ref().unwrap().speed.is_none());

    handle_key(&mut app, enter, 80);
    assert!(matches!(
        handle_key(&mut app, enter, 80),
        Action::SelectModel { value, speed: ModelSpeed::Standard }
            if value == "openai-codex/gpt-new"
    ));

    let models = vanora_core::runtime::model_catalog::parse_provider_catalog(
        "vanora",
        json!([
            {"id":"gpt-new", "api":"openai-responses", "supportsFast":true}
        ]),
    )
    .unwrap();
    app.model_autocomplete_items = models.iter().map(PromptAutocompleteItem::from).collect();
    open_model_picker(&mut app);
    handle_key(&mut app, enter, 80);
    handle_key(&mut app, key(KeyCode::Down), 80);
    assert!(matches!(
        handle_key(&mut app, enter, 80),
        Action::SelectModel { value, speed: ModelSpeed::Fast }
            if value == "vanora/gpt-new"
    ));
}

#[test]
fn the_same_model_id_from_another_provider_has_no_speed_picker() {
    init_test_theme();
    let mut app = test_app();
    app.model_autocomplete_items = vec![prompt_model_autocomplete_item(
        "github-copilot",
        "gpt-6.2-sol",
        None,
    )];
    open_model_picker(&mut app);
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 80),
        Action::SelectModel { value, speed: ModelSpeed::Standard }
            if value == "github-copilot/gpt-6.2-sol"
    ));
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

// Exercise the remote catalog boundary since it intentionally filters out private
// fields, and dropping either piece of presentation metadata changes selection.
#[test]
fn ranked_models_are_searchable_by_label_in_both_pickers() {
    let models = [("qwen-a", 2, "draft"), ("qwen-z", 0, "preset")].map(|(id, rank, label)| {
        serde_json::from_value(serde_json::json!({
            "provider": "local", "api": "openai-completions", "id": id, "name": id,
            "input": ["text"], "reasoning": false, "contextWindow": 8192, "maxTokens": 8192,
            "rank": rank, "label": label
        }))
        .unwrap()
    });
    let catalog = remote_model_catalog(models);
    for (query, expected) in [
        ("", "local/qwen-z"),
        ("qwen", "local/qwen-z"),
        ("draft", "local/qwen-a"),
    ] {
        let filtered =
            filtered_model_picker_items(&catalog.items, query, ModelScope::All, &[], None, None);
        assert_eq!(
            filtered.first().map(|item| item.value.as_str()),
            Some(expected),
            "{query}"
        );
    }
    let mut app = test_app();
    app.scoped_model_options = catalog.scoped_options;
    app.scoped_models = vec![
        scoped_model("local", "qwen-a"),
        scoped_model("local", "qwen-z"),
    ];
    open_scoped_models_editor(&mut app);
    let editor = app.scoped_models_editor.as_ref().unwrap();
    let visible = filtered_scoped_models_indices(&editor.items, "preset");
    assert_eq!(visible, [1]);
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

fn scoped_option(provider: &str, model_id: &str, name: &str) -> ScopedModelOption {
    ScopedModelOption {
        provider: provider.to_owned(),
        model_id: model_id.to_owned(),
        name: name.to_owned(),
        label: None,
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
        scoped_scope_from_selection(enabled.as_deref(), &options, &[]),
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
    assert!(scoped_scope_from_selection(reenabled.as_deref(), &options, &[]).is_empty());

    let single = scoped_selection_toggle(Some(&[]), &all_ids, &all_ids[2]);
    assert_eq!(single, Some(vec![all_ids[2].clone()]));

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
    assert!(scoped_scope_from_selection(Some(&[]), &options, &[]).is_empty());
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
        scoped_models_save_action(None, &options, &[]),
        ScopedModelsSave::Clear
    );
    assert_eq!(
        scoped_models_save_action(Some(&[]), &options, &[]),
        ScopedModelsSave::Clear
    );
    assert_eq!(
        scoped_models_save_action(Some(&all_ids), &options, &[]),
        ScopedModelsSave::Clear
    );
    assert_eq!(
        scoped_models_save_action(Some(&[all_ids[0].clone()]), &options, &[]),
        ScopedModelsSave::Persist(vec![scoped_model("anthropic", "claude-sonnet")])
    );
    assert_eq!(
        scoped_models_save_action(
            Some(&["unavailable/model".to_owned(), all_ids[1].clone()]),
            &options,
            &[],
        ),
        ScopedModelsSave::Persist(vec![scoped_model("openai", "gpt-5")])
    );
}

#[test]
fn scoped_models_save_retains_reasoning_pins_at_all_selected() {
    let options = vec![
        scoped_option("anthropic", "claude-sonnet", "Claude Sonnet"),
        scoped_option("openai", "gpt-5", "GPT-5"),
    ];
    let pins = [ScopedModel {
        provider: "openai".to_owned(),
        model_id: "gpt-5".to_owned(),
        thinking_level: Some(ThinkingSelection::Off),
    }];
    let ids = options
        .iter()
        .map(ScopedModelOption::key)
        .collect::<Vec<_>>();
    let expected = vec![scoped_model("anthropic", "claude-sonnet"), pins[0].clone()];
    assert_eq!(
        scoped_scope_from_selection(Some(&ids), &options, &pins),
        expected
    );
    assert_eq!(
        scoped_models_save_action(Some(&ids), &options, &pins),
        ScopedModelsSave::Persist(expected),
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
            label: option.label.clone(),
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

    // Ctrl+S writes the row order, not the order the picks were made in.
    match handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        80,
    ) {
        Action::SaveScopedModels(save) => assert_eq!(
            save,
            ScopedModelsSave::Persist(vec![
                scoped_model("anthropic", "haiku"),
                scoped_model("anthropic", "claude"),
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

    // Saving an explicit reorder keeps the order even when every model is enabled.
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
            assert_eq!(
                save,
                ScopedModelsSave::Persist(vec![
                    scoped_model("openai", "gpt"),
                    scoped_model("anthropic", "claude"),
                ])
            )
        }
        _ => panic!("Ctrl+S did not save the model scope"),
    }
}

#[test]
fn scoped_models_editor_toggles_a_provider_and_keeps_the_row_order() {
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

    // Ctrl+P again turns the provider back on, which enables every model again.
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        80,
    );
    assert_eq!(app.scoped_models_editor.as_ref().unwrap().enabled_ids, None);
    assert!(app.scoped_models.is_empty());

    // A provider toggle keeps the surviving picks in row order, not the order they were picked.
    let mut out_of_order = scoped_editor_app(
        &[
            ("anthropic", "claude"),
            ("openai", "gpt"),
            ("google", "gemini"),
        ],
        Some(vec![
            "google/gemini".to_owned(),
            "openai/gpt".to_owned(),
            "anthropic/claude".to_owned(),
        ]),
    );
    out_of_order.scoped_models_editor.as_mut().unwrap().selected = 1;
    handle_key(
        &mut out_of_order,
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        80,
    );
    assert_eq!(
        out_of_order
            .scoped_models_editor
            .as_ref()
            .unwrap()
            .enabled_ids,
        Some(vec![
            "anthropic/claude".to_owned(),
            "google/gemini".to_owned(),
        ])
    );
    assert_eq!(
        out_of_order.scoped_models,
        vec![
            scoped_model("anthropic", "claude"),
            scoped_model("google", "gemini"),
        ]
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
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    );
    assert_eq!(
        app.scoped_models_editor.as_ref().unwrap().enabled_ids,
        Some(vec!["openai/gpt".to_owned()])
    );

    // Esc closes the editor and clears its search row.
    let action = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(matches!(action, Action::None));
    assert!(app.scoped_models_editor.is_none());
    assert!(app.scoped_models_query.is_empty());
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
}

// A direct toggle needs to restore the previous level even when a remote session
// reports the same selection more than once. The picker only sets explicit levels.
#[test]
fn persistent_toggle_uses_the_current_models_levels() {
    let mut app = test_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let high = ThinkingSelection::Level(ThinkingLevel::High);
    app.update_model_info(&json!({"reasoning":true,"supportsPersistent":true}));
    app.update_thinking_selection(high);
    for expected in [ThinkingSelection::Persistent, high] {
        assert!(handle_tui_persistent_command(&mut app, &tx, "/persistent"));
        let SessionSettingRequest::Thinking(request) = rx.try_recv().unwrap() else {
            panic!("expected a thinking selection")
        };
        assert_eq!(request.selection, expected);
        app.handle_worker_event(UiEvent::ThinkingLevelFinished {
            command: request.command,
            selection: Some(expected),
            error: None,
            uncertain: false,
        });
        app.update_thinking_selection(expected);
    }
    app.update_model_info(&json!({"reasoning":true}));
    assert!(handle_tui_thinking_command(
        &mut app,
        &tx,
        "/thinking persistent"
    ));
    assert!(rx.try_recv().is_err());
}

#[test]
fn thinking_without_argument_opens_a_model_level_picker() {
    let mut app = test_app();
    app.update_model_info(&json!({"reasoning":true,"supportsPersistent":true}));
    app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Low);
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    assert!(handle_tui_thinking_command(
        &mut app,
        &setting_tx,
        "/thinking"
    ));
    let picker = app.thinking_picker.as_ref().expect("picker opens");
    assert!(picker.items.iter().any(|item| item.value == "persistent"));
    assert_eq!(
        picker
            .items
            .get(picker.selected)
            .map(|item| item.value.as_str()),
        Some("low")
    );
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
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            80
        ),
        Action::SaveThinkingLevel(ThinkingSelection::Level(ThinkingLevel::Medium))
    ));
    assert_eq!(
        app.thinking_selection,
        ThinkingSelection::Level(ThinkingLevel::Low)
    );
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
    save_default_model_value(&mut app, &path, "openai/team/model-1");
    assert_eq!(
        app.default_model_value.as_deref(),
        Some("openai/team/model-1")
    );

    let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["defaultModel"], "openai/team/model-1");
    assert_eq!(value["theme"], "light");

    let providers = [vanora_core::runtime::ConfiguredProviderModels {
        provider: "openai".parse().unwrap(),
        models: vanora_core::runtime::model_catalog::parse_provider_catalog(
            "openai",
            json!([{"id":"other", "api":"openai-responses"}, {"id":"team/model-1", "api":"openai-responses"}]),
        )
        .unwrap(),
        auth: Default::default(),
    }];
    let settings = VanoraSettings::read_for_user(directory.path());
    let (_, selected) =
        vanora_core::runtime::select_host_chat_model(&providers, &settings).unwrap();
    assert_eq!(selected.id, "team/model-1");
}

#[test]
fn saving_thinking_writes_default_thinking_level() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"light"}"#).unwrap();

    thinking_save_status(ThinkingSelection::Level(ThinkingLevel::High), &path);

    let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["defaultThinkingLevel"], "high");
    assert_eq!(value["theme"], "light");

    thinking_save_status(ThinkingSelection::Unspecified, &path);
    let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["defaultThinkingLevel"], "high");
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
        picker
            .filtered_item(picker.selected)
            .map(|item| item.value.clone())
    };
    assert_eq!(selected(&app).as_deref(), Some("anthropic/claude"));

    // The default is outside the scope. It should gain focus only when visible.
    let directory = tempfile::tempdir().unwrap();
    save_default_model_value(
        &mut app,
        &directory.path().join("settings.json"),
        "google/gemini",
    );
    handle_key(&mut app, key(KeyCode::Tab), 80);
    assert_eq!(app.model_picker_scope, ModelScope::All);
    assert_eq!(selected(&app).as_deref(), Some("google/gemini"));

    handle_key(&mut app, key(KeyCode::Tab), 80);
    assert_eq!(app.model_picker_scope, ModelScope::Scoped);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::SelectModel { value, speed: ModelSpeed::Standard }
            if value == "anthropic/claude"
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

    // Left moves the cursor back and the next character inserts in the middle; a query edit
    // resets the selection.
    for _ in 0..2 {
        handle_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE), 80);
    }
    handle_key(&mut app, key(KeyCode::Char('x'), KeyModifiers::NONE), 80);
    let picker = app.model_picker.as_ref().unwrap();
    assert_eq!(picker.query, "gxpt");
    assert_eq!(picker.selected, 0, "a query edit resets the selection");

    // The picker's own keys keep working with a query in the line.
    app.scoped_models = vec![ScopedModel {
        provider: "openai".to_owned(),
        model_id: "gpt-5".to_owned(),
        thinking_level: None,
    }];
    let scope = app.model_picker_scope;
    handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::NONE), 80);
    assert_eq!(app.model_picker_scope, scope.toggle());
    assert_eq!(app.model_picker.as_ref().unwrap().query, "gxpt");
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

    app.handle_worker_event(UiEvent::ModelCatalogRefreshed {
        request_id: request.request_id,
        provider: request.provider,
        result: Ok(vec![
            prompt_model_autocomplete_item("openai", "gpt-6", Some("GPT-6")),
            prompt_model_autocomplete_item("openai", "gpt-4", Some("GPT-4")),
            prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
        ]),
    });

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
    assert!(app.model_catalog_refresh.is_none());
}

#[test]
fn model_catalog_refresh_discards_stale_provider_results() {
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
}
