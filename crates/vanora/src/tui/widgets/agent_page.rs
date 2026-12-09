//! The agent page: one run, one agent of a run, or one workflow cell, in the main column beside
//! the agents sidebar, redrawn from the live run as it goes.
//!
//! An agent's page is what it did, in order: each model turn, the messages it received, its
//! reasoning, what it wrote, and every tool call drawn the way the transcript draws one, with its
//! input and its result. The reader steps through the entries and opens one to read all of it. A
//! run of several agents shows an overview of them, and a workflow cell its output and the runs
//! its script started; each opens into the agent or the run the reader picks. A team session's
//! page reads the same way, from the conversation the session saved, after the tasks it owns.

use crate::runtime::{
    BackgroundSubagentSnapshot, SubagentHistoryEntry, SubagentHistoryEvent, SubagentNoticeLevel,
    SubagentStepSnapshot, SubagentStepStatus, SubagentToolCall, SubagentToolStatus, TeamSession,
    WorkflowRunSnapshot,
};
use ratatui::{
    style::{Modifier, Style},
    text::Line,
};

use crate::tui::{
    AgentHistory, AgentKey, AgentPageState, App, PageEntry, ToolCallDetails, run_title,
    sanitize_single_line, sanitize_terminal_text, theme,
    widgets::{
        agents::{clip, elapsed, run_glyph, run_state, step_glyph, step_state},
        markdown::{MarkdownLayout, markdown_lines},
        status_line::format_elapsed,
        text, tool_card,
    },
};

/// The page's rows, and where each entry the reader can move to lies among them.
pub(crate) struct AgentPage {
    pub(crate) lines: Vec<Line<'static>>,
    /// Each entry with its first row and the row after its last.
    pub(crate) entries: Vec<(PageEntry, usize, usize)>,
    /// The original messages for diagnostics this page renders, including folded details.
    pub(crate) diagnostics: String,
}

/// How many rows a folded message shows.
const FOLDED_MESSAGE_ROWS: usize = 6;

/// How many rows folded reasoning shows.
const FOLDED_THINKING_ROWS: usize = 2;

/// How many rows a reply shows before it folds. Replies are what an agent says, so most show in
/// full; a long one folds like the rest.
const FOLDED_REPLY_ROWS: usize = 40;

/// The columns in front of every entry, where the focused one is marked.
const GUTTER: usize = 2;

/// What a folded tool card or text tells the reader to press to read the rest.
const OPEN_KEY: &str = "enter";

/// A page as it is built: its rows, and the entries among them.
struct Page<'a> {
    lines: Vec<Line<'static>>,
    entries: Vec<(PageEntry, usize, usize)>,
    diagnostics: String,
    width: usize,
    state: &'a AgentPageState,
}

impl<'a> Page<'a> {
    fn new(width: usize, state: &'a AgentPageState) -> Self {
        Self {
            lines: Vec::new(),
            entries: Vec::new(),
            diagnostics: String::new(),
            width: width.max(GUTTER + 8),
            state,
        }
    }

    /// A row that is not an entry, wrapped to the page.
    fn line(&mut self, line: Line<'static>) {
        self.lines.extend(text::wrap_lines(&[line], self.width));
    }

    fn rows(&mut self, rows: Vec<Line<'static>>) {
        self.lines.extend(text::wrap_lines(&rows, self.width));
    }

    /// A blank row, unless the page is empty or already ends with one.
    fn gap(&mut self) {
        if self
            .lines
            .last()
            .is_some_and(|line| text::line_width(line) > 0)
        {
            self.lines.push(text::line(Vec::new()));
        }
    }

    /// The columns an entry's rows have beside the gutter.
    fn inner(&self) -> usize {
        self.width - GUTTER
    }

    fn focused(&self, entry: &PageEntry) -> bool {
        self.state.focus.as_ref() == Some(entry)
    }

    fn expanded(&self, entry: &PageEntry) -> bool {
        self.state.is_expanded(entry)
    }

    /// An entry's rows behind the gutter, which marks the focused entry along its whole height.
    /// The page puts its own gap between entries, so an entry's trailing blank rows are dropped.
    fn entry(&mut self, entry: PageEntry, mut rows: Vec<Line<'static>>) {
        while rows.last().is_some_and(|row| text::line_width(row) == 0) {
            rows.pop();
        }
        let gutter = if self.focused(&entry) {
            text::span(theme::fg("accent").add_modifier(Modifier::BOLD), "▌ ")
        } else {
            text::plain("  ")
        };
        let start = self.lines.len();
        for mut row in text::wrap_lines(&rows, self.inner()) {
            row.spans.insert(0, gutter.clone());
            self.lines.push(row);
        }
        self.entries.push((entry, start, self.lines.len()));
    }

