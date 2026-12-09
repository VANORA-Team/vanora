//! The agents sidebar: a menu of the work the session orchestrates.
//!
//! Its sections are the work still going, the team the session joined, and what finished, each
//! under a header that counts it. A run still going opens into a row per agent when it has
//! several, and each agent still working shows what it does now under its name; a workflow cell
//! lists the runs its script started. The team section lists the other members, whether each
//! works now and on what, and what is open on the team's board. A finished run takes one row.
//! Every entry opens its own page beside the menu, in [`super::agent_page`].

use std::time::{SystemTime, UNIX_EPOCH};

use crate::runtime::{
    BackgroundSubagentSnapshot, BackgroundSubagentStatus, SubagentStepSnapshot, SubagentStepStatus,
    WorkflowRunSnapshot,
};
use ratatui::{
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
};

use crate::tui::{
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
    /// The screen cell of every painted preview chevron, with the entry it opens or closes.
    pub(crate) toggles: Vec<(u16, u16, AgentKey)>,
    /// The first body row on screen, which the next frame starts from.
    pub(crate) scroll: usize,
}

impl SidebarHits {
    /// The entry whose preview chevron is painted at the screen cell, if one is.
    pub(crate) fn toggle_at(&self, column: u16, row: u16) -> Option<&AgentKey> {
        self.toggles
            .iter()
            .find(|(painted_row, painted_column, _)| {
                *painted_row == row && *painted_column == column
            })
            .map(|(_, _, key)| key)
    }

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

/// One sidebar row: its line, the entry it belongs to, which headers and notes lack, and the
/// column of the chevron that opens or closes the entry's conversation preview, on an agent's
/// own row.
pub(crate) struct SidebarRow {
    pub(crate) line: Line<'static>,
    pub(crate) key: Option<AgentKey>,
    pub(crate) toggle: Option<usize>,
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
    let (kept, _) = crate::tui::truncate_fragment_to_width(text, width.saturating_sub(1));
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

/// The most open tasks the team's board lists before it counts the rest.
const BOARD_ROWS: usize = 6;

/// The sidebar's body rows for `width` columns: a menu of sections, each under a header that
/// names it and counts it.
///
/// What is still going comes first, with what each working agent does now under it; then the
/// team the session joined, its other members and what is open on its board; then what finished,
/// one row each, since its page holds the rest. A section with nothing in it is left out.
pub(crate) fn sidebar_rows(app: &App, width: usize, now_ms: u64) -> Vec<SidebarRow> {
    let selected = app.sidebar_focused.then(|| app.selected_agent()).flatten();
    let selected = selected.as_ref();
    let menu = crate::tui::sidebar_menu(app);
    let mut rows = Vec::new();
    if menu.is_empty() && app.team_name.is_none() {
        rows.push(note_row("Nothing running", "muted"));
        rows.push(note_row("Runs and workflows the agent", "dim"));
        rows.push(note_row("starts show up here.", "dim"));
        rows.push(note_row("", "dim"));
        rows.push(note_row("/team join works with other", "dim"));
        rows.push(note_row("sessions on this workspace.", "dim"));
        return rows;
    }
    if !menu.running.is_empty() {
        let has_queued = menu
            .running
            .iter()
            .any(|item| matches!(item, crate::tui::MenuItem::Workflow(cell, _) if cell.queued));
        let title = if has_queued { "Active" } else { "Running" };
        push_section(&mut rows, title, None, menu.running.len(), width);
        for item in &menu.running {
            push_item_rows(&mut rows, app, item, selected, width, now_ms, false);
        }
    }
    if let Some(team) = &app.team_name {
        push_team_rows(&mut rows, app, team, selected, width);
    }
    if !menu.finished.is_empty() {
        push_section(&mut rows, "Finished", None, menu.finished.len(), width);
        for item in &menu.finished {
            push_item_rows(&mut rows, app, item, selected, width, now_ms, true);
        }
    }
    rows
}

/// A section's header, `NAME · detail ─── count`, after a blank row when rows come before it.
fn push_section(
    rows: &mut Vec<SidebarRow>,
    name: &str,
    detail: Option<&str>,
    count: usize,
    width: usize,
) {
    if !rows.is_empty() {
        rows.push(SidebarRow {
            line: text::line(Vec::new()),
            key: None,
            toggle: None,
        });
    }
    let mut spans = vec![text::span(
        theme::fg("muted").add_modifier(Modifier::BOLD),
        format!(" {}", name.to_uppercase()),
    )];
    if let Some(detail) = detail {
        spans.push(text::span(
            theme::fg("muted"),
            format!(" · {}", sanitize_single_line(detail)),
        ));
    }
    let count = format!(" {count} ");
    let used = text::line_width(&text::line(spans.clone()));
    // The label gives way before the count does.
    let room = width.saturating_sub(display_width(&count) + 2);
    if used > room {
        spans = vec![text::span(
            theme::fg("muted").add_modifier(Modifier::BOLD),
            clip(&crate::tui::line_text(&text::line(spans)), room),
        )];
    }
    let used = text::line_width(&text::line(spans.clone()));
    spans.push(text::plain(" "));
    spans.push(text::span(
        theme::fg("borderMuted"),
        "─".repeat(width.saturating_sub(used + 1 + display_width(&count))),
    ));
    spans.push(text::span(theme::fg("dim"), count));
    rows.push(SidebarRow {
        line: text::line(spans),
        key: None,
        toggle: None,
    });
}

fn note_row(note: &str, color: &'static str) -> SidebarRow {
    SidebarRow {
        line: text::line(vec![text::span(theme::fg(color), format!(" {note}"))]),
        key: None,
        toggle: None,
    }
}

/// An item's rows: a run, or a workflow with the runs its script started under it. A finished
/// item is compact, one row a run.
fn push_item_rows(
    rows: &mut Vec<SidebarRow>,
    app: &App,
    item: &crate::tui::MenuItem<'_>,
    selected: Option<&AgentKey>,
    width: usize,
    now_ms: u64,
    compact: bool,
) {
    match item {
        crate::tui::MenuItem::Run(run) => {
            push_run_rows(rows, app, run, selected, width, now_ms, " ", compact);
        }
        crate::tui::MenuItem::Workflow(workflow, runs) => {
            let key = AgentKey::Workflow(workflow.id.clone());
            let (glyph, color) = if workflow.queued {
                ("◇", "muted")
            } else if workflow.running {
                ("◆", "accent")
            } else if workflow.cancelled {
                ("◇", "warning")
            } else if workflow.failed {
                ("✗", "error")
            } else {
                ("◇", "success")
            };
            let mut left = vec![text::span(
                theme::fg("text"),
                crate::tui::workflow_title(app, workflow),
            )];
            if workflow.queued {
                left.push(text::span(theme::fg("muted"), " · queued"));
            } else if let Some(phase) = last_phase(workflow) {
                left.push(text::span(theme::fg("muted"), format!(" · {phase}")));
            }
            rows.push(SidebarRow {
                line: spread(
                    text::span(theme::fg(color), format!("   {glyph} ")),
                    left,
                    Some(text::span(
                        theme::fg("dim"),
                        format_elapsed(workflow.elapsed_ms / 1_000),
                    )),
                    width,
                    selected == Some(&key),
                ),
                key: Some(key),
                toggle: None,
            });
            for run in runs {
                push_run_rows(rows, app, run, selected, width, now_ms, "   ", compact);
            }
        }
        crate::tui::MenuItem::Process(process) => {
            let key = AgentKey::Process(process.session_id.clone());
            let unread = app.unread_processes.contains(&process.session_id);
            let (glyph, color) = if process.is_running() {
                ("●", "accent")
            } else if process.is_failed() {
                ("✗", "error")
            } else {
                ("✓", "success")
            };
            let title_style = if process.is_running() || unread {
                theme::fg("text")
            } else {
                theme::fg("muted")
            };
            let right = elapsed(Some(process.started_at_ms), process.ended_at_ms, now_ms)
                .unwrap_or_else(|| format_elapsed(process.elapsed_ms(now_ms) / 1_000));
            let right = if unread {
                Some(text::span(
                    theme::fg("accent").add_modifier(Modifier::BOLD),
                    format!("• {right}").trim_end().to_owned(),
                ))
            } else {
                Some(text::span(theme::fg("dim"), right))
            };
            rows.push(SidebarRow {
                line: spread(
                    text::span(theme::fg("dim"), "   "),
                    vec![
                        text::span(theme::fg(color), format!("{glyph} ")),
                        text::span(
                            title_style,
                            sanitize_single_line(&crate::tui::process_title(process)),
                        ),
                    ],
                    right,
                    width,
                    selected == Some(&key),
                ),
                key: Some(key.clone()),
                toggle: None,
            });
            if process.is_running()
                && !compact
                && let Some(last_line) = process
                    .output_preview
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
            {
                push_detail_row(rows, "   ", last_line, width, &key);
            }
        }
    }
}

/// The team section: the other members, each with whether it works now and what it works on,
/// then what is open on the shared board.
fn push_team_rows(
    rows: &mut Vec<SidebarRow>,
    app: &App,
    team: &str,
    selected: Option<&AgentKey>,
    width: usize,
) {
    push_section(rows, "Team", Some(team), app.team_sessions.len(), width);
    if app.team_sessions.is_empty() {
        rows.push(note_row("No other session joined yet", "dim"));
    }
    let own_workspace = app
        .workspace_root
        .as_deref()
        .map(|root| root.display().to_string());
    for session in &app.team_sessions {
        let key = AgentKey::Team(session.id.clone());
        let working = session.status == crate::runtime::TeamSessionStatus::Working;
        let (glyph, color, state, state_color) = if working {
            ("●", "accent", "working", "accent")
        } else {
            ("○", "muted", "idle", "dim")
        };
        rows.push(SidebarRow {
            line: spread(
                text::span(theme::fg(color), format!(" {glyph} ")),
                vec![text::span(
                    theme::fg(if working { "text" } else { "muted" }),
                    sanitize_single_line(&crate::tui::team_session_label(session)),
                )],
                Some(text::span(theme::fg(state_color), state)),
                width,
                selected == Some(&key),
            ),
            key: Some(key.clone()),
            toggle: None,
        });
        // What a member works on is the board task it took; failing that, where it works when
        // that is somewhere else than this session (and not already used as the session's label).
        let owns = |owner: &str| owner == session.id || Some(owner) == session.name.as_deref();
        let detail = app
            .team_tasks
            .iter()
            .find(|task| task.status == "in_progress" && task.owner.as_deref().is_some_and(owns))
            .map(|task| task.title.clone())
            .or_else(|| {
                crate::tui::team_session_has_name_or_title(session)
                    .then(|| {
                        session
                            .workspace
                            .as_deref()
                            .filter(|workspace| Some(*workspace) != own_workspace.as_deref())
                            .and_then(crate::tui::workspace_dir_name)
                            .map(|name| format!("in {name}"))
                    })
                    .flatten()
            });
        if let Some(detail) = detail {
            push_detail_row(rows, "   ", &detail, width, &key);
        }
    }
    push_board_rows(rows, app, width);
}

/// The shared board under the team: a count of its tasks by state, then the ones still open,
/// the ones being worked first.
fn push_board_rows(rows: &mut Vec<SidebarRow>, app: &App, width: usize) {
    let tasks = &app.team_tasks;
    if tasks.is_empty() {
        return;
    }
    let done = |id: &str| {
        tasks
            .iter()
            .any(|task| task.id == id && task.status == "completed")
    };
    let waiting = |task: &crate::runtime::TeamTask| {
        task.status == "pending" && task.depends_on.iter().any(|id| !done(id))
    };
    let count = |pick: &dyn Fn(&crate::runtime::TeamTask) -> bool| {
        tasks.iter().filter(|task| pick(task)).count()
    };
    let mut summary = Vec::new();
    for (label, number) in [
        ("active", count(&|task| task.status == "in_progress")),
        (
            "open",
            count(&|task| task.status == "pending" && !waiting(task)),
        ),
        ("waiting", count(&|task| waiting(task))),
        ("blocked", count(&|task| task.status == "blocked")),
        ("done", count(&|task| task.status == "completed")),
    ] {
        if number > 0 {
            summary.push(format!("{number} {label}"));
        }
    }
    // The counts wrap under the label rather than lose the last of them to a narrow panel.
    let room = width.saturating_sub(7).max(1);
    let mut lines: Vec<String> = Vec::new();
    for item in summary {
        match lines.last_mut() {
            Some(line) if display_width(line) + 3 + display_width(&item) <= room => {
                line.push_str(" · ");
                line.push_str(&item);
            }
            _ => lines.push(item),
        }
    }
    for (index, line) in lines.into_iter().enumerate() {
        rows.push(SidebarRow {
            line: text::line(vec![
                text::span(
                    theme::fg("muted"),
                    if index == 0 { " board " } else { "       " },
                ),
                text::span(theme::fg("dim"), clip(&line, room)),
            ]),
            key: None,
            toggle: None,
        });
    }
    let rank = |task: &crate::runtime::TeamTask| match task.status.as_str() {
        "in_progress" => 0,
        "pending" if !waiting(task) => 1,
        "pending" => 2,
        "blocked" => 3,
        _ => 4,
    };
    let mut open = tasks
        .iter()
        .filter(|task| task.status != "completed")
        .collect::<Vec<_>>();
    open.sort_by_key(|task| rank(task));
    let right_cap = (width / 2).max(12);
    for task in open.iter().take(BOARD_ROWS) {
        let (glyph, color, right) = match rank(task) {
            0 => (
                "●",
                "accent",
                task.owner
                    .as_deref()
                    .map(|owner| crate::tui::team_task_owner_label(app, owner)),
            ),
            1 => ("○", "text", None),
            2 => (
                "◌",
                "dim",
                Some(clip(
                    &crate::tui::team_task_dependency_label(tasks, &task.depends_on),
                    right_cap,
                )),
            ),
            _ => ("!", "warning", Some("blocked".to_owned())),
        };
        rows.push(SidebarRow {
            line: spread(
                text::span(theme::fg(color), format!("   {glyph} ")),
                vec![text::span(
                    theme::fg(if rank(task) == 0 { "text" } else { "muted" }),
                    sanitize_single_line(&task.title),
                )],
                right.map(|right| text::span(theme::fg("dim"), sanitize_single_line(&right))),
                width,
                false,
            ),
            key: None,
            toggle: None,
        });
    }
    if open.len() > BOARD_ROWS {
        rows.push(note_row(
            &format!("   +{} more on the board", open.len() - BOARD_ROWS),
            "dim",
        ));
    }
}

/// The last `phase()` a workflow run reported, from its output.
fn last_phase(workflow: &WorkflowRunSnapshot) -> Option<String> {
    workflow
        .output
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("## phase:"))
        .map(|phase| sanitize_single_line(phase.trim()))
}

/// A run's rows, `indent` columns in: its own, then, while it runs, one per agent when it has
/// several, each with what a working agent does now. A `compact` run is its own row alone.
#[allow(clippy::too_many_arguments)]
fn push_run_rows(
    rows: &mut Vec<SidebarRow>,
    app: &App,
    run: &BackgroundSubagentSnapshot,
    selected: Option<&AgentKey>,
    width: usize,
    now_ms: u64,
    indent: &'static str,
    compact: bool,
) {
    let key = AgentKey::Run(run.task_id.clone());
    let (glyph, color) = run_glyph(run.status);
    let unread = app.unread_subagent_runs.contains(&run.task_id);
    // A run of one agent opens its conversation in place: its chevron leads the row.
    let previewable = run.steps.len() == 1;
    let open = previewable && app.preview_open(&key);
    let title_style = if crate::tui::run_is_active(run.status) || unread {
        theme::fg("text")
    } else {
        theme::fg("muted")
    };
    // A run of several agents says how far it got: how many of its agents are done.
    let mut right = elapsed(Some(run.started_at_ms), run.ended_at_ms, now_ms).unwrap_or_default();
    if run.steps.len() > 1 && crate::tui::run_is_active(run.status) {
        let done = run
            .steps
            .iter()
            .filter(|step| step.status == SubagentStepStatus::Completed)
            .count();
        right = format!("{done}/{} {right}", run.steps.len());
    }
    // A run that finished since the reader last looked is marked new where its time is.
    let right = right.trim().to_owned();
    let right = if unread {
        Some(text::span(
            theme::fg("accent").add_modifier(Modifier::BOLD),
            format!("• {right}").trim_end().to_owned(),
        ))
    } else {
        (!right.is_empty()).then(|| text::span(theme::fg("dim"), right))
    };
    rows.push(SidebarRow {
        line: spread(
            text::span(
                theme::fg("dim"),
                format!("{indent}{} ", chevron(previewable, open)),
            ),
            vec![
                text::span(theme::fg(color), format!("{glyph} ")),
                text::span(
                    title_style,
                    sanitize_single_line(&crate::tui::run_title(run)),
                ),
            ],
            right,
            width,
            selected == Some(&key),
        ),
        key: Some(key.clone()),
        toggle: previewable.then(|| display_width(indent)),
    });
    if open {
        push_preview_rows(
            rows,
            app,
            (&run.task_id, 0),
            &format!("{indent}│ "),
            width,
            &key,
        );
        return;
    }
    // A finished run lists its agents on its page, not here, the way the selection skips them.
    if compact || !crate::tui::run_is_active(run.status) {
        return;
    }
    if let [step] = run.steps.as_slice() {
        push_activity_row(rows, step, format!("{indent}  "), width, &key);
        return;
    }
    let last = run.steps.len().saturating_sub(1);
    for (index, step) in run.steps.iter().enumerate() {
        let step_key = AgentKey::Step {
            task_id: run.task_id.clone(),
            index,
        };
        let open = app.preview_open(&step_key);
        let (glyph, color) = step_glyph(step.status);
        let branch = if index == last { "  └ " } else { "  ├ " };
        rows.push(SidebarRow {
            line: spread(
                text::span(theme::fg("borderMuted"), format!("{indent}{branch}")),
                vec![
                    text::span(theme::fg("dim"), format!("{} ", chevron(true, open))),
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
            toggle: Some(display_width(indent) + display_width(branch)),
        });
        let rail = if index == last { "    " } else { "  │ " };
        if open {
            push_preview_rows(
                rows,
                app,
                (&run.task_id, index),
                &format!("{indent}{rail}│ "),
                width,
                &step_key,
            );
        } else {
            push_activity_row(rows, step, format!("{indent}{rail}  "), width, &step_key);
        }
    }
}

/// The chevron in front of an agent that opens its conversation in place: `▸` closed, `▾` open,
/// and a blank for an entry that has none, so the glyphs after it line up.
fn chevron(previewable: bool, open: bool) -> &'static str {
    match (previewable, open) {
        (false, _) => " ",
        (true, false) => "▸",
        (true, true) => "▾",
    }
}

/// The most rows an agent's preview takes in the sidebar; its page holds the rest.
const PREVIEW_ROWS: usize = 14;

/// The most rows one message of a preview takes before it is cut.
const PREVIEW_MESSAGE_ROWS: usize = 3;

/// An agent's conversation shown in place under its row, `prefix` in front of every row: its
/// task, what it wrote, and each tool it called with what it called it on, in the order they
/// happened, the latest ones when there are more than the sidebar has room for. Reasoning and the
/// turns themselves are left to the page.
fn push_preview_rows(
    rows: &mut Vec<SidebarRow>,
    app: &App,
    (task_id, step): (&str, usize),
    prefix: &str,
    width: usize,
    key: &AgentKey,
) {
    let room = width.saturating_sub(display_width(prefix)).max(1);
    let history = app.agent_histories.get(&(task_id.to_owned(), step));
    let mut items: Vec<Vec<Line<'static>>> = Vec::new();
    match history.filter(|history| history.loaded) {
        Some(history) => {
            if history.dropped > 0 {
                items.push(vec![preview_note(
                    &format!("{} earlier entries left out", history.dropped),
                    room,
                )]);
            }
            for entry in &history.entries {
                if let Some(item) = preview_item(&entry.event, room) {
                    items.push(item);
                }
            }
            if items.is_empty() {
                items.push(vec![preview_note("nothing yet", room)]);
            }
        }
        None => {
            // Before the first read lands, the task the run started with stands in for it.
            if let Some(prompt) = app
                .subagent_run(task_id)
                .and_then(|run| run.steps.get(step))
                .map(|step| step.prompt.clone())
            {
                items.push(preview_prompt(&prompt, room));
            }
            let note = match history.and_then(|history| history.error.as_deref()) {
                Some(error) => format!("could not read: {error}"),
                None => "reading…".to_owned(),
            };
            items.push(vec![preview_note(&note, room)]);
        }
    }
    // The latest items that fit, in order, after a count of the ones left out.
    let mut kept = Vec::new();
    let mut used = 0;
    let mut left_out = 0;
    for item in items.into_iter().rev() {
        if left_out == 0 && used + item.len() <= PREVIEW_ROWS {
            used += item.len();
            kept.push(item);
        } else {
            left_out += 1;
        }
    }
    kept.reverse();
    let mut lines = Vec::new();
    if left_out > 0 {
        lines.push(preview_note(
            &format!("⋯ {left_out} earlier · ⏎ opens all"),
            room,
        ));
    }
    lines.extend(kept.into_iter().flatten());
    for line in lines {
        let mut spans = vec![text::span(theme::fg("borderMuted"), prefix.to_owned())];
        spans.extend(line.spans);
        rows.push(SidebarRow {
            line: text::line(spans),
            key: Some(key.clone()),
            toggle: None,
        });
    }
}

/// One history entry as preview rows, `room` columns wide; `None` for what the preview leaves
/// out.
fn preview_item(
    event: &crate::runtime::SubagentHistoryEvent,
    room: usize,
) -> Option<Vec<Line<'static>>> {
    use crate::runtime::{SubagentHistoryEvent as Event, SubagentNoticeLevel, SubagentToolStatus};
    Some(match event {
        Event::Prompt { text } => preview_prompt(text, room),
        Event::Reply { text } => wrap_preview(&plain_text(text), room, PREVIEW_MESSAGE_ROWS)
            .into_iter()
            .map(|row| text::line(vec![text::span(theme::fg("text"), row)]))
            .collect(),
        Event::Tool(call) => {
            let (glyph, color) = match call.status {
                SubagentToolStatus::Running => ("●", "accent"),
                SubagentToolStatus::Completed => ("✓", "success"),
                SubagentToolStatus::Failed => ("✗", "error"),
            };
            let (label, detail) = tool_label(call);
            let used = 2 + display_width(&label);
            let mut spans = vec![
                text::span(theme::fg(color), format!("{glyph} ")),
                text::span(theme::fg("text").add_modifier(Modifier::BOLD), label),
            ];
            if !detail.is_empty() && room > used + 1 {
                spans.push(text::span(
                    theme::fg("muted"),
                    format!(" {}", clip(&detail, room - used - 1)),
                ));
            }
            vec![text::line(spans)]
        }
        Event::Turn {
            error: Some(error), ..
        } => vec![preview_line(
            "✗ ",
            &format!("turn failed: {error}"),
            "error",
            room,
        )],
        Event::Retry {
            attempt,
            max_attempts,
            error,
            ..
        } => vec![preview_line(
            "↻ ",
            &format!("retry {attempt}/{max_attempts}: {error}"),
            "warning",
            room,
        )],
        Event::Notice { level, message } => {
            let color = match level {
                SubagentNoticeLevel::Info => "dim",
                SubagentNoticeLevel::Warning => "warning",
                SubagentNoticeLevel::Error => "error",
            };
            vec![preview_line("! ", message, color, room)]
        }
        Event::Turn { .. } | Event::Thinking { .. } => return None,
    })
}

/// A message the agent received: `›` and its first rows.
fn preview_prompt(text: &str, room: usize) -> Vec<Line<'static>> {
    wrap_preview(&plain_text(text), room.saturating_sub(2).max(1), 2)
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            text::line(vec![
                text::span(theme::fg("accent"), if index == 0 { "› " } else { "  " }),
                text::span(theme::fg("muted").add_modifier(Modifier::ITALIC), row),
            ])
        })
        .collect()
}

