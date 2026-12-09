//! Project trust picker.

use super::block::blank_row;
#[cfg(test)]
use super::block::block;
use super::picker::{PickerBlock, dim_row, muted_row, primary_display_keys, select_keys_display};
use super::rows::{RowRun, clip_runs, row_run, runs_row};
use crate::tui::widgets::text;
use crate::tui::{App, TRUST_PICKER_OPTIONS, keymap, sanitize_single_line};
#[cfg(test)]
use ratatui::text::Line;

/// The trust picker title, bold in the accent colour like pi's `Project trust`.
fn trust_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "Project trust");
    title.bold = true;
    vec![title]
}

/// The saved project decision in words; `partial` is the Vanora-only state a
/// project plugin hash set falls into when only some hashes match settings.
fn trust_saved_decision_label(picker: &crate::tui::TrustPicker) -> &'static str {
    match picker.saved_decision() {
        crate::tui::TrustSavedDecision::Trusted => "trusted",
        crate::tui::TrustSavedDecision::Untrusted => "untrusted",
        crate::tui::TrustSavedDecision::Partial => "partial",
    }
}

/// One trust option row: the cursor, pi's saved-option check mark, and the label.
fn trust_option_runs(label: &str, selected: bool, saved: bool, width: u16) -> Vec<RowRun> {
    let cursor = if selected {
        row_run(Some("accent"), "→ ")
    } else {
        row_run(None, "  ")
    };
    let marker = saved.then(|| row_run(Some("accent"), "✓ "));
    let label = row_run(if selected { Some("accent") } else { None }, label);
    clip_runs(
        std::iter::once(cursor)
            .chain(marker)
            .chain(std::iter::once(label)),
        usize::from(width.max(1)),
    )
}

/// The trust picker footer: its keys come from the current keymap.
fn trust_hint_runs(app: &App, width: u16) -> Vec<RowRun> {
    let keymap = app.keymap.current();
    let content = format!(
        "  {} select · {} save · {} cancel",
        select_keys_display(&keymap),
        primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
        primary_display_keys(&keymap, keymap::SELECT_CANCEL),
    );
    clip_runs([row_run(Some("muted"), content)], usize::from(width.max(1)))
}

/// The project trust picker: pi's title and path over the saved decision, the
/// open session's trust state, the project plugin hashes, and the two options.
///
/// The list shows the plugin hashes and whether their saved trust matches.
pub(super) fn trust_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.trust_picker else {
        return PickerBlock::default();
    };
    let columns = usize::from(width.max(1));
    let workspace = sanitize_single_line(&picker.workspace.display().to_string());
    let session = if picker.session_trusted {
        "trusted"
    } else {
        "untrusted"
    };
    let mut rows = PickerBlock::new([
        runs_row(trust_title_runs()),
        muted_row(text::clip_text(&workspace, columns)),
        blank_row(),
        muted_row(text::clip_text(
            &format!(
                "Saved decision: {} ({workspace})",
                trust_saved_decision_label(picker)
            ),
            columns,
        )),
        if app.remote_access.is_some() {
            muted_row("Core plugin trust is checked when plugins load")
        } else {
            muted_row(text::clip_text(
                &format!("Current session: {session}"),
                columns,
            ))
        },
        dim_row(if app.remote_access.is_some() {
            "Restart the Core to refresh startup plugins."
        } else {
            "Changes apply to future sessions."
        }),
        blank_row(),
    ]);
    for plugin in &picker.plugins {
        let mut runs = vec![row_run(Some("muted"), "  ")];
        if plugin.trusted {
            runs.push(row_run(Some("accent"), "✓ "));
        }
        runs.push(row_run(
            Some(if plugin.trusted { "text" } else { "muted" }),
            sanitize_single_line(&plugin.name),
        ));
        use vanora_protocol::PluginSignatureStatus;
        let signature = match picker.signatures.get(&plugin.name) {
            Some(PluginSignatureStatus::Verified { signer }) => {
                format!("Verified · {}", sanitize_single_line(signer))
            }
            Some(PluginSignatureStatus::UnknownSigner { signer }) => {
                format!("Unknown signer · {}", sanitize_single_line(signer))
            }
            Some(PluginSignatureStatus::Invalid) => "Invalid signature".to_owned(),
            Some(PluginSignatureStatus::Unsigned) => "Unsigned".to_owned(),
            None => "Signature unavailable".to_owned(),
        };
        runs.push(row_run(Some("muted"), format!("  ·  {signature}")));
        rows.push(runs_row(clip_runs(runs, columns)));
    }
    rows.push(blank_row());
    for (index, label) in TRUST_PICKER_OPTIONS.iter().enumerate() {
        rows.push_item(
            [runs_row(trust_option_runs(
                label,
                index == picker.selected,
                picker.option_is_saved(index),
                width,
            ))],
            index,
            index == picker.selected,
        );
    }
    rows.push(blank_row());
    rows.push(runs_row(trust_hint_runs(app, width)));
    rows
}

#[cfg(test)]
pub(super) fn trust_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(trust_picker_block(app, width).rows)
}
