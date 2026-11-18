//! The status row above the editor: session status and the active key hints.

use ratatui::text::Line;

use crate::{App, InteractionKind, Tab, UiInteractionRequest, keymap, login, theme, widgets::text};

/// The status row padded to `width` columns.
///
/// The reply-needed prefix names the other tabs, so the row needs the tab list
/// as well as the active app.
pub(crate) fn status_line(
    app: &App,
    tabs: &[Tab],
    active_tab: usize,
    width: usize,
) -> Line<'static> {
    let keymap = app.keymap.current();
    let pending_other_tabs = tabs
        .iter()
        .enumerate()
        .filter(|(index, tab)| *index != active_tab && tab.app.current_interaction().is_some())
        .map(|(_, tab)| {
            let kind = match tab
                .app
                .current_interaction()
                .map(UiInteractionRequest::kind)
            {
                Some(InteractionKind::Question { .. }) => "ask",
                Some(InteractionKind::Permission { .. }) => "permission",
                Some(InteractionKind::PlanApproval { .. }) => "plan",
                None => "reply",
            };
            format!("Tab {} ({kind})", tab.id)
        })
        .collect::<Vec<_>>();
    let editor_hint = if app.login.is_some() {
        login::editor_hint(app)
            .unwrap_or(" · Esc cancel")
            .to_owned()
    } else if app.scoped_models_editor.is_some() {
        " · ↑/↓ select · Space/Enter toggle · a all · c clear · s save · Esc close".to_owned()
    } else if app
        .durable_panel
        .as_ref()
        .is_some_and(|panel| panel.detail.is_some())
    {
        " · ↑/↓/PgUp/PgDn scroll · n next page · r reload · Esc back · read-only".to_owned()
    } else if app.durable_panel.is_some() {
        " · ↑/↓ select · Enter details · r refresh · Esc close · read-only".to_owned()
    } else if app.model_picker.is_some() {
        " · type to filter · ↑/↓ select · Enter switch · Esc cancel".to_owned()
    } else if app.theme_picker.is_some() {
        " · ↑/↓ preview · Enter save · Esc cancel".to_owned()
    } else if app.thinking_picker.is_some() {
        " · ↑/↓ select · Enter apply · Esc cancel".to_owned()
    } else if app.settings_picker.is_some() {
        " · ↑/↓ select · Enter/Space change · Esc close".to_owned()
    } else if app.branch_picker.is_some() {
        " · ↑/↓ move · PgUp/PgDn page · Ctrl/Alt+←/→ branch · Enter open · Esc cancel".to_owned()
    } else if app.session_picker.is_some() {
        " · ↑/↓ select · Enter open · Esc cancel".to_owned()
    } else if app.prompt_autocomplete_menu.is_some() {
        " · ↑/↓ select · Tab/Enter complete · Esc dismiss".to_owned()
    } else if app.tool_detail_focus.is_some() {
        " · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return"
            .to_owned()
    } else if app.manual_compaction_pending {
        " · Esc/Ctrl+C interrupt compaction".to_owned()
    } else if app.state == crate::RunState::Editing {
        format!(
            " · Ctrl+C clear · Ctrl+D exit · {} thinking · {} model · {} back · {} models · {} paste · ↑/↓ history · Alt+←/→ word · Ctrl+W delete word · Ctrl+- undo · Ctrl+Shift+Z redo · Shift+Enter newline",
            keymap.display_keys(keymap::THINKING_CYCLE),
            keymap.display_keys(keymap::MODEL_CYCLE_FORWARD),
            keymap.display_keys(keymap::MODEL_CYCLE_BACKWARD),
            keymap.display_keys(keymap::MODEL_SELECT),
            keymap.display_keys(keymap::CLIPBOARD_PASTE_IMAGE),
        )
    } else if app.state == crate::RunState::Running {
        format!(
            " · Ctrl+C clear · Ctrl+D exit · {} thinking · {} model · {} back · {} models · {} paste · while running: /steer or /follow-up · Esc interrupt",
            keymap.display_keys(keymap::THINKING_CYCLE),
            keymap.display_keys(keymap::MODEL_CYCLE_FORWARD),
            keymap.display_keys(keymap::MODEL_CYCLE_BACKWARD),
            keymap.display_keys(keymap::MODEL_SELECT),
            keymap.display_keys(keymap::CLIPBOARD_PASTE_IMAGE),
        )
    } else {
        String::new()
    };
    let tool_detail_hint = if app.login.is_some()
        || app.model_picker.is_some()
        || app.theme_picker.is_some()
        || app.thinking_picker.is_some()
        || app.settings_picker.is_some()
        || app.session_picker.is_some()
        || app.branch_picker.is_some()
        || app.scoped_models_editor.is_some()
        || app.durable_panel.is_some()
        || app.tool_detail_focus.is_some()
    {
        String::new()
    } else {
        format!(
            " · click tool details · {} latest tool · F4 browse tools",
            keymap.display_keys(keymap::TOOLS_EXPAND)
        )
    };
    let access_key = keymap.display_keys(keymap::ACCESS_TOGGLE);
    let app_status = if let Some(panel) = &app.access_panel {
        panel.status.clone()
    } else if app.is_view_only() {
        format!(
            "{} · view-only · {access_key} access{tool_detail_hint}",
            app.status
        )
    } else if app.provider_label == "Remote server" {
        format!(
            "{}{editor_hint}{tool_detail_hint} · {access_key} access",
            app.status
        )
    } else {
        format!("{}{editor_hint}{tool_detail_hint}", app.status)
    };
    let app_status = if app.plan_active {
        format!("PLAN · {app_status}")
    } else {
        app_status
    };
    let status = if pending_other_tabs.is_empty() {
        format!(" {}", app_status)
    } else {
        format!(
            " Reply needed: {} · {} to switch · {}",
            pending_other_tabs.join(", "),
            keymap.display_keys(keymap::TAB_NEXT),
            app_status
        )
    };
    let status_lower = app_status.to_ascii_lowercase();
    let status_token = if status_lower.contains("error")
        || status_lower.contains("failed")
        || status_lower.contains("denied")
        || status_lower.contains("unavailable")
        || status_lower.contains("could not")
        || status_lower.contains("cannot")
    {
        "error"
    } else if status_lower.contains("uncertain")
        || status_lower.contains("waiting")
        || status_lower.contains("interrupt")
    {
        "warning"
    } else if status_lower.contains("complete")
        || status_lower.contains("reloaded")
        || status_lower.contains("set to")
        || status_lower.contains("attached")
        || status_lower.contains("cleared")
        || status_lower.contains("saved")
        || status_lower.contains("created")
        || status_lower.contains("revoked")
    {
        "success"
    } else {
        "text"
    };
    text::pad(
        text::line(vec![text::span(theme::fg(status_token), status)]),
        u16::try_from(width).unwrap_or(u16::MAX),
    )
}
