//! The agents sidebar.
//!
//! The sidebar lists every run the agent started, newest first: a run with several agents opens
//! into a row per agent, and each agent still working shows what it does now under its name. The
//! workflow cells follow, each with the runs its script started, and then the team sessions. The
//! page an entry opens is in [`super::agent_page`].

use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::{
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
};
use vanora_core::{
    BackgroundSubagentSnapshot, BackgroundSubagentStatus, SubagentStepSnapshot, SubagentStepStatus,
    WorkflowCellSnapshot,
};

use crate::{
    AgentKey, App, display_width, run_status_label, sanitize_single_line, theme,
    widgets::{status_line::format_elapsed, text},
};

/// Where the last frame painted the sidebar, and which entry each of its rows shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SidebarHits {
    /// The panel, borders included.
    pub(crate) area: Option<Rect>,
    /// The screen row of every painted entry row, with its entry.
    pub(crate) rows: Vec<(u16, AgentKey)>,
    /// The first body row on screen, which the next frame starts from.
    pub(crate) scroll: usize,
}

impl SidebarHits {
    /// The entry painted at the screen cell, if the cell is on one of the sidebar's rows.
    pub(crate) fn entry_at(&self, column: u16, row: u16) -> Option<&AgentKey> {
        let area = self.area?;
        if column < area.x || column >= area.x + area.width {
            return None;
        }
        self.rows
            .iter()
            .find(|(painted, _)| *painted == row)
            .map(|(_, key)| key)
    }

    /// Whether the screen cell is inside the panel.
    pub(crate) fn contains(&self, column: u16, row: u16) -> bool {
        self.area.is_some_and(|area| {
            column >= area.x
                && column < area.x + area.width
                && row >= area.y
                && row < area.y + area.height
        })
    }
}

/// One sidebar row: its line, and the entry it belongs to, which headers and notes lack.
pub(crate) struct SidebarRow {
    pub(crate) line: Line<'static>,
    pub(crate) key: Option<AgentKey>,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// How long something has run: until it ended, or until now.
pub(crate) fn elapsed(
    started_at_ms: Option<u64>,
    ended_at_ms: Option<u64>,
    now_ms: u64,
) -> Option<String> {
    let started = started_at_ms?;
    let ended = ended_at_ms.unwrap_or(now_ms);
    Some(format_elapsed(ended.saturating_sub(started) / 1_000))
}

/// A run's glyph and the color that tells its state at a glance.
pub(crate) fn run_glyph(status: BackgroundSubagentStatus) -> (&'static str, &'static str) {
    match status {
        BackgroundSubagentStatus::Running => ("●", "accent"),
        BackgroundSubagentStatus::Cancelling => ("◐", "warning"),
        BackgroundSubagentStatus::Completed => ("✓", "success"),
        BackgroundSubagentStatus::Failed => ("✗", "error"),
        BackgroundSubagentStatus::Cancelled => ("■", "muted"),
        BackgroundSubagentStatus::Interrupted => ("⏸", "warning"),
    }
}

pub(crate) fn step_glyph(status: SubagentStepStatus) -> (&'static str, &'static str) {
    match status {
        SubagentStepStatus::Pending => ("◌", "dim"),
        SubagentStepStatus::Running => ("●", "accent"),
        SubagentStepStatus::Completed => ("✓", "success"),
        SubagentStepStatus::Failed => ("✗", "error"),
        SubagentStepStatus::Skipped => ("–", "dim"),
        SubagentStepStatus::Cancelled => ("■", "muted"),
        SubagentStepStatus::Interrupted => ("⏸", "warning"),
    }
}

/// What the reader calls a run's state: an agent still running is working on it.
pub(crate) fn run_state(status: BackgroundSubagentStatus) -> &'static str {
    match status {
        BackgroundSubagentStatus::Running => "working",
        BackgroundSubagentStatus::Cancelling => "stopping",
        BackgroundSubagentStatus::Completed => "completed",
        BackgroundSubagentStatus::Failed => "failed",
        BackgroundSubagentStatus::Cancelled => "stopped",
        BackgroundSubagentStatus::Interrupted => "interrupted",
    }
}

