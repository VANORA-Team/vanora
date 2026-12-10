//! The agents sidebar and the agent page: what they list for runs, agents and workflow cells,
//! how the keys and the mouse select, open, steer and stop, where the sidebar paints, and how the
//! page reads, shows and steps through what an agent did.

use super::*;
use crate::runtime::{
    BackgroundSubagentKind, BackgroundSubagentSnapshot, BackgroundSubagentStatus,
    SubagentHistoryEntry, SubagentHistoryEvent, SubagentHistoryPage, SubagentStepSnapshot,
    SubagentStepStatus, SubagentToolCall, SubagentToolStatus, WorkflowRunSnapshot,
};

use crate::tui::PageEntry;

const NOW: u64 = 1_000_000;

fn step(agent: &str, status: SubagentStepStatus, activity: Option<&str>) -> SubagentStepSnapshot {
    SubagentStepSnapshot {
        id: format!("step-{agent}"),
        agent: agent.to_owned(),
        prompt: format!("{agent} the parser change\nwith details"),
        cwd: None,
        owns: Vec::new(),
        status,
        model: Some("gpt-5".to_owned()),
        model_source: Some("role".to_owned()),
        branch: None,
        output: (status == SubagentStepStatus::Completed).then(|| "All **green**.".to_owned()),
        error: (status == SubagentStepStatus::Failed).then(|| "tests failed".to_owned()),
        started_at_ms: (status != SubagentStepStatus::Pending).then_some(NOW - 45_000),
        ended_at_ms: status.is_terminal().then_some(NOW - 15_000),
        activity: activity.map(str::to_owned),
        log: vec![
            "▸ read src/parser.rs".to_owned(),
            "“Looking at the parser first”".to_owned(),
        ],
        turns: 3,
        tool_calls: 5,
        tokens: 12_400,
        value: None,
        last_progress_at_ms: None,
        history_revision: 0,
    }
}

fn run(
    task_id: &str,
    kind: BackgroundSubagentKind,
    status: BackgroundSubagentStatus,
    steps: Vec<SubagentStepSnapshot>,
    started_at_ms: u64,
) -> BackgroundSubagentSnapshot {
    BackgroundSubagentSnapshot {
        task_id: task_id.to_owned(),
        parent_session_id: None,
        kind,
        status,
        steps,
        output: None,
        error: None,
        started_at_ms,
        ended_at_ms: (!crate::tui::run_is_active(status)).then_some(started_at_ms + 60_000),
        origin: None,
    }
}

fn entry(seq: u64, turn: u32, event: SubagentHistoryEvent) -> SubagentHistoryEntry {
    SubagentHistoryEntry {
        seq,
        revision: seq,
        at_ms: NOW - 40_000 + seq * 1_000,
        turn,
        event,
    }
}

fn tool(id: &str, status: SubagentToolStatus, output: &str) -> SubagentHistoryEvent {
    SubagentHistoryEvent::Tool(SubagentToolCall {
        id: id.to_owned(),
        name: "bash".to_owned(),
        input: serde_json::json!({ "command": format!("cargo test {id}") }),
        status,
        output: Some(output.to_owned()),
        output_truncated: false,
        details: None,
        ended_at_ms: (status != SubagentToolStatus::Running).then_some(NOW - 20_000),
        duration_ms: (status != SubagentToolStatus::Running).then_some(1_500),
    })
}

/// What the solo fixer did: its task, a turn with reasoning, a reply and a finished command, and
/// a second turn running another.
fn fixer_history() -> SubagentHistoryPage {
    let long_output = (1..=30)
        .map(|line| format!("test case_{line} ... ok"))
        .collect::<Vec<_>>()
        .join("\n");
    let entries = vec![
        entry(
            1,
            0,
            SubagentHistoryEvent::Prompt {
                text: "fixer the parser change".to_owned(),
            },
        ),
        entry(
            2,
            1,
            SubagentHistoryEvent::Turn {
                ended_at_ms: Some(NOW - 30_000),
                tokens: 2_400,
                stop_reason: Some("toolUse".to_owned()),
                error: None,
            },
        ),
        entry(
            3,
            1,
            SubagentHistoryEvent::Thinking {
                text: "first thought\nsecond thought\nthird thought\nfourth thought".to_owned(),
                redacted: false,
            },
        ),
        entry(
            4,
            1,
            SubagentHistoryEvent::Reply {
                text: "Running the **parser** tests.".to_owned(),
            },
        ),
        entry(
            5,
            1,
            tool("parser", SubagentToolStatus::Completed, &long_output),
        ),
        entry(
            6,
            2,
            SubagentHistoryEvent::Turn {
                ended_at_ms: None,
                tokens: 0,
                stop_reason: None,
                error: None,
            },
        ),
        entry(
            7,
            2,
            SubagentHistoryEvent::Prompt {
                text: "also check the lexer".to_owned(),
            },
        ),
        entry(
            8,
            2,
            tool("lexer", SubagentToolStatus::Running, "Compiling"),
        ),
    ];
    SubagentHistoryPage {
        task_id: "solo".to_owned(),
        step: 0,
        revision: 8,
        first_seq: 1,
        dropped: 0,
        entries,
        more: false,
    }
}

