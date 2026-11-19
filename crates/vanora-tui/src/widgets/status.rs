//! The chrome rows above the editor: the session status with its active key hints, and the
//! transcript search bar that opens in the status slot while a search owns the keys.

use ratatui::{style::Modifier, text::Line};

use crate::{
    App, BranchPickerKind, InteractionKind, Tab, TranscriptSearch, UiInteractionRequest, keymap,
    login, theme,
    widgets::text,
};

/// The search bar that opens above the editor while a transcript search owns the keys.
///
/// The query carries a reverse-video block cursor at its end, and the match counter and the keys
/// that walk the matches follow it. The row is clipped to `width` and padded, so a long query
/// never spills into the neighbouring rows.
pub(crate) fn search_line(search: &TranscriptSearch, width: usize) -> Line<'static> {
    let width = u16::try_from(width).unwrap_or(u16::MAX);
    let suffix = if search.matches.is_empty() {
        " no matches · Esc close".to_owned()
    } else {
        format!(
            " {}/{} · Enter next · Shift+Enter prev · Esc close",
            search.current + 1,
            search.matches.len()
        )
    };
    let style = theme::fg("text");
    let line = text::line(vec![
        text::span(style, " Search: "),
        text::span(style, crate::sanitize_single_line(&search.query)),
        text::span(style.add_modifier(Modifier::REVERSED), "▏"),
        text::span(style, suffix),
    ]);
    text::pad(text::clip(line, width), width)
}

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
        " · Ctrl+S save · Ctrl+A all · Ctrl+X clear · Ctrl+P provider · Alt+↑/↓ reorder · Space toggle · Esc close".to_owned()
    } else if app
        .durable_panel
        .as_ref()
        .is_some_and(|panel| panel.detail.is_some())
    {
        " · ↑/↓/PgUp/PgDn scroll · n next page · r reload · Esc back · read-only".to_owned()
    } else if app.durable_panel.is_some() {
        " · ↑/↓ select · Enter details · r refresh · Esc close · read-only".to_owned()
    } else if app.model_picker.is_some() {
        if app.scoped_models.is_empty() {
            " · type to filter · ↑/↓ select · Enter switch · Ctrl+S default · Esc cancel".to_owned()
        } else {
            " · type to filter · Tab scope (all/scoped) · ↑/↓ select · Enter switch · Ctrl+S default · Esc cancel".to_owned()
        }
    } else if app.theme_picker.is_some() {
        " · ↑/↓ preview · Enter save · Esc cancel".to_owned()
    } else if app.thinking_picker.is_some() {
        " · ↑/↓ select · Enter apply · Esc cancel".to_owned()
    } else if app.settings_picker.is_some() {
        " · ↑/↓ select · Enter/Space change · Esc close".to_owned()
    } else if let Some(picker) = &app.branch_picker {
        match picker.kind {
            BranchPickerKind::Tree => {
                " · ↑/↓ move · PgUp/PgDn page · Ctrl/Alt+←/→ branch · Shift+L label · Shift+T label time · s summarize · type to search · Ctrl+T/U/A filter · Enter open · Esc cancel"
                    .to_owned()
            }
            BranchPickerKind::Fork => " · ↑/↓ select · Enter open · Esc cancel".to_owned(),
        }
    } else if let Some(picker) = &app.session_picker {
        if picker.pending_delete.is_some() {
            " · Delete session? Enter confirm · Esc/n cancel".to_owned()
        } else {
            " · type to search · Tab scope · Ctrl+N named · Ctrl+P path · ↑/↓ select · Enter open · Ctrl+R rename · Ctrl+S sort · Ctrl+D delete · Esc cancel"
                .to_owned()
        }
    } else if app.prompt_autocomplete_menu.is_some() {
        " · ↑/↓ select · Tab/Enter complete · Esc dismiss".to_owned()
    } else if app.tool_detail_focus.is_some() {
        " · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return"
            .to_owned()
    } else if app.manual_compaction_pending {
        " · Esc/Ctrl+C interrupt compaction".to_owned()
    } else {
        // Idle and running keep the row free of resident key hints; the composer
        // and the panels carry them while they matter.
        String::new()
    };
    // The hint opens with a separator because it normally trails the status text. When nothing
    // else leads the row it leads instead, so keep a single leading space and drop the separator.
    let editor_hint = if app.status.is_empty() && pending_other_tabs.is_empty() {
        editor_hint.replacen(" · ", " ", 1)
    } else {
        editor_hint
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
        let view_only_separator = if app.status.is_empty() { "" } else { " · " };
        format!(
            "{}{view_only_separator}view-only · {access_key} access{tool_detail_hint}",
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
        let body = app_status
            .strip_prefix(" · ")
            .or_else(|| app_status.strip_prefix(' '))
            .unwrap_or(&app_status);
        if body.is_empty() {
            "PLAN".to_owned()
        } else {
            format!("PLAN · {body}")
        }
    } else {
        app_status
    };
    // The hint names a key that only works while the transcript owns the scroll keys. The row it
    // trails always carries the tool-detail hint, so it never has to open the row itself.
    let app_status = if app.scroll_from_bottom > 0 && crate::transcript_scroll_active(app) {
        format!(
            "{app_status} · ↓ {} more · {} latest",
            app.scroll_from_bottom,
            keymap.display_keys(keymap::ALT_SCREEN_BOTTOM)
        )
    } else {
        app_status
    };
    let status_lower = app_status.to_ascii_lowercase();
    let status = if pending_other_tabs.is_empty() {
        if app_status.starts_with(' ') {
            app_status
        } else {
            format!(" {app_status}")
        }
    } else {
        let pending = pending_other_tabs.join(", ");
        let switch = keymap.display_keys(keymap::TAB_NEXT);
        if app_status.is_empty() {
            format!(" Reply needed: {pending} · {switch} to switch")
        } else if app_status.starts_with(" · ") {
            format!(" Reply needed: {pending} · {switch} to switch{app_status}")
        } else {
            format!(" Reply needed: {pending} · {switch} to switch · {app_status}")
        }
    };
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
