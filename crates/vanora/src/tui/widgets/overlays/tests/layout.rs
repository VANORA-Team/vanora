use super::super::branch::branch_picker;
use super::super::models::model_picker;
use super::super::scoped_models::scoped_models_editor;
use super::super::session::session_picker;
use super::super::settings::settings_picker;
use super::super::theme::theme_picker;
use super::super::thinking::thinking_picker;
use super::super::{DockPickerRows, transcript_dock, transcript_overlay};
use super::cases::overlay_cases;
use super::fixtures::{
    WIDTHS, app_with, assert_panel_hint, fork_items, frame_width, model_item, model_items,
    row_text, rows_text, scoped_items, scoped_models, session_items, session_picker_state,
    session_tree, test_app, thinking_picker_state, tree_first_item_index, tree_items,
    trust_picker_state,
};
use crate::tui::widgets::{init_test_theme, text};
use crate::tui::{
    BranchPicker, BranchPickerKind, BranchSummaryPicker, EntryId, LineEditor, ModelThinkingPicker,
    ModelThinkingStage, PermissionPresetPicker, PickerMouseHits, PickerMouseTarget,
    ScopedModelsEditor, SessionId, SessionTreeFilter, SettingsPicker, SettingsRow, ThemePicker,
    ThinkingPicker, overlay_lines,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;
use std::{collections::BTreeMap, ops::Range, path::PathBuf};

#[test]
fn the_login_panel_rows_follow_the_login_selection() {
    let mut app = app_with(crate::tui::login::open_test_auth_type_panel);
    let first = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
    let second = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
    assert_eq!(first, second, "the same login state paints the same dock");

    let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
    assert!(crate::tui::login::handle_key(
        &mut app,
        down,
        &PickerMouseHits::default()
    ));
    let changed = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
    assert_ne!(first, changed, "a login selection change repaints the dock");
}

#[test]
fn the_login_panel_is_framed_by_rules_around_a_plain_title() {
    init_test_theme();
    let width = 80u16;
    let border = "─".repeat(usize::from(width));
    let app = app_with(crate::tui::login::open_test_auth_type_panel);
    let (rows, hits) = transcript_dock(&app, width, usize::from(width), usize::MAX);
    let panel = picker_panel_rows(&rows, &hits, Some(PickerMouseTarget::Login), &border);
    let unframed = crate::tui::login::render_panel(&app, usize::from(width), usize::MAX)
        .expect("the fixture opens a login panel");
    assert_eq!(
        rows.len(),
        unframed.lines.len() + 1,
        "the frame adds two borders and the dock drops the leading separator"
    );
    assert_eq!(
        row_text(&rows[panel.start]),
        format!("╭{}╮", "─".repeat(78)),
        "the panel opens with a rounded top border"
    );
    assert_eq!(
        row_text(&rows[panel.end - 1]),
        format!("╰{}╯", "─".repeat(78)),
        "the panel closes with a rounded bottom border"
    );
    assert!(
        rows[panel.start + 1..panel.end - 1]
            .iter()
            .all(|row| row_text(row).starts_with("│ ") && row_text(row).ends_with(" │")),
        "every panel row sits between the rails"
    );
    let title_row = row_text(&rows[panel.start + 1]);
    assert_eq!(
        title_row.trim_end_matches(['│', ' ']),
        "│ Login",
        "the plain title follows the top border"
    );
    assert!(
        !title_row.contains("──"),
        "the title carries no rule of its own: {title_row:?}"
    );

    let closed = test_app();
    assert!(
        transcript_dock(&closed, width, usize::from(width), usize::MAX)
            .0
            .is_empty(),
        "a closed login panel paints no frame"
    );
}

#[test]
fn overlay_lines_drops_the_separator_blank_row() {
    let app = app_with(|app| {
        app.thinking_picker = Some(ThinkingPicker {
            items: ["low", "medium", "high"]
                .into_iter()
                .map(|level| model_item(level, ""))
                .collect(),
            selected: 1,
        });
    });

    let overlay = transcript_overlay(&app, 80);
    assert_eq!(
        text::line_width(&overlay[0]),
        0,
        "the overlay opens with the separator blank row"
    );

    let rows = overlay_lines(&overlay, 80);
    assert_eq!(rows.len(), overlay.len() - 1);
    assert_eq!(
        row_text(&rows[0]),
        format!("╭{}╮", "─".repeat(78)),
        "the top border starts the wrapped rows"
    );
    assert_eq!(
        row_text(&rows[1]).trim_end_matches(['│', ' ']),
        "│ Thinking level",
        "the plain title follows the top border"
    );
}

#[test]
fn every_overlay_state_frames_its_panels_inside_the_width() {
    let cases = overlay_cases();
    assert_eq!(cases.len(), 55, "every overlay state stays covered");
    for (label, app) in cases {
        for width in WIDTHS {
            let rows = overlay_lines(&transcript_overlay(&app, frame_width(width)), width);
            let mut inside = false;
            for row in &rows {
                let text = row_text(row);
                assert!(
                    text::line_width(row) <= width,
                    "{label} · width {width}: {text:?} overflows"
                );
                if text.starts_with('╭') && text.ends_with('╮') {
                    assert!(!inside, "{label}: a panel opens inside another");
                    inside = true;
                } else if text.starts_with('╰') && text.ends_with('╯') {
                    assert!(inside, "{label}: a panel closes that never opened");
                    inside = false;
                } else if inside {
                    assert!(
                        text.starts_with("│ ") && text.ends_with(" │"),
                        "{label} · width {width}: {text:?} sits between the rails"
                    );
                    assert_eq!(text::line_width(row), width, "{label}: {text:?}");
                }
            }
            assert!(!inside, "{label}: every panel closes");
        }
    }
}

#[test]
fn overlay_lines_of_an_empty_overlay_has_no_rows() {
    assert!(overlay_lines(&[], 80).is_empty());
}

/// The rows one picker panel covers in the wrapped dock, its top border through its bottom
/// border.
fn picker_panel_rows(
    rows: &[Line<'static>],
    hits: &DockPickerRows,
    target: Option<PickerMouseTarget>,
    border: &str,
) -> Range<usize> {
    match target {
        Some(target) => hits
            .panels
            .iter()
            .find(|(_, panel_target)| *panel_target == target)
            .map(|(range, _)| range.clone())
            .unwrap_or_else(|| panic!("{target:?} paints no panel")),
        None => {
            let _ = border;
            let first = rows
                .iter()
                .position(|row| row_text(row).starts_with('╭'))
                .expect("the picker paints a top border");
            let last = rows
                .iter()
                .rposition(|row| row_text(row).starts_with('╰'))
                .expect("the picker paints a bottom border");
            first..last + 1
        }
    }
}

#[test]
fn every_picker_paints_a_border_above_and_below_a_plain_title() {
    init_test_theme();
    let width = 80u16;
    let border = String::new();
    let cases = [
        (
            "thinking",
            Some(PickerMouseTarget::Thinking),
            app_with(|app| app.thinking_picker = Some(thinking_picker_state())),
            "Thinking level",
        ),
        (
            "theme",
            Some(PickerMouseTarget::Theme),
            app_with(|app| {
                app.theme_picker = Some(ThemePicker::new(
                    vec!["dark".to_owned(), "light".to_owned()],
                    0,
                ));
            }),
            "Theme",
        ),
        (
            "permissions",
            Some(PickerMouseTarget::Permissions),
            app_with(|app| {
                app.permission_preset_picker = Some(PermissionPresetPicker {
                    selected: 0,
                    setting_tx: None,
                });
            }),
            "Permissions",
        ),
        (
            "session",
            Some(PickerMouseTarget::Session),
            app_with(|app| {
                app.session_picker = Some(session_picker_state(session_items(3), 0, None));
            }),
            "Resume Session (All)",
        ),
        (
            "tree",
            Some(PickerMouseTarget::Tree),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    last_selected: None,
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: tree_items(3),
                    selected: 0,
                    tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
                });
            }),
            "Session Tree",
        ),
        (
            "fork",
            Some(PickerMouseTarget::Fork),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    last_selected: None,
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Fork,
                    items: fork_items(3),
                    selected: 0,
                    tree: None,
                });
            }),
            "Fork from Message",
        ),
        (
            "settings",
            Some(PickerMouseTarget::Settings),
            app_with(|app| {
                app.settings_picker = Some(SettingsPicker {
                    items: vec![SettingsRow::Theme, SettingsRow::AutoRetry],
                    selected: 0,
                });
            }),
            "Settings",
        ),
        (
            "trust",
            Some(PickerMouseTarget::Trust),
            app_with(|app| {
                app.trust_picker = Some(trust_picker_state(&[("alpha", "hash")], &[]));
            }),
            "Project trust",
        ),
        (
            "model",
            Some(PickerMouseTarget::Model),
            app_with(|app| {
                app.model_picker =
                    Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
            }),
            "Select model",
        ),
        (
            "scoped models",
            Some(PickerMouseTarget::ScopedModels),
            app_with(|app| {
                app.scoped_models_editor = Some(ScopedModelsEditor {
                    items: scoped_items(3),
                    selected: 0,
                    enabled_ids: None,
                    dirty: false,
                });
            }),
            "Model Configuration",
        ),
        (
            "model thinking",
            Some(PickerMouseTarget::ModelThinking),
            app_with(|app| {
                app.model_thinking_picker = Some(ModelThinkingPicker {
                    settings_path: PathBuf::from("/work/vanora/settings.json"),
                    models: model_items(2),
                    overrides: BTreeMap::new(),
                    stage: ModelThinkingStage::Models,
                    selected: 0,
                });
            }),
            "Default thinking level per model",
        ),
    ];

    for (label, target, app, title) in cases {
        let (rows, hits) = transcript_dock(&app, width, usize::from(width), usize::MAX);
        let panel = picker_panel_rows(&rows, &hits, target, &border);
        assert_eq!(
            row_text(&rows[panel.start]),
            format!("╭{}╮", "─".repeat(usize::from(width) - 2)),
            "{label}: the panel opens with a rounded top border"
        );
        assert_eq!(
            row_text(&rows[panel.end - 1]),
            format!("╰{}╯", "─".repeat(usize::from(width) - 2)),
            "{label}: the panel closes with a rounded bottom border"
        );
        let inner_rule = format!("│ {} │", "─".repeat(usize::from(width) - 4));
        assert_eq!(
            rows[panel.clone()]
                .iter()
                .filter(|row| row_text(row) == inner_rule)
                .count(),
            usize::from(label == "tree"),
            "{label}: only the tree draws a rule inside its frame, under its search"
        );
        let title_row = row_text(&rows[panel.start + 1]);
        assert!(
            title_row.contains(title),
            "{label}: the plain title follows the top border: {title_row:?}"
        );
        assert!(
            !title_row.contains("──"),
            "{label}: the title carries no rule of its own: {title_row:?}"
        );
    }
}