fn page_text(app: &App, key: &AgentKey, width: usize) -> String {
    crate::tui::widgets::agent_page::agent_page(app, key, width, NOW)
        .lines
        .iter()
        .map(crate::tui::line_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Lay the open page out the way a frame does, so the page keys know where its entries are.
fn lay_out_page(app: &mut App, width: usize, rows: usize) {
    let key = app.agent_view.clone().expect("a page is open");
    let page = crate::tui::widgets::agent_page::agent_page(app, &key, width, NOW);
    let frame = crate::tui::AgentPageFrame {
        view: Some(key),
        total: page.lines.len(),
        rows,
        first_screen_row: 1,
        entries: page.entries,
    };
    app.adopt_agent_page_frame(Some(frame));
}

/// A batch with a working and a finished agent, a single working agent, and a finished run.
fn agents_app() -> App {
    init_test_theme();
    let mut app = test_app();
    app.subagent_runs = vec![
        run(
            "old",
            BackgroundSubagentKind::Single,
            BackgroundSubagentStatus::Completed,
            vec![step("docs", SubagentStepStatus::Completed, None)],
            NOW - 600_000,
        ),
        run(
            "batch",
            BackgroundSubagentKind::Parallel,
            BackgroundSubagentStatus::Running,
            vec![
                step(
                    "reviewer",
                    SubagentStepStatus::Running,
                    Some("bash cargo test"),
                ),
                step("tester", SubagentStepStatus::Completed, None),
            ],
            NOW - 90_000,
        ),
        run(
            "solo",
            BackgroundSubagentKind::Single,
            BackgroundSubagentStatus::Running,
            vec![step(
                "fixer",
                SubagentStepStatus::Running,
                Some("edit src/lib.rs"),
            )],
            NOW - 30_000,
        ),
    ];
    app.workflow_runs = vec![WorkflowRunSnapshot {
        id: "wf-3".to_owned(),
        title: None,
        started_at_ms: NOW - 12_000,
        queued: false,
        running: true,
        failed: false,
        cancelled: false,
        elapsed_ms: 12_000,
        output: "## phase: review\n## phase: merge\n".to_owned(),
    }];
    app
}

fn texts(rows: &[crate::tui::widgets::agents::SidebarRow]) -> Vec<String> {
    rows.iter()
        .map(|row| crate::tui::line_text(&row.line))
        .collect()
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn the_sidebar_lists_runs_newest_first_with_their_agents_and_what_they_do() {
    let app = agents_app();
    let rows = crate::tui::widgets::agents::sidebar_rows(&app, 44, NOW);
    let texts = texts(&rows);
    let at = |needle: &str| {
        texts
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} in {texts:#?}"))
    };
    // The work still going comes first, newest first, under a header that counts it: the two
    // runs and the workflow cell, with its last phase.
    assert_eq!(at("RUNNING"), 0, "{texts:#?}");
    assert!(
        texts[at("RUNNING")].trim_end().ends_with(" 3"),
        "{texts:#?}"
    );
    assert!(at("fixer: fixer the parser change") < at("batch 2 agents"));
    assert!(at("batch 2 agents") < at("◆ Workflow · merge"));
    assert!(
        !texts.iter().any(|row| row.contains("wf-3")),
        "internal workflow run IDs stay out of the sidebar: {texts:#?}"
    );
    // A single agent's activity sits under its run; a batch lists its agents in a tree and says
    // how many of them are done.
    assert!(texts[at("fixer:") + 1].contains("↳ edit src/lib.rs"));
    assert!(
        texts[at("batch 2 agents")]
            .trim_end()
            .ends_with("1/2 1m 30s"),
        "{texts:#?}"
    );
    assert!(texts[at("batch 2 agents") + 1].contains("├ ▸ ● reviewer"));
    assert!(texts[at("├ ▸ ● reviewer") + 1].contains("│   ↳ bash cargo test"));
    assert!(texts[at("├ ▸ ● reviewer") + 2].contains("└ ▸ ✓ tester"));
    // An agent that opens its conversation in place leads with a chevron; a run of several
    // agents leaves the column blank, so the glyphs line up.
    assert!(texts[at("fixer:")].starts_with(" ▸ ● fixer"), "{texts:#?}");
    assert!(
        texts[at("batch 2 agents")].starts_with("   ● batch"),
        "{texts:#?}"
    );
    // Elapsed time sits at the right edge of each run and agent.
    assert!(
        texts[at("fixer:")].trim_end().ends_with("30s"),
        "{texts:#?}"
    );
    assert!(texts[at("├ ▸ ● reviewer")].trim_end().ends_with("45s"));
    // What finished follows under its own header, one row a run.
    assert!(at("◆ Workflow") < at("FINISHED"));
    assert!(
        texts[at("FINISHED")].trim_end().ends_with(" 1"),
        "{texts:#?}"
    );
    assert_eq!(at("docs: docs the parser change"), at("FINISHED") + 1);
    assert_eq!(texts.len(), at("FINISHED") + 2, "{texts:#?}");
    // Every agent row maps back to its entry, and headers map to none.
    assert_eq!(
        rows[at("├ ▸ ● reviewer")].key,
        Some(AgentKey::Step {
            task_id: "batch".to_owned(),
            index: 0
        })
    );
    assert_eq!(rows[at("RUNNING")].key, None);
    assert_eq!(rows[at("FINISHED")].key, None);
    // No blank row opens the list.
    assert!(!texts[0].trim().is_empty());
}

#[test]
fn an_empty_sidebar_says_where_runs_come_from() {
    init_test_theme();
    let app = test_app();
    let texts = texts(&crate::tui::widgets::agents::sidebar_rows(&app, 40, NOW));
    assert_eq!(texts[0].trim(), "Nothing running");
    assert!(
        texts.iter().any(|row| row.contains("/team join")),
        "it says how to work with other sessions: {texts:#?}"
    );
}

#[test]
fn the_sidebar_paints_beside_the_conversation_while_a_run_works() {
    let mut app = agents_app();
    assert!(crate::tui::subagent_sidebar_visible(&app, 120));
    assert!(!crate::tui::subagent_sidebar_visible(&app, 90));
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(140, 30)).expect("test terminal");
    let mut frame = terminal.get_frame();
    let rows = draw(&app, &[], 0, &mut frame, ImageProtocol::Off);
    let buffer = frame.buffer_mut().clone();
    let area = rows.sidebar.area.expect("the sidebar painted");
    let viewport = crate::tui::draw::frame_viewport(Rect::new(0, 0, 140, 30));
    assert_eq!(area.width, 40);
    assert_eq!(area.x, viewport.right() - area.width);
    let title: String = (area.x..area.x + area.width)
        .map(|x| buffer[(x, area.y)].symbol().to_owned())
        .collect();
    // The title carries no glyph a terminal may draw wider than its width.
    assert!(title.contains("─ Agents · 2 working"), "{title}");
    // A press on a painted row finds its entry.
    let (row, entry) = rows.sidebar.rows[0].clone();
    assert_eq!(rows.sidebar.entry_at(area.x + 2, row), Some(&entry));
    assert_eq!(rows.sidebar.entry_at(area.x - 1, row), None);

    for run in &mut app.subagent_runs {
        run.status = BackgroundSubagentStatus::Completed;
    }
    assert!(crate::tui::subagent_sidebar_visible(&app, 140));

    // A workflow can keep the sidebar visible between agents or while queued.
    app.workflow_runs[0].running = false;
    app.workflow_runs[0].queued = true;
    assert!(crate::tui::subagent_sidebar_visible(&app, 140));
    app.workflow_runs[0].queued = false;
    assert!(!crate::tui::subagent_sidebar_visible(&app, 140));

    let _ = app.focus_agents();
    app.blur_agents();
    assert!(crate::tui::subagent_sidebar_visible(&app, 140));
}

#[test]
fn the_sidebar_leaves_the_transcript_scrollbar_its_own_column() {
    init_test_theme();
    let mut app = agents_app();
    app.scrollbar_mode = preferences::ScrollbarMode::Always;
    for line in 0..60 {
        app.transcript.push_str(&format!("history line {line}\n"));
    }
    let (_, drawn) = draw_rows(&app, &[], 140, 30);
    let buffer = draw_frame_buffer(&app, &[], 140, 30);
    let sidebar = drawn.sidebar.area.expect("the sidebar painted");
    let viewport = crate::tui::draw::frame_viewport(Rect::new(0, 0, 140, 30));
    assert_eq!(
        sidebar.x,
        viewport.x + crate::tui::draw::main_column_width(&app, 140, viewport.width),
        "the sidebar opens where the transcript column ends"
    );
    let scrollbar = drawn
        .transcript
        .scrollbar
        .expect("the overflow draws a track");
    assert_eq!(
        scrollbar.column,
        sidebar.x - 1,
        "the track keeps the transcript's right edge instead of the frame's"
    );
    assert!(
        !scrollbar.hovered(sidebar.x, scrollbar.first_row),
        "a press on the sidebar is not a press on the track"
    );
    // The track really is painted in that column, thumb and all, on every row of the window.
    let track: String = (0..scrollbar.rows)
        .map(|offset| buffer[(scrollbar.column, scrollbar.first_row + offset)].symbol())
        .collect();
    assert!(
        track.chars().all(|glyph| glyph == '│' || glyph == '┃'),
        "the track and its thumb own the column: {track}"
    );
    assert!(
        track.contains('┃'),
        "the overflow puts a thumb on the track: {track}"
    );
    // The frame's last column belongs to the sidebar's border, which must never carry the thumb;
    // its top row is the block's corner rather than a side.
    let border: String = (0..scrollbar.rows)
        .map(|offset| buffer[(139, scrollbar.first_row + offset)].symbol())
        .collect();
    assert!(
        !border.contains('┃') && !border.contains('█'),
        "the sidebar's right border carries no thumb: {border}"
    );
}

#[test]
fn scrolling_an_agent_page_shows_its_scrollbar_beside_the_sidebar() {
    let mut app = agents_app();
    app.open_agent(AgentKey::Run("solo".to_owned()));
    app.apply_agent_history("solo".to_owned(), 0, Ok(fixer_history()));
    app.agent_page.expand_all = true;
    app.scrollbar_mode = preferences::ScrollbarMode::Auto;

    let (_, mut initial) = draw_rows(&app, &[], 140, 24);
    assert!(initial.document_rows > initial.painted_rows);
    assert!(initial.transcript.scrollbar.is_none());
    app.adopt_agent_page_frame(initial.agent_page.clone());
    let mut painted = conversation::PaintedScroll::default();
    conversation::after_frame(&mut app, &mut initial, &mut painted);

    conversation::transcript_wheel(&mut app, mouse_event(MouseEventKind::ScrollUp, 3, 10));
    let now = Instant::now();
    assert!(conversation::track_scroll(&mut app, &mut painted, now));
    let (_, drawn) = draw_rows(&app, &[], 140, 24);
    let sidebar = drawn.sidebar.area.expect("the sidebar painted");
    let scrollbar = drawn
        .transcript
        .scrollbar
        .expect("the page showed its track");
    assert_eq!(scrollbar.column, sidebar.x - 1);
    assert_eq!(scrollbar.scroll, TranscriptScroll::Preview);
    app.adopt_agent_page_frame(drawn.agent_page.clone());

    let thumb_row = scrollbar.first_row + scrollbar.thumb_start;
    let press = mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        thumb_row,
        scrollbar.column,
    );
    conversation::press(&mut app, &drawn, press, now);
    assert!(app.transcript_scrollbar_drag);
    assert!(app.agent_page.focus.is_none());
    let drag = mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        scrollbar.first_row + scrollbar.rows - 1,
        scrollbar.column,
    );
    assert!(conversation::drag(&mut app, &drawn, drag, now));
    assert_eq!(app.sidebar_preview_scroll_from_bottom, 0);
}

