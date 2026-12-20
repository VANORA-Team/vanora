//! The settings picker and its submenus.

use super::*;

#[test]
fn permissions_picker_shows_the_active_granular_approval_categories() {
    let settings = RpcPermissionSettings {
        sandbox_mode: vanora_core::protocol::SandboxMode::WorkspaceWrite,
        approval_policy: "granular:rules,project-mcp"
            .parse::<vanora_core::runtime::permissions::ApprovalPolicy>()
            .unwrap()
            .into(),
        auto_review: false,
        network_access: false,
    };
    let description = permission_settings_description(&settings);
    assert!(
        description.contains("granular:rules,project-mcp"),
        "{description}"
    );
}

#[test]
fn permissions_picker_marks_the_current_preset_and_applies_selections() {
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
    app.state = RunState::Running;
    assert!(handle_tui_permissions_command(
        &mut app,
        Some(&setting_tx),
        "/permissions"
    ));
    app.permission_preset_picker.as_mut().unwrap().selected = PermissionPreset::ALL
        .iter()
        .position(|preset| *preset == PermissionPreset::ApproveForMeWithNetwork)
        .unwrap();
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::None
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::PermissionPreset(
            PermissionPreset::ApproveForMeWithNetwork
        ))
    ));
    assert!(app.permission_preset_picker.is_none());
}

#[test]
fn default_permissions_can_be_saved_and_cleared_without_changing_the_session() {
    init_test_theme();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    let mut app = test_app();
    app.permission_preset = Some(PermissionPreset::FullAccess);
    open_settings_picker(&mut app);
    let press = |app: &mut App, code| handle_key(app, KeyEvent::new(code, KeyModifiers::NONE), 80);
    for ch in "permissions".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    let open = |app: &mut App| {
        press(app, KeyCode::Enter);
        let picker = app.permission_preset_picker.as_mut().unwrap();
        let PermissionPickerTarget::Default(settings_path) = &mut picker.target else {
            panic!("settings must open the default permissions picker");
        };
        settings_path.clone_from(&path);
    };
    open(&mut app);
    press(&mut app, KeyCode::End);
    press(&mut app, KeyCode::Up);
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        vanora_core::runtime::read_settings_value_at(&path).unwrap()["defaultPermissions"],
        "read-only"
    );
    assert_eq!(app.permission_preset, Some(PermissionPreset::FullAccess));

    open(&mut app);
    press(&mut app, KeyCode::End);
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        vanora_core::runtime::read_settings_value_at(&path).unwrap(),
        json!({"theme":"dark"})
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
fn settings_search_only_activates_visible_matches() {
    init_test_theme();
    let mut app = test_app();
    app.settings_picker = Some(SettingsPicker::new(
        vec![SettingsRow::AutoRetry, SettingsRow::QuietStartup],
        0,
    ));
    let press = |app: &mut App, code| handle_key(app, KeyEvent::new(code, KeyModifiers::NONE), 80);
    for ch in "ST qt!".chars() {
        assert!(matches!(press(&mut app, KeyCode::Char(ch)), Action::None));
    }
    let (rows, drawn) = draw_rows(&app, &[], 80, 24);
    assert!(rows.iter().any(|row| row.contains("ST qt!")));
    assert!(drawn.picker.items.is_empty());
    assert!(matches!(press(&mut app, KeyCode::Enter), Action::None));

    press(&mut app, KeyCode::Backspace);
    assert!(matches!(
        press(&mut app, KeyCode::Enter),
        Action::Settings(SettingsRow::QuietStartup)
    ));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        80,
    );
    assert!(matches!(
        press(&mut app, KeyCode::Char(' ')),
        Action::Settings(SettingsRow::AutoRetry)
    ));
}

#[test]
fn settings_theme_submenu_receives_keys_until_it_closes() {
    init_test_theme();
    let mut app = test_app();
    open_settings_picker(&mut app);
    let press = |app: &mut App, code| handle_key(app, KeyEvent::new(code, KeyModifiers::NONE), 80);
    for ch in "th".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Left);
    assert!(matches!(press(&mut app, KeyCode::Enter), Action::None));
    assert!(app.theme_picker.is_some(), "the theme submenu opens");
    assert!(app.settings_picker.is_some(), "settings stays underneath");

    assert!(!route_bracketed_paste(&mut app, "ignored"));
    assert!(matches!(press(&mut app, KeyCode::Esc), Action::None));
    assert!(app.theme_picker.is_none(), "Esc closes the theme submenu");
    press(&mut app, KeyCode::Enter);
    assert!(
        app.theme_picker.is_some(),
        "the same filtered row stays selected"
    );
}

