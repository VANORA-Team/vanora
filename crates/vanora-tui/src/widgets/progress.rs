//! The progress summary row under the welcome block, the pinned goal rule, the goal summary, and
//! the `/todos` step rows.

use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use crate::{
    App, Goal, GoalStatus, TodoItem, TodoStatus, display_width, sanitize_single_line, theme,
    widgets::text,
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

/// The goal's identity and lifecycle state.
fn goal_identity_spans(goal: &Goal) -> Vec<Span<'static>> {
    let token = goal_status_token(goal.status);
    vec![
        text::span(theme::fg(token), "◎"),
        text::span(
            theme::fg("text").add_modifier(Modifier::BOLD),
            format!(" Goal #{}", goal.id),
        ),
        text::span(theme::fg(token), format!(" {}", goal.status.label())),
    ]
}

/// The objective, as wide rows read it after the state.
fn goal_title_span(goal: &Goal) -> Span<'static> {
    text::span(
        theme::fg("muted"),
        format!("  {}", sanitize_single_line(&goal.title)),
    )
}

/// The usage accounted to the goal, when it tracked any.
fn goal_usage_span(goal: &Goal) -> Option<Span<'static>> {
    let usage = match goal.token_budget {
        Some(budget) => Some(format!(" · {}/{} tokens", goal.tokens_used, budget)),
        None if goal.tokens_used > 0 => Some(format!(" · {} tokens", goal.tokens_used)),
        None => None,
    };
    usage.map(|usage| text::span(theme::fg("dim"), usage))
}

/// The objective and the usage accounted to the goal, both as one phrase.
fn goal_context_spans(goal: &Goal) -> Vec<Span<'static>> {
    let mut spans = vec![goal_title_span(goal)];
    spans.extend(goal_usage_span(goal));
    spans
}

/// What a goal reads as, wherever it shows: its identity, its lifecycle state, its objective and
/// the usage accounted to it.
fn goal_spans(goal: &Goal) -> Vec<Span<'static>> {
    let mut spans = goal_identity_spans(goal);
    spans.extend(goal_context_spans(goal));
    spans
}

/// The goal's rule pinned between the transcript and the plan.
///
/// The welcome block's progress summary scrolls away with the history, so a goal that keeps the
/// runtime working across turns would otherwise leave its lifecycle state off screen. The rule
/// names the goal the way the summary does and ends with the command that opens the rest of the
/// contract. The state comes first: a narrow rule drops the command, then the usage, then the
/// objective, so what the goal is doing stays on screen after everything that only describes it.
pub(crate) fn goal_dock(app: &App, width: usize) -> Option<Line<'static>> {
    let goal = app.goal_state.current()?;
    if width == 0 {
        return None;
    }
    let width_of = |spans: &[Span<'static>]| text::line_width(&text::line(spans.to_vec()));
    let rule = theme::fg("border");
    let mut identity = vec![text::span(rule, "── ")];
    identity.extend(goal_identity_spans(goal));
    let mut with_title = identity.clone();
    with_title.push(goal_title_span(goal));
    let mut with_usage = with_title.clone();
    with_usage.extend(goal_usage_span(goal));
    let mut spans = if width_of(&with_usage) <= width {
        with_usage
    } else if width_of(&with_title) <= width {
        with_title
    } else {
        identity
    };
    spans.push(text::plain(" "));
    // The command that opens the goal's details is the key at the end of the rule, as the plan's
    // rule names the key that folds it.
    let used = width_of(&spans);
    let hint = " /goal ";
    let hint_width = display_width(hint);
    let (fill, hint) = match width.checked_sub(used + hint_width + 1) {
        Some(fill) => (fill, hint),
        None => (width.saturating_sub(used), ""),
    };
    spans.push(text::span(rule, "─".repeat(fill)));
    if !hint.is_empty() {
        spans.push(text::span(theme::fg("dim"), hint));
        spans.push(text::span(rule, "─"));
    }
    Some(text::line(spans))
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
        spans.extend(goal_spans(goal));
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
    // The plan's steps are pinned above the status band; the goal's details open with /goal.
    if goal.is_some() {
        spans.push(separator());
        spans.push(text::span(theme::fg("accent"), "/goal"));
        spans.push(text::span(
            theme::fg("dim").add_modifier(Modifier::ITALIC),
            " details",
        ));
    }
    Some(text::line(spans))
}

pub(crate) fn goal_summary(app: &App) -> String {
    let Some(goal) = app.goal_state.current() else {
        return "No goal is currently set. Start one with /goal <objective>.".to_owned();
    };
    let mut lines = vec![
        "Goal".to_owned(),
        format!("Status: {}", goal.status.label()),
        format!("Objective: {}", goal.title),
        format!("Time used: {}s", goal.time_used_seconds),
        format!("Tokens used: {}", goal.tokens_used),
    ];
    if let Some(budget) = goal.token_budget {
        lines.push(format!("Token budget: {budget}"));
    }
    if let Some(limit) = goal.automatic_turn_limit {
        lines.push(format!("Automatic turns: {}/{limit}", goal.automatic_turns));
    }
    for (label, value) in [
        ("Description", &goal.description),
        ("Progress", &goal.progress),
        ("Success", &goal.success_criteria),
        ("Verification", &goal.verification),
        ("Constraints", &goal.constraints),
        ("Evidence", &goal.completion_evidence),
        ("Summary", &goal.summary),
    ] {
        if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
            lines.push(format!("{label}: {value}"));
        }
    }
    let commands = match goal.status {
        GoalStatus::Active => "/goal edit, /goal pause, /goal resume, /goal clear",
        GoalStatus::Paused | GoalStatus::Blocked | GoalStatus::UsageLimited => {
            "/goal edit, /goal resume, /goal clear"
        }
        GoalStatus::BudgetLimited | GoalStatus::Completed => "/goal edit, /goal clear",
    };
    lines.push(format!("Commands: {commands}"));
    lines.join("\n")
}

/// One step of the `/todos` list, marked the way the pinned plan and the TODO cards mark it.
pub(crate) fn plan_step_line(first: bool, item: &TodoItem) -> Line<'static> {
    let prefix = if first {
        text::span(theme::fg("dim"), "  └ ")
    } else {
        text::plain("    ")
    };
    let mut spans: Vec<Span<'static>> = vec![prefix];
    spans.extend(super::plan::step_spans(item, false, true));
    text::line(spans)
}