#[test]
fn keys_walk_the_entries_and_open_the_agent_page() {
    let mut app = agents_app();
    let focus = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        80,
    );
    // Focusing refreshes the workflow cells the sidebar lists.
    assert!(matches!(
        focus,
        Action::Subagent(SessionSettingRequest::Workflows)
    ));
    assert!(app.sidebar_focused);
    assert_eq!(app.selected_agent(), Some(AgentKey::Run("solo".to_owned())));
    handle_key(&mut app, key(KeyCode::Down), 80);
    handle_key(&mut app, key(KeyCode::Down), 80);
    assert_eq!(
        app.selected_agent(),
        Some(AgentKey::Step {
            task_id: "batch".to_owned(),
            index: 0
        })
    );
    // What finished is last.
    handle_key(&mut app, key(KeyCode::End), 80);
    assert_eq!(app.selected_agent(), Some(AgentKey::Run("old".to_owned())));
    handle_key(&mut app, key(KeyCode::Up), 80);
    assert_eq!(
        app.selected_agent(),
        Some(AgentKey::Workflow("wf-3".to_owned()))
    );
    handle_key(&mut app, key(KeyCode::Home), 80);
    handle_key(&mut app, key(KeyCode::Enter), 80);
    assert_eq!(app.agent_view, Some(AgentKey::Run("solo".to_owned())));
    // The page follows `]` to the next agent and keeps the keys.
    handle_key(&mut app, key(KeyCode::Char(']')), 80);
    assert_eq!(app.agent_view, Some(AgentKey::Run("batch".to_owned())));
    handle_key(&mut app, key(KeyCode::Esc), 80);
    assert_eq!(app.agent_view, None);
    assert!(app.sidebar_focused);
    handle_key(&mut app, key(KeyCode::Esc), 80);
    assert!(!app.sidebar_focused);
}

#[test]
fn stopping_a_run_takes_a_second_press() {
    let mut app = agents_app();
    app.focus_agents();
    let first = handle_key(&mut app, key(KeyCode::Char('x')), 80);
    assert!(matches!(first, Action::None));
    assert!(
        app.status.starts_with("Press x again to stop fixer"),
        "{}",
        app.status
    );
    let Action::Subagent(SessionSettingRequest::StopSubagent { task_id }) =
        handle_key(&mut app, key(KeyCode::Char('x')), 80)
    else {
        panic!("the second press stops the run");
    };
    assert_eq!(task_id, "solo");

    // A finished run has nothing to stop.
    handle_key(&mut app, key(KeyCode::End), 80);
    assert_eq!(app.selected_agent(), Some(AgentKey::Run("old".to_owned())));
    handle_key(&mut app, key(KeyCode::Char('x')), 80);
    assert_eq!(app.status, "The subagent run is already completed");
}

#[test]
fn steering_addresses_the_composer_to_the_run() {
    let mut app = agents_app();
    app.focus_agents();
    handle_key(&mut app, key(KeyCode::Char('f')), 80);
    let steer = app
        .subagent_steer
        .clone()
        .expect("the composer is addressed to the run");
    assert_eq!(
        steer.target,
        crate::tui::SteerTarget::Run("solo".to_owned())
    );
    assert!(steer.follow_up);
    assert!(!app.sidebar_focused);
    let placeholder = crate::tui::line_text(&widgets::composer::placeholder_row(&app, 80));
    assert!(
        placeholder.contains("Follow up fixer: fixer the parser change · Esc cancel"),
        "{placeholder}"
    );
    handle_key(&mut app, key(KeyCode::Esc), 80);
    assert_eq!(app.subagent_steer, None);

    // A finished run takes no messages.
    app.focus_agents();
    app.select_agent(AgentKey::Run("old".to_owned()));
    handle_key(&mut app, key(KeyCode::Char('s')), 80);
    assert_eq!(app.subagent_steer, None);
    assert!(app.status.contains("completed"), "{}", app.status);
}

#[test]
fn before_its_history_arrives_the_page_shows_the_agents_summary() {
    let app = agents_app();
    let reviewer = AgentKey::Step {
        task_id: "batch".to_owned(),
        index: 0,
    };
    let text = page_text(&app, &reviewer, 80);
    assert!(text.contains("● reviewer"), "{text}");
    assert!(
        text.contains("agent 1 of 2 in batch 2 agents: reviewer the parser change"),
        "{text}"
    );
    assert!(
        text.contains("batch · working · 45s · gpt-5 (role) · 3 turns · 5 tool calls · 12k tokens"),
        "{text}"
    );
    assert!(text.contains("Reading what the agent did…"), "{text}");
    assert!(text.contains("bash cargo test"), "{text}");
    assert!(text.contains("▸ read src/parser.rs"), "{text}");
    assert!(
        !text.contains("tester"),
        "a step's page shows only that agent: {text}"
    );

    // A read that failed says so, and the summary stays.
    let mut failed = agents_app();
    failed.apply_agent_history(
        "batch".to_owned(),
        0,
        Err("unknown command get_subagent_history".to_owned()),
    );
    let text = page_text(&failed, &reviewer, 80);
    assert!(
        text.contains("could not be read: unknown command get_subagent_history"),
        "{text}"
    );

    let gone = page_text(&app, &AgentKey::Run("missing".to_owned()), 80);
    assert!(gone.contains("no longer listed"));
}

#[test]
fn an_agents_history_shows_its_turns_messages_reasoning_and_tool_calls() {
    let mut app = agents_app();
    app.apply_agent_history("solo".to_owned(), 0, Ok(fixer_history()));
    let solo = AgentKey::Run("solo".to_owned());
    let text = page_text(&app, &solo, 90);
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} in\n{text}"))
    };
    // The first message is the task; a later one is a message the agent received.
    assert!(at("› Task") < at("── turn 1 · 8s · 2.4k tokens"));
    assert!(at("› Message") > at("── turn 2 · working"));
    assert!(text.contains("also check the lexer"));
    // Reasoning folds to its first rows.
    assert!(text.contains("✻ Thinking"));
    assert!(text.contains("second thought"));
    assert!(!text.contains("fourth thought"), "{text}");
    // A reply renders as markdown.
    assert!(text.contains("Running the parser tests."), "{text}");
    // Tool calls are the transcript's cards, folded to a preview of their output.
    assert!(text.contains("cargo test parser"), "{text}");
    assert!(text.contains("test case_30 ... ok"), "{text}");
    assert!(!text.contains("test case_1 ... ok"), "{text}");
    assert!(text.contains("enter to expand"), "{text}");
    assert!(text.contains("cargo test lexer"), "{text}");

    // Opened, the card shows the whole output and the reasoning all its lines.
    app.agent_page.toggled.insert(PageEntry::History(5));
    app.agent_page.toggled.insert(PageEntry::History(3));
    let open = page_text(&app, &solo, 90);
    assert!(open.contains("test case_1 ... ok"), "{open}");
    assert!(open.contains("fourth thought"), "{open}");

    // Every entry but the turn rules can be stepped to, in order.
    let entries = crate::tui::widgets::agent_page::agent_page(&app, &solo, 90, NOW).entries;
    assert_eq!(
        entries
            .iter()
            .map(|(entry, ..)| entry.clone())
            .collect::<Vec<_>>(),
        [1, 3, 4, 5, 7, 8].map(PageEntry::History)
    );
    assert!(entries.windows(2).all(|pair| pair[0].2 <= pair[1].1));
}

#[test]
fn a_finished_agents_last_reply_is_its_result() {
    let mut app = agents_app();
    let mut history = fixer_history();
    history.task_id = "old".to_owned();
    history.entries.truncate(5);
    history.entries.push(entry(
        6,
        1,
        SubagentHistoryEvent::Reply {
            text: "All **green**.".to_owned(),
        },
    ));
    app.apply_agent_history("old".to_owned(), 0, Ok(history));
    let text = page_text(&app, &AgentKey::Run("old".to_owned()), 90);
    assert!(text.contains("  ✓ Result\n  All green."), "{text}");
    assert_eq!(
        text.matches("All green.").count(),
        1,
        "the result shows once: {text}"
    );
}