    fn note(&mut self, note: &str, color: &'static str) {
        self.line(text::line(vec![text::span(
            theme::fg(color),
            note.to_owned(),
        )]));
    }

    fn section(&mut self, title: &str, color: &'static str) {
        self.gap();
        self.line(text::line(vec![text::span(
            theme::fg(color).add_modifier(Modifier::BOLD),
            title.to_owned(),
        )]));
    }

    fn record_diagnostic(&mut self, message: &str) {
        if !message.trim().is_empty() {
            if !self.diagnostics.is_empty() {
                self.diagnostics.push('\n');
            }
            self.diagnostics.push_str(message);
        }
    }

    fn error_section(&mut self, error: &str) {
        self.record_diagnostic(error);
        self.section("Error", "error");
        self.rows(text_rows(error, theme::fg("error"), 2, self.width));
    }

    fn finish(self) -> AgentPage {
        AgentPage {
            lines: self.lines,
            entries: self.entries,
            diagnostics: self.diagnostics,
        }
    }
}

/// The agent page for `key`, in `width` columns.
pub(crate) fn agent_page(app: &App, key: &AgentKey, width: usize, now_ms: u64) -> AgentPage {
    let mut page = Page::new(width, &app.agent_page);
    match key {
        AgentKey::Workflow(id) => match app.workflow_runs.iter().find(|run| &run.id == id) {
            Some(workflow) => workflow_page(&mut page, app, workflow, now_ms),
            None => page.note("This workflow run is no longer listed.", "muted"),
        },
        AgentKey::Process(id) => match app.background_process(id) {
            Some(process) => process_page(&mut page, process, now_ms),
            None => page.note("This background process is no longer listed.", "muted"),
        },
        AgentKey::Team(id) => match app.team_session(id) {
            Some(session) => team_page(&mut page, app, session, now_ms),
            None => page.note("This team session is no longer registered.", "muted"),
        },
        AgentKey::Run(task_id) | AgentKey::Step { task_id, .. } => {
            let Some(run) = app.subagent_run(task_id) else {
                page.note("This run is no longer listed.", "muted");
                return page.finish();
            };
            match key {
                AgentKey::Step { index, .. } => match run.steps.get(*index) {
                    Some(step) => agent_history_page(&mut page, app, run, *index, step, now_ms),
                    None => page.note("This agent is no longer listed.", "muted"),
                },
                _ if run.steps.len() == 1 => {
                    agent_history_page(&mut page, app, run, 0, &run.steps[0], now_ms);
                }
                _ => run_overview(&mut page, app, run, now_ms),
            }
        }
    }
    page.finish()
}

/// What a step's numbers say: its state, how long it ran, its model, and how much it did.
fn step_facts(step: &SubagentStepSnapshot, now_ms: u64) -> Vec<String> {
    let mut facts = vec![step_state(step.status).to_owned()];
    if let Some(elapsed) = elapsed(step.started_at_ms, step.ended_at_ms, now_ms) {
        facts.push(elapsed);
    }
    if let Some(model) = &step.model {
        facts.push(match &step.model_source {
            Some(source) => format!("{model} ({source})"),
            None => model.clone(),
        });
    }
    if step.turns > 0 {
        facts.push(plural(step.turns.into(), "turn"));
    }
    if step.tool_calls > 0 {
        facts.push(plural(step.tool_calls.into(), "tool call"));
    }
    if step.tokens > 0 {
        facts.push(format!(
            "{} tokens",
            crate::tui::format_token_count(step.tokens)
        ));
    }
    facts
}

fn plural(count: u64, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn title_line(glyph: &str, color: &'static str, title: &str) -> Line<'static> {
    text::line(vec![
        text::span(
            theme::fg(color).add_modifier(Modifier::BOLD),
            format!("{glyph} "),
        ),
        text::span(
            theme::fg("text").add_modifier(Modifier::BOLD),
            sanitize_single_line(title),
        ),
    ])
}

fn muted_line(text_: String) -> Line<'static> {
    text::line(vec![text::span(
        theme::fg("muted"),
        sanitize_single_line(&text_),
    )])
}

/// `body`'s rows in `style`, `indent` columns in, wrapped to `width`.
fn text_rows(body: &str, style: Style, indent: usize, width: usize) -> Vec<Line<'static>> {
    let lines = body
        .lines()
        .map(|line| text::line(vec![text::span(style, sanitize_terminal_text(line))]))
        .collect::<Vec<_>>();
    let pad = " ".repeat(indent);
    text::wrap_lines(&lines, width.saturating_sub(indent).max(8))
        .into_iter()
        .map(|mut row| {
            row.spans.insert(0, text::plain(pad.clone()));
            row
        })
        .collect()
}

