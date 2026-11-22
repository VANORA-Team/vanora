//! The progress summary row and the expandable goal/plan panel.

use ratatui::text::{Line, Span};

use crate::{
    App, GoalStatus, TodoItem, TodoStatus, keymap, sanitize_single_line, theme, widgets::text,
};

pub(crate) fn progress_summary(app: &App) -> Line<'static> {
    let completed = app
        .todo_state
        .items()
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let goal = app.goal_state.current().map_or_else(
        || "Goal: none".to_owned(),
        |goal| {
            let usage = match goal.token_budget {
                Some(budget) => format!(" · {}/{} tokens", goal.tokens_used, budget),
                None if goal.tokens_used > 0 => format!(" · {} tokens", goal.tokens_used),
                None => String::new(),
            };
            format!(
                "Goal #{} [{}]{usage}: {}",
                goal.id,
                goal.status.label(),
                sanitize_single_line(&goal.title)
            )
        },
    );
    let details_key = app.keymap.current().display_keys(keymap::PROGRESS_TOGGLE);
    let details = if app.show_progress_details {
        format!("{details_key} hide")
    } else {
        format!("{details_key} details")
    };
    text::line(vec![text::span(
        theme::fg("muted"),
        format!(
            " {goal} · Plan {completed}/{} · {details} ",
            app.todo_state.items().len()
        ),
    )])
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

    let status = match goal.status {
        GoalStatus::Active => text::span(theme::fg("accent"), goal.status.label()),
        GoalStatus::Paused | GoalStatus::Blocked => {
            text::span(theme::fg("warning"), goal.status.label())
        }
        GoalStatus::Completed => text::span(theme::fg("success"), goal.status.label()),
        GoalStatus::UsageLimited | GoalStatus::BudgetLimited => {
            text::span(theme::fg("error"), goal.status.label())
        }
    };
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
        TodoStatus::Completed => ("✔", "success", "dim"),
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