#[test]
fn the_page_reads_an_agents_history_as_it_changes() {
    let mut app = agents_app();
    let start = Instant::now();
    assert!(
        app.agent_history_request(start).is_none(),
        "no page is open"
    );
    app.open_agent(AgentKey::Run("solo".to_owned()));
    let Some(SessionSettingRequest::SubagentHistory {
        task_id,
        step,
        after,
    }) = app.agent_history_request(start)
    else {
        panic!("the page reads the agent's whole history first");
    };
    assert_eq!((task_id.as_str(), step, after), ("solo", 0, None));
    assert!(
        app.agent_history_request(start).is_none(),
        "one read at a time"
    );
    app.apply_agent_history("solo".to_owned(), 0, Ok(fixer_history()));
    assert!(app.agent_history_request(start).is_none(), "up to date");

    // The run list says the history moved: read what changed since.
    app.subagent_runs[2].steps[0].history_revision = 9;
    assert!(matches!(
        app.agent_history_request(start),
        Some(SessionSettingRequest::SubagentHistory { after: Some(8), .. })
    ));
    let mut next = fixer_history();
    next.revision = 9;
    next.entries = vec![SubagentHistoryEntry {
        revision: 9,
        ..entry(8, 2, tool("lexer", SubagentToolStatus::Completed, "ok"))
    }];
    app.apply_agent_history("solo".to_owned(), 0, Ok(next));
    let history = app.viewed_agent_history().expect("the history is held");
    assert_eq!(history.entries.len(), 8, "the call changed in place");
    assert!(matches!(
        &history.entries[7].event,
        SubagentHistoryEvent::Tool(call) if call.status == SubagentToolStatus::Completed
    ));

    // A working agent is read again now and then, for the output a command prints.
    assert!(app.agent_history_request(start).is_none());
    assert!(
        app.agent_history_request(start + Duration::from_secs(2))
            .is_some()
    );

    // A read the history dropped entries for leaves the held ones in step.
    let mut trimmed = fixer_history();
    trimmed.first_seq = 4;
    trimmed.dropped = 3;
    trimmed.entries.clear();
    app.apply_agent_history("solo".to_owned(), 0, Ok(trimmed));
    let history = app.viewed_agent_history().unwrap();
    assert_eq!(history.entries.first().map(|entry| entry.seq), Some(4));
    assert_eq!(history.dropped, 3);

    // The histories of runs that are gone are let go.
    app.handle_worker_event(UiEvent::SubagentRuns(Vec::new()));
    assert!(app.agent_histories.is_empty());
}

#[test]
fn page_keys_step_through_entries_open_them_and_go_up() {
    let mut app = agents_app();
    app.focus_agents();
    let reviewer = AgentKey::Step {
        task_id: "batch".to_owned(),
        index: 0,
    };
    app.open_agent(reviewer.clone());
    let mut history = fixer_history();
    history.task_id = "batch".to_owned();
    app.apply_agent_history("batch".to_owned(), 0, Ok(history));
    lay_out_page(&mut app, 90, 200);

    // n lands on the first entry in view, then steps on; p steps back.
    handle_key(&mut app, key(KeyCode::Char('n')), 80);
    assert_eq!(app.agent_page.focus, Some(PageEntry::History(1)));
    handle_key(&mut app, key(KeyCode::Tab), 80);
    handle_key(&mut app, key(KeyCode::Tab), 80);
    handle_key(&mut app, key(KeyCode::Char('n')), 80);
    assert_eq!(app.agent_page.focus, Some(PageEntry::History(5)));
    handle_key(&mut app, key(KeyCode::Char('p')), 80);
    assert_eq!(app.agent_page.focus, Some(PageEntry::History(4)));

    // Enter opens the focused entry in place, and closes it again.
    handle_key(&mut app, key(KeyCode::Enter), 80);
    assert!(app.agent_page.is_expanded(&PageEntry::History(4)));
    assert!(app.agent_page.keep_top);
    handle_key(&mut app, key(KeyCode::Enter), 80);
    assert!(!app.agent_page.is_expanded(&PageEntry::History(4)));

    // e opens every entry at once.
    handle_key(&mut app, key(KeyCode::Char('e')), 80);
    assert!(app.agent_page.is_expanded(&PageEntry::History(8)));

    // Esc lets go of the entry, then goes up to the run, on the agent it came from.
    handle_key(&mut app, key(KeyCode::Esc), 80);
    assert_eq!(app.agent_page.focus, None);
    assert_eq!(app.agent_view, Some(reviewer));
    handle_key(&mut app, key(KeyCode::Esc), 80);
    assert_eq!(app.agent_view, Some(AgentKey::Run("batch".to_owned())));
    assert_eq!(app.agent_page.focus, Some(PageEntry::Agent(0)));

    // On the run's overview, Enter opens the focused agent's history.
    lay_out_page(&mut app, 90, 200);
    handle_key(&mut app, key(KeyCode::Char('n')), 80);
    assert_eq!(app.agent_page.focus, Some(PageEntry::Agent(1)));
    handle_key(&mut app, key(KeyCode::Enter), 80);
    assert_eq!(
        app.agent_view,
        Some(AgentKey::Step {
            task_id: "batch".to_owned(),
            index: 1
        })
    );
    assert_eq!(app.agent_page.focus, None, "a new page starts afresh");
}

#[test]
fn a_batchs_overview_lists_its_agents_and_result() {
    let mut app = agents_app();
    app.subagent_runs[1].output = Some("Combined: **2** agents".to_owned());
    let text = page_text(&app, &AgentKey::Run("batch".to_owned()), 90);
    assert!(
        text.contains("● batch 2 agents: reviewer the parser change"),
        "{text}"
    );
    assert!(
        text.contains("batch · working · 1m 30s · 2 agents"),
        "{text}"
    );
    assert!(
        !text.contains("2 agents · batch"),
        "the internal task ID stays off the overview header: {text}"
    );
    assert!(
        text.contains("● reviewer · working · 45s · gpt-5 (role) · 3 turns"),
        "{text}"
    );
    assert!(text.contains("↳ bash cargo test"), "{text}");
    assert!(text.contains("✓ tester · completed"), "{text}");
    assert!(text.contains("✓ All **green**."), "{text}");
    assert!(text.contains("Combined: 2 agents"), "{text}");
    let entries = crate::tui::widgets::agent_page::agent_page(
        &app,
        &AgentKey::Run("batch".to_owned()),
        90,
        NOW,
    )
    .entries;
    assert_eq!(entries.len(), 2);
}

#[test]
fn the_agents_overview_copies_the_error_behind_its_preview() {
    let mut app = agents_app();
    let error = "Validation failed\nDetails outside the preview";
    app.subagent_runs[1].steps[1].error = Some(error.to_owned());
    let key = AgentKey::Run("batch".to_owned());
    let text = page_text(&app, &key, 90);
    assert!(text.contains("Validation failed"));
    assert!(!text.contains("Details outside the preview"));
    app.open_agent(key);

    let backend = ratatui::backend::TestBackend::new(90, 26);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let rows = draw(&app, &[], 0, frame, ImageProtocol::Off);
            let feedback = crate::tui::feedback::draw(frame, &app, 0, &rows).unwrap();
            assert_eq!(feedback.text, error);
        })
        .unwrap();
}

#[test]
fn a_workflows_runs_are_listed_under_it() {
    let mut app = agents_app();
    app.subagent_runs[2].origin = Some("wf-3".to_owned());
    let texts = texts(&crate::tui::widgets::agents::sidebar_rows(&app, 44, NOW));
    let at = |needle: &str| {
        texts
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} in {texts:#?}"))
    };
    assert!(at("◆ Workflow") < at("fixer: fixer the parser change"));
    assert!(
        !texts.iter().any(|row| row.contains("wf-3")),
        "no internal workflow IDs in the sidebar: {texts:#?}"
    );
    assert!(
        texts[at("fixer:")].starts_with("   ▸ ● "),
        "indented under its workflow: {texts:#?}"
    );
    assert!(
        texts[at("fixer:") + 1].starts_with("     ↳ edit src/lib.rs"),
        "{texts:#?}"
    );
    // The keys walk the sidebar in the order it shows: the run right after its workflow.
    let keys = crate::tui::agent_keys(&app);
    let wf = keys
        .iter()
        .position(|key| key == &AgentKey::Workflow("wf-3".to_owned()))
        .expect("the workflow is an entry");
    assert_eq!(keys[wf + 1], AgentKey::Run("solo".to_owned()));

    // The workflow's page lists the run, which Enter opens, and Esc goes back up to it.
    app.focus_agents();
    app.open_agent(AgentKey::Workflow("wf-3".to_owned()));
    let text = page_text(&app, &AgentKey::Workflow("wf-3".to_owned()), 90);
    assert!(text.contains("◆ Workflow"), "{text}");
    assert!(
        !text.contains("wf-3"),
        "the workflow page hides its internal run ID: {text}"
    );
    assert!(
        text.contains("● fixer: fixer the parser change · working"),
        "{text}"
    );
    assert!(text.contains("▸ merge"), "phases are marked: {text}");
    lay_out_page(&mut app, 90, 200);
    handle_key(&mut app, key(KeyCode::Enter), 80);
    assert_eq!(
        app.agent_page.focus,
        Some(PageEntry::Run("solo".to_owned()))
    );
    handle_key(&mut app, key(KeyCode::Enter), 80);
    assert_eq!(app.agent_view, Some(AgentKey::Run("solo".to_owned())));
    let solo_text = page_text(&app, &AgentKey::Run("solo".to_owned()), 90);
    assert!(solo_text.contains("started by Workflow"), "{solo_text}");
    assert!(
        !solo_text.contains("wf-3"),
        "child pages never show raw workflow IDs: {solo_text}"
    );
    handle_key(&mut app, key(KeyCode::Esc), 80);
    assert_eq!(app.agent_view, Some(AgentKey::Workflow("wf-3".to_owned())));

    // A run from a workflow the sidebar does not list asks once for the runs.
    let start = Instant::now();
    app.workflow_runs[0].running = false;
    app.subagent_runs[1].origin = Some("wf-9".to_owned());
    assert!(app.workflows_due(start));
    assert!(!app.workflows_due(start));
}