/// Markdown an agent wrote, as the transcript renders an assistant's, `indent` columns in.
fn markdown_rows(body: &str, indent: usize, width: usize) -> Vec<Line<'static>> {
    let mut layout = MarkdownLayout::default();
    let pad = " ".repeat(indent);
    markdown_lines(
        body.trim_end(),
        &mut layout,
        width.saturating_sub(indent).max(8),
    )
    .lines
    .into_iter()
    .map(|mut row| {
        row.spans.insert(0, text::plain(pad.clone()));
        row
    })
    .collect()
}

/// `body` folded to its first `limit` rows unless it is open, with a note of what the fold hides.
fn fold(mut body: Vec<Line<'static>>, open: bool, limit: usize) -> Vec<Line<'static>> {
    if open || body.len() <= limit + 1 {
        return body;
    }
    let hidden = body.len() - limit;
    body.truncate(limit);
    body.push(text::line(vec![text::span(
        theme::fg("dim"),
        format!("  … {hidden} more lines · {OPEN_KEY} to open"),
    )]));
    body
}

fn agent_history_page(
    page: &mut Page,
    app: &App,
    run: &BackgroundSubagentSnapshot,
    index: usize,
    step: &SubagentStepSnapshot,
    now_ms: u64,
) {
    let (glyph, color) = step_glyph(step.status);
    if run.steps.len() == 1 {
        page.line(title_line(glyph, color, &run_title(run)));
    } else {
        page.line(title_line(glyph, color, &step.agent));
        page.line(muted_line(format!(
            "agent {} of {} in {}",
            index + 1,
            run.steps.len(),
            run_title(run)
        )));
    }
    let mut facts = vec![run.kind.run_label().to_owned()];
    facts.extend(step_facts(step, now_ms));
    page.line(muted_line(facts.join(" · ")));
    let mut origin = Vec::new();
    if let Some(workflow) = crate::tui::run_origin_label(app, run) {
        origin.push(workflow);
    }
    if let Some(branch) = &step.branch {
        origin.push(format!("branch {branch}"));
    }
    if !origin.is_empty() {
        page.line(muted_line(origin.join(" · ")));
    }

    let history = app
        .agent_histories
        .get(&(run.task_id.clone(), index))
        .filter(|history| history.loaded && !history.entries.is_empty());
    match history {
        Some(history) => history_rows(page, app, history, &HistoryEnd::of(step)),
        None => summary_rows(page, app, run, index, step),
    }
    if crate::tui::run_is_active(run.status) {
        page.gap();
        page.line(text::line(vec![text::span(
            theme::fg("dim"),
            "n/p step through · enter open · s steer · f follow up · x stop the run",
        )]));
    }
}

/// Where the agent whose history a page shows stands, for what follows its entries.
#[derive(Default)]
struct HistoryEnd<'a> {
    /// What it does now, while it works.
    working: Option<&'a str>,
    /// It completed, so its last reply is its result.
    completed: bool,
    /// Its result, shown at the end unless a reply already shows it.
    output: Option<&'a str>,
    error: Option<&'a str>,
}

impl<'a> HistoryEnd<'a> {
    fn of(step: &'a SubagentStepSnapshot) -> Self {
        Self {
            working: (step.status == SubagentStepStatus::Running)
                .then(|| step.activity.as_deref().unwrap_or("working")),
            completed: step.status == SubagentStepStatus::Completed,
            output: step
                .status
                .is_terminal()
                .then_some(step.output.as_deref())
                .flatten(),
            error: step.error.as_deref(),
        }
    }
}