pub(crate) fn step_state(status: SubagentStepStatus) -> &'static str {
    match status {
        SubagentStepStatus::Pending => "waiting",
        SubagentStepStatus::Running => "working",
        SubagentStepStatus::Completed => "completed",
        SubagentStepStatus::Failed => "failed",
        SubagentStepStatus::Skipped => "skipped",
        SubagentStepStatus::Cancelled => "stopped",
        SubagentStepStatus::Interrupted => "interrupted",
    }
}

/// `text` cut to `width` columns with an ellipsis.
pub(crate) fn clip(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    let (kept, _) = crate::truncate_fragment_to_width(text, width.saturating_sub(1));
    format!("{kept}…")
}

/// A row with `left` and `right` at the two ends of `width` columns; `left` gives way.
fn spread(
    marker: Span<'static>,
    left: Vec<Span<'static>>,
    right: Option<Span<'static>>,
    width: usize,
    selected: bool,
) -> Line<'static> {
    let right_width = right
        .as_ref()
        .map_or(0, |span| display_width(&span.content) + 1);
    let room = width.saturating_sub(display_width(&marker.content) + right_width);
    let mut spans = vec![marker];
    let mut used = 0;
    for span in left {
        let span_width = display_width(&span.content);
        if used + span_width <= room {
            used += span_width;
            spans.push(span);
        } else {
            let rest = room.saturating_sub(used);
            if rest > 0 {
                spans.push(Span::styled(clip(&span.content, rest), span.style));
                used += display_width(&clip(&span.content, rest));
            }
            break;
        }
    }
    if let Some(right) = right {
        spans.push(text::plain(" ".repeat(room.saturating_sub(used) + 1)));
        spans.push(right);
    }
    let mut line = text::line(spans);
    if selected {
        let filled = text::line_width(&line);
        if filled < width {
            line.spans.push(text::plain(" ".repeat(width - filled)));
        }
        for span in &mut line.spans {
            span.style = span
                .style
                .patch(theme::selection_style())
                .add_modifier(Modifier::BOLD);
        }
    }
    line
}

/// The sidebar's body rows for `width` columns.
pub(crate) fn sidebar_rows(app: &App, width: usize, now_ms: u64) -> Vec<SidebarRow> {
    let selected = app.sidebar_focused.then(|| app.selected_agent()).flatten();
    let mut rows = Vec::new();
    let runs = crate::ordered_runs(&app.subagent_runs);
    if runs.is_empty() && app.workflow_cells.is_empty() && app.team_sessions.is_empty() {
        rows.push(note_row("No agents yet", "muted"));
        rows.push(note_row("The agent delegates with the agent tool;", "dim"));
        rows.push(note_row("its runs show up here.", "dim"));
        return rows;
    }
    // A run a listed workflow started is listed under the workflow instead.
    for run in runs
        .iter()
        .copied()
        .filter(|run| crate::run_cell(app, run).is_none())
    {
        push_run_rows(&mut rows, app, run, selected.as_ref(), width, now_ms, "");
    }
    if !app.workflow_cells.is_empty() {
        rows.push(SidebarRow {
            line: text::line(Vec::new()),
            key: None,
        });
        rows.push(header_row("Workflows"));
        for cell in &app.workflow_cells {
            let key = AgentKey::Workflow(cell.id.clone());
            let (glyph, color) = if cell.running {
                ("◆", "accent")
            } else {
                ("◇", "success")
            };
            let mut left = vec![text::span(theme::fg("text"), cell.id.clone())];
            if let Some(phase) = last_phase(cell) {
                left.push(text::span(theme::fg("muted"), format!(" · {phase}")));
            }
            rows.push(SidebarRow {
                line: spread(
                    text::span(theme::fg(color), format!(" {glyph} ")),
                    left,
                    Some(text::span(
                        theme::fg("dim"),
                        format_elapsed(cell.elapsed_ms / 1_000),
                    )),
                    width,
                    selected.as_ref() == Some(&key),
                ),
                key: Some(key),
            });
            for run in crate::cell_runs(app, &cell.id) {
                push_run_rows(&mut rows, app, run, selected.as_ref(), width, now_ms, "  ");
            }
        }
    }
    if !app.team_sessions.is_empty() {
        rows.push(SidebarRow {
            line: text::line(Vec::new()),
            key: None,
        });
        rows.push(header_row("Team"));
        for session in &app.team_sessions {
            let key = AgentKey::Team(session.id.clone());
            rows.push(SidebarRow {
                line: spread(
                    text::span(theme::fg("muted"), " ◇ "),
                    vec![text::span(
                        theme::fg("text"),
                        sanitize_single_line(&crate::team_session_label(session)),
                    )],
                    None,
                    width,
                    selected.as_ref() == Some(&key),
                ),
                key: Some(key.clone()),
            });
            // What a member works on is the shared task it took.
            let owns = |owner: &str| owner == session.id || Some(owner) == session.name.as_deref();
            if let Some(task) = app.team_tasks.iter().find(|task| {
                task.status == "in_progress" && task.owner.as_deref().is_some_and(owns)
            }) {
                let room = width.saturating_sub(5);
                rows.push(SidebarRow {
                    line: text::line(vec![
                        text::span(theme::fg("dim"), "   ↳ "),
                        text::span(
                            theme::fg("dim").add_modifier(Modifier::ITALIC),
                            clip(&sanitize_single_line(&task.title), room),
                        ),
                    ]),
                    key: Some(key),
                });
            }
        }
    }
    rows
}

