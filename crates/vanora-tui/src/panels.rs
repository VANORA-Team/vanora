//! Goal, todos, usage and access panel rows.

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

/// Every window of a plan quota, `5h 77% left, resets in 2h 14m`, after the plan's name, with
/// the resets counted from `now` in Unix seconds.
pub(crate) fn plan_quota_spans(quota: &vanora_core::PlanQuota, now: i64) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if let Some(plan) = quota.plan.as_deref() {
        spans.push(text::span(theme::fg("text"), sanitize_single_line(plan)));
    }
    for window in &quota.windows {
        if !spans.is_empty() {
            spans.push(text::span(theme::fg("dim"), " · "));
        }
        let left = window.remaining_percent();
        let token = if left <= 10.0 {
            "error"
        } else if left <= 30.0 {
            "warning"
        } else {
            "success"
        };
        spans.push(text::span(
            theme::fg("muted"),
            format!("{} ", window.label()),
        ));
        spans.push(text::span(theme::fg(token), format!("{left:.0}% left")));
        if let Some(resets_at) = window.resets_at {
            spans.push(text::span(
                theme::fg("muted"),
                format!(
                    ", resets in {}",
                    format_reset_in(resets_at.saturating_sub(now))
                ),
            ));
        }
    }
    spans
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

/// The `/usage` page: what the status band sums up, in full. The first group reads the spend, the
/// cache, the model's writing speed and the context; the second lists the session's tokens by kind.
pub(crate) fn render_usage_panel(app: &App) -> Vec<Line<'static>> {
    const LABEL_WIDTH: usize = 13;
    let row = |first: bool, label: &str, value: Vec<Span<'static>>| {
        let mut spans = vec![
            if first {
                text::span(theme::fg("dim"), "  └ ")
            } else {
                text::plain("    ")
            },
            text::span(theme::fg("dim"), format!("{label:<LABEL_WIDTH$}")),
        ];
        spans.extend(value);
        text::line(spans)
    };
    let heading = |title: &str| {
        text::line(vec![
            text::span(theme::fg("dim"), "•"),
            text::plain(" "),
            text::span(
                theme::fg("text").add_modifier(Modifier::BOLD),
                title.to_owned(),
            ),
        ])
    };
    let value = |token: &str, text: String| text::span(theme::fg(token), text);
    let usage = app.session_usage.unwrap_or_default();

    let mut lines = vec![heading("Usage")];
    let model = app
        .current_model_value
        .as_deref()
        .map_or_else(|| sanitize_single_line(&app.model_label), model_value_label);
    lines.push(row(true, "Model", vec![value("text", model)]));
    let now = i64::try_from(unix_now_ms() / 1_000).unwrap_or(i64::MAX);
    lines.push(row(
        false,
        "Plan",
        match &app.plan_quota {
            Some(quota) => plan_quota_spans(quota, now),
            None => vec![value(
                "muted",
                "no quota reported by this provider; the band shows the spend".to_owned(),
            )],
        },
    ));
    let mut spend = vec![value("warning", format!("${:.3}", usage.cost))];
    if app.subscription_credential {
        spend.push(value("muted", " · subscription credential".to_owned()));
    }
    lines.push(row(false, "Spend", spend));
    lines.push(row(
        false,
        "Cache",
        match app.last_cache_hit_rate.filter(|rate| rate.is_finite()) {
            Some(rate) => vec![
                value("text", format!("{rate:.0}%")),
                value(
                    "muted",
                    " of the last request's prompt came from the cache".to_owned(),
                ),
            ],
            None => vec![value("muted", "no cached request yet".to_owned())],
        },
    ));
    let speed = &app.token_speed;
    lines.push(row(
        false,
        "Speed",
        match (speed.last, speed.average()) {
            (Some(last), Some(average)) => vec![
                value("text", format_token_speed(last)),
                value("muted", " on the last response · ".to_owned()),
                value("text", format_token_speed(average)),
                value(
                    "muted",
                    format!(
                        " over {} response{}, timed from the first token",
                        speed.responses,
                        if speed.responses == 1 { "" } else { "s" }
                    ),
                ),
            ],
            _ => vec![value("muted", "no response timed yet".to_owned())],
        },
    ));
    let context = match (app.context_percent, app.context_window) {
        (Some(percent), Some(window)) => {
            format!("{percent:.0}% of {} tokens", format_session_integer(window))
        }
        (Some(percent), None) => format!("{percent:.0}%"),
        (None, Some(window)) => format!("{} token window", format_session_integer(window)),
        (None, None) => "not reported yet".to_owned(),
    };
    lines.push(row(
        false,
        "Context",
        vec![
            value("text", context),
            value(
                "muted",
                format!(
                    " · automatic compaction {}",
                    if app.auto_compaction_enabled {
                        "on"
                    } else {
                        "off"
                    }
                ),
            ),
        ],
    ));

    lines.push(text::line(Vec::new()));
    lines.push(heading("Tokens this session"));
    let total = usage.input + usage.output + usage.cache_read + usage.cache_write;
    for (index, (label, count)) in [
        ("Input", usage.input),
        ("Output", usage.output),
        ("Cache read", usage.cache_read),
        ("Cache write", usage.cache_write),
        ("Total", total),
    ]
    .into_iter()
    .enumerate()
    {
        lines.push(row(
            index == 0,
            label,
            vec![value("text", format_session_integer(count))],
        ));
    }
    lines
}

