//! Goal, todos and access panel rows.

use super::*;

pub(crate) struct AccessPanel {
    pub(crate) identity: RemoteAccess,
    pub(crate) session_id: String,
    pub(crate) grants: Vec<RemoteSessionGrant>,
    pub(crate) selected: usize,
    pub(crate) created_token: Option<RemoteCreatedGrant>,
    pub(crate) confirmation: Option<AccessConfirmation>,
    pub(crate) status: String,
}

pub(crate) enum AccessConfirmation {
    Revoke(String),
    SharePersonalDesktopHistory(RemoteGrantPermission),
}

pub(crate) struct DurablePanel {
    pub(crate) tasks: Vec<RemoteDurableTask>,
    pub(crate) selected: usize,
    pub(crate) loading: bool,
    pub(crate) detail: Option<DurableTaskDetail>,
}

pub(crate) struct DurableTaskDetail {
    pub(crate) task: RemoteDurableTask,
    pub(crate) entries: Vec<RemoteDurableEntry>,
    pub(crate) next_after: Option<i64>,
    pub(crate) loading: bool,
}

/// The ANSI predecessor of [`widgets::progress::plan_step_line`]; only the frozen oracle copies
/// still build plan rows as strings.
#[cfg(test)]
pub(crate) fn plan_step_line(first: bool, item: &TodoItem) -> String {
    let prefix = if first {
        theme::foreground("dim", "  └ ")
    } else {
        "    ".to_owned()
    };
    let (marker, marker_token, text_token) = widgets::plan::step_marker(item.status);
    let mut line = format!(
        "{prefix}{} {}",
        theme::foreground(marker_token, marker),
        theme::foreground(text_token, &widgets::plan::step_label(item))
    );
    if let Some(details) = item
        .details
        .as_deref()
        .filter(|details| !details.trim().is_empty())
    {
        line.push_str(&theme::foreground(
            "dim",
            &format!(" · {}", sanitize_single_line(details)),
        ));
    }
    line
}

/// The ANSI predecessor of [`widgets::progress::goal_lines`]; only the frozen oracle copies still
/// build goal rows as strings.
#[cfg(test)]
pub(crate) fn goal_panel_lines(app: &App) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(goal) = app.goal_state.current() {
        let status = match goal.status {
            GoalStatus::Active => theme::foreground("accent", goal.status.label()),
            GoalStatus::Paused | GoalStatus::Blocked => {
                theme::foreground("warning", goal.status.label())
            }
            GoalStatus::Completed => theme::foreground("success", goal.status.label()),
            GoalStatus::UsageLimited | GoalStatus::BudgetLimited => {
                theme::foreground("error", goal.status.label())
            }
        };
        lines.push(format!(
            "{} {}  {status}",
            theme::foreground("dim", "•"),
            theme::foreground("text", "Goal")
        ));
        lines.push(format!(
            "  {} {}: {}",
            theme::foreground("dim", "└"),
            theme::foreground("dim", "Objective"),
            theme::foreground("text", &sanitize_single_line(&goal.title))
        ));
        let mut parts = vec![format!("{}s elapsed", goal.time_used_seconds)];
        parts.push(match goal.token_budget {
            Some(budget) => format!("{}/{} tokens", goal.tokens_used, budget),
            None => format!("{} tokens", goal.tokens_used),
        });
        if let Some(limit) = goal.automatic_turn_limit {
            parts.push(format!(
                "{}/{} automatic turns",
                goal.automatic_turns, limit
            ));
        }
        let usage = parts.join(", ");
        lines.push(format!(
            "    {}: {}",
            theme::foreground("dim", "Usage"),
            theme::foreground("text", &usage)
        ));
        for (label, value) in [
            ("Description", goal.description.as_deref()),
            ("Progress", goal.progress.as_deref()),
            ("Success", goal.success_criteria.as_deref()),
            ("Verification", goal.verification.as_deref()),
            ("Constraints", goal.constraints.as_deref()),
            ("Evidence", goal.completion_evidence.as_deref()),
            ("Summary", goal.summary.as_deref()),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                lines.push(format!(
                    "    {}: {}",
                    theme::foreground("dim", label),
                    theme::foreground("text", &sanitize_single_line(value))
                ));
            }
        }
        // Codex lists the commands that apply to the current lifecycle state.
        let commands = match goal.status {
            GoalStatus::Active => "/goal edit, /goal pause, /goal clear",
            GoalStatus::Paused | GoalStatus::Blocked | GoalStatus::UsageLimited => {
                "/goal edit, /goal resume, /goal clear"
            }
            GoalStatus::BudgetLimited => "/goal edit, /goal resume (drops the budget), /goal clear",
            GoalStatus::Completed => "/goal edit, /goal clear",
        };
        lines.push(format!(
            "    {} {commands}",
            theme::foreground("dim", "Commands:")
        ));
    } else {
        lines.push(format!(
            "{} {}",
            theme::foreground("dim", "•"),
            theme::foreground("text", "Goal")
        ));
        lines.push(format!(
            "  {} {}",
            theme::foreground("dim", "└"),
            theme::foreground("text", "No goal is currently set.")
        ));
        lines.push(format!(
            "    {} /goal <objective>",
            theme::foreground("dim", "Set one with")
        ));
    }
    lines
}