#[test]
fn image_auto_resize_request_and_completion_update_the_state() {
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    assert!(send_image_auto_resize_request(&setting_tx, false, true));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::ImageAutoResize {
            enabled: false,
            save_default: true
        })
    ));

    let (closed_tx, closed_rx) = mpsc::unbounded_channel();
    drop(closed_rx);
    assert!(!send_image_auto_resize_request(&closed_tx, true, true));

    let mut app = test_app();
    app.handle_worker_event(UiEvent::ImageAutoResizeFinished {
        enabled: Some(false),
        error: None,
    });
    assert!(!app.auto_resize_images);
}

#[test]
fn remote_image_auto_resize_renders_the_connected_core_value() {
    let mut app = test_app();
    app.remote_access = Some(vanora_core::remote::RemoteAccess::Owner);
    app.auto_resize_images = false;
    assert_eq!(
        settings_row_value(&app, SettingsRow::AutoResizeImages),
        "Unavailable"
    );

    app.handle_worker_event(UiEvent::RemoteImageAutoResizeInfo(Some(true)));
    assert_eq!(
        settings_row_value(&app, SettingsRow::AutoResizeImages),
        "true"
    );

    app.handle_worker_event(UiEvent::RemoteImageAutoResizeInfo(Some(false)));
    assert_eq!(
        settings_row_value(&app, SettingsRow::AutoResizeImages),
        "false"
    );
}

#[test]
fn frame_margins_editor_previews_all_four_sides_until_save_or_cancel() {
    init_test_theme();
    let mut app = test_app();
    open_settings_picker(&mut app);
    let settings = app.settings_picker.as_mut().unwrap();
    settings.selected = settings
        .items
        .iter()
        .position(|row| *row == SettingsRow::FrameMargins)
        .unwrap();
    let settings_row = settings.selected;
    app.frame_margins_draft = Some(preferences::FrameMargins { size: 1 });
    let (before, drawn) = draw_rows(&app, &[], 80, 24);
    assert!(drawn.picker.items.is_empty());

    let press = |app: &mut App, code| handle_key(app, KeyEvent::new(code, KeyModifiers::NONE), 80);
    assert!(matches!(press(&mut app, KeyCode::Left), Action::None));
    let (rows, preview) = draw_rows(&app, &[], 80, 24);
    assert_eq!(preview.tab_strip_row, 0);
    assert!(rows[23].starts_with('╰') && rows[23].ends_with('╯'));
    assert!(matches!(
        press(&mut app, KeyCode::Enter),
        Action::SaveFrameMargins(preferences::FrameMargins { size: 0 })
    ));
    assert!(matches!(press(&mut app, KeyCode::Right), Action::None));
    let (rows, preview) = draw_rows(&app, &[], 80, 24);
    assert_eq!(preview.tab_strip_row, 1);
    assert!(rows[22].starts_with(" ╰") && rows[22].ends_with("╯ "));
    assert!(matches!(
        press(&mut app, KeyCode::Enter),
        Action::SaveFrameMargins(preferences::FrameMargins { size: 1 })
    ));
    assert!(matches!(press(&mut app, KeyCode::Right), Action::None));
    let (_, preview) = draw_rows(&app, &[], 80, 24);
    assert_eq!(preview.tab_strip_row, 2);
    assert!(matches!(press(&mut app, KeyCode::Esc), Action::None));
    let (after, restored) = draw_rows(&app, &[], 80, 24);
    assert_eq!(restored.tab_strip_row, drawn.tab_strip_row);
    assert_eq!(after[22], before[22]);
    assert!(app.frame_margins_draft.is_none());
    assert_eq!(app.settings_picker.unwrap().selected, settings_row);
}