fn note_row(note: &str, color: &'static str) -> SidebarRow {
    SidebarRow {
        line: text::line(vec![text::span(theme::fg(color), format!(" {note}"))]),
        key: None,
    }
}

fn header_row(title: &str) -> SidebarRow {
    SidebarRow {
        line: text::line(vec![text::span(
            theme::fg("muted").add_modifier(Modifier::BOLD),
            format!(" {title}"),
        )]),
        key: None,
    }
}

/// The last `phase()` a workflow cell reported, from its output.
fn last_phase(cell: &WorkflowCellSnapshot) -> Option<String> {
    cell.output
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("## phase:"))
        .map(|phase| sanitize_single_line(phase.trim()))
}

/// A run's rows, `indent` columns in: its own, then one per agent when it has several, each with
/// what a working agent does now.
fn push_run_rows(
    rows: &mut Vec<SidebarRow>,
    app: &App,
    run: &BackgroundSubagentSnapshot,
    selected: Option<&AgentKey>,
    width: usize,
    now_ms: u64,
    indent: &'static str,
) {
    let key = AgentKey::Run(run.task_id.clone());
    let (glyph, color) = run_glyph(run.status);
    let unread = app.unread_subagent_runs.contains(&run.task_id);
    let marker = if unread {
        text::span(
            theme::fg("accent").add_modifier(Modifier::BOLD),
            format!("{indent}•{glyph} "),
        )
    } else {
        text::span(theme::fg(color), format!("{indent} {glyph} "))
    };
    let title_style = if crate::run_is_active(run.status) || unread {
        theme::fg("text")
    } else {
        theme::fg("muted")
    };
    rows.push(SidebarRow {
        line: spread(
            marker,
            vec![text::span(
                title_style,
                sanitize_single_line(&crate::run_title(run)),
            )],
            elapsed(Some(run.started_at_ms), run.ended_at_ms, now_ms)
                .map(|elapsed| text::span(theme::fg("dim"), elapsed)),
            width,
            selected == Some(&key),
        ),
        key: Some(key.clone()),
    });
    if let [step] = run.steps.as_slice() {
        push_activity_row(rows, step, format!("{indent}   "), width, &key);
        return;
    }
    let last = run.steps.len().saturating_sub(1);
    for (index, step) in run.steps.iter().enumerate() {
        let step_key = AgentKey::Step {
            task_id: run.task_id.clone(),
            index,
        };
        let (glyph, color) = step_glyph(step.status);
        let branch = if index == last { "   └ " } else { "   ├ " };
        rows.push(SidebarRow {
            line: spread(
                text::span(theme::fg("borderMuted"), format!("{indent}{branch}")),
                vec![
                    text::span(theme::fg(color), format!("{glyph} ")),
                    text::span(
                        if step.status == SubagentStepStatus::Running {
                            theme::fg("text")
                        } else {
                            theme::fg("muted")
                        },
                        sanitize_single_line(&step.agent),
                    ),
                ],
                elapsed(step.started_at_ms, step.ended_at_ms, now_ms)
                    .map(|elapsed| text::span(theme::fg("dim"), elapsed)),
                width,
                selected == Some(&step_key),
            ),
            key: Some(step_key.clone()),
        });
        let rail = if index == last {
            "       "
        } else {
            "   │   "
        };
        push_activity_row(rows, step, format!("{indent}{rail}"), width, &step_key);
    }
}

