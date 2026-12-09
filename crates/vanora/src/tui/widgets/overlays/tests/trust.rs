use super::super::trust::trust_picker;
use super::fixtures::{app_with, row_text, trust_picker_state};
use crate::tui::theme;
use crate::tui::widgets::init_test_theme;
use ratatui::style::Modifier;

#[test]
fn trust_picker_renders_partial_decisions_plugin_rows_and_options() {
    init_test_theme();
    let app = app_with(|app| {
        app.trust_picker = Some(trust_picker_state(
            &[("alpha", "sha256:alpha"), ("beta", "sha256:beta")],
            &[("alpha", "sha256:alpha")],
        ));
    });
    let rows = trust_picker(&app, 120);

    assert_eq!(row_text(&rows[1]), "Project trust");
    assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
    assert!(rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(row_text(&rows[2]), "/work/vanora");
    assert_eq!(rows[2].spans[0].style.fg, theme::fg("muted").fg);
    assert_eq!(row_text(&rows[4]), "Saved decision: partial (/work/vanora)");
    assert_eq!(row_text(&rows[5]), "Current session: untrusted");
    assert_eq!(row_text(&rows[6]), "Changes apply to future sessions.");
    assert_eq!(row_text(&rows[8]), "  ✓ alpha  ·  Signature unavailable");
    assert_eq!(rows[8].spans[1].style.fg, theme::fg("accent").fg);
    assert_eq!(row_text(&rows[9]), "  beta  ·  Signature unavailable");
    assert_eq!(rows[9].spans[1].style.fg, theme::fg("muted").fg);
    assert_eq!(row_text(&rows[11]), "→ Trust verified plugins");
    assert_eq!(rows[11].spans[0].style.fg, theme::fg("accent").fg);
    assert_eq!(row_text(&rows[12]), "  Revoke project plugin trust");
    assert_eq!(row_text(&rows[14]), "  ↑↓ select · enter save · esc cancel");
}

#[test]
fn trust_picker_marks_a_fully_trusted_project_and_its_saved_option() {
    init_test_theme();
    let app = app_with(|app| {
        app.trust_picker = Some(trust_picker_state(
            &[("alpha", "sha256:alpha")],
            &[("alpha", "sha256:alpha")],
        ));
    });
    let rows = trust_picker(&app, 120);

    assert_eq!(row_text(&rows[4]), "Saved decision: trusted (/work/vanora)");
    assert_eq!(row_text(&rows[5]), "Current session: trusted");
    assert_eq!(row_text(&rows[8]), "  ✓ alpha  ·  Signature unavailable");
    assert_eq!(row_text(&rows[10]), "→ ✓ Trust verified plugins");
    assert_eq!(row_text(&rows[11]), "  Revoke project plugin trust");
}
