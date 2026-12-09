//! The agent's plan: the one way a TODO step is marked wherever it shows, and the plan pinned
//! between the transcript and the working row, so the steps stay on screen while the agent works
//! through them instead of scrolling away with the history.

use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use crate::tui::{
    App, TodoItem, TodoStatus, display_width, keymap, sanitize_single_line, theme,
    widgets::{progress::plan_meter, text},
};

/// The most step rows the pinned plan shows; a longer plan shows a window around its current step.
const MAX_STEP_ROWS: usize = 5;

/// The columns in front of a pinned step, so its marker sits under the plan's title.
const STEP_INDENT: &str = "   ";

/// How a step's status is marked: its glyph, the glyph's color, and the color of the step's text.
pub(crate) fn step_marker(status: TodoStatus) -> (&'static str, &'static str, &'static str) {
    match status {
        TodoStatus::Completed => ("✓", "success", "dim"),
        TodoStatus::InProgress => ("▸", "accent", "text"),
        TodoStatus::Pending => ("○", "dim", "muted"),
        TodoStatus::Blocked => ("!", "error", "text"),
    }
}

/// What a step reads as: what the agent is doing while the step runs, its title otherwise.
pub(crate) fn step_label(item: &TodoItem) -> String {
    let label = match (item.status, item.active_form.as_deref()) {
        (TodoStatus::InProgress, Some(active)) if !active.trim().is_empty() => active,
        _ => item.title.as_str(),
    };
    sanitize_single_line(label)
}

/// One step: its marker, its label, bold when `emphasis`, and its details when `details`.
pub(crate) fn step_spans(item: &TodoItem, emphasis: bool, details: bool) -> Vec<Span<'static>> {
    let (marker, marker_token, text_token) = step_marker(item.status);
    let mut label_style = theme::fg(text_token);
    if emphasis {
        label_style = label_style.add_modifier(Modifier::BOLD);
    }
    let mut spans = vec![
        text::span(theme::fg(marker_token), marker),
        text::plain(" "),
        text::span(label_style, step_label(item)),
    ];
    if details
        && let Some(details) = item
            .details
            .as_deref()
            .filter(|details| !details.trim().is_empty())
    {
        spans.push(text::span(
            theme::fg("dim"),
            format!(" · {}", sanitize_single_line(details)),
        ));
    }
    spans
}

/// The step the plan is on: the first in progress, else the first not done yet, else the last.
pub(crate) fn current_step(items: &[TodoItem]) -> usize {
    items
        .iter()
        .position(|item| item.status == TodoStatus::InProgress)
        .or_else(|| {
            items
                .iter()
                .position(|item| item.status != TodoStatus::Completed)
        })
        .unwrap_or(items.len().saturating_sub(1))
}

/// The first of the `window` steps the pinned plan shows out of `total`: one step of context
/// before the current one, and never past the end.
fn window_start(current: usize, window: usize, total: usize) -> usize {
    current.saturating_sub(1).min(total.saturating_sub(window))
}

