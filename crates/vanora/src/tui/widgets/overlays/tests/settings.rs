use super::super::models::model_picker;
use super::super::settings::{
    settings_description_lines, settings_label_width, settings_picker, settings_row_content,
};
use super::super::theme::theme_picker;
use super::fixtures::{app_with, row_text, selected_row_text};
use crate::tui::widgets::{init_test_theme, text};
use crate::tui::{LineEditor, SettingsPicker, SettingsRow, ThemePicker, theme};
use ratatui::text::Line;

/// The theme picker over the settings the initialized theme manager reports, with `selected`
/// on the row that lists `setting`. Row 0 is the leading blank row and row 1 the title, so the
/// first item lands on row 2.
fn theme_picker_rows(selected: usize, width: u16) -> Vec<Line<'static>> {
    let app = app_with(|app| {
        app.theme_picker = Some(ThemePicker::new(theme::available_settings(), selected));
    });
    theme_picker(&app, width)
}

#[test]
fn theme_picker_prefixes_the_current_theme_with_a_check_on_its_label() {
    init_test_theme();
    let rows = theme_picker_rows(2, 120);
    assert_eq!(
        row_text(&rows[4]),
        selected_row_text(format!("→ ✓ dark{}(current)", " ".repeat(28)), 120),
        "the current theme keeps the select cursor and carries the check prefix"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row_text(row).contains('✓'))
            .count(),
        1,
        "only the current theme is checked"
    );
    assert_eq!(
        row_text(&rows[5]),
        format!("    light{}Light appearance", " ".repeat(27)),
        "an unselected theme leaves the check column blank"
    );
}

#[test]
fn theme_picker_lists_the_automatic_entry_for_the_light_dark_setting() {
    init_test_theme();
    assert_eq!(theme::setting_label("light/dark"), "automatic");
    assert!(
        theme::available_settings()
            .iter()
            .any(|setting| setting == "light/dark"),
        "the picker's automatic row carries the persisted light/dark setting"
    );

    let rows = theme_picker_rows(1, 120);
    assert_eq!(
        row_text(&rows[3]),
        selected_row_text(
            format!(
                "→   automatic{}Use separate themes for light and dark terminal appearance",
                " ".repeat(23)
            ),
            120
        ),
        "the automatic entry follows the system theme and takes the select cursor"
    );
    assert!(
        rows.iter().all(|row| !row_text(row).contains("light/dark")),
        "the automatic entry is named automatic instead of after its setting value"
    );
}

#[test]
fn theme_picker_describes_the_system_theme_with_the_terminal_colors_text() {
    init_test_theme();
    let rows = theme_picker_rows(2, 120);
    assert_eq!(
        row_text(&rows[2]),
        format!(
            "    system{}Theme created from your terminal's colors",
            " ".repeat(26)
        ),
        "the system theme uses pi's description of a terminal-colored theme"
    );
}

#[test]
fn theme_picker_describes_the_other_themes_by_their_appearance() {
    init_test_theme();
    let rows = theme_picker_rows(2, 120);
    assert_eq!(
        row_text(&rows[5]),
        format!("    light{}Light appearance", " ".repeat(27)),
        "a named theme is described by the appearance its file declares"
    );
}

#[test]
fn theme_picker_clips_its_rows_to_the_terminal_width() {
    init_test_theme();
    let rows = theme_picker_rows(2, 20);
    assert_eq!(
        row_text(&rows[2]),
        "    system          ",
        "a 20-column terminal keeps only the label column"
    );
    assert_eq!(
        row_text(&rows[4]),
        format!("→ ✓ dark{}", " ".repeat(12)),
        "the current row clips its check label to the label column"
    );
    for row in &rows {
        assert!(
            text::line_width(row) <= 20,
            "a narrow terminal clips every theme picker row: {:?}",
            row_text(row)
        );
    }

    let rows = theme_picker_rows(2, 10);
    assert_eq!(row_text(&rows[2]), "    system");
    assert_eq!(row_text(&rows[4]), "→ ✓ dark  ");
}

#[test]
fn settings_rows_show_true_and_false_after_the_label_column() {
    init_test_theme();
    let app = app_with(|app| {
        app.auto_compaction_enabled = true;
        app.auto_retry_enabled = false;
        app.settings_picker = Some(SettingsPicker {
            items: vec![SettingsRow::AutoCompaction, SettingsRow::AutoRetry],
            selected: 0,
        });
    });
    let rows = settings_picker(&app, 80);
    assert_eq!(
        row_text(&rows[2]),
        "→ Auto-compact  true",
        "the selected row puts the cursor before the label and the value after it"
    );
    assert_eq!(
        row_text(&rows[3]),
        "  Auto-retry    false",
        "an unselected row pads the label, not the value, to the column"
    );
    assert_eq!(
        rows[2].spans[0].style,
        theme::fg("accent"),
        "the selected row paints the accent color"
    );
    assert_eq!(
        rows[3].spans[0].style,
        theme::fg("muted"),
        "every other row paints the muted color"
    );
}