/// The entries of a history, in order, with the turns between them.
fn history_rows(page: &mut Page, app: &App, history: &AgentHistory, end: &HistoryEnd) {
    if history.dropped > 0 {
        page.gap();
        page.line(text::line(vec![text::span(
            theme::fg("dim").add_modifier(Modifier::ITALIC),
            format!(
                "… {} earlier entries were let go to keep the history bounded",
                history.dropped
            ),
        )]));
    }
    let first_prompt = history
        .entries
        .iter()
        .find(|entry| matches!(entry.event, SubagentHistoryEvent::Prompt { .. }))
        .map(|entry| entry.seq);
    let result = end.completed.then(|| result_seq(history)).flatten();
    for entry in &history.entries {
        let key = PageEntry::History(entry.seq);
        let open = page.expanded(&key);
        let inner = page.inner();
        let rows = match &entry.event {
            SubagentHistoryEvent::Turn { error, .. } => {
                if let Some(error) = error {
                    page.record_diagnostic(error);
                }
                page.gap();
                let width = page.width;
                page.rows(turn_rows(entry, width));
                continue;
            }
            SubagentHistoryEvent::Prompt { text } => {
                let label = if Some(entry.seq) == first_prompt {
                    "Task"
                } else {
                    "Message"
                };
                prompt_rows(text, label, open, inner)
            }
            SubagentHistoryEvent::Thinking { text, redacted } => {
                thinking_rows(text, *redacted, open, inner)
            }
            SubagentHistoryEvent::Reply { text } => {
                reply_rows(text, Some(entry.seq) == result, open, inner)
            }
            SubagentHistoryEvent::Tool(call) => {
                let focused = page.focused(&key);
                tool_rows(call, open, focused, inner, app)
            }
            SubagentHistoryEvent::Retry {
                attempt,
                max_attempts,
                delay_ms,
                error,
            } => {
                page.record_diagnostic(error);
                retry_rows(*attempt, *max_attempts, *delay_ms, error, open, inner)
            }
            SubagentHistoryEvent::Notice { level, message } => {
                if matches!(
                    level,
                    SubagentNoticeLevel::Warning | SubagentNoticeLevel::Error
                ) {
                    page.record_diagnostic(message);
                }
                notice_rows(*level, message, inner)
            }
        };
        page.gap();
        page.entry(key, rows);
    }
    if let Some(activity) = end.working {
        let running_tool = history.entries.last().is_some_and(|entry| {
            matches!(&entry.event, SubagentHistoryEvent::Tool(call)
                if call.status == SubagentToolStatus::Running)
        });
        if !running_tool {
            page.gap();
            page.line(text::line(vec![text::span(
                theme::fg("accent").add_modifier(Modifier::ITALIC),
                format!("◌ {}", sanitize_single_line(activity)),
            )]));
        }
    }
    if result.is_none()
        && let Some(output) = end.output.filter(|output| !output.trim().is_empty())
    {
        page.section("Result", "success");
        let width = page.width;
        page.rows(markdown_rows(output, 2, width));
    }
    if let Some(error) = end.error {
        page.error_section(error);
    }
}

/// The reply that is the agent's result: its last one, with nothing after it but its turn's end.
fn result_seq(history: &AgentHistory) -> Option<u64> {
    history
        .entries
        .iter()
        .rev()
        .find(|entry| !matches!(entry.event, SubagentHistoryEvent::Turn { .. }))
        .filter(|entry| matches!(entry.event, SubagentHistoryEvent::Reply { .. }))
        .map(|entry| entry.seq)
}

/// The rule that opens a model turn: its number, how long it took, and the tokens it used.
fn turn_rows(entry: &SubagentHistoryEntry, width: usize) -> Vec<Line<'static>> {
    let SubagentHistoryEvent::Turn {
        ended_at_ms,
        tokens,
        stop_reason,
        error,
    } = &entry.event
    else {
        return Vec::new();
    };
    let mut parts = vec![format!("turn {}", entry.turn)];
    match ended_at_ms {
        Some(ended) => parts.push(format_elapsed(ended.saturating_sub(entry.at_ms) / 1_000)),
        None => parts.push("working".to_owned()),
    }
    if *tokens > 0 {
        parts.push(format!(
            "{} tokens",
            crate::tui::format_token_count(*tokens)
        ));
    }
    // The usual reasons a turn ends say nothing; a cut-off or a refusal does.
    if let Some(reason) = stop_reason.as_deref().filter(|reason| {
        !matches!(
            *reason,
            "stop" | "toolUse" | "tool_use" | "end_turn" | "endTurn"
        )
    }) {
        parts.push(format!("ended: {reason}"));
    }
    let label = format!(" {} ", sanitize_single_line(&parts.join(" · ")));
    let rule = width.saturating_sub(crate::tui::display_width(&label) + 2);
    let label_style = if ended_at_ms.is_some() {
        theme::fg("muted")
    } else {
        theme::fg("accent")
    };
    let mut rows = vec![text::line(vec![
        text::span(theme::fg("borderMuted"), "──"),
        text::span(label_style, clip(&label, width.saturating_sub(2))),
        text::span(theme::fg("borderMuted"), "─".repeat(rule)),
    ])];
    if let Some(error) = error {
        rows.extend(text_rows(
            &format!("✗ {error}"),
            theme::fg("error"),
            2,
            width,
        ));
    }
    rows
}