#[test]
fn every_picker_names_its_keys() {
    init_test_theme();

    let thinking = app_with(|app| app.thinking_picker = Some(thinking_picker_state()));
    let rows = thinking_picker(&thinking, 240);
    assert_panel_hint(
        "thinking",
        &rows,
        &[
            "up/down select",
            "enter apply",
            "ctrl+s default",
            "esc cancel",
        ],
    );
    assert!(
        row_text(&rows[2]).starts_with("→ "),
        "the thinking list keeps the select cursor: {:?}",
        row_text(&rows[2])
    );

    let theme = app_with(|app| {
        app.theme_picker = Some(ThemePicker::new(
            vec!["dark".to_owned(), "light".to_owned()],
            0,
        ));
    });
    let rows = theme_picker(&theme, 240);
    assert_panel_hint(
        "theme",
        &rows,
        &["up/down preview", "enter save", "esc cancel"],
    );
    assert!(
        row_text(&rows[2]).starts_with("→ "),
        "the theme list keeps the select cursor: {:?}",
        row_text(&rows[2])
    );

    // The session picker is the one panel whose keys sit in the header's hint rows, the way
    // pi writes them, instead of in a footer.
    let session = app_with(|app| {
        app.session_picker = Some(session_picker_state(session_items(3), 0, None));
    });
    let rows = session_picker(&session, 240);
    assert_eq!(
        row_text(&rows[2]),
        "↑↓ select · tab scope · ctrl+n named · ctrl+p path · ctrl+s sort · ctrl+d delete",
        "the first hint row carries the walk and the filters"
    );
    assert_eq!(
        row_text(&rows[3]),
        "enter open · ctrl+r rename · esc cancel",
        "the second hint row carries the actions"
    );
    assert!(
        row_text(&rows[5]).starts_with("› "),
        "the session list paints the thread cursor: {:?}",
        row_text(&rows[5])
    );

    let tree = app_with(|app| {
        app.branch_picker = Some(BranchPicker {
            last_selected: None,
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items: tree_items(3),
            selected: 0,
            tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
        });
    });
    let rows = branch_picker(&tree, 240);
    // The tree is the one panel whose keys sit under its title, the way pi's `TreeHelp`
    // prints them, instead of in a footer.
    assert_eq!(row_text(&rows[1]), "  Session Tree");
    let help = row_text(&rows[2]);
    for hint in [
        "↑/↓ move",
        "ctrl+←/→ branch",
        "ctrl+x copy",
        "shift+l label",
        "filters ctrl+d/t/u/l/a",
        "cycle ctrl+o/shift+ctrl+o",
    ] {
        assert!(
            help.contains(hint),
            "the tree help {help:?} carries {hint:?}"
        );
    }
    assert!(
        row_text(&rows[3]).starts_with("  Type to search: "),
        "the tree prints its query line under the help: {:?}",
        row_text(&rows[3])
    );
    let first = tree_first_item_index(&rows);
    assert!(
        row_text(&rows[first]).starts_with("› "),
        "the tree paints the thread cursor: {:?}",
        row_text(&rows[first])
    );

    let fork = app_with(|app| {
        app.branch_picker = Some(BranchPicker {
            last_selected: None,
            session_id: SessionId::new(),
            kind: BranchPickerKind::Fork,
            items: fork_items(3),
            selected: 1,
            tree: None,
        });
    });
    let rows = branch_picker(&fork, 240);
    assert_panel_hint("fork", &rows, &["↑↓ select", "enter open", "esc cancel"]);
    assert_eq!(
        row_text(&rows[6]).trim_end(),
        "› turn 1",
        "the fork list paints the selected message with pi's cursor"
    );

    let settings = app_with(|app| {
        app.settings_picker = Some(SettingsPicker {
            items: vec![SettingsRow::Theme, SettingsRow::AutoCompaction],
            selected: 0,
        });
    });
    let rows = settings_picker(&settings, 240);
    assert_panel_hint(
        "settings",
        &rows,
        &["enter/Space to change", "esc to cancel"],
    );
    assert!(
        row_text(&rows[2]).starts_with("→ "),
        "the settings list keeps the select cursor: {:?}",
        row_text(&rows[2])
    );

    let model = app_with(|app| {
        app.scoped_models = scoped_models(&["test-provider/model-0"]);
        app.model_picker = Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
    });
    let rows = model_picker(&model, 240);
    assert_panel_hint(
        "model",
        &rows,
        &[
            "type filter",
            "up/down select",
            "tab scope",
            "enter switch",
            "ctrl+s default",
            "esc cancel",
        ],
    );
    assert!(
        row_text(&rows[4]).starts_with("→ "),
        "the model list keeps the select cursor: {:?}",
        row_text(&rows[4])
    );

    let scoped = app_with(|app| {
        app.scoped_models_editor = Some(ScopedModelsEditor {
            items: scoped_items(3),
            selected: 0,
            enabled_ids: None,
            dirty: false,
        });
    });
    let rows = scoped_models_editor(&scoped, 240);
    assert_panel_hint(
        "scoped models",
        &rows,
        &[
            "enter toggle",
            "ctrl+a all",
            "ctrl+x clear",
            "ctrl+p provider",
            "alt+up/alt+down reorder",
            "ctrl+s save",
            "esc close",
        ],
    );
    assert!(
        row_text(&rows[4]).starts_with("→ "),
        "the scoped-models list keeps the select cursor: {:?}",
        row_text(&rows[4])
    );
    assert_eq!(row_text(&rows[1]), "Model Configuration");
    assert!(
        row_text(&rows[3]).starts_with("> "),
        "the search row sits between the title and the list: {:?}",
        row_text(&rows[3])
    );
    assert!(
        rows.iter()
            .any(|row| row_text(row) == "  Model Name: Model 0 (test-provider)"),
        "the list tail names the selected model"
    );

    for (label, panel) in [
        ("thinking", thinking_picker(&thinking, 20)),
        ("theme", theme_picker(&theme, 20)),
        ("session", session_picker(&session, 20)),
        ("tree", branch_picker(&tree, 20)),
        ("fork", branch_picker(&fork, 20)),
        ("settings", settings_picker(&settings, 20)),
        ("model", model_picker(&model, 20)),
        ("scoped models", scoped_models_editor(&scoped, 20)),
    ] {
        let footer = panel
            .get(panel.len() - 2)
            .expect("a panel paints a footer row before its trailing blank row");
        assert!(
            text::line_width(footer) <= 20,
            "{label}: a narrow terminal clips the footer instead of wrapping it"
        );
    }
}

