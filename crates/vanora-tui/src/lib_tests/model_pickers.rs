//! Model, scoped-model and thinking pickers, and the model catalog refresh.

use super::*;

#[test]
fn codex_model_picker_requires_an_explicit_fast_choice() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut app = test_app();
    app.model_autocomplete_items = vec![prompt_model_autocomplete_item(
        "openai-codex",
        "gpt-6.2-sol",
        None,
    )];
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
            if value == "openai-codex/gpt-6.2-sol"
    ));

    open_model_picker(&mut app);
    handle_key(&mut app, enter, 80);
    handle_key(&mut app, key(KeyCode::Down), 80);
    assert!(matches!(
        handle_key(&mut app, enter, 80),
        Action::SelectModel { value, speed: ModelSpeed::Fast }
            if value == "openai-codex/gpt-6.2-sol"
    ));
}

#[test]
fn remote_speed_choices_describe_the_target_model_catalog_entry() {
    let mut app = test_app();
    app.remote_access = Some(RemoteAccess::Owner);
    let model = "openai-codex/gpt-6.2-sol";
    app.model_autocomplete_items = vec![prompt_model_autocomplete_item(
        "openai-codex",
        "gpt-6.2-sol",
        None,
    )];
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    app.model_speed = Some(ModelSpeed::Fast);
    open_model_picker(&mut app);
    assert!(matches!(
        handle_key(&mut app, enter, 80),
        Action::SelectModel { value, speed: ModelSpeed::Standard } if value == model
    ));

    app.model_speed = None;
    app.remote_fast_models.insert(model.to_owned());
    open_model_picker(&mut app);
    assert!(matches!(handle_key(&mut app, enter, 80), Action::None));
    assert!(app.model_picker.as_ref().unwrap().speed.is_some());
}

#[test]
fn the_same_model_id_from_another_provider_has_no_speed_picker() {
    let mut app = test_app();
    app.model_autocomplete_items = vec![prompt_model_autocomplete_item(
        "openai",
        "gpt-6.2-sol",
        None,
    )];
    open_model_picker(&mut app);
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 80),
        Action::SelectModel { value, speed: ModelSpeed::Standard }
            if value == "openai/gpt-6.2-sol"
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
fn a_model_is_named_with_its_provider_in_parentheses() {
    assert_eq!(
        model_with_provider("anthropic", "claude-opus"),
        "claude-opus (anthropic)"
    );
    assert_eq!(
        model_with_provider("", "claude-opus"),
        "claude-opus",
        "a model without a known provider is named alone"
    );
    assert_eq!(
        model_value_label("openrouter/moonshotai/kimi-k2"),
        "moonshotai/kimi-k2 (openrouter)",
        "the provider is the value's first segment; the model id keeps its own slashes"
    );

    let item = prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5"));
    assert_eq!(
        item.label, "gpt-5 (openai)",
        "the /model menu names the provider"
    );
    assert_eq!(
        item.value, "openai/gpt-5",
        "completing it still inserts the value the command takes"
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
    save_default_model_value(&mut app, &path, "test-provider/model-1");
    assert_eq!(
        app.default_model_value.as_deref(),
        Some("test-provider/model-1")
    );
    assert_eq!(app.status, "Default model: model-1 (test-provider)");

    let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["defaultModel"], "test-provider/model-1");
    assert_eq!(value["theme"], "light");
}

#[test]
fn saving_thinking_writes_default_thinking_level() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"light"}"#).unwrap();

    let status = thinking_save_status(ThinkingSelection::Level(ThinkingLevel::High), &path);
    assert!(status.contains("Thinking level high"));
    assert!(status.contains("saved as the defaultThinkingLevel setting"));

    let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["defaultThinkingLevel"], "high");
    assert_eq!(value["theme"], "light");

    let status = thinking_save_status(ThinkingSelection::Unspecified, &path);
    assert!(status.contains("provider default"));
    assert!(status.contains("defaultThinkingLevel"));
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