fn prompt_rows(text: &str, label: &str, open: bool, width: usize) -> Vec<Line<'static>> {
    let mut rows = vec![text::line(vec![
        text::span(theme::fg("accent").add_modifier(Modifier::BOLD), "› "),
        text::span(
            theme::fg("accent").add_modifier(Modifier::BOLD),
            label.to_owned(),
        ),
    ])];
    rows.extend(fold(
        text_rows(text, theme::fg("text"), 2, width),
        open,
        FOLDED_MESSAGE_ROWS,
    ));
    rows
}

fn thinking_rows(text: &str, redacted: bool, open: bool, width: usize) -> Vec<Line<'static>> {
    let style = theme::fg("dim").add_modifier(Modifier::ITALIC);
    if redacted && text.trim().is_empty() {
        return vec![text::line(vec![text::span(
            style,
            "✻ Thinking · hidden by the provider",
        )])];
    }
    let mut rows = vec![text::line(vec![text::span(style, "✻ Thinking")])];
    rows.extend(fold(
        text_rows(text, style, 2, width),
        open,
        FOLDED_THINKING_ROWS,
    ));
    rows
}

fn reply_rows(text: &str, result: bool, open: bool, width: usize) -> Vec<Line<'static>> {
    let body = markdown_rows(text, 0, width);
    if result {
        let mut rows = vec![text::line(vec![text::span(
            theme::fg("success").add_modifier(Modifier::BOLD),
            "✓ Result",
        )])];
        rows.extend(body);
        return rows;
    }
    fold(body, open, FOLDED_REPLY_ROWS)
}

/// A tool call as the transcript draws one: its card, folded to a preview of its result, or open
/// with the whole of it.
fn tool_rows(
    call: &SubagentToolCall,
    open: bool,
    focused: bool,
    width: usize,
    app: &App,
) -> Vec<Line<'static>> {
    let running = call.status == SubagentToolStatus::Running;
    let detail = ToolCallDetails {
        name: call.name.clone(),
        input: call.input.clone(),
        session_command: None,
        output: call.output.clone(),
        output_newlines: call.output.as_deref().map_or(0, |output| {
            output.bytes().filter(|byte| *byte == b'\n').count()
        }),
        preview_details: running.then(|| call.details.clone()).flatten(),
        result_details: (!running).then(|| call.details.clone()).flatten(),
        finished: !running,
        output_truncated: call.output_truncated,
        image_previews: Vec::new(),
        is_error: call.status == SubagentToolStatus::Failed,
        duration_ms: call.duration_ms,
    };
    let card = tool_card::render_card(
        &detail,
        tool_card::CardView {
            show_details: open,
            focused,
            viewport: None,
            viewport_focused: false,
            image_cell_size: None,
        },
        width,
        app.workspace_root.as_deref(),
        OPEN_KEY,
    )
    .lines;
    if !open {
        return card;
    }
    // An open card shows the result, which for most tools leaves the call out of its title; the
    // call itself, in full, goes above it.
    let mut rows = vec![crate::tui::tool_call_title(
        &detail,
        app.workspace_root.as_deref(),
    )];
    rows.extend(card);
    rows
}

fn retry_rows(
    attempt: u32,
    max_attempts: u32,
    delay_ms: u64,
    error: &str,
    open: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let mut rows = vec![text::line(vec![text::span(
        theme::fg("warning"),
        format!(
            "↻ Retrying, attempt {attempt} of {max_attempts}, in {}",
            format_elapsed(delay_ms.div_ceil(1_000))
        ),
    )])];
    rows.extend(fold(
        text_rows(error, theme::fg("muted"), 2, width),
        open,
        1,
    ));
    rows
}

fn notice_rows(level: SubagentNoticeLevel, message: &str, width: usize) -> Vec<Line<'static>> {
    let (glyph, color) = match level {
        SubagentNoticeLevel::Info => ("•", "muted"),
        SubagentNoticeLevel::Warning => ("!", "warning"),
        SubagentNoticeLevel::Error => ("✗", "error"),
    };
    text_rows(&format!("{glyph} {message}"), theme::fg(color), 0, width)
}