/// A one-row entry: `mark`, then `message` in `color`, cut to `room`.
fn preview_line(mark: &str, message: &str, color: &'static str, room: usize) -> Line<'static> {
    text::line(vec![
        text::span(theme::fg(color), mark.to_owned()),
        text::span(
            theme::fg(color),
            clip(
                &sanitize_single_line(message),
                room.saturating_sub(display_width(mark)),
            ),
        ),
    ])
}

/// A dim note in the preview.
fn preview_note(note: &str, room: usize) -> Line<'static> {
    text::line(vec![text::span(
        theme::fg("dim").add_modifier(Modifier::ITALIC),
        clip(note, room),
    )])
}

/// `text` without the Markdown marks that would read as clutter on one row.
fn plain_text(text: &str) -> String {
    text.replace("**", "")
        .replace('`', "")
        .lines()
        .map(|line| line.trim_start_matches(['#', '>', ' ']))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` wrapped at words into rows of `room` columns, at most `max_rows` of them, the last cut
/// with an ellipsis when more was left.
fn wrap_preview(text: &str, room: usize, max_rows: usize) -> Vec<String> {
    let text = sanitize_single_line(text);
    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut more = false;
    for word in text.split_whitespace() {
        if rows.len() == max_rows {
            more = true;
            break;
        }
        let candidate = if current.is_empty() {
            word.to_owned()
        } else {
            format!("{current} {word}")
        };
        if display_width(&candidate) <= room {
            current = candidate;
        } else if current.is_empty() {
            // A word longer than the row takes a row of its own, cut.
            rows.push(clip(word, room));
        } else {
            rows.push(std::mem::replace(&mut current, word.to_owned()));
        }
    }
    if !current.is_empty() {
        if rows.len() < max_rows {
            rows.push(current);
        } else {
            more = true;
        }
    }
    if more && let Some(last) = rows.last_mut() {
        *last = clip(&format!("{last} …"), room);
    }
    rows
}

/// What a tool call reads as in a preview: the tool, named as a reader would, and what it was
/// called on: a command, a path or a pattern.
fn tool_label(call: &crate::runtime::SubagentToolCall) -> (String, String) {
    let field = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| call.input.get(*name).and_then(serde_json::Value::as_str))
            .map(str::to_owned)
    };
    let detail = match call.name.as_str() {
        "bash" => field(&["command"]),
        "read" | "write" | "edit" | "ls" => field(&["path", "file_path"]),
        "grep" | "find" => field(&["pattern"]),
        "workflow" => field(&["title", "action"]),
        _ => call
            .input
            .as_object()
            .and_then(|input| {
                input.iter().find_map(|(key, value)| {
                    if key == "id" || key.ends_with("_id") || key.ends_with("Id") {
                        return None;
                    }
                    value.as_str()
                })
            })
            .map(str::to_owned),
    }
    .unwrap_or_default();
    let name = call.name.replace('_', " ");
    let mut characters = name.chars();
    let label = characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default();
    (label, sanitize_single_line(&detail))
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
    push_detail_row(rows, &indent, activity, width, key);
}

/// A `↳ detail` row under an entry, `indent` columns in, cut to the row: what an agent does now,
/// or what a team member works on.
fn push_detail_row(
    rows: &mut Vec<SidebarRow>,
    indent: &str,
    detail: &str,
    width: usize,
    key: &AgentKey,
) {
    let room = width.saturating_sub(display_width(indent) + 2);
    rows.push(SidebarRow {
        line: text::line(vec![
            text::span(theme::fg("borderMuted"), indent.to_owned()),
            text::span(theme::fg("dim"), "↳ "),
            text::span(
                theme::fg("dim").add_modifier(Modifier::ITALIC),
                clip(&sanitize_single_line(detail), room),
            ),
        ]),
        key: Some(key.clone()),
        toggle: None,
    });
}

/// The panel's title: what it lists, and how many agents are working.
///
/// It carries no icon: the box-drawing and geometric glyphs a title might use are one column by
/// their Unicode width, yet some terminals (Windows Terminal among them) draw them wider, over the
/// letter after them.
pub(crate) fn sidebar_title(app: &App) -> Line<'static> {
    let working = app
        .subagent_runs
        .iter()
        .flat_map(|run| run.steps.iter())
        .filter(|step| step.status == SubagentStepStatus::Running)
        .count();
    let mut spans = vec![
        text::span(theme::fg("borderMuted"), "─ "),
        text::span(theme::fg("accent").add_modifier(Modifier::BOLD), "Agents"),
    ];
    if working > 0 {
        spans.push(text::span(
            theme::fg("muted"),
            format!(" · {working} working"),
        ));
    }
    let shells = app
        .background_processes
        .iter()
        .filter(|process| process.is_running())
        .count();
    if shells > 0 {
        spans.push(text::span(
            theme::fg("muted"),
            format!(
                " · {shells} {}",
                if shells == 1 { "shell" } else { "shells" }
            ),
        ));
    }
    let unread = app.unread_subagent_runs.len() + app.unread_processes.len();
    if unread > 0 {
        spans.push(text::span(theme::fg("accent"), format!(" · {unread} new")));
    }
    spans.push(text::span(theme::fg("borderMuted"), " "));
    text::line(spans)
}

/// The keys the focused sidebar takes, in its last row: only what the selected entry, or the
/// open page, answers. A narrow panel keeps the hints that come first.
pub(crate) fn sidebar_footer(app: &App, width: usize) -> Line<'static> {
    let hints = match &app.agent_view {
        Some(view) => crate::tui::entry_hints(app, Some(view), true),
        None => crate::tui::entry_hints(app, app.selected_agent().as_ref(), false),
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

/// The Agents sidebar list shown in the main view when the terminal is too narrow for a sidebar.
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
        sanitize_single_line(&crate::tui::run_title(run)),
        run_status_label(run.status)
    )
}
