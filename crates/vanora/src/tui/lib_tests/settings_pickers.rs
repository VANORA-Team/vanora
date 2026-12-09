//! The settings picker and its submenus.

use super::*;

#[test]
fn permissions_picker_shows_the_active_granular_approval_categories() {
    let approval = "granular:rules,project-mcp".parse().unwrap();
    let axes = crate::runtime::permissions::PermissionAxes::new(
        crate::runtime::permissions::SandboxMode::WorkspaceWrite,
        approval,
    );
    let description = permission_settings_description(&permission_settings(axes));
    assert_eq!(
        description,
        "sandbox workspace-write · approval granular:rules,project-mcp · auto-review off"
    );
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
    app.state = RunState::Running;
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
    assert_eq!(app.status, "Applying Full access…");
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
fn image_auto_resize_request_and_completion_update_status() {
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
    assert_eq!(app.status, "Auto-resize images: false");

    app.handle_worker_event(UiEvent::ImageAutoResizeFinished {
        enabled: None,
        error: Some("session unavailable".to_owned()),
    });
    assert!(app.status.contains("session unavailable"), "{}", app.status);
}

#[test]
fn remote_image_auto_resize_renders_the_connected_core_value() {
    let mut app = test_app();
    app.remote_access = Some(crate::client::RemoteAccess::Owner);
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
fn frame_margins_editor_changes_all_four_sides_from_one_row() {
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
    let (rows, hits) = crate::tui::widgets::overlays::transcript_dock(&app, 80, 80, usize::MAX);
    let rendered: String = rows
        .iter()
        .flat_map(|row| &row.spans)
        .map(|span| span.content.as_ref())
        .collect();
    assert!(rendered.contains("Size  1"));
    assert!(!rendered.contains("Enabled"));
    assert!(hits.screen_hits(0, rows.len()).items.is_empty());

    let press = |app: &mut App, code| handle_key(app, KeyEvent::new(code, KeyModifiers::NONE), 80);
    assert!(matches!(press(&mut app, KeyCode::Left), Action::None));
    assert!(matches!(
        press(&mut app, KeyCode::Enter),
        Action::SaveFrameMargins(preferences::FrameMargins { size: 0 })
    ));
    assert!(matches!(press(&mut app, KeyCode::Right), Action::None));
    assert!(matches!(
        press(&mut app, KeyCode::Enter),
        Action::SaveFrameMargins(preferences::FrameMargins { size: 1 })
    ));
    assert!(matches!(press(&mut app, KeyCode::Esc), Action::None));
    assert!(app.frame_margins_draft.is_none());
    assert_eq!(app.settings_picker.unwrap().selected, settings_row);
}

#[test]
fn settings_rows_use_pis_labels() {
    assert_eq!(SettingsRow::AutoCompaction.label(), "Auto-compact");
    assert_eq!(SettingsRow::HideThinking.label(), "Hide thinking");
    assert_eq!(SettingsRow::NoticeCacheMisses.label(), "Cache miss notices");
    assert_eq!(
        SettingsRow::NoticeCacheWarming.label(),
        "Cache warming notices"
    );
    assert_eq!(
        SettingsRow::NoticeCompactionCosts.label(),
        "Compaction cost notices"
    );
    assert_eq!(
        SettingsRow::NoticeReasoningDrops.label(),
        "Dropped reasoning notices"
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
            SettingsRow::ShowTips,
            SettingsRow::TuiMode,
            SettingsRow::FrameMargins,
            SettingsRow::FullscreenExitOutput,
            SettingsRow::DefaultProjectTrust,
            SettingsRow::AutoCompaction,
            SettingsRow::CompactionThreshold,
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
            SettingsRow::NoticeCacheMisses,
            SettingsRow::NoticeCacheWarming,
            SettingsRow::NoticeCompactionCosts,
            SettingsRow::NoticeReasoningDrops,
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
            SettingsRow::CopyBehavior,
            SettingsRow::WheelScroll,
            SettingsRow::Mermaid,
            SettingsRow::ModelThinking,
            SettingsRow::CodeIndent,
        ]
    );
    assert_eq!(available_settings_rows(&app).len(), 43);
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
        settings_row_value(&app, SettingsRow::NoticeCacheMisses),
        "false"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::NoticeCacheWarming),
        "false"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::NoticeCompactionCosts),
        "false"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::NoticeReasoningDrops),
        "false"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::ShowTips), "true");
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
    assert_eq!(
        settings_row_value(&app, SettingsRow::CopyBehavior),
        "on select",
        "a selection copies itself by default, as it did before the explicit copy"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::WheelScroll), "auto");
    assert_eq!(settings_row_value(&app, SettingsRow::TuiMode), "fullscreen");
    assert_eq!(
        settings_row_value(&app, SettingsRow::FullscreenExitOutput),
        "banner"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::DefaultProjectTrust),
        "ask"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::Mermaid), "streaming");
    assert_eq!(settings_row_value(&app, SettingsRow::ModelThinking), "none");
    assert_eq!(settings_row_value(&app, SettingsRow::CodeIndent), "\"  \"");
    app.show_thinking_blocks = false;
    app.notice_cache_misses = true;
    app.notice_cache_warming = true;
    app.notice_compaction_costs = true;
    app.notice_reasoning_drops = true;
    app.show_tips = false;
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
        settings_row_value(&app, SettingsRow::NoticeCacheMisses),
        "true"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::NoticeCacheWarming),
        "true"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::NoticeCompactionCosts),
        "true"
    );
    assert_eq!(
        settings_row_value(&app, SettingsRow::NoticeReasoningDrops),
        "true"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::ShowTips), "false");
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
    assert_eq!(
        settings_row_value(&app, SettingsRow::CopyBehavior),
        "explicit"
    );
    assert_eq!(settings_row_value(&app, SettingsRow::WheelScroll), "5");
    assert_eq!(next_queue_mode(QueueMode::All), QueueMode::OneAtATime);
    assert_eq!(next_queue_mode(QueueMode::OneAtATime), QueueMode::All);
    assert_eq!(queue_mode_label(QueueMode::All), "all");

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
    app.settings_picker = Some(SettingsPicker {
        items: vec![
            SettingsRow::AutoCompaction,
            SettingsRow::CompactionThreshold,
        ],
        selected: 1,
    });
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
        assert_eq!(crate::runtime::http_idle_timeout_ms(), expected);
        assert_eq!(
            crate::runtime::http_idle_timeout_at(&path).unwrap(),
            Some(expected)
        );
        assert_eq!(
            settings_row_value(&app, SettingsRow::HttpIdleTimeout),
            crate::runtime::format_http_idle_timeout(expected)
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
            crate::runtime::read_preferred_transport_at(&path).unwrap(),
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
        crate::runtime::read_preferred_transport_at(&path).unwrap(),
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
        crate::runtime::read_install_telemetry_at(&path).unwrap(),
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
        crate::runtime::read_install_telemetry_at(&path).unwrap(),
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
        crate::runtime::read_install_telemetry_at(&path).unwrap(),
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
        crate::runtime::read_model_thinking_levels_at(&path).unwrap(),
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
        crate::runtime::read_model_thinking_levels_at(&path)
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
        crate::runtime::read_anthropic_extra_usage_warning_at(&path).unwrap(),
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
        crate::runtime::read_anthropic_extra_usage_warning_at(&path).unwrap(),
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