/// What the page shows of an agent before its history arrives, or when there is none to read:
/// its task, what it does now, its recent activity and what it wrote.
fn summary_rows(
    page: &mut Page,
    app: &App,
    run: &BackgroundSubagentSnapshot,
    index: usize,
    step: &SubagentStepSnapshot,
) {
    let history = app.agent_histories.get(&(run.task_id.clone(), index));
    let note = match history {
        Some(AgentHistory {
            error: Some(error), ..
        }) => {
            page.record_diagnostic(error);
            Some((
                format!(
                    "What the agent did could not be read: {}",
                    sanitize_single_line(error)
                ),
                "warning",
            ))
        }
        Some(history) if history.loaded => {
            if run.status == crate::runtime::BackgroundSubagentStatus::Interrupted {
                Some((
                    "This run was restored after a restart; what its agent did was not kept."
                        .to_owned(),
                    "dim",
                ))
            } else if step.status == SubagentStepStatus::Pending {
                Some(("This agent has not started yet.".to_owned(), "dim"))
            } else {
                None
            }
        }
        _ => Some(("Reading what the agent did…".to_owned(), "dim")),
    };
    let width = page.width;
    page.section("Task", "accent");
    page.rows(text_rows(&step.prompt, theme::fg("text"), 2, width));
    if let Some((note, color)) = note {
        page.gap();
        page.note(&note, color);
    }
    if let Some(activity) = step.activity.as_deref() {
        page.section("Now", "accent");
        page.line(text::line(vec![
            text::plain("  "),
            text::span(
                theme::fg("text").add_modifier(Modifier::ITALIC),
                sanitize_single_line(activity),
            ),
        ]));
    }
    if !step.log.is_empty() {
        page.section("Activity", "accent");
        for entry in &step.log {
            let style = if entry.starts_with('✗') {
                page.record_diagnostic(entry);
                theme::fg("error")
            } else if entry.starts_with('“') {
                theme::fg("text")
            } else {
                theme::fg("muted")
            };
            page.line(text::line(vec![
                text::plain("  "),
                text::span(
                    style,
                    clip(&sanitize_single_line(entry), width.saturating_sub(2)),
                ),
            ]));
        }
    }
    if let Some(output) = step
        .output
        .as_deref()
        .filter(|output| !output.trim().is_empty())
    {
        page.section("Output", "accent");
        page.rows(markdown_rows(output, 2, width));
    }
    if let Some(error) = step.error.as_deref() {
        page.error_section(error);
    }
}

/// A run of several agents: one entry per agent with how far it got, then the combined result.
fn run_overview(page: &mut Page, app: &App, run: &BackgroundSubagentSnapshot, now_ms: u64) {
    let (glyph, color) = run_glyph(run.status);
    page.line(title_line(glyph, color, &run_title(run)));
    let mut facts = vec![
        run.kind.run_label().to_owned(),
        run_state(run.status).to_owned(),
    ];
    if let Some(elapsed) = elapsed(Some(run.started_at_ms), run.ended_at_ms, now_ms) {
        facts.push(elapsed);
    }
    facts.push(format!("{} agents", run.steps.len()));
    page.line(muted_line(facts.join(" · ")));
    if let Some(workflow) = crate::tui::run_origin_label(app, run) {
        page.line(muted_line(workflow));
    }
    page.section("Agents", "accent");
    for (index, step) in run.steps.iter().enumerate() {
        if let Some(error) = &step.error {
            page.record_diagnostic(error);
        }
        let inner = page.inner();
        page.gap();
        page.entry(PageEntry::Agent(index), agent_rows(step, inner, now_ms));
    }
    if let Some(output) = run
        .output
        .as_deref()
        .filter(|output| !output.trim().is_empty())
    {
        page.section("Result", "success");
        let width = page.width;
        page.rows(markdown_rows(output, 2, width));
    }
    if let Some(error) = run.error.as_deref() {
        page.error_section(error);
    }
    page.gap();
    page.line(text::line(vec![text::span(
        theme::fg("dim"),
        if crate::tui::run_is_active(run.status) {
            "n/p pick an agent · enter read what it did · s steer · x stop the run"
        } else {
            "n/p pick an agent · enter read what it did"
        },
    )]));
}

/// One agent of a run on the run's overview.
fn agent_rows(step: &SubagentStepSnapshot, width: usize, now_ms: u64) -> Vec<Line<'static>> {
    let (glyph, color) = step_glyph(step.status);
    let mut rows = vec![text::line(vec![
        text::span(
            theme::fg(color).add_modifier(Modifier::BOLD),
            format!("{glyph} "),
        ),
        text::span(
            theme::fg("text").add_modifier(Modifier::BOLD),
            sanitize_single_line(&step.agent),
        ),
        text::span(
            theme::fg("muted"),
            format!(" · {}", step_facts(step, now_ms).join(" · ")),
        ),
    ])];
    let detail = |glyph: &str, body: &str, style: Style| {
        text::line(vec![
            text::plain("  "),
            text::span(
                style,
                clip(
                    &format!("{glyph}{}", sanitize_single_line(body)),
                    width.saturating_sub(2),
                ),
            ),
        ])
    };
    rows.push(detail(
        "",
        &crate::tui::task_label(&step.prompt),
        theme::fg("muted"),
    ));
    if step.status == SubagentStepStatus::Running
        && let Some(activity) = step.activity.as_deref()
    {
        rows.push(detail(
            "↳ ",
            activity,
            theme::fg("dim").add_modifier(Modifier::ITALIC),
        ));
    }
    let first_line = |body: &str| {
        body.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_owned()
    };
    if let Some(error) = step.error.as_deref() {
        rows.push(detail("✗ ", &first_line(error), theme::fg("error")));
    } else if let Some(output) = step.output.as_deref() {
        rows.push(detail("✓ ", &first_line(output), theme::fg("text")));
    }
    rows
}