#[test]
fn the_workflow_runs_are_listed_again_while_one_runs() {
    let mut app = agents_app();
    let start = Instant::now();
    // wf-3 runs: its phase and time are read about once a second.
    assert!(app.workflows_due(start));
    assert!(!app.workflows_due(start + Duration::from_millis(500)));
    assert!(app.workflows_due(start + Duration::from_millis(1_100)));
    // Once it finished, only the agent's workflow tool brings another read.
    app.workflow_runs[0].running = false;
    assert!(!app.workflows_due(start + Duration::from_secs(5)));
    app.handle_worker_event(UiEvent::Agent(crate::runtime::AgentEvent::ToolCallEnd {
        id: "call".to_owned(),
        name: "workflow".to_owned(),
        content: "Started workflow wf-4".to_owned(),
        is_error: false,
        details: None,
        duration_ms: None,
    }));
    assert!(app.workflows_due(start + Duration::from_secs(5)));
}

fn team_task(id: &str, title: &str, status: &str, owner: Option<&str>) -> crate::runtime::TeamTask {
    crate::runtime::TeamTask {
        id: id.to_owned(),
        title: title.to_owned(),
        details: String::new(),
        status: status.to_owned(),
        owner: owner.map(str::to_owned),
        depends_on: Vec::new(),
        created_by: "lead".to_owned(),
        updated_at: NOW / 1_000,
    }
}

fn team_app() -> App {
    let mut app = agents_app();
    app.workspace_root = Some(std::path::PathBuf::from("/work/vanora"));
    app.team_name = Some("vanora".to_owned());
    app.team_member = Some("lead-session".to_owned());
    app.team_sessions = vec![
        crate::runtime::TeamSession {
            id: "1f0c9a2e-7c3b-4b8e-9f20-5be1c8a04d11".to_owned(),
            name: Some("Code reviewer".to_owned()),
            title: None,
            workspace: Some("/work/vanora".to_owned()),
            status: crate::runtime::TeamSessionStatus::Working,
            updated_at: NOW / 1_000 - 30,
        },
        crate::runtime::TeamSession {
            id: "2a7d0b31-0000-4000-8000-000000000002".to_owned(),
            name: None,
            title: Some("Fix the flaky retry test".to_owned()),
            workspace: Some("/work/vanora-retry".to_owned()),
            status: crate::runtime::TeamSessionStatus::Idle,
            updated_at: NOW / 1_000 - 5,
        },
    ];
    let mut waiting = team_task("team-6", "Ship the release", "pending", None);
    waiting.depends_on = vec!["team-5".to_owned()];
    app.team_tasks = vec![
        team_task(
            "team-4",
            "Review the parser change",
            "in_progress",
            Some("Code reviewer"),
        ),
        team_task("team-5", "Write the changelog", "pending", None),
        waiting,
        team_task("team-7", "Fix the CI cache", "blocked", None),
        team_task(
            "team-8",
            "Plan the release",
            "in_progress",
            Some("lead-session"),
        ),
        team_task("team-3", "Bump the version", "completed", None),
    ];
    app
}

fn reviewer_history(revision: u64) -> crate::runtime::TeamSessionHistory {
    crate::runtime::TeamSessionHistory {
        session_id: "1f0c9a2e-7c3b-4b8e-9f20-5be1c8a04d11".to_owned(),
        name: Some("Code reviewer".to_owned()),
        revision,
        message_count: 12,
        unchanged: false,
        earlier: true,
        entries: fixer_history().entries,
    }
}

#[test]
fn team_members_show_who_they_are_whether_they_work_and_on_what() {
    let app = team_app();
    let rows = crate::tui::widgets::agents::sidebar_rows(&app, 44, NOW);
    let texts = texts(&rows);
    let at = |needle: &str| {
        texts
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} in {texts:#?}"))
    };
    let reviewer = AgentKey::Team("1f0c9a2e-7c3b-4b8e-9f20-5be1c8a04d11".to_owned());
    assert!(
        texts[at("TEAM · vanora")].trim_end().ends_with(" 2"),
        "the section names the team and counts its other members: {texts:#?}"
    );
    let row = at("● Code reviewer");
    assert_eq!(rows[row].key, Some(reviewer.clone()));
    assert!(texts[row].trim_end().ends_with("working"), "{texts:#?}");
    assert!(
        texts[row + 1].contains("↳ Review the parser change"),
        "{texts:#?}"
    );
    // A session without a name goes by the start of its first message, idle, and where it works
    // when that is another workspace.
    let other = at("○ Fix the flaky retry test");
    assert!(texts[other].trim_end().ends_with("idle"), "{texts:#?}");
    assert!(texts[other + 1].contains("↳ in vanora-retry"), "{texts:#?}");
    assert!(
        !texts
            .iter()
            .any(|row| row.contains("2a7d0b31") || row.contains("team-")),
        "no raw session or task IDs: {texts:#?}"
    );

    // The board counts its tasks, wrapping the counts on a narrow panel, and lists what is open,
    // the ones being worked first.
    let counts = format!("{} {}", texts[at(" board ")], texts[at(" board ") + 1]);
    for count in ["2 active", "1 open", "1 waiting", "1 blocked", "1 done"] {
        assert!(counts.contains(count), "{count:?} in {texts:#?}");
    }
    let board = texts[at(" board ")..].to_vec();
    let place = |needle: &str| {
        board
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} in {board:#?}"))
    };
    assert!(place("Review the parser") < place("Write the changelog"));
    assert!(board[place("Plan the release")].trim_end().ends_with("you"));
    assert!(
        board[place("Ship the release")].contains("after Write the"),
        "{board:#?}"
    );
    assert!(
        board[place("Fix the CI cache")]
            .trim_end()
            .ends_with("blocked")
    );
    assert!(
        !board.iter().any(|row| row.contains("Bump the version")),
        "done tasks only count"
    );

    // The team sits between the work still going and what finished.
    let keys = crate::tui::agent_keys(&app);
    let team = keys.iter().position(|key| key == &reviewer).unwrap();
    let finished = |key: &AgentKey| {
        key.task_id()
            .and_then(|id| app.subagent_run(id))
            .is_some_and(|run| !crate::tui::run_is_active(run.status))
    };
    assert!(!keys[..team].iter().any(finished), "{keys:?}");
    assert!(keys[team..].iter().any(finished), "{keys:?}");
}

#[test]
fn an_approval_takes_the_keys_from_an_open_page_and_gives_them_back() {
    let mut app = team_app();
    app.focus_agents();
    let reviewer = AgentKey::Team("1f0c9a2e-7c3b-4b8e-9f20-5be1c8a04d11".to_owned());
    app.open_agent(reviewer.clone());
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions
        .push_back(UiInteractionRequest::Remote {
            deferred: false,
            id: 9,
            kind: InteractionKind::Permission {
                reason: None,
                prefix_rule: None,
                tool_name: "bash".to_owned(),
                input: serde_json::json!({ "command": "cargo test" }),
                requested_by: None,
                owner_only: false,
            },
        });
    // `a` allows once: the approval answers, though the page has the keys.
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('a')), 80),
        Action::Respond(InteractionResponse::Permission(
            PermissionDecision::AllowOnce
        ))
    ));
    assert_eq!(app.agent_view, Some(reviewer.clone()));
    assert!(app.sidebar_focused, "the page keeps the keys for after");

    // Once the session runs again, the page has the keys back.
    app.pending_interactions.clear();
    app.state = RunState::Running;
    handle_key(&mut app, key(KeyCode::Char('e')), 80);
    assert!(app.agent_page.expand_all, "the page took the key");

    // The wheel over the page scrolls the page, not the conversation under it.
    let conversation = app.scroll_from_bottom;
    app.scroll_with_wheel(-1, false);
    assert!(app.sidebar_preview_scroll_from_bottom > 0);
    assert_eq!(app.scroll_from_bottom, conversation);
}

