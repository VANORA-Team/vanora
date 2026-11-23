//! The progress summary row and the expandable goal/plan panel.

use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use crate::{
    App, GoalStatus, TodoItem, TodoStatus, keymap, sanitize_single_line, theme, widgets::text,
};

/// The token a goal status is painted in, wherever the goal shows.
fn goal_status_token(status: GoalStatus) -> &'static str {
    match status {
        GoalStatus::Active => "accent",
        GoalStatus::Paused | GoalStatus::Blocked => "warning",
        GoalStatus::Completed => "success",
        GoalStatus::UsageLimited | GoalStatus::BudgetLimited => "error",
    }
}

/// A plan's completion as an eight-cell meter: `▰` for the share done, `▱` for the rest.
pub(crate) fn plan_meter(completed: usize, total: usize) -> String {
    const CELLS: usize = 8;
    if total == 0 {
        return "▱".repeat(CELLS);
    }
    let filled = (completed * CELLS + total / 2) / total;
    format!(
        "{}{}",
        "▰".repeat(filled.min(CELLS)),
        "▱".repeat(CELLS - filled.min(CELLS))
    )
}

/// The one-row summary under the welcome block: the goal and its state, the plan's progress, and
/// the key that opens the details. A session with neither a goal nor a plan gets no row at all.
pub(crate) fn progress_summary(app: &App) -> Option<Line<'static>> {
    let items = app.todo_state.items();
    let goal = app.goal_state.current();
    if goal.is_none() && items.is_empty() {
        return None;
    }
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let separator = || text::span(theme::fg("dim"), "  ·  ");
    let mut spans = vec![text::plain(" ")];
    if let Some(goal) = goal {
        let token = goal_status_token(goal.status);
        spans.push(text::span(theme::fg(token), "◎"));
        spans.push(text::span(
            theme::fg("text").add_modifier(Modifier::BOLD),
            format!(" Goal #{}", goal.id),
        ));
        spans.push(text::span(
            theme::fg(token),
            format!(" {}", goal.status.label()),
        ));
        spans.push(text::span(
            theme::fg("muted"),
            format!("  {}", sanitize_single_line(&goal.title)),
        ));
        let usage = match goal.token_budget {
            Some(budget) => Some(format!(" · {}/{} tokens", goal.tokens_used, budget)),
            None if goal.tokens_used > 0 => Some(format!(" · {} tokens", goal.tokens_used)),
            None => None,
        };
        if let Some(usage) = usage {
            spans.push(text::span(theme::fg("dim"), usage));
        }
    }
    if !items.is_empty() {
        if goal.is_some() {
            spans.push(separator());
        }
        let token = if completed == items.len() {
            "success"
        } else {
            "accent"
        };
        spans.push(text::span(
            theme::fg(token),
            plan_meter(completed, items.len()),
        ));
        spans.push(text::span(
            theme::fg("muted"),
            format!(" Plan {completed}/{}", items.len()),
        ));
    }
    let details_key = app.keymap.current().display_keys(keymap::PROGRESS_TOGGLE);
    spans.push(separator());
    spans.push(text::span(theme::fg("accent"), details_key.to_lowercase()));
    spans.push(text::span(
        theme::fg("dim").add_modifier(Modifier::ITALIC),
        if app.show_progress_details {
            " hide"
        } else {
            " details"
        },
    ));
    Some(text::line(spans))
}

pub(crate) fn progress_panel(app: &App) -> Vec<Line<'static>> {
    let mut lines = goal_lines(app);
    let items = app.todo_state.items();
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    lines.push(text::line(vec![
        text::span(theme::fg("dim"), "•"),
        text::plain(" "),
        text::span(theme::fg("text"), "Plan"),
        text::plain(format!("  {completed}/{} completed", items.len())),
    ]));
    const MAX_VISIBLE_TODO_ITEMS: usize = 6;
    for (index, item) in items.iter().take(MAX_VISIBLE_TODO_ITEMS).enumerate() {
        lines.push(plan_step_line(index == 0, item));
    }
    if items.len() > MAX_VISIBLE_TODO_ITEMS {
        lines.push(text::line(vec![
            text::plain("    "),
            text::span(
                theme::fg("dim"),
                format!(
                    "… {} more plan step(s)",
                    items.len() - MAX_VISIBLE_TODO_ITEMS
                ),
            ),
        ]));
    }
    lines
}

pub(crate) fn goal_lines(app: &App) -> Vec<Line<'static>> {
    let Some(goal) = app.goal_state.current() else {
        return vec![
            text::line(vec![
                text::span(theme::fg("dim"), "•"),
                text::plain(" "),
                text::span(theme::fg("text"), "Goal"),
            ]),
            text::line(vec![
                text::plain("  "),
                text::span(theme::fg("dim"), "└"),
                text::plain(" "),
                text::span(theme::fg("text"), "No goal is currently set."),
            ]),
            text::line(vec![
                text::plain("    "),
                text::span(theme::fg("dim"), "Set one with"),
                text::plain(" "),
                text::plain("/goal <objective>"),
            ]),
        ];
    };

    let status = text::span(
        theme::fg(goal_status_token(goal.status)),
        goal.status.label(),
    );
    let mut lines = vec![
        text::line(vec![
            text::span(theme::fg("dim"), "•"),
            text::plain(" "),
            text::span(theme::fg("text"), "Goal"),
            text::plain("  "),
            status,
        ]),
        text::line(vec![
            text::plain("  "),
            text::span(theme::fg("dim"), "└"),
            text::plain(" "),
            text::span(theme::fg("dim"), "Objective"),
            text::plain(": "),
            text::span(theme::fg("text"), sanitize_single_line(&goal.title)),
        ]),
    ];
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
    lines.push(text::line(vec![
        text::plain("    "),
        text::span(theme::fg("dim"), "Usage"),
        text::plain(": "),
        text::span(theme::fg("text"), usage),
    ]));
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
            lines.push(text::line(vec![
                text::plain("    "),
                text::span(theme::fg("dim"), label),
                text::plain(": "),
                text::span(theme::fg("text"), sanitize_single_line(value)),
            ]));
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
    lines.push(text::line(vec![
        text::plain("    "),
        text::span(theme::fg("dim"), "Commands:"),
        text::plain(" "),
        text::plain(commands),
    ]));
    lines
}

pub(crate) fn plan_step_line(first: bool, item: &TodoItem) -> Line<'static> {
    let prefix = if first {
        text::span(theme::fg("dim"), "  └ ")
    } else {
        text::plain("    ")
    };
    let (marker, marker_token, text_token) = match item.status {
        TodoStatus::Completed => ("✓", "success", "dim"),
        TodoStatus::InProgress => ("□", "accent", "text"),
        TodoStatus::Pending => ("□", "dim", "dim"),
        TodoStatus::Blocked => ("!", "error", "text"),
    };
    let mut spans: Vec<Span<'static>> = vec![
        prefix,
        text::span(theme::fg(marker_token), marker),
        text::plain(" "),
        text::span(theme::fg(text_token), sanitize_single_line(&item.title)),
    ];
    if let Some(details) = item
        .details
        .as_deref()
        .filter(|details| !details.is_empty())
    {
        spans.push(text::plain(" · "));
        spans.push(text::span(theme::fg("dim"), sanitize_single_line(details)));
    }
    text::line(spans)
}