/// The access panel rows: a plain-text body, one line per row the builder's newlines split into.
pub(crate) fn render_access_panel(panel: &AccessPanel) -> Vec<Line<'static>> {
    let mut lines = vec![
        plain_row("── Server access and sharing ──"),
        plain_row(format!(
            "Session: {}",
            sanitize_terminal_text(&panel.session_id)
        )),
        text::line(Vec::new()),
    ];
    match &panel.identity {
        RemoteAccess::Paired { device_id } => {
            lines.push(plain_row("Identity: paired LAN device"));
            lines.push(plain_row(format!(
                "Device ID: {}",
                sanitize_terminal_text(device_id)
            )));
        }
        RemoteAccess::Owner => {
            lines.push(plain_row("Identity: server owner"));
            lines.push(text::line(Vec::new()));
            lines.push(plain_row("Active sharing grants:"));
            if panel.grants.is_empty() {
                lines.push(plain_row("  (none)"));
            } else {
                for (index, grant) in panel.grants.iter().enumerate() {
                    let marker = if index == panel.selected { "›" } else { " " };
                    let expires_at = grant.expires_at_ms.map_or_else(
                        || "never".to_owned(),
                        |expires| format!("{expires} ms since Unix epoch"),
                    );
                    lines.push(plain_row(format!(
                        "{marker} {} · grant {} · created {} ms · expires {expires_at}",
                        grant.permission,
                        sanitize_terminal_text(&grant.grant_id),
                        grant.created_at_ms
                    )));
                }
            }
            lines.push(text::line(Vec::new()));
            lines.push(plain_row(
                "View grants can read this session. Full grants can send prompts and control it.",
            ));
        }
        RemoteAccess::Grant {
            grant_id,
            session_id,
            permission,
            expires_at_ms,
        } => {
            lines.push(plain_row("Identity: guest bearer grant"));
            lines.push(plain_row(format!("Permission: {permission}")));
            lines.push(plain_row(format!(
                "Grant ID: {}",
                sanitize_terminal_text(grant_id)
            )));
            lines.push(plain_row(format!(
                "Session: {}",
                sanitize_terminal_text(session_id)
            )));
            lines.push(match expires_at_ms {
                Some(expires_at_ms) => {
                    plain_row(format!("Expires at: {expires_at_ms} ms since Unix epoch"))
                }
                None => plain_row("Expires: never"),
            });
            lines.push(plain_row("This token applies to this session only."));
        }
    }
    if let Some(created) = &panel.created_token {
        lines.push(text::line(Vec::new()));
        lines.push(plain_row(format!(
            "── New {} bearer token · shown once ──",
            created.grant.permission
        )));
        lines.push(plain_row(sanitize_terminal_text(&created.bearer_token)));
        lines.push(text::line(Vec::new()));
        lines.push(plain_row(
            "Copy or record it now; the server cannot retrieve it later.",
        ));
    }
    if let Some(confirmation) = &panel.confirmation {
        lines.push(text::line(Vec::new()));
        match confirmation {
            AccessConfirmation::Revoke(grant_id) => lines.push(plain_row(format!(
                "Confirm revocation of grant {}? Press y to revoke or n to cancel.",
                sanitize_terminal_text(grant_id)
            ))),
            AccessConfirmation::SharePersonalDesktopHistory(permission) => {
                lines.push(plain_row(format!(
                    "This {permission} grant can reveal information from a personal desktop in the session history."
                )));
                lines.push(plain_row("Press y to share or n to cancel."));
            }
        }
    }
    // The builder terminated every row with a newline, which opens a last empty row.
    lines.push(text::line(Vec::new()));
    lines
}