#[test]
fn a_press_outside_the_sidebar_and_its_page_gives_the_keys_back() {
    let mut app = agents_app();
    app.focus_agents();
    // A press on the sidebar keeps them.
    assert!(!app.press_outside_agents(true, 5));
    assert!(app.sidebar_focused);
    // A press anywhere else, the editor included, gives them back.
    assert!(app.press_outside_agents(false, 22));
    assert!(!app.sidebar_focused);
    assert!(
        !app.press_outside_agents(false, 22),
        "nothing left to give back"
    );

    // With the agent page open, a press on the page keeps the keys; one below it, on the
    // editor, gives them back and closes the page.
    app.focus_agents();
    app.open_agent(AgentKey::Run("solo".to_owned()));
    lay_out_page(&mut app, 90, 10);
    assert!(!app.press_outside_agents(false, 4), "row 4 is on the page");
    assert_eq!(app.agent_view, Some(AgentKey::Run("solo".to_owned())));
    assert!(app.press_outside_agents(false, 20));
    assert!(!app.sidebar_focused);
    assert_eq!(app.agent_view, None);
}

#[test]
fn an_agent_opens_its_conversation_in_place_in_the_order_it_happened() {
    let mut app = agents_app();
    app.focus_agents();
    let solo = AgentKey::Run("solo".to_owned());
    app.select_agent(solo.clone());
    let rows_of = |app: &App| crate::tui::widgets::agents::sidebar_rows(app, 44, NOW);
    let row = |rows: &[crate::tui::widgets::agents::SidebarRow], needle: &str| {
        rows.iter()
            .position(|row| crate::tui::line_text(&row.line).contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} in {:#?}", texts(rows)))
    };

    // Closed, the agent shows a chevron that opens it, at the row's first column.
    let rows = rows_of(&app);
    let fixer = row(&rows, "fixer: fixer the parser change");
    assert!(crate::tui::line_text(&rows[fixer].line).starts_with(" ▸ ● fixer"));
    assert_eq!(rows[fixer].toggle, Some(1));
    assert!(texts(&rows)[fixer + 1].contains("↳ edit src/lib.rs"));

    // Space opens it. Before the history is read, the task stands in for it.
    handle_key(&mut app, key(KeyCode::Char(' ')), 80);
    assert!(app.preview_open(&solo));
    let texts_now = texts(&rows_of(&app));
    assert!(texts_now[fixer].starts_with(" ▾ ● fixer"), "{texts_now:#?}");
    assert!(texts_now[fixer + 1].starts_with(" │ › fixer the parser change"));
    assert!(texts_now[fixer + 2].contains("reading…"), "{texts_now:#?}");
    // The sidebar reads the history of an agent it previews, though no page is open.
    assert!(matches!(
        app.agent_history_request(Instant::now()),
        Some(SessionSettingRequest::SubagentHistory { ref task_id, step: 0, .. }) if task_id == "solo"
    ));

    // Read, it shows the conversation in order: messages, replies and tool calls interleaved,
    // reasoning and the turns themselves left to the page.
    app.apply_agent_history("solo".to_owned(), 0, Ok(fixer_history()));
    let rows = rows_of(&app);
    let preview = texts(&rows)[fixer + 1..]
        .iter()
        .take_while(|row| row.starts_with(" │"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        preview,
        [
            " │ › fixer the parser change",
            " │ Running the parser tests.",
            " │ ✓ Bash cargo test parser",
            " │ › also check the lexer",
            " │ ● Bash cargo test lexer",
        ],
        "{:#?}",
        texts(&rows)
    );
    assert!(
        rows[fixer + 1..fixer + 6]
            .iter()
            .all(|row| row.key == Some(solo.clone())),
        "a press on the preview selects the agent"
    );
    assert!(!preview.iter().any(|row| row.contains("thought")));

    // An agent of a batch opens the same way, under its branch.
    let reviewer = AgentKey::Step {
        task_id: "batch".to_owned(),
        index: 0,
    };
    let rows = rows_of(&app);
    let step_row = row(&rows, "├ ▸ ● reviewer");
    assert!(
        crate::tui::line_text(&rows[step_row].line).starts_with("   ├ ▸ ● reviewer"),
        "{:#?}",
        texts(&rows)
    );
    assert_eq!(rows[step_row].toggle, Some(5));
    app.toggle_sidebar_preview(&reviewer);
    let texts_now = texts(&rows_of(&app));
    assert!(texts_now[step_row + 1].starts_with("   │ │ › reviewer the parser"));

    // Space again closes it; Enter still opens the agent's whole conversation on its page.
    handle_key(&mut app, key(KeyCode::Char(' ')), 80);
    assert!(!app.preview_open(&solo));
    handle_key(&mut app, key(KeyCode::Enter), 80);
    assert_eq!(app.agent_view, Some(solo));
}

#[test]
fn a_long_conversation_previews_its_latest_entries() {
    let mut app = agents_app();
    let solo = AgentKey::Run("solo".to_owned());
    app.toggle_sidebar_preview(&solo);
    let mut page = fixer_history();
    page.entries = (1..=30)
        .map(|seq| {
            entry(
                seq,
                1,
                SubagentHistoryEvent::Reply {
                    text: format!("reply {seq}"),
                },
            )
        })
        .collect();
    page.revision = 30;
    app.apply_agent_history("solo".to_owned(), 0, Ok(page));
    let all = texts(&crate::tui::widgets::agents::sidebar_rows(&app, 44, NOW));
    let preview = all
        .iter()
        .filter(|row| row.starts_with(" │"))
        .cloned()
        .collect::<Vec<_>>();
    assert!(preview.len() <= 15, "{preview:#?}");
    assert!(preview[0].contains("earlier · ⏎ opens all"), "{preview:#?}");
    assert_eq!(preview.last().map(String::as_str), Some(" │ reply 30"));
}

#[test]
fn a_session_in_no_team_shows_no_team() {
    let mut app = team_app();
    app.team_name = None;
    app.team_sessions.clear();
    app.team_tasks.clear();
    let solo = texts(&crate::tui::widgets::agents::sidebar_rows(&app, 44, NOW));
    assert!(!solo.iter().any(|row| row.contains("TEAM")), "{solo:#?}");
    assert!(
        !crate::tui::agent_keys(&app)
            .iter()
            .any(|key| matches!(key, AgentKey::Team(_)))
    );

    // Joined but alone: the section says so.
    app.team_name = Some("vanora".to_owned());
    let alone = texts(&crate::tui::widgets::agents::sidebar_rows(&app, 44, NOW));
    assert!(
        alone
            .iter()
            .any(|row| row.contains("No other session joined yet")),
        "{alone:#?}"
    );
}

#[test]
fn the_footer_offers_only_what_the_selected_entry_answers() {
    let mut app = team_app();
    app.focus_agents();
    let footer =
        |app: &App| crate::tui::line_text(&crate::tui::widgets::agents::sidebar_footer(app, 80));
    app.select_agent(AgentKey::Team(
        "1f0c9a2e-7c3b-4b8e-9f20-5be1c8a04d11".to_owned(),
    ));
    let team = footer(&app);
    assert!(
        team.contains("s steer") && team.contains("r reload"),
        "{team}"
    );
    assert!(
        !team.contains("x stop"),
        "a team session is not stopped from here: {team}"
    );

    let finished = crate::tui::agent_keys(&app)
        .into_iter()
        .find(|key| {
            key.task_id()
                .and_then(|id| app.subagent_run(id))
                .is_some_and(|run| !crate::tui::run_is_active(run.status))
        })
        .expect("a finished run");
    app.select_agent(finished);
    let done = footer(&app);
    assert!(done.contains("⏎ open"), "{done}");
    assert!(
        !done.contains("x stop") && !done.contains("s steer"),
        "{done}"
    );
}

#[test]
fn a_team_sessions_page_reads_its_conversation_as_it_goes() {
    let mut app = team_app();
    app.focus_agents();
    let reviewer = AgentKey::Team("1f0c9a2e-7c3b-4b8e-9f20-5be1c8a04d11".to_owned());
    app.open_agent(reviewer.clone());
    let start = Instant::now();
    let Some(SessionSettingRequest::TeamHistory { session, known }) =
        app.team_history_request(start)
    else {
        panic!("the page reads the session's conversation");
    };
    assert_eq!(session, "1f0c9a2e-7c3b-4b8e-9f20-5be1c8a04d11");
    assert_eq!(known, None);
    let text = page_text(&app, &reviewer, 90);
    assert!(text.contains("Reading what the session did…"), "{text}");

    app.apply_team_history(session.clone(), Ok(reviewer_history(7)));
    let text = page_text(&app, &reviewer, 90);
    assert!(text.contains("● Code reviewer"), "{text}");
    assert!(
        text.contains("working · team vanora · 12 messages"),
        "{text}"
    );
    assert!(
        !text.contains("1f0c9a2e") && !text.contains("team-4"),
        "the team page hides raw session and task IDs: {text}"
    );
    assert!(text.contains("in /work/vanora"), "{text}");
    assert!(
        text.contains("▸ Review the parser change · in progress"),
        "{text}"
    );
    assert!(text.contains("… earlier messages are left out"), "{text}");
    assert!(text.contains("› Task"), "{text}");
    assert!(text.contains("cargo test parser"), "{text}");

    // Read again now and then, with the revision held, which an unchanged reply keeps.
    assert!(app.team_history_request(start).is_none());
    let Some(SessionSettingRequest::TeamHistory { known, .. }) =
        app.team_history_request(start + Duration::from_secs(4))
    else {
        panic!("the page reads the session again");
    };
    assert_eq!(known, Some(7));
    app.apply_team_history(
        session.clone(),
        Ok(crate::runtime::TeamSessionHistory {
            unchanged: true,
            entries: Vec::new(),
            ..reviewer_history(7)
        }),
    );
    assert_eq!(app.team_histories[&session].history.entries.len(), 8);

    // s addresses the composer to the session; x says a team session stops on its own.
    lay_out_page(&mut app, 90, 200);
    handle_key(&mut app, key(KeyCode::Char('s')), 80);
    let steer = app
        .subagent_steer
        .clone()
        .expect("addressed to the session");
    assert_eq!(steer.target, crate::tui::SteerTarget::Team(session.clone()));
    assert_eq!(steer.label, "Code reviewer");
    app.subagent_steer = None;
    app.sidebar_focused = true;
    handle_key(&mut app, key(KeyCode::Char('x')), 80);
    assert!(app.status.contains("runs on its own"), "{}", app.status);

    // A read that fails says so and keeps what was read.
    app.apply_team_history(session, Err("the store is locked".to_owned()));
    let text = page_text(&app, &reviewer, 90);
    assert!(
        text.contains("could not be read: the store is locked"),
        "{text}"
    );
    assert!(text.contains("cargo test parser"), "{text}");
}

#[test]
fn the_page_keeps_the_rows_a_reader_scrolled_to_while_it_grows() {
    let mut app = agents_app();
    app.focus_agents();
    app.open_agent(AgentKey::Run("solo".to_owned()));
    app.apply_agent_history("solo".to_owned(), 0, Ok(fixer_history()));
    lay_out_page(&mut app, 90, 10);
    let total = app.agent_page.layout.total;

    // At the end, the page follows what is added.
    assert_eq!(app.agent_page_offset(total + 5), 0);
    // Scrolled up, the rows in view stay put as rows are added below.
    app.sidebar_preview_scroll_from_bottom = 4;
    assert_eq!(app.agent_page_offset(total + 5), 9);
    // An entry opened at the end of the page grows in place instead of pushing up.
    app.sidebar_preview_scroll_from_bottom = 0;
    app.agent_page.keep_top = true;
    assert_eq!(app.agent_page_offset(total + 3), 3);

    // Stepping to an entry out of view scrolls just enough to show it.
    app.agent_page.keep_top = false;
    app.sidebar_preview_scroll_from_bottom = 0;
    lay_out_page(&mut app, 90, 10);
    handle_key(&mut app, key(KeyCode::Home), 80);
    lay_out_page(&mut app, 90, 10);
    for _ in 0..6 {
        handle_key(&mut app, key(KeyCode::Char('n')), 80);
    }
    assert_eq!(app.agent_page.focus, Some(PageEntry::History(8)));
    let layout = app.agent_page.layout.clone();
    let (_, start, end) = layout
        .entries
        .iter()
        .find(|(entry, ..)| entry == &PageEntry::History(8))
        .cloned()
        .unwrap();
    let max = layout.total - layout.rows;
    let top = max - app.sidebar_preview_scroll_from_bottom.min(max);
    assert!(
        start >= top && end <= top + layout.rows,
        "{start}..{end} in {top}+10"
    );
}

#[test]
fn a_click_on_a_page_entry_opens_it() {
    let mut app = agents_app();
    app.focus_agents();
    app.open_agent(AgentKey::Run("solo".to_owned()));
    app.apply_agent_history("solo".to_owned(), 0, Ok(fixer_history()));
    lay_out_page(&mut app, 90, 200);
    let (_, start, _) = app.agent_page.layout.entries[3].clone();
    // The window starts at the page's first row, painted on screen row 1.
    assert!(app.click_agent_page(u16::try_from(start).unwrap() + 1));
    assert_eq!(app.agent_page.focus, Some(PageEntry::History(5)));
    assert!(app.agent_page.is_expanded(&PageEntry::History(5)));
    assert!(
        !app.click_agent_page(0),
        "the row above the page holds no entry"
    );
}

#[test]
fn a_click_selects_an_entry_and_a_second_opens_it() {
    let mut app = agents_app();
    let entry = AgentKey::Step {
        task_id: "batch".to_owned(),
        index: 1,
    };
    let action = app.click_agent(entry.clone());
    assert!(matches!(
        action,
        Some(Action::Subagent(SessionSettingRequest::Workflows))
    ));
    assert!(app.sidebar_focused);
    assert_eq!(app.selected_agent(), Some(entry.clone()));
    assert_eq!(app.agent_view, None);
    app.click_agent(entry.clone());
    assert_eq!(app.agent_view, Some(entry));
}

#[test]
fn a_finished_run_is_marked_new_unless_its_page_is_open() {
    let mut app = agents_app();
    let mut finished = app.subagent_runs.clone();
    for run in &mut finished {
        run.status = BackgroundSubagentStatus::Completed;
    }
    app.agent_view = Some(AgentKey::Run("solo".to_owned()));
    app.handle_worker_event(UiEvent::SubagentRuns(finished));
    assert!(app.unread_subagent_runs.contains("batch"));
    assert!(!app.unread_subagent_runs.contains("solo"));
    let title = crate::tui::line_text(&crate::tui::widgets::agents::sidebar_title(&app));
    assert!(title.contains("1 new"), "{title}");
}

#[test]
fn the_sidebar_keeps_the_selected_entry_in_view() {
    use crate::tui::widgets::agents::sidebar_scroll;
    assert_eq!(sidebar_scroll(0, 30, 10, Some(4)), 0);
    assert_eq!(sidebar_scroll(0, 30, 10, Some(14)), 5);
    assert_eq!(sidebar_scroll(12, 30, 10, Some(3)), 3);
    assert_eq!(sidebar_scroll(25, 30, 10, None), 20);
}

#[test]
fn workflow_and_subagent_labels_hide_internal_ids() {
    let mut app = agents_app();
    app.workflow_runs = vec![
        WorkflowRunSnapshot {
            id: "wf-550e8400-e29b-41d4-a716-446655440001".to_owned(),
            title: None,
            started_at_ms: NOW - 30_000,
            queued: false,
            running: true,
            failed: false,
            cancelled: false,
            elapsed_ms: 30_000,
            output: "## phase: explore\n".to_owned(),
        },
        WorkflowRunSnapshot {
            id: "wf-550e8400-e29b-41d4-a716-446655440002".to_owned(),
            title: None,
            started_at_ms: NOW - 10_000,
            queued: false,
            running: true,
            failed: false,
            cancelled: false,
            elapsed_ms: 10_000,
            output: "## phase: verify\n".to_owned(),
        },
        WorkflowRunSnapshot {
            id: "wf-550e8400-e29b-41d4-a716-446655440003".to_owned(),
            title: Some("Status band review".to_owned()),
            started_at_ms: NOW - 5_000,
            queued: false,
            running: true,
            failed: false,
            cancelled: false,
            elapsed_ms: 5_000,
            output: "## phase: merge\n".to_owned(),
        },
    ];
    app.subagent_runs[2].origin = Some("wf-550e8400-e29b-41d4-a716-446655440003".to_owned());
    app.subagent_runs[1].origin = Some("wf-550e8400-e29b-41d4-a716-446655449999".to_owned());

    let sidebar = texts(&crate::tui::widgets::agents::sidebar_rows(&app, 48, NOW));
    let joined = sidebar.join("\n");
    assert!(joined.contains("◆ Status band review · merge"), "{joined}");
    assert!(joined.contains("◆ Workflow 2 · verify"), "{joined}");
    assert!(joined.contains("◆ Workflow 1 · explore"), "{joined}");
    let pos_titled = sidebar
        .iter()
        .position(|row| row.contains("Status band review"))
        .unwrap();
    let pos_w2 = sidebar
        .iter()
        .position(|row| row.contains("Workflow 2"))
        .unwrap();
    let pos_w1 = sidebar
        .iter()
        .position(|row| row.contains("Workflow 1"))
        .unwrap();
    assert!(
        pos_titled < pos_w2 && pos_w2 < pos_w1,
        "workflows are ordered newest first: {sidebar:#?}"
    );
    assert!(
        !joined.contains("wf-550e"),
        "sidebar leaked internal workflow ID: {joined}"
    );

    let workflow_page = page_text(
        &app,
        &AgentKey::Workflow("wf-550e8400-e29b-41d4-a716-446655440003".to_owned()),
        90,
    );
    assert!(
        workflow_page.contains("◆ Status band review"),
        "{workflow_page}"
    );
    assert!(
        workflow_page.contains("workflow · running"),
        "{workflow_page}"
    );
    assert!(!workflow_page.contains("wf-550e"), "{workflow_page}");

    let child_page = page_text(&app, &AgentKey::Run("solo".to_owned()), 90);
    assert!(
        child_page.contains("started by workflow · Status band review"),
        "{child_page}"
    );
    let orphaned_page = page_text(&app, &AgentKey::Run("batch".to_owned()), 90);
    assert!(
        orphaned_page.contains("started by a workflow"),
        "{orphaned_page}"
    );
    assert!(!orphaned_page.contains("wf-550e"), "{orphaned_page}");

    let empty_run = run(
        "subagent-internal-00000042",
        BackgroundSubagentKind::Parallel,
        BackgroundSubagentStatus::Running,
        Vec::new(),
        NOW,
    );
    assert_eq!(crate::tui::run_title(&empty_run), "batch");
}

#[test]
fn team_labels_and_panel_hide_internal_ids() {
    let mut app = team_app();
    // Unnamed sessions fall back to workspace directory name or "Unnamed session", never UUIDs.
    app.team_sessions.push(crate::runtime::TeamSession {
        id: "9c8b7a6d-1234-4567-89ab-cdef01234567".to_owned(),
        name: None,
        title: None,
        workspace: Some("/work/vanora-docs".to_owned()),
        status: crate::runtime::TeamSessionStatus::Idle,
        updated_at: NOW / 1_000,
    });
    app.team_sessions.push(crate::runtime::TeamSession {
        id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_owned(),
        name: None,
        title: None,
        workspace: None,
        status: crate::runtime::TeamSessionStatus::Idle,
        updated_at: NOW / 1_000,
    });
    app.team_tasks.push(team_task(
        "team-99",
        "Audit permissions",
        "in_progress",
        Some("11111111-2222-4333-8444-555555555555"),
    ));

    let sidebar = texts(&crate::tui::widgets::agents::sidebar_rows(&app, 48, NOW));
    let joined = sidebar.join("\n");
    assert!(joined.contains("○ vanora-docs"), "{joined}");
    assert!(
        !joined.contains("↳ in vanora-docs"),
        "do not repeat the directory already used as the session label: {joined}"
    );
    assert!(joined.contains("○ Unnamed session"), "{joined}");
    assert!(joined.contains("teammate"), "{joined}");
    for leaked in ["9c8b7a6d", "aaaaaaaa", "11111111", "team-99", "team-4"] {
        assert!(
            !joined.contains(leaked),
            "sidebar leaked internal team ID {leaked:?}: {joined}"
        );
    }

    let team_panel = crate::tui::render_team_panel(&app)
        .iter()
        .map(crate::tui::line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        team_panel.contains("Code reviewer · working"),
        "{team_panel}"
    );
    assert!(
        team_panel.contains("Unnamed session · idle"),
        "{team_panel}"
    );
    assert!(
        team_panel.contains("Audit permissions · teammate"),
        "{team_panel}"
    );
    assert!(
        team_panel.contains("after Write the changelog"),
        "{team_panel}"
    );
    for leaked in [
        "1f0c9a2e", "9c8b7a6d", "11111111", "team-4", "team-5", "team-99",
    ] {
        assert!(
            !team_panel.contains(leaked),
            "team panel leaked internal ID {leaked:?}: {team_panel}"
        );
    }
}

#[test]
fn background_processes_stay_out_of_the_sidebar_but_keep_their_page() {
    init_test_theme();
    let mut app = test_app();
    app.handle_worker_event(UiEvent::WorkflowRuns(vec![WorkflowRunSnapshot {
        id: "wf-1".to_owned(),
        title: Some("Deploy pipeline".to_owned()),
        queued: false,
        running: true,
        failed: false,
        cancelled: false,
        output: "## phase: verify\nall checks green".to_owned(),
        started_at_ms: NOW - 5_000,
        elapsed_ms: 5_000,
    }]));
    app.handle_worker_event(UiEvent::BackgroundProcesses(vec![
        BackgroundProcessSnapshot {
            session_id: "7".to_owned(),
            command: "npm run dev -- --port 3000".to_owned(),
            working_directory: "/workspace/app".to_owned(),
            status: BackgroundProcessStatus::Running,
            exit_code: None,
            timed_out: false,
            started_at_ms: NOW - 12_000,
            ended_at_ms: None,
            output_preview: "vite v6 ready in 120ms\nLocal: http://localhost:3000/\n".to_owned(),
        },
    ]));

    // A background shell process is not an agent: the sidebar neither lists it nor counts it, and
    // the keys never stop on it.
    let title = crate::tui::line_text(&crate::tui::widgets::agents::sidebar_title(&app));
    assert!(!title.contains("shell"), "{title}");
    let rows = texts(&crate::tui::widgets::agents::sidebar_rows(&app, 52, NOW));
    let joined = rows.join("\n");
    assert!(!joined.contains("bash:"), "{joined}");
    assert!(
        !joined.contains("Local: http://localhost:3000/"),
        "a process output line is not a sidebar row: {joined}"
    );
    assert!(
        rows.iter()
            .find(|row| row.contains("RUNNING"))
            .is_some_and(|row| row.trim_end().ends_with(" 1")),
        "only the workflow counts as running: {rows:#?}"
    );
    assert!(
        !crate::tui::agent_keys(&app)
            .iter()
            .any(|key| matches!(key, AgentKey::Process(_))),
        "the menu and its keys leave processes out"
    );

    // Double-pressing `x` stops an active workflow.
    let wf_key = AgentKey::Workflow("wf-1".to_owned());
    assert!(app.request_subagent_stop(&wf_key).is_none());
    assert!(app.status.contains("Press x again"), "{}", app.status);
    assert!(matches!(
        app.request_subagent_stop(&wf_key),
        Some(Action::Subagent(SessionSettingRequest::StopWorkflow { ref run_id })) if run_id == "wf-1"
    ));

    // The process page is kept for other surfaces, though the sidebar no longer opens it.
    let proc_key = AgentKey::Process("7".to_owned());
    app.open_agent(proc_key.clone());
    let page = crate::tui::widgets::agent_page::agent_page(&app, &proc_key, 80, NOW)
        .lines
        .iter()
        .map(crate::tui::line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(page.contains("npm run dev -- --port 3000"), "{page}");
    assert!(page.contains("in /workspace/app"), "{page}");
    assert!(page.contains("Local: http://localhost:3000/"), "{page}");
    assert!(page.contains("x stop process"), "{page}");

    assert!(app.request_subagent_stop(&proc_key).is_none());
    assert!(matches!(
        app.request_subagent_stop(&proc_key),
        Some(Action::Subagent(SessionSettingRequest::StopProcess { ref session_id })) if session_id == "7"
    ));
}

#[test]
fn a_background_process_alone_does_not_open_the_sidebar() {
    init_test_theme();
    let mut app = test_app();
    app.handle_worker_event(UiEvent::BackgroundProcesses(vec![
        BackgroundProcessSnapshot {
            session_id: "7".to_owned(),
            command: "npm run dev".to_owned(),
            working_directory: "/workspace/app".to_owned(),
            status: BackgroundProcessStatus::Running,
            exit_code: None,
            timed_out: false,
            started_at_ms: NOW - 1_000,
            ended_at_ms: None,
            output_preview: String::new(),
        },
    ]));
    assert!(app.has_active_processes());
    assert!(
        !crate::tui::subagent_sidebar_visible(&app, 120),
        "a shell process is not an agent and must not open the agents sidebar"
    );
}
