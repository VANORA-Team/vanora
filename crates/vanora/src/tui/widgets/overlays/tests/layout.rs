use super::super::{DockPickerRows, transcript_dock, transcript_overlay};
use super::cases::overlay_cases;
use super::fixtures::{WIDTHS, app_with, frame_width, model_items, row_text, test_app};
use crate::tui::widgets::{init_test_theme, text};
use crate::tui::{
    BranchSummaryPicker, EntryId, ModelThinkingPicker, ModelThinkingStage, PickerMouseTarget,
    overlay_lines,
};
use ratatui::text::Line;
use std::{collections::BTreeMap, ops::Range, path::PathBuf};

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