#[test]
fn warnings_model_thinking_and_branch_summary_pickers_register_mouse_hits() {
    init_test_theme();

    let mut warnings_app = test_app();
    warnings_app.warnings_picker = Some(crate::tui::WarningsPicker {
        settings_path: PathBuf::from("/work/vanora/settings.json"),
        selected: 0,
    });
    let (_, hits) = transcript_dock(&warnings_app, 60, 60, usize::MAX);
    assert!(
        hits.items
            .iter()
            .any(|(_, row)| row.target == PickerMouseTarget::Warnings && row.item == 0),
        "warnings picker must expose clickable item rows"
    );

    let mut thinking_app = test_app();
    thinking_app.model_thinking_picker = Some(ModelThinkingPicker {
        settings_path: PathBuf::from("/work/vanora/settings.json"),
        models: model_items(2),
        overrides: BTreeMap::new(),
        stage: ModelThinkingStage::Models,
        selected: 0,
    });
    let (_, hits) = transcript_dock(&thinking_app, 60, 60, usize::MAX);
    assert!(
        hits.items
            .iter()
            .any(|(_, row)| row.target == PickerMouseTarget::ModelThinking && row.item == 1),
        "model thinking picker must expose clickable item rows"
    );

    let mut summary_app = test_app();
    summary_app.branch_summary_picker = Some(BranchSummaryPicker {
        target: EntryId::new(),
        selected: 0,
    });
    let (_, hits) = transcript_dock(&summary_app, 60, 60, usize::MAX);
    assert!(
        hits.items
            .iter()
            .any(|(_, row)| row.target == PickerMouseTarget::BranchSummary && row.item == 2),
        "branch summary picker must expose clickable item rows"
    );
}