/// The rows of the pinned plan, `width` columns wide and at most `max_rows` tall; none while the
/// session has no plan.
///
/// A rule opens it with the plan's progress, so the steps read apart from the transcript above
/// them, and names the key that folds it. Expanded, the steps follow, a window of them around the
/// current step when the plan is longer than the room; folded (by the key, a finished plan, or a
/// terminal with no room for more), the rule alone names the current step.
pub(crate) fn plan_dock(app: &App, width: usize, max_rows: usize) -> Vec<Line<'static>> {
    let items = app.todo_state.items();
    if items.is_empty() || max_rows == 0 || width == 0 {
        return Vec::new();
    }
    let total = items.len();
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let finished = completed == total;
    let folded = app.plan_collapsed || finished || max_rows < 3;
    let current = current_step(items);

    let rule = theme::fg("border");
    let mut header = vec![text::span(rule, "── ")];
    if finished {
        header.push(text::span(theme::fg("success"), "✓ Plan complete"));
        header.push(text::span(
            theme::fg("muted"),
            format!(" {completed}/{total}"),
        ));
    } else {
        header.push(text::span(
            theme::fg("text").add_modifier(Modifier::BOLD),
            "Plan ",
        ));
        header.push(text::span(
            theme::fg("accent"),
            plan_meter(completed, total),
        ));
        header.push(text::span(
            theme::fg("muted"),
            format!(" {completed}/{total}"),
        ));
        if folded {
            header.push(text::span(theme::fg("dim"), " · "));
            header.extend(step_spans(&items[current], false, false));
        }
    }
    header.push(text::plain(" "));
    let key = app
        .keymap
        .current()
        .display_keys(keymap::PROGRESS_TOGGLE)
        .to_lowercase();
    let hint = if finished {
        String::new()
    } else if folded {
        format!(" {key} expand ")
    } else {
        format!(" {key} collapse ")
    };
    // The rule runs to the right edge with the key at its end; a row too narrow for both keeps
    // the plan and drops the key, and the painter clips what is still too wide.
    let used = text::line_width(&text::line(header.clone()));
    let (hint, fill) = match width.checked_sub(used + display_width(&hint) + 1) {
        Some(fill) if !hint.is_empty() => (hint, fill),
        _ => (String::new(), width.saturating_sub(used)),
    };
    header.push(text::span(rule, "─".repeat(fill)));
    if !hint.is_empty() {
        header.push(text::span(theme::fg("dim"), hint));
        header.push(text::span(rule, "─"));
    }
    let mut rows = vec![text::line(header)];
    if folded {
        return rows;
    }

    let room = (max_rows - 1).min(MAX_STEP_ROWS);
    // A plan longer than the room gives its last row to a count of the steps left out.
    let window = if total <= room {
        total
    } else {
        room.saturating_sub(1).max(1)
    };
    let start = window_start(current, window, total);
    let end = start + window;
    for (index, item) in items.iter().enumerate().take(end).skip(start) {
        let current = index == current;
        let details = current || item.status == TodoStatus::Blocked;
        let mut spans = vec![text::plain(STEP_INDENT)];
        spans.extend(step_spans(item, current, details));
        rows.push(text::line(spans));
    }
    let earlier = start;
    let later = total - end;
    if earlier + later > 0 {
        let mut hidden = Vec::new();
        if earlier > 0 {
            hidden.push(format!("{earlier} earlier"));
        }
        if later > 0 {
            hidden.push(format!("{later} more"));
        }
        rows.push(text::line(vec![
            text::plain(STEP_INDENT),
            text::span(theme::fg("dim"), format!("⋯ {}", hidden.join(" · "))),
        ]));
    }
    rows
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tui::widgets::{equivalence::test_app, init_test_theme};

    fn app_with_plan(steps: &[(&str, &str)]) -> App {
        let mut app = test_app();
        let todos = steps
            .iter()
            .map(|(title, status)| {
                json!({
                    "title": title,
                    "activeForm": format!("Doing {title}"),
                    "status": status,
                })
            })
            .collect::<Vec<_>>();
        app.todo_state
            .execute(&json!({ "todos": todos }))
            .expect("the plan steps");
        app
    }

    fn plan_rows(app: &App, width: usize, max_rows: usize) -> Vec<String> {
        plan_dock(app, width, max_rows)
            .iter()
            .map(crate::tui::line_text)
            .collect()
    }

    #[test]
    fn no_plan_pins_nothing() {
        init_test_theme();
        assert!(plan_dock(&test_app(), 80, 6).is_empty());
    }

    #[test]
    fn the_pinned_plan_opens_on_a_rule_and_lists_its_steps() {
        init_test_theme();
        let app = app_with_plan(&[
            ("read the loader", "completed"),
            ("wire the setting", "in_progress"),
            ("update the tests", "pending"),
        ]);
        let rows = plan_rows(&app, 60, 6);
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows[0].starts_with("── Plan ▰▰▰▱▱▱▱▱ 1/3 "), "{rows:?}");
        assert!(
            rows[0].ends_with(" alt+o collapse ─"),
            "the rule names the key that folds it: {rows:?}"
        );
        assert_eq!(display_width(&rows[0]), 60, "the rule spans the width");
        assert_eq!(rows[1], "   ✓ read the loader");
        assert_eq!(
            rows[2], "   ▸ Doing wire the setting",
            "the running step reads as what the agent is doing"
        );
        assert_eq!(rows[3], "   ○ update the tests");
    }

    #[test]
    fn a_long_plan_shows_a_window_around_the_current_step() {
        init_test_theme();
        let mut steps = Vec::new();
        for index in 0..10 {
            let status = match index {
                0..=5 => "completed",
                6 => "in_progress",
                _ => "pending",
            };
            steps.push((format!("step {index}"), status));
        }
        let steps = steps
            .iter()
            .map(|(title, status)| (title.as_str(), *status))
            .collect::<Vec<_>>();
        let app = app_with_plan(&steps);
        let rows = plan_rows(&app, 60, 6);
        assert_eq!(
            rows.len(),
            6,
            "the rule, four steps and the count: {rows:?}"
        );
        assert_eq!(
            rows[1], "   ✓ step 5",
            "one step of context before the current one"
        );
        assert_eq!(rows[2], "   ▸ Doing step 6");
        assert_eq!(rows[5], "   ⋯ 5 earlier · 1 more");
    }

    #[test]
    fn a_folded_or_finished_plan_takes_one_row() {
        init_test_theme();
        let mut app = app_with_plan(&[("read", "completed"), ("wire", "in_progress")]);
        app.plan_collapsed = true;
        let rows = plan_rows(&app, 70, 6);
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].contains("1/2 · ▸ Doing wire"),
            "the folded rule names the current step: {rows:?}"
        );
        assert!(rows[0].contains("alt+o expand"), "{rows:?}");

        app.plan_collapsed = false;
        assert_eq!(
            plan_dock(&app, 70, 2).len(),
            1,
            "a terminal without room for steps folds the plan"
        );

        let finished = app_with_plan(&[("read", "completed"), ("wire", "completed")]);
        let rows = plan_rows(&finished, 40, 6);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with("── ✓ Plan complete 2/2 "), "{rows:?}");
    }

    #[test]
    fn every_status_has_its_own_marker() {
        let markers = [
            TodoStatus::Completed,
            TodoStatus::InProgress,
            TodoStatus::Pending,
            TodoStatus::Blocked,
        ]
        .map(|status| step_marker(status).0);
        assert_eq!(markers, ["✓", "▸", "○", "!"]);
    }
}