pub(crate) fn render_goal_panel(app: &App) -> Vec<Line<'static>> {
    widgets::progress::goal_lines(app)
}

pub(crate) fn render_todos_panel(app: &App) -> Vec<Line<'static>> {
    let items = app.todo_state.items();
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let mut lines = vec![text::line(vec![
        text::span(theme::fg("dim"), "•"),
        text::plain(" "),
        text::span(theme::fg("text"), "Plan"),
        text::plain(format!("  {completed}/{} completed", items.len())),
    ])];
    if items.is_empty() {
        lines.push(text::line(vec![
            text::plain("  "),
            text::span(theme::fg("dim"), "└"),
            text::plain(" (no steps provided)"),
        ]));
    } else {
        for (index, item) in items.iter().enumerate() {
            lines.push(widgets::progress::plan_step_line(index == 0, item));
        }
    }
    lines
}

/// How long until a quota window resets: `45m`, `2h 14m`, `3d 4h`; `now` once it is due.
pub(crate) fn format_reset_in(seconds: i64) -> String {
    if seconds <= 0 {
        return "now".to_owned();
    }
    let minutes = (seconds + 59) / 60;
    let (days, hours, minutes) = (minutes / 1_440, minutes % 1_440 / 60, minutes % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

/// Formats a Unix millisecond timestamp as a human-readable UTC date and time.
pub(crate) fn format_unix_ms(timestamp_ms: u64) -> String {
    let total_seconds = timestamp_ms / 1_000;
    let days = (total_seconds / 86_400) as i64;
    let seconds_of_day = total_seconds % 86_400;
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Converts days since 1970-01-01 into `(year, month, day)` in the proleptic Gregorian calendar
/// (Howard Hinnant's civil-from-days algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Explicit surface and foreground style for access panel rows so `--use-theme light` stays
/// legible even on a dark terminal instead of painting `Color::Reset`.
fn access_style(foreground_token: &str) -> Style {
    let bg = theme::color("toolPendingBg")
        .or_else(|| theme::color("userMessageBg"))
        .filter(|color| *color != Color::Reset);
    let fg = theme::color(foreground_token)
        .or_else(|| theme::color("text"))
        .filter(|color| *color != Color::Reset)
        .or(match bg {
            // In indexed system themes where `text` is left to the terminal default, ensure high
            // contrast against the explicit gray surface band.
            Some(Color::Indexed(index)) if index >= 244 => Some(Color::Black),
            Some(Color::Indexed(_)) => Some(Color::White),
            _ => None,
        });
    let mut style = Style::new();
    if let Some(fg) = fg {
        style = style.fg(fg);
    }
    if let Some(bg) = bg {
        style = style.bg(bg);
    }
    style
}

fn access_row(foreground_token: &str, content: impl Into<String>) -> Line<'static> {
    text::line(vec![text::span(
        access_style(foreground_token),
        content.into(),
    )])
}

/// The access panel rows: explicitly themed surface/text rows with human-readable timestamps.
pub(crate) fn render_access_panel(panel: &AccessPanel) -> Vec<Line<'static>> {
    let mut lines = vec![
        access_row("accent", "── Server access and sharing ──"),
        access_row(
            "text",
            format!("Session: {}", sanitize_terminal_text(&panel.session_id)),
        ),
        text::line(Vec::new()),
    ];
    match &panel.identity {
        RemoteAccess::Paired { device_id } => {
            lines.push(access_row("text", "Identity: paired LAN device"));
            lines.push(access_row(
                "text",
                format!("Device ID: {}", sanitize_terminal_text(device_id)),
            ));
        }
        RemoteAccess::Owner => {
            lines.push(access_row("text", "Identity: server owner"));
            lines.push(text::line(Vec::new()));
            lines.push(access_row("accent", "Active sharing grants:"));
            if panel.grants.is_empty() {
                lines.push(access_row("muted", "  (none)"));
            } else {
                for (index, grant) in panel.grants.iter().enumerate() {
                    let marker = if index == panel.selected { "›" } else { " " };
                    let token = if index == panel.selected {
                        "text"
                    } else {
                        "muted"
                    };
                    let expires_at = grant
                        .expires_at_ms
                        .map_or_else(|| "never".to_owned(), format_unix_ms);
                    lines.push(access_row(
                        token,
                        format!(
                            "{marker} {} · grant {} · created {} · expires {expires_at}",
                            grant.permission,
                            sanitize_terminal_text(&grant.grant_id),
                            format_unix_ms(grant.created_at_ms)
                        ),
                    ));
                }
            }
            lines.push(text::line(Vec::new()));
            lines.push(access_row(
                "muted",
                "View grants can read this session. Full grants can send prompts and control it.",
            ));
        }
        RemoteAccess::Grant {
            grant_id,
            session_id,
            permission,
            expires_at_ms,
        } => {
            lines.push(access_row("text", "Identity: guest bearer grant"));
            lines.push(access_row("text", format!("Permission: {permission}")));
            lines.push(access_row(
                "text",
                format!("Grant ID: {}", sanitize_terminal_text(grant_id)),
            ));
            lines.push(access_row(
                "text",
                format!("Session: {}", sanitize_terminal_text(session_id)),
            ));
            lines.push(match expires_at_ms {
                Some(expires_at_ms) => access_row(
                    "text",
                    format!("Expires at: {}", format_unix_ms(*expires_at_ms)),
                ),
                None => access_row("text", "Expires: never"),
            });
            lines.push(access_row(
                "muted",
                "This token applies to this session only.",
            ));
        }
    }
    if let Some(created) = &panel.created_token {
        lines.push(text::line(Vec::new()));
        lines.push(access_row(
            "accent",
            format!(
                "── New {} bearer token · shown once ──",
                created.grant.permission
            ),
        ));
        lines.push(access_row(
            "text",
            sanitize_terminal_text(&created.bearer_token),
        ));
        lines.push(text::line(Vec::new()));
        lines.push(access_row(
            "muted",
            "Copy or record it now; the server cannot retrieve it later.",
        ));
    }
    if let Some(confirmation) = &panel.confirmation {
        lines.push(text::line(Vec::new()));
        match confirmation {
            AccessConfirmation::Revoke(grant_id) => lines.push(access_row(
                "warning",
                format!(
                    "Confirm revocation of grant {}? Press y to revoke or n to cancel.",
                    sanitize_terminal_text(grant_id)
                ),
            )),
            AccessConfirmation::SharePersonalDesktopHistory(permission) => {
                lines.push(access_row(
                    "warning",
                    format!(
                        "This {permission} grant can reveal information from a personal desktop in the session history."
                    ),
                ));
                lines.push(access_row("warning", "Press y to share or n to cancel."));
            }
        }
    }
    // The builder terminated every row with a newline, which opens a last empty row.
    lines.push(text::line(Vec::new()));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_ms_timestamps_format_as_utc_calendar_strings() {
        assert_eq!(format_unix_ms(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_unix_ms(1_700_000_000_000), "2023-11-14 22:13:20 UTC");
        assert_eq!(format_unix_ms(1_700_003_600_000), "2023-11-14 23:13:20 UTC");
        assert_eq!(format_unix_ms(1_709_164_800_000), "2024-02-29 00:00:00 UTC");
    }

    #[test]
    fn access_panel_uses_explicit_theme_colors_and_readable_timestamps() {
        crate::widgets::init_test_theme();
        let panel = AccessPanel {
            identity: RemoteAccess::Owner,
            session_id: "session-1".to_owned(),
            grants: vec![RemoteSessionGrant {
                grant_id: "grant-1".to_owned(),
                session_id: "session-1".to_owned(),
                permission: RemoteGrantPermission::View,
                created_at_ms: 1_700_000_000_000,
                revoked_at_ms: None,
                expires_at_ms: Some(1_700_003_600_000),
            }],
            selected: 0,
            created_token: None,
            confirmation: None,
            status: String::new(),
        };
        let rows = render_access_panel(&panel);
        let text = rows
            .iter()
            .map(crate::line_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("2023-11-14 22:13:20 UTC"), "{text}");
        assert!(text.contains("2023-11-14 23:13:20 UTC"), "{text}");
        assert!(!text.contains("ms since Unix epoch"), "{text}");

        for line in &rows {
            for span in &line.spans {
                assert!(
                    !matches!(span.style.fg, None | Some(Color::Reset)),
                    "span {:?} should use an explicit theme fg instead of Color::Reset",
                    span.content
                );
                assert!(
                    !matches!(span.style.bg, None | Some(Color::Reset)),
                    "span {:?} should use an explicit theme surface bg instead of Color::Reset",
                    span.content
                );
            }
        }
    }
}