/// A workflow run: the runs its script started, then its output with each phase marked.
fn workflow_page(page: &mut Page, app: &App, workflow: &WorkflowRunSnapshot, now_ms: u64) {
    let (glyph, color, state) = if workflow.queued {
        ("◇", "muted", "queued")
    } else if workflow.running {
        ("◆", "accent", "running")
    } else if workflow.cancelled {
        ("◇", "warning", "cancelled")
    } else if workflow.failed {
        ("✗", "error", "failed")
    } else {
        ("◇", "success", "finished")
    };
    let title = crate::tui::workflow_title(app, workflow);
    page.line(title_line(glyph, color, &title));
    let mut facts = Vec::new();
    if workflow
        .title
        .as_deref()
        .is_some_and(|title| !title.trim().is_empty())
    {
        facts.push("workflow".to_owned());
    }
    facts.push(state.to_owned());
    facts.push(format_elapsed(workflow.elapsed_ms / 1_000));
    page.line(muted_line(facts.join(" · ")));
    let runs = crate::tui::workflow_child_runs(app, &workflow.id);
    if !runs.is_empty() {
        page.section("Agents", "accent");
        for run in runs {
            let inner = page.inner();
            page.gap();
            page.entry(
                PageEntry::Run(run.task_id.clone()),
                workflow_run_rows(run, inner, now_ms),
            );
        }
    }
    page.section("Output", "accent");
    if workflow.output.trim().is_empty() {
        page.note("  (no output yet)", "dim");
    } else {
        let width = page.width;
        for line in workflow.output.lines() {
            match line.strip_prefix("## phase:") {
                Some(phase) => {
                    page.gap();
                    page.line(text::line(vec![text::span(
                        theme::fg("accent").add_modifier(Modifier::BOLD),
                        format!("▸ {}", sanitize_single_line(phase.trim())),
                    )]));
                }
                None => page.rows(text_rows(line, theme::fg("text"), 2, width)),
            }
        }
    }
    page.gap();
    page.line(text::line(vec![text::span(
        theme::fg("dim"),
        if workflow.is_active() {
            "n/p pick a run · enter read what it did · x stop · r refresh"
        } else {
            "n/p pick a run · enter read what it did · r refresh"
        },
    )]));
}

/// A background shell process started by `bash`: its command, status, working directory, and
/// buffered output tail.
fn process_page(page: &mut Page, process: &crate::tui::BackgroundProcessSnapshot, now_ms: u64) {
    let (glyph, color, state) = match process.status {
        crate::tui::BackgroundProcessStatus::Running => ("●", "accent", "running".to_owned()),
        crate::tui::BackgroundProcessStatus::Exited if process.timed_out => {
            ("✗", "error", "timed out".to_owned())
        }
        crate::tui::BackgroundProcessStatus::Exited => match process.exit_code {
            Some(0) | None => ("✓", "success", "exited (0)".to_owned()),
            Some(code) => ("✗", "error", format!("exited ({code})")),
        },
    };
    page.line(title_line(
        glyph,
        color,
        &crate::tui::process_title(process),
    ));
    let mut facts = vec!["background shell".to_owned(), state];
    facts.push(
        elapsed(Some(process.started_at_ms), process.ended_at_ms, now_ms)
            .unwrap_or_else(|| format_elapsed(process.elapsed_ms(now_ms) / 1_000)),
    );
    page.line(muted_line(facts.join(" · ")));
    if !process.working_directory.trim().is_empty() {
        page.line(muted_line(format!("in {}", process.working_directory)));
    }
    page.section("Command", "accent");
    let width = page.width;
    page.rows(text_rows(&process.command, theme::fg("text"), 2, width));
    page.section("Output", "accent");
    if process.output_preview.trim().is_empty() {
        page.note(
            if process.is_running() {
                "  (no output yet)"
            } else {
                "  (no output)"
            },
            "dim",
        );
    } else {
        page.rows(text_rows(
            process.output_preview.trim_end(),
            theme::fg("text"),
            2,
            width,
        ));
    }
    page.gap();
    page.line(text::line(vec![text::span(
        theme::fg("dim"),
        if process.is_running() {
            "x stop process · r refresh · esc back"
        } else {
            "r refresh · esc back"
        },
    )]));
}