#[test]
fn settings_rows_show_current_values_and_hide_remote_view_only_actions() {
    init_test_theme();
    let mut app = test_app();

    app.remote_access = Some(RemoteAccess::Grant {
        grant_id: "grant".to_owned(),
        session_id: "session".to_owned(),
        permission: RemoteGrantPermission::View,
        expires_at_ms: None,
        participant_name: None,
    });
    assert_eq!(available_settings_rows(&app), vec![SettingsRow::Theme]);
}

#[test]
fn compaction_threshold_uses_a_draft_until_confirmed() {
    let mut app = test_app();
    app.compaction_trigger_percent = Some(85);
    app.settings_picker = Some(SettingsPicker::new(
        vec![
            SettingsRow::AutoCompaction,
            SettingsRow::CompactionThreshold,
        ],
        1,
    ));
    app.compaction_threshold_draft = Some(CompactionThresholdDraft { percent: Some(85) });
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    handle_key(&mut app, key(KeyCode::Right), 80);
    assert_eq!(
        settings_row_value(&app, SettingsRow::CompactionThreshold),
        "‹ 86% ›"
    );
    assert_eq!(app.compaction_trigger_percent, Some(85));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::SaveCompactionThreshold(Some(86))
    ));
    handle_key(&mut app, key(KeyCode::Home), 80);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::SaveCompactionThreshold(None)
    ));
    handle_key(&mut app, key(KeyCode::Esc), 80);
    assert_eq!(
        settings_row_value(&app, SettingsRow::CompactionThreshold),
        "85%"
    );
    assert!(app.settings_picker.is_some());
    assert!(app.prompt.is_empty());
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
        assert_eq!(vanora_core::runtime::http_idle_timeout_ms(), expected);
        assert_eq!(
            vanora_core::runtime::http_idle_timeout_at(&path).unwrap(),
            Some(expected)
        );
    }
    // An unknown value cycles back to the 30-second default.
    assert_eq!(next_http_idle_timeout(1_000), 30_000);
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
            vanora_core::runtime::read_preferred_transport_at(&path).unwrap(),
            Some(expected)
        );
        match setting_rx.try_recv() {
            Ok(SessionSettingRequest::Transport(sent)) => assert_eq!(sent, expected),
            _ => panic!("expected a transport setting request for {expected:?}"),
        }
    }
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
    assert!(setting_rx.try_recv().is_err());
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
        vanora_core::runtime::read_preferred_transport_at(&path).unwrap(),
        Some(PreferredTransport::WebsocketCached)
    );
    assert!(setting_rx.try_recv().is_err());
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
        vanora_core::runtime::read_install_telemetry_at(&path).unwrap(),
        Some(false)
    );
    match setting_rx.try_recv() {
        Ok(SessionSettingRequest::InstallTelemetry(sent)) => assert!(!sent),
        _ => panic!("expected an install telemetry setting request"),
    }
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains(r#""theme":"dark""#)
    );

    run::set_install_telemetry(&mut app, &path, &setting_tx, true, true);
    assert!(app.install_telemetry);
    assert_eq!(
        vanora_core::runtime::read_install_telemetry_at(&path).unwrap(),
        Some(true)
    );
    match setting_rx.try_recv() {
        Ok(SessionSettingRequest::InstallTelemetry(sent)) => assert!(sent),
        _ => panic!("expected an install telemetry setting request"),
    }

    app.handle_worker_event(UiEvent::InstallTelemetryFinished { enabled: true });
    assert!(app.install_telemetry);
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
    assert!(setting_rx.try_recv().is_err());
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
        vanora_core::runtime::read_install_telemetry_at(&path).unwrap(),
        Some(false)
    );
    assert!(setting_rx.try_recv().is_err());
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
        vanora_core::runtime::read_model_thinking_levels_at(&path).unwrap(),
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
        vanora_core::runtime::read_model_thinking_levels_at(&path)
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
fn settings_enter_opens_the_warnings_submenu_over_settings() {
    init_test_theme();
    let mut app = test_app();
    open_warnings_from_settings(&mut app);
    assert!(app.settings_picker.is_some(), "settings stays underneath");
    assert!(app.warnings_picker.is_some());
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
        vanora_core::runtime::read_anthropic_extra_usage_warning_at(&path).unwrap(),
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
        vanora_core::runtime::read_anthropic_extra_usage_warning_at(&path).unwrap(),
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