/// The line under a working agent that says what it does now.
fn push_activity_row(
    rows: &mut Vec<SidebarRow>,
    step: &SubagentStepSnapshot,
    indent: String,
    width: usize,
    key: &AgentKey,
) {
    if step.status != SubagentStepStatus::Running {
        return;
    }
    let Some(activity) = step.activity.as_deref() else {
        return;
    };
    let room = width.saturating_sub(display_width(&indent) + 2);
    rows.push(SidebarRow {
        line: text::line(vec![
            text::span(theme::fg("borderMuted"), indent),
            text::span(theme::fg("dim"), "↳ "),
            text::span(
                theme::fg("dim").add_modifier(Modifier::ITALIC),
                clip(&sanitize_single_line(activity), room),
            ),
        ]),
        key: Some(key.clone()),
    });
}

/// The panel's title: what it lists, and how many agents are working.
pub(crate) fn sidebar_title(app: &App) -> Line<'static> {
    let working = app
        .subagent_runs
        .iter()
        .flat_map(|run| run.steps.iter())
        .filter(|step| step.status == SubagentStepStatus::Running)
        .count();
    let mut spans = vec![
        text::span(theme::fg("borderMuted"), "─ "),
        text::span(theme::fg("accent").add_modifier(Modifier::BOLD), "⧉ agents"),
    ];
    if working > 0 {
        spans.push(text::span(
            theme::fg("muted"),
            format!(" · {working} working"),
        ));
    }
    let unread = app.unread_subagent_runs.len();
    if unread > 0 {
        spans.push(text::span(theme::fg("accent"), format!(" · {unread} new")));
    }
    spans.push(text::span(theme::fg("borderMuted"), " "));
    text::line(spans)
}

/// The keys the focused sidebar takes, in its last row.
pub(crate) fn sidebar_footer(app: &App, width: usize) -> Line<'static> {
    let hints: &[&str] = if app.agent_view.is_some() {
        &[
            "esc back",
            "n/p step",
            "⏎ open",
            "[ ] agents",
            "s steer",
            "x stop",
        ]
    } else {
        // Stopping outranks a follow-up when the panel is too narrow for every hint.
        &["⏎ open", "s steer", "x stop", "f follow up", "esc"]
    };
    let mut row = String::from(" ");
    for hint in hints {
        let candidate = if row.trim().is_empty() {
            format!(" {hint}")
        } else {
            format!("{row} · {hint}")
        };
        if display_width(&candidate) > width {
            break;
        }
        row = candidate;
    }
    text::line(vec![text::span(theme::fg("dim"), row)])
}

/// The first row of the selected entry, so the frame can keep it in view.
pub(crate) fn selected_row(rows: &[SidebarRow], selected: Option<&AgentKey>) -> Option<usize> {
    let selected = selected?;
    rows.iter()
        .position(|row| row.key.as_ref() == Some(selected))
}

/// The body row the panel starts from: the last frame's, moved just enough to keep the selected
/// entry in view.
pub(crate) fn sidebar_scroll(
    previous: usize,
    rows: usize,
    visible: usize,
    selected: Option<usize>,
) -> usize {
    let max = rows.saturating_sub(visible);
    let mut scroll = previous.min(max);
    if let Some(selected) = selected {
        if selected < scroll {
            scroll = selected;
        } else if selected >= scroll + visible {
            scroll = selected + 1 - visible.max(1);
        }
    }
    scroll.min(max)
}

/// The `/tasks` page: the sidebar's list at the page's width.
pub(crate) fn agents_page(app: &App, width: usize, now_ms: u64) -> Vec<Line<'static>> {
    let mut lines = vec![sidebar_title(app), text::line(Vec::new())];
    lines.extend(
        sidebar_rows(app, width, now_ms)
            .into_iter()
            .map(|row| row.line),
    );
    lines
}

/// The status of a run in a sentence, for the status line.
pub(crate) fn run_status_sentence(run: &BackgroundSubagentSnapshot) -> String {
    format!(
        "{} {}",
        sanitize_single_line(&crate::run_title(run)),
        run_status_label(run.status)
    )
}