#[test]
fn settings_label_column_is_the_widest_label_capped_at_36_columns() {
    init_test_theme();
    assert_eq!(
        settings_label_width(["Auto-compact", "Auto-retry"].into_iter()),
        12,
        "the column is the widest label of the list"
    );
    let long = "x".repeat(40);
    assert_eq!(
        settings_label_width([long.as_str()].into_iter()),
        36,
        "a label wider than 36 columns does not push the value off the row"
    );
    assert_eq!(
        settings_row_content("Auto-compact", "true", 12, true, 80),
        "→ Auto-compact  true",
        "a label at the column width is followed by the two-space separator"
    );
    assert_eq!(
        settings_row_content("Auto-retry", "false", 12, false, 80),
        "  Auto-retry    false",
        "a shorter label is padded out to the column before the separator"
    );
    assert_eq!(
        settings_row_content("Auto-compact", "true", 36, false, 20),
        "  Auto-compact      ",
        "a narrow row clips the value instead of wrapping it"
    );
}

#[test]
fn settings_description_wraps_below_the_list_in_the_dim_color() {
    init_test_theme();
    let app = app_with(|app| {
        app.settings_picker = Some(SettingsPicker {
            items: vec![SettingsRow::FullscreenExitOutput],
            selected: 0,
        });
    });
    let width = 60;
    let rows = settings_picker(&app, width);
    let descriptions =
        settings_description_lines(SettingsRow::FullscreenExitOutput.description(), width);
    assert!(
        descriptions.len() > 1,
        "the description wraps at 56 columns"
    );
    assert_eq!(
        text::line_width(&rows[3]),
        0,
        "the description starts one blank row below the list"
    );
    for (index, description) in descriptions.iter().enumerate() {
        let row = &rows[4 + index];
        assert_eq!(
            row_text(row),
            *description,
            "a wrapped row is the `  ` prefix plus one wrapped line"
        );
        assert!(description.starts_with("  "), "{description:?}");
        assert!(
            text::line_width(row) <= usize::from(width) - 2,
            "the wrapped row stays inside the width-4 column: {description:?}"
        );
        assert_eq!(
            row.spans[0].style,
            theme::fg("dim"),
            "the description paints the dim color"
        );
    }
    assert_eq!(
        descriptions
            .iter()
            .map(|description| description.trim())
            .collect::<Vec<_>>()
            .join(" "),
        SettingsRow::FullscreenExitOutput.description(),
        "the wrapped rows spell out the whole description"
    );
}

#[test]
fn settings_footer_names_the_confirm_and_cancel_keys() {
    init_test_theme();
    let app = app_with(|app| {
        app.settings_picker = Some(SettingsPicker {
            items: vec![SettingsRow::Theme, SettingsRow::AutoCompaction],
            selected: 0,
        });
    });
    let rows = settings_picker(&app, 80);
    let footer = &rows[rows.len() - 2];
    assert_eq!(row_text(footer), "  enter/Space to change · esc to cancel");
    assert_eq!(footer.spans[0].style, theme::fg("dim"));
    assert_eq!(
        text::line_width(&rows[rows.len() - 1]),
        0,
        "the footer sits before the block's trailing blank row"
    );
}

#[test]
fn model_speed_picker_uses_the_selected_codex_models_description() {
    for (value, description) in [
        ("openai-codex/gpt-6.2-sol", "2x speed, increased usage"),
        ("openai-codex/gpt-6.1-terra", "1.5x speed"),
        ("openai-codex/gpt-5.6-sol", "1.5x speed, increased usage"),
        ("openai-codex/future-model", "increased usage"),
        ("openai/gpt-6.2-sol", "increased usage"),
    ] {
        let app = app_with(|app| {
            let mut picker = app.model_picker_with(Vec::new(), LineEditor::default(), 0);
            picker.speed = Some(crate::tui::ModelSpeedPicker {
                value: value.to_owned(),
                selected: 0,
                standalone: false,
            });
            app.model_picker = Some(picker);
        });
        let rows = model_picker(&app, 80);
        let fast_row = rows
            .iter()
            .map(row_text)
            .find(|row| row.trim_start().starts_with("Fast"))
            .expect("the speed picker displays a Fast row");
        assert_eq!(
            fast_row.trim_start().strip_prefix("Fast").unwrap().trim(),
            description,
            "{value}"
        );
    }
}