/// A team session: the shared tasks it owns, then what it did, read from the conversation it
/// saved, the way an agent's history reads.
fn team_page(page: &mut Page, app: &App, session: &TeamSession, _now_ms: u64) {
    let working = session.status == crate::runtime::TeamSessionStatus::Working;
    page.line(title_line(
        if working { "●" } else { "○" },
        if working { "accent" } else { "muted" },
        &crate::tui::team_session_label(session),
    ));
    let read = app.team_histories.get(&session.id);
    // Whether it works now, which team it belongs to, and how many messages it has saved.
    let mut facts = vec![if working { "working" } else { "idle" }.to_owned()];
    if let Some(team) = &app.team_name {
        facts.push(format!("team {team}"));
    }
    if let Some(read) = read.filter(|read| read.history.loaded) {
        facts.push(plural(read.messages as u64, "message"));
    }
    page.line(muted_line(facts.join(" · ")));
    if let Some(workspace) = &session.workspace {
        page.line(muted_line(format!("in {workspace}")));
    }

    let owns = |owner: &str| owner == session.id || Some(owner) == session.name.as_deref();
    let tasks = app
        .team_tasks
        .iter()
        .filter(|task| task.owner.as_deref().is_some_and(owns))
        .collect::<Vec<_>>();
    if !tasks.is_empty() {
        page.section("Tasks", "accent");
        for task in tasks {
            let (glyph, color) = match task.status.as_str() {
                "completed" => ("✓", "success"),
                "in_progress" => ("▸", "accent"),
                "blocked" => ("!", "warning"),
                _ => ("○", "dim"),
            };
            page.line(text::line(vec![
                text::plain("  "),
                text::span(theme::fg(color), format!("{glyph} ")),
                text::span(theme::fg("text"), sanitize_single_line(&task.title)),
                text::span(
                    theme::fg("muted"),
                    format!(" · {}", task.status.replace('_', " ")),
                ),
            ]));
        }
    }

    if let Some(error) = read.and_then(|read| read.history.error.as_deref()) {
        page.record_diagnostic(error);
        page.gap();
        page.note(
            &format!(
                "What the session did could not be read: {}",
                sanitize_single_line(error)
            ),
            "warning",
        );
    }
    match read.filter(|read| read.history.loaded) {
        Some(read) if !read.history.entries.is_empty() => {
            if read.earlier {
                page.gap();
                page.line(text::line(vec![text::span(
                    theme::fg("dim").add_modifier(Modifier::ITALIC),
                    "… earlier messages are left out",
                )]));
            }
            history_rows(page, app, &read.history, &HistoryEnd::default());
        }
        Some(_) => {
            page.gap();
            page.note("This session has saved no messages yet.", "dim");
        }
        None if read.is_some_and(|read| read.history.error.is_some()) => {}
        None => {
            page.gap();
            page.note("Reading what the session did…", "dim");
        }
    }
    page.gap();
    page.line(text::line(vec![text::span(
        theme::fg("dim"),
        "n/p step through · enter open · s steer · f follow up · r read again",
    )]));
}

/// One run a workflow started, on the workflow's page.
fn workflow_run_rows(
    run: &BackgroundSubagentSnapshot,
    width: usize,
    now_ms: u64,
) -> Vec<Line<'static>> {
    let (glyph, color) = run_glyph(run.status);
    let mut facts = vec![run_state(run.status).to_owned()];
    if let Some(elapsed) = elapsed(Some(run.started_at_ms), run.ended_at_ms, now_ms) {
        facts.push(elapsed);
    }
    let mut rows = vec![text::line(vec![
        text::span(
            theme::fg(color).add_modifier(Modifier::BOLD),
            format!("{glyph} "),
        ),
        text::span(theme::fg("text"), sanitize_single_line(&run_title(run))),
        text::span(theme::fg("muted"), format!(" · {}", facts.join(" · "))),
    ])];
    for step in &run.steps {
        if step.status == SubagentStepStatus::Running
            && let Some(activity) = step.activity.as_deref()
        {
            rows.push(text::line(vec![
                text::plain("  "),
                text::span(
                    theme::fg("dim").add_modifier(Modifier::ITALIC),
                    clip(
                        &format!("↳ {}", sanitize_single_line(activity)),
                        width.saturating_sub(2),
                    ),
                ),
            ]));
        }
    }
    rows
}
