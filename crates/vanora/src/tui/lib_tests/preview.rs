//! Renders a handful of representative frames to an HTML gallery, so a change to the chrome can be
//! looked at in a browser instead of a terminal.
//!
//! Run with `VANORA_TUI_PREVIEW=<dir> cargo test -p vanora preview_gallery -- --ignored`; the
//! gallery lands in `<dir>/tui-preview.html`.

use super::*;
use ratatui::buffer::Buffer;

const TERMINAL_BG: (u8, u8, u8) = (0x16, 0x17, 0x1d);
const TERMINAL_FG: (u8, u8, u8) = (0xd4, 0xd6, 0xde);

fn css_color(color: Color, fallback: (u8, u8, u8)) -> String {
    let (r, g, b) = match color {
        Color::Reset => fallback,
        Color::Black => (0x1d, 0x1f, 0x28),
        Color::Red => (0xf7, 0x76, 0x8e),
        Color::Green => (0x9e, 0xce, 0x6a),
        Color::Yellow => (0xe0, 0xaf, 0x68),
        Color::Blue => (0x7a, 0xa2, 0xf7),
        Color::Magenta => (0xbb, 0x9a, 0xf7),
        Color::Cyan => (0x7d, 0xcf, 0xff),
        Color::Gray => (0xa9, 0xb1, 0xd6),
        Color::DarkGray => (0x56, 0x5f, 0x89),
        Color::LightRed => (0xff, 0x89, 0x9d),
        Color::LightGreen => (0xb9, 0xf2, 0x7c),
        Color::LightYellow => (0xff, 0x9e, 0x64),
        Color::LightBlue => (0x7d, 0xcf, 0xff),
        Color::LightMagenta => (0xc0, 0xa8, 0xff),
        Color::LightCyan => (0xb4, 0xf9, 0xf8),
        Color::White => (0xc0, 0xca, 0xf5),
        Color::Indexed(index) => (index, index, index),
        Color::Rgb(r, g, b) => (r, g, b),
    };
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn escape(symbol: &str) -> String {
    symbol
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn buffer_html(buffer: &Buffer) -> String {
    let area = buffer.area;
    let mut html = String::new();
    for row in 0..area.height {
        html.push_str("<div class=\"row\">");
        let mut column = 0;
        while column < area.width {
            let cell = &buffer[(column, row)];
            let width = strip_ansi(cell.symbol()).width().max(1) as u16;
            let mut fg = css_color(cell.fg, TERMINAL_FG);
            let mut bg = css_color(cell.bg, TERMINAL_BG);
            if cell.modifier.contains(Modifier::REVERSED) {
                std::mem::swap(&mut fg, &mut bg);
            }
            let mut style = format!("color:{fg};background:{bg};");
            if cell.modifier.contains(Modifier::BOLD) {
                style.push_str("font-weight:700;");
            }
            if cell.modifier.contains(Modifier::DIM) {
                style.push_str("opacity:.6;");
            }
            if cell.modifier.contains(Modifier::ITALIC) {
                style.push_str("font-style:italic;");
            }
            if cell.modifier.contains(Modifier::UNDERLINED) {
                style.push_str("text-decoration:underline;");
            }
            let symbol = if cell.symbol().is_empty() {
                " "
            } else {
                cell.symbol()
            };
            // Terminal escapes (OSC markers) ride on some cells; keep only the visible tail.
            let visible = strip_ansi(symbol);
            let visible = if visible.is_empty() {
                " ".to_owned()
            } else {
                visible
            };
            html.push_str(&format!(
                "<span style=\"{style}width:{}ch\">{}</span>",
                width,
                escape(&visible)
            ));
            column += width;
        }
        html.push_str("</div>");
    }
    html
}

fn preview_tab(app: App) -> Tab {
    let mut tab = test_tab(1);
    tab.title = "vanora".to_owned();
    tab.autocomplete_root = Some(PathBuf::from("/home/dev/code/vanora"));
    tab.git_branch = Some("rust-rewrite".to_owned());
    tab.app = app;
    tab
}

fn base_app() -> App {
    let mut app = App::new("anthropic", None, "claude-opus-4-5", String::new(), None);
    app.state = RunState::Editing;
    app.current_model_value = Some("anthropic/claude-opus-4-5".to_owned());
    app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
    app.context_window = Some(200_000);
    app.startup_resources = vec![
        ("Context".to_owned(), vec!["AGENTS.md".to_owned()]),
        (
            "Skills".to_owned(),
            vec![
                "review".to_owned(),
                "release".to_owned(),
                "triage".to_owned(),
            ],
        ),
    ];
    app
}

fn stream_text(app: &mut App, index: usize, text: &str) {
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextStart {
            content_index: index,
        },
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: text.to_owned(),
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextEnd {
            content_index: index,
            content: text.to_owned(),
        },
    });
}

fn stream_thinking(app: &mut App, index: usize, text: &str) {
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingStart {
            content_index: index,
        },
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingDelta {
            content_index: index,
            delta: text.to_owned(),
        },
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingEnd {
            content_index: index,
            content: text.to_owned(),
        },
    });
}

fn tool(
    app: &mut App,
    id: &str,
    name: &str,
    input: Value,
    output: &str,
    error: bool,
    details: Option<Value>,
) {
    app.handle_agent_event(AgentEvent::ToolCallStart {
        id: id.to_owned(),
        name: name.to_owned(),
        input,
        arguments_error: None,
    });
    app.handle_agent_event(AgentEvent::ToolCallEnd {
        id: id.to_owned(),
        name: name.to_owned(),
        content: output.to_owned(),
        is_error: error,
        details,
        duration_ms: Some(840),
    });
}

fn conversation_app() -> App {
    let mut app = base_app();
    app.quiet_startup = true;
    append_user_transcript_message(
        &mut app.transcript,
        "The footer truncates the model name on narrow terminals. Can you find out why and fix it?",
        "",
    );
    app.handle_agent_event(AgentEvent::AgentStart);
    stream_thinking(
        &mut app,
        0,
        "The footer lives in widgets/footer.rs. The model label is right-aligned, so it is probably clipped before the provider qualifier is dropped.",
    );
    stream_text(
        &mut app,
        1,
        "Let me look at how the footer lays out its stats row.",
    );
    tool(
        &mut app,
        "t1",
        "read",
        json!({"path": "/home/dev/code/vanora/crates/vanora/src/tui/src/widgets/footer.rs", "offset": 120, "limit": 40}),
        "fn footer_model_right(app: &App, stats_left_width: usize, width: usize) -> String {\n    if app.needs_login {\n        return sanitize_single_line(&app.model_label);\n    }\n    let thinking = match app.thinking_selection {",
        false,
        None,
    );
    tool(
        &mut app,
        "t2",
        "bash",
        json!({"command": "cargo test -p vanora footer -- --quiet"}),
        "running 9 tests\n.........\ntest result: ok. 9 passed; 0 failed; 0 ignored",
        false,
        None,
    );
    app.handle_agent_event(AgentEvent::ToolCallStart {
        id: "t3".to_owned(),
        name: "edit".to_owned(),
        input: json!({"path": "/home/dev/code/vanora/crates/vanora/src/tui/src/widgets/footer.rs", "edits": []}),
        arguments_error: None,
    });
    app.handle_agent_event(AgentEvent::ToolCallPreview {
        id: "t3".to_owned(),
        details: json!({"editDiff": {
            "path": "crates/vanora/src/tui/src/widgets/footer.rs",
            "replacementCount": 1,
            "addedLines": 1,
            "removedLines": 1,
            "diff": "   let qualified = format!(\"({provider}) {right}\");\n-  if stats_left_width + 2 + width_of(&qualified) <= width {\n+  if stats_left_width + MIN_GAP + width_of(&qualified) <= width {\n       return qualified;"
        }}),
    });
    tool(
        &mut app,
        "t3",
        "edit",
        json!({"path": "/home/dev/code/vanora/crates/vanora/src/tui/src/widgets/footer.rs", "edits": []}),
        "Successfully replaced 1 block in footer.rs.",
        false,
        Some(json!({"editDiff": {
            "path": "crates/vanora/src/tui/src/widgets/footer.rs",
            "replacementCount": 1,
            "addedLines": 1,
            "removedLines": 1,
            "diff": "   let qualified = format!(\"({provider}) {right}\");\n-  if stats_left_width + 2 + width_of(&qualified) <= width {\n+  if stats_left_width + MIN_GAP + width_of(&qualified) <= width {\n       return qualified;"
        }})),
    );
    tool(
        &mut app,
        "t4",
        "grep",
        json!({"pattern": "MIN_GAP", "path": "crates/vanora/src/tui/src"}),
        "error: regex parse error: unclosed group",
        true,
        None,
    );
    tool(
        &mut app,
        "t4b",
        "write",
        json!({"path": "/home/dev/code/vanora/README.md", "content": "# Task runner\n\nPython 3.11+ command runner.\n\n## Run\n\n```bash\npython runner.py tasks.json\n```\n"}),
        "Wrote README.md",
        false,
        None,
    );
    stream_text(
        &mut app,
        2,
        "## What was wrong\n\nThe right-hand label was measured **before** the provider qualifier was dropped, so a long model id was clipped instead of shortened.\n\n- `footer_model_right` now drops `(provider)` first\n- the gap uses one `MIN_GAP` constant\n\n```rust\nconst MIN_GAP: usize = 2;\n```\n\nAll footer tests pass.",
    );
    app.handle_agent_event(AgentEvent::TurnEnd {
        turn: 1,
        tool_calls: 4,
        usage: None,
        stop_reason: Some("stop".to_owned()),
        response_id: None,
        error_message: None,
        message: None,
        tool_results: Vec::new(),
    });
    app.handle_agent_event(AgentEvent::AgentEnd);
    app.transcript.record_bash_block(BashBlock {
        command: "git status --short".to_owned(),
        output: " M crates/vanora/src/tui/src/widgets/footer.rs
?? notes.md"
            .to_owned(),
        is_error: true,
        cancelled: false,
        exit_code: Some(1),
        full_output_path: None,
        full_output_error: None,
        exclude_from_context: false,
        truncated: false,
    });
    append_user_transcript_message(
        &mut app.transcript,
        "Great. Now run the whole crate's tests.",
        "",
    );
    app.handle_agent_event(AgentEvent::AgentStart);
    stream_thinking(
        &mut app,
        0,
        "Running the full suite takes a minute; start it.",
    );
    app.handle_agent_event(AgentEvent::ToolCallStart {
        id: "t5".to_owned(),
        name: "bash".to_owned(),
        input: json!({"command": "cargo test -p vanora"}),
        arguments_error: None,
    });
    app.handle_agent_event(AgentEvent::ToolCallOutput {
        id: "t5".to_owned(),
        delta: "   Compiling vanora v0.1.0\n    Finished test profile in 41.2s\n     Running unittests src/lib.rs\n".to_owned(),
        truncated: false,
    });
    app.todo_state
        .execute(&json!({
            "todos": [
                {"title": "Find why the model label clips", "status": "completed"},
                {"title": "Fix the footer gap", "status": "completed"},
                {"title": "Run the crate's tests", "activeForm": "Running the crate's tests", "status": "in_progress"},
                {"title": "Summarise the change", "status": "pending"}
            ]
        }))
        .expect("todos");
    app.session_cost = 0.4821;
    app.last_cache_hit_rate = Some(76.4);
    let first_token = Instant::now();
    app.token_speed.start();
    app.token_speed.first_token(first_token);
    app.token_speed
        .finish(1_240, first_token + Duration::from_secs(20));
    app.plan_quota = Some(crate::runtime::PlanQuota {
        plan: Some("plus".to_owned()),
        windows: vec![
            crate::runtime::PlanQuotaWindow {
                used_percent: 23.0,
                window_minutes: Some(300),
                resets_at: None,
            },
            crate::runtime::PlanQuotaWindow {
                used_percent: 61.0,
                window_minutes: Some(10_080),
                resets_at: None,
            },
        ],
    });
    app.context_percent = Some(38.6);
    app.auto_compaction_enabled = true;
    app.spinner_frame = 3;
    app.prompt = "also check clippy".to_owned();
    app.cursor = app.prompt.len();
    app
}

fn render(app: &App, width: u16, height: u16) -> Buffer {
    let tabs = vec![preview_tab(test_app())];
    draw_frame_buffer(app, &tabs, width, height)
}

#[test]
#[ignore = "writes an HTML gallery for manual review"]
fn preview_gallery() {
    init_test_theme();
    let Some(dir) = env::var_os("VANORA_TUI_PREVIEW") else {
        return;
    };
    let mut sections = Vec::new();

    let welcome = base_app();
    sections.push(("Welcome · 110×34", render(&welcome, 110, 34)));

    // The history search: its results, grouped by session, and the viewer on one match.
    {
        use crate::runtime::{
            EntryId, SessionId as Id, SessionSearchHit, SessionSearchRole as Role,
        };
        let now = crate::tui::unix_now_ms();
        let (retries, older) = (Id::new(), Id::new());
        // The session the viewer opens, saved the way a conversation saves it.
        let directory = tempfile::tempdir().unwrap();
        let store = crate::runtime::SessionStore::project(directory.path());
        let footer = store
            .create(crate::runtime::SessionMetadata::new(serde_json::json!({
                "cwd": directory.path(),
                "name": "Even out the footer gap",
            })))
            .unwrap()
            .id;
        let append = |data: serde_json::Value| store.append(footer, "message", data).unwrap().id;
        let user = |text: &str| serde_json::json!({"type": "user", "payload": text});
        append(user("The status band looks uneven at 80 columns."));
        append(serde_json::json!({"type": "assistant", "payload": {
            "text": "Let me look at how the band lays out its segments.",
            "tool_calls": [{"id": "read1", "name": "read",
                "input": {"path": "src/widgets/status_line.rs"}}],
        }}));
        append(serde_json::json!({"type": "tool_result", "payload": {
            "id": "read1",
            "content": "pub(crate) const MIN_GAP: usize = 2;\nfn gauge_spans(app: &App) -> Vec<Span> {",
        }}));
        append(user("Can you make the footer gap the same on every row?"));
        let picked = append(serde_json::json!({"type": "assistant", "payload": {"text":
            "The **footer gap** was two columns because the band added its own padding on top \
             of the separator's.\n\n- It now uses one `MIN_GAP` constant\n- The narrow terminal \
             test checks every row"}}));
        append(user("Great. Now run the whole crate's tests."));
        append(serde_json::json!({"type": "assistant", "payload": {"text":
            "All 909 tests pass, and the footer gap is one column on every row."}}));

        // Named sessions are titled by their name, the others by their first message, as
        // `/resume` lists them.
        let hit = |session, title: (Option<&str>, &str), role, minutes: u64, snippet: &str| {
            SessionSearchHit {
                session_id: session,
                entry_id: if session == footer {
                    picked
                } else {
                    EntryId::new()
                },
                session_name: title.0.map(str::to_owned),
                session_preview: Some(title.1.to_owned()),
                created_at_ms: now - minutes * 60_000,
                role,
                snippet: snippet.to_owned(),
            }
        };
        let footer_title = (
            Some("Even out the footer gap"),
            "The status band looks uneven at 80 columns.",
        );
        let hits = vec![
            hit(
                footer,
                footer_title,
                Role::Title,
                12,
                "Even out the footer gap",
            ),
            hit(
                footer,
                footer_title,
                Role::User,
                14,
                "can you make the footer gap the same on every row?",
            ),
            hit(
                footer,
                footer_title,
                Role::Assistant,
                13,
                "…the footer gap was two columns because the band added its own padding, so it now uses one MIN_GAP constant…",
            ),
            hit(
                retries,
                (
                    None,
                    "why does the Codex retry banner jump on narrow terminals?",
                ),
                Role::Assistant,
                26 * 60,
                "…kept the footer gap out of this change; the retry banner reuses the same spacing…",
            ),
            hit(
                older,
                (None, "rework the status band"),
                Role::Compaction,
                6 * 24 * 60,
                "Summary: the footer gap and the status band were reworked; tests cover narrow terminals…",
            ),
        ];
        let search_app = || {
            let mut app = base_app();
            app.history_search = Some(crate::tui::history_search::Browser::preview(
                "~/codes/vanora",
                "footer gap",
                hits.clone(),
            ));
            app
        };
        // The search's tab, and the tab the picked match opened beside it.
        let mut session_tab = preview_tab(test_app());
        session_tab.title = "Even out the footer gap".to_owned();
        let tabs = vec![preview_tab(search_app()), session_tab];
        let screen = |app: &App, active: usize| {
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(110, 24)).expect("test terminal");
            let mut frame = terminal.get_frame();
            draw(app, &tabs, active, &mut frame, ImageProtocol::Off);
            frame.buffer_mut().clone()
        };
        sections.push(("History search results · 110×24", screen(&search_app(), 0)));

        // The picked match opens like a resumed session, with the conversation search open on the
        // query and moved to the match.
        let snapshot = store.load(footer).unwrap();
        let (history, anchor_at) =
            transcript_from_entries(snapshot.active_branch().unwrap(), Some(picked));
        let mut opened = base_app();
        opened.pending_search_anchor = opened
            .transcript
            .merge_history_after_header_at(history, anchor_at);
        input::open_transcript_search(&mut opened, "footer gap");
        opened.return_to_search = Some(tabs[0].id);
        settle_frames(&mut opened, &tabs, 1, 110, 24);
        sections.push((
            "A picked match in its session's tab · 110×24",
            screen(&opened, 1),
        ));
    }

    // Vix's poses, each caught at its moment: a blink, a glance while the agent works, and an ear
    // flick while the tab waits.
    for (title, state, at) in [
        ("Vix blinking (idle) · 110×12", RunState::Editing, 4_620),
        ("Vix reading (working) · 110×12", RunState::Running, 600),
        (
            "Vix glancing right (working) · 110×12",
            RunState::Running,
            1_600,
        ),
        (
            "Vix flicking an ear (waiting) · 110×12",
            RunState::AwaitingInteraction,
            1_800,
        ),
    ] {
        let mut posed = base_app();
        posed.state = state;
        posed.mascot_epoch = Instant::now() - std::time::Duration::from_millis(at);
        sections.push((title, render(&posed, 110, 12)));
    }

    let mut compact = conversation_app();
    compact.state = RunState::Editing;
    compact.prompt.clear();
    compact.cursor = 0;
    compact.context_window = Some(200_000);
    compact.context_percent = Some(82.0);
    crate::tui::status_band::open_compact_confirm(&mut compact);
    sections.push((
        "Compact confirmation (band icon) · 110×30",
        render(&compact, 110, 30),
    ));

    let mut path = conversation_app();
    path.band_path_selection = Some("F:/Data/codes/vanora/vanora".to_owned());
    sections.push(("Path selected on the band · 110×16", render(&path, 110, 16)));

    let conversation = conversation_app();
    sections.push((
        "Conversation, running · 110×56",
        render(&conversation, 110, 56),
    ));

    let mut session = conversation_app();
    session.state = RunState::Editing;
    session.prompt.clear();
    session.cursor = 0;
    session.context_window = Some(200_000);
    session.context_percent = Some(39.0);
    let now = i64::try_from(crate::tui::unix_now_ms() / 1_000).unwrap_or_default();
    session.plan_quota = Some(crate::runtime::PlanQuota {
        plan: Some("pro".to_owned()),
        windows: vec![
            crate::runtime::PlanQuotaWindow {
                used_percent: 38.0,
                window_minutes: Some(300),
                resets_at: Some(now + 2 * 3_600 + 14 * 60),
            },
            crate::runtime::PlanQuotaWindow {
                used_percent: 74.0,
                window_minutes: Some(10_080),
                resets_at: Some(now + 3 * 86_400 + 4 * 3_600),
            },
        ],
    });
    let mut stats = crate::runtime::SessionStatsSnapshot {
        session_id: Some("0198d2c4-7a1e-7c3b-9f20-5be1c8a04d11".to_owned()),
        total_messages: 128,
        user_messages: 42,
        assistant_messages: 86,
        tool_calls: 311,
        tool_results: 309,
        tokens: crate::runtime::SessionStatsTokens {
            input: 174_600,
            output: 48_200,
            cache_read: 2_219_300,
            cache_write: 18_400,
            total: 2_460_500,
        },
        cost: 3.412,
        cache_rebilled: 0.21,
        ..crate::runtime::SessionStatsSnapshot::default()
    };
    stats
        .cost_by_model
        .insert("anthropic/claude-opus-4-5".to_owned(), 3.1);
    stats.cost_by_model.insert("openai/gpt-5".to_owned(), 0.312);
    session.open_session_page();
    session.finish_session_page(
        Some("Fix the footer layout".to_owned()),
        Some(PathBuf::from(
            "~/.vanora/sessions/2026-11/0198d2c4-7a1e-7c3b-9f20-5be1c8a04d11.jsonl",
        )),
        Some(stats),
        None,
    );
    sections.push(("/session page · 110×44", render(&session, 110, 44)));

    // The agents sidebar while a batch and a single delegate work, the page of one agent beside
    // it, and the composer addressed to a run.
    {
        use crate::runtime::{
            BackgroundSubagentKind as Kind, BackgroundSubagentSnapshot as Run,
            BackgroundSubagentStatus as Status, SubagentStepSnapshot as Step,
            SubagentStepStatus as StepStatus, WorkflowRunSnapshot,
        };
        let now = crate::tui::unix_now_ms();
        let step = |agent: &str, prompt: &str, status, seconds: u64, activity: Option<&str>| Step {
            id: format!("step-{agent}"),
            agent: agent.to_owned(),
            prompt: prompt.to_owned(),
            cwd: None,
            owns: Vec::new(),
            status,
            model: Some("gpt-5.2-sol".to_owned()),
            model_source: Some("role".to_owned()),
            branch: None,
            output: (status == StepStatus::Completed).then(|| {
                "The footer gap comes from the band's own padding.\n\n- `MIN_GAP` is now the \
                 only spacing\n- 909 tests pass"
                    .to_owned()
            }),
            value: None,
            error: None,
            started_at_ms: (status != StepStatus::Pending).then(|| now - seconds * 1_000),
            ended_at_ms: status.is_terminal().then(|| now - 4_000),
            last_progress_at_ms: None,
            activity: activity.map(str::to_owned),
            log: vec![
                "▸ grep MIN_GAP in crates/vanora/src/tui".to_owned(),
                "▸ read crates/vanora/src/tui/src/widgets/status_line.rs".to_owned(),
                "“The gap is added twice: once by the band, once by the separator.”".to_owned(),
                "▸ bash cargo test -p vanora status_band".to_owned(),
            ],
            turns: 6,
            tool_calls: 11,
            tokens: 48_300,
            history_revision: 0,
        };
        let make = || {
            let mut agents = conversation_app();
            agents.state = RunState::Running;
            agents.subagent_runs = vec![
                Run {
                    task_id: "subagent-1".to_owned(),
                    parent_session_id: None,
                    kind: Kind::Single,
                    status: Status::Completed,
                    steps: vec![step(
                        "docs",
                        "Update the changelog for the footer fix",
                        StepStatus::Completed,
                        300,
                        None,
                    )],
                    output: None,
                    error: None,
                    started_at_ms: now - 300_000,
                    ended_at_ms: Some(now - 240_000),
                    origin: None,
                },
                Run {
                    task_id: "subagent-2".to_owned(),
                    parent_session_id: None,
                    kind: Kind::Parallel,
                    status: Status::Running,
                    steps: vec![
                        step(
                            "reviewer",
                            "Review the status band layout change for regressions",
                            StepStatus::Running,
                            95,
                            Some("bash cargo test -p vanora status_band"),
                        ),
                        step(
                            "explorer",
                            "Find every caller of gauge_spans",
                            StepStatus::Completed,
                            80,
                            None,
                        ),
                        step(
                            "tester",
                            "Run the narrow terminal tests",
                            StepStatus::Pending,
                            0,
                            None,
                        ),
                    ],
                    output: None,
                    error: None,
                    started_at_ms: now - 95_000,
                    ended_at_ms: None,
                    origin: None,
                },
                Run {
                    task_id: "subagent-3".to_owned(),
                    parent_session_id: None,
                    kind: Kind::Single,
                    status: Status::Running,
                    steps: vec![step(
                        "fixer",
                        "Even out the footer gap at 80 columns",
                        StepStatus::Running,
                        40,
                        Some("edit crates/vanora/src/tui/src/widgets/status_line.rs"),
                    )],
                    output: None,
                    error: None,
                    started_at_ms: now - 40_000,
                    ended_at_ms: None,
                    origin: None,
                },
                Run {
                    task_id: "subagent-4".to_owned(),
                    parent_session_id: None,
                    kind: Kind::Single,
                    status: Status::Running,
                    steps: vec![step(
                        "explorer",
                        "Map the callers of the band renderer",
                        StepStatus::Running,
                        20,
                        Some("grep render_band"),
                    )],
                    output: None,
                    error: None,
                    started_at_ms: now - 20_000,
                    ended_at_ms: None,
                    origin: Some("wf-2".to_owned()),
                },
            ];
            agents.unread_subagent_runs.insert("subagent-1".to_owned());
            agents.workflow_runs = vec![WorkflowRunSnapshot {
                id: "wf-2".to_owned(),
                title: Some("Status band review".to_owned()),
                started_at_ms: now - 62_000,
                queued: false,
                running: true,
                failed: false,
                cancelled: false,
                elapsed_ms: 62_000,
                output: "## phase: review\n## phase: merge\n".to_owned(),
            }];
            agents
        };
        sections.push((
            "Agents sidebar, two runs working · 140×36",
            render(&make(), 140, 36),
        ));

        // What the reviewer did so far: its task, a turn of searching and reading, and the tests
        // it runs now.
        let reviewer_history = || {
            use crate::runtime::{
                SubagentHistoryEntry as Entry, SubagentHistoryEvent as Event, SubagentHistoryPage,
                SubagentToolCall, SubagentToolStatus as ToolStatus,
            };
            let tool = |id: &str,
                        name: &str,
                        input: serde_json::Value,
                        status: ToolStatus,
                        output: &str,
                        duration_ms: Option<u64>| {
                Event::Tool(SubagentToolCall {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    input,
                    status,
                    output: Some(output.to_owned()),
                    output_truncated: false,
                    details: None,
                    ended_at_ms: duration_ms.map(|_| now),
                    duration_ms,
                })
            };
            let events = [
                (
                    95,
                    0,
                    Event::Prompt {
                        text:
                            "Review the status band layout change for regressions. Focus on narrow \
                           terminals and the footer gap."
                                .to_owned(),
                    },
                ),
                (
                    95,
                    1,
                    Event::Turn {
                        ended_at_ms: Some(now - 70_000),
                        tokens: 9_800,
                        stop_reason: Some("toolUse".to_owned()),
                        error: None,
                    },
                ),
                (
                    93,
                    1,
                    Event::Thinking {
                        text:
                            "The change touches the band renderer and the separator. I should find \
                           who calls gauge_spans, then check the gap at 80 columns.\nThe narrow \
                           layout drops segments from the right."
                                .to_owned(),
                        redacted: false,
                    },
                ),
                (
                    90,
                    1,
                    Event::Reply {
                        text: "I'll start with the renderer and its callers.".to_owned(),
                    },
                ),
                (
                    89,
                    1,
                    tool(
                        "call-1",
                        "grep",
                        serde_json::json!({"pattern": "gauge_spans", "path": "crates/vanora/src/tui/src"}),
                        ToolStatus::Completed,
                        "crates/vanora/src/tui/src/widgets/status_line.rs:212\n\
                     crates/vanora/src/tui/src/status_band.rs:88",
                        Some(120),
                    ),
                ),
                (
                    88,
                    1,
                    tool(
                        "call-2",
                        "read",
                        serde_json::json!({"path": "crates/vanora/src/tui/src/widgets/status_line.rs"}),
                        ToolStatus::Completed,
                        "pub(crate) fn gauge_spans(width: usize) -> Vec<Span<'static>> {\n    \
                     let gap = MIN_GAP + band_padding(width);\n    …\n}",
                        Some(30),
                    ),
                ),
                (
                    70,
                    2,
                    Event::Turn {
                        ended_at_ms: None,
                        tokens: 0,
                        stop_reason: None,
                        error: None,
                    },
                ),
                (
                    68,
                    2,
                    Event::Reply {
                        text: "The gap is added **twice**: once by the band and once by the \
                           separator. Running the band tests to confirm."
                            .to_owned(),
                    },
                ),
                (
                    66,
                    2,
                    tool(
                        "call-3",
                        "bash",
                        serde_json::json!({"command": "cargo test -p vanora status_band"}),
                        ToolStatus::Running,
                        "   Compiling vanora v0.1.0\n    Finished `test` profile\n     Running \
                     unittests src/lib.rs\n\nrunning 14 tests\ntest \
                     status_band::narrow_band_keeps_the_gap ... ok\ntest \
                     status_band::footer_gap_at_80 ... ok",
                        None,
                    ),
                ),
            ];
            let entries = events
                .into_iter()
                .enumerate()
                .map(|(index, (seconds_ago, turn, event))| Entry {
                    seq: index as u64 + 1,
                    revision: index as u64 + 1,
                    at_ms: now - seconds_ago * 1_000,
                    turn,
                    event,
                })
                .collect::<Vec<_>>();
            SubagentHistoryPage {
                task_id: "subagent-2".to_owned(),
                step: 0,
                revision: entries.len() as u64,
                first_seq: 1,
                dropped: 0,
                entries,
                more: false,
            }
        };
        let reviewer = AgentKey::Step {
            task_id: "subagent-2".to_owned(),
            index: 0,
        };
        let mut focused = make();
        let _ = focused.focus_agents();
        focused.select_agent(reviewer.clone());
        focused.open_agent(reviewer.clone());
        focused.apply_agent_history("subagent-2".to_owned(), 0, Ok(reviewer_history()));
        sections.push((
            "Agent history beside the focused sidebar · 140×40",
            render(&focused, 140, 40),
        ));

        // The reviewer's conversation opened in place in the sidebar, beside the conversation.
        let mut previewed = make();
        let _ = previewed.focus_agents();
        previewed.select_agent(reviewer.clone());
        previewed.toggle_sidebar_preview(&reviewer);
        previewed.apply_agent_history("subagent-2".to_owned(), 0, Ok(reviewer_history()));
        sections.push((
            "An agent's conversation previewed in the sidebar · 140×40",
            render(&previewed, 140, 40),
        ));

        // The running command focused and opened: its whole output so far.
        let mut opened = make();
        let _ = opened.focus_agents();
        opened.open_agent(reviewer.clone());
        opened.apply_agent_history("subagent-2".to_owned(), 0, Ok(reviewer_history()));
        opened.toggle_page_entry(crate::tui::PageEntry::History(9));
        sections.push((
            "Agent history, the running command opened · 140×40",
            render(&opened, 140, 40),
        ));
        // Too narrow for the sidebar, the page takes the whole width.
        sections.push((
            "Agent history on a narrow terminal · 78×36",
            render(&opened, 78, 36),
        ));

        let mut overview = make();
        let _ = overview.focus_agents();
        overview.open_agent(AgentKey::Run("subagent-2".to_owned()));
        overview.agent_page.focus = Some(crate::tui::PageEntry::Agent(0));
        sections.push((
            "A batch's overview, one agent focused · 140×36",
            render(&overview, 140, 36),
        ));

        let mut workflow = make();
        let _ = workflow.focus_agents();
        workflow.open_agent(AgentKey::Workflow("wf-2".to_owned()));
        sections.push((
            "A workflow and the agent it started · 140×30",
            render(&workflow, 140, 30),
        ));

        // Another session on the team, the shared task it took, and what it did.
        let member = "1f0c9a2e-7c3b-4b8e-9f20-5be1c8a04d11";
        let mut team = make();
        team.team_name = Some("vanora".to_owned());
        team.team_member = Some("lead".to_owned());
        team.team_sessions = vec![
            crate::runtime::TeamSession {
                id: member.to_owned(),
                name: Some("Code reviewer".to_owned()),
                title: None,
                workspace: Some("/home/dev/code/vanora".to_owned()),
                status: crate::runtime::TeamSessionStatus::Working,
                updated_at: now / 1_000 - 40,
            },
            crate::runtime::TeamSession {
                id: "2a7d0b31-0000-4000-8000-000000000002".to_owned(),
                name: None,
                title: Some("Fix the flaky retry test".to_owned()),
                workspace: Some("/home/dev/code/vanora-retry".to_owned()),
                status: crate::runtime::TeamSessionStatus::Idle,
                updated_at: now / 1_000 - 10,
            },
        ];
        let task =
            |id: &str, title: &str, status: &str, owner: Option<&str>| crate::runtime::TeamTask {
                id: id.to_owned(),
                title: title.to_owned(),
                details: String::new(),
                status: status.to_owned(),
                owner: owner.map(str::to_owned),
                depends_on: Vec::new(),
                created_by: "lead".to_owned(),
                updated_at: now / 1_000,
            };
        team.team_tasks = vec![
            task(
                "team-4",
                "Review the status band change",
                "in_progress",
                Some(member),
            ),
            task("team-5", "Write the changelog", "pending", None),
            task("team-7", "Fix the CI cache", "blocked", None),
            task("team-3", "Bump the version", "completed", None),
        ];
        let _ = team.focus_agents();
        team.open_agent(AgentKey::Team(member.to_owned()));
        let mut read = reviewer_history();
        read.entries.retain(|entry| entry.turn != 2);
        team.apply_team_history(
            member.to_owned(),
            Ok(crate::runtime::TeamSessionHistory {
                session_id: member.to_owned(),
                name: Some("Code reviewer".to_owned()),
                revision: 1,
                message_count: 9,
                unchanged: false,
                earlier: false,
                entries: read.entries,
            }),
        );
        sections.push((
            "A team session's page beside the sidebar · 140×40",
            render(&team, 140, 40),
        ));

        let mut steering = make();
        steering.prompt.clear();
        steering.cursor = 0;
        let _ = steering.focus_agents();
        steering.begin_subagent_steer(&AgentKey::Run("subagent-3".to_owned()), false);
        sections.push((
            "Composer addressed to a run · 140×20",
            render(&steering, 140, 20),
        ));
    }

    let mut asking = conversation_app();
    asking.prompt.clear();
    asking.cursor = 0;
    let (id, _) = asking.open_side_question("why did you skip the integration tests?");
    asking.push_side_question_text(
        id,
        "They need a running **Postgres**, and the sandbox blocks the network, so I ran the unit \
         tests instead",
    );
    sections.push((
        "/btw streaming while the agent works · 110×40",
        render(&asking, 110, 40),
    ));

    // An idle conversation whose session kept two earlier side questions.
    let with_history = || {
        let mut app = conversation_app();
        app.state = RunState::Editing;
        app.prompt.clear();
        app.cursor = 0;
        app.load_side_question_history(
            Some("preview".to_owned()),
            [
                (
                    "why did you skip the integration tests?",
                    "They need a running Postgres, and the sandbox blocks the network.",
                    42,
                ),
                (
                    "is the footer change backwards compatible?",
                    "Yes: the old keys still parse, and the new one is optional.",
                    14,
                ),
            ]
            .into_iter()
            .map(
                |(question, answer, minutes)| crate::runtime::SideQuestionRecord {
                    question: question.to_owned(),
                    answer: answer.to_owned(),
                    usage: None,
                    recorded_at_ms: crate::tui::unix_now_ms().saturating_sub(minutes * 60_000),
                },
            )
            .collect(),
        );
        app
    };
    let mut answered = with_history();
    let (id, _) = answered.open_side_question("which files did you change so far?");
    answered.push_side_question_text(
        id,
        "So far I changed three files:\n\n- `src/loader.rs`: reads `config.toml` before the \
         defaults\n- `src/config.rs`: the new `retries` key\n- `tests/loader.rs`: covers a \
         missing file\n\nNothing is committed yet.",
    );
    answered.finish_side_question(
        id,
        Ok(Some(crate::runtime::SideAnswer {
            question: "which files did you change so far?".to_owned(),
            text: String::new(),
            usage: Some(crate::runtime::ProviderUsage {
                input_tokens: 2_900,
                output_tokens: 180,
                cache_read_tokens: 26_400,
                total_tokens: 29_480,
                cost: Some(crate::runtime::ProviderUsageCost {
                    total: 0.0041,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            provider: "anthropic".to_owned(),
            model: "claude-opus-4-5".to_owned(),
        })),
    );
    sections.push(("/btw answered · 110×36", render(&answered, 110, 36)));

    let mut history = with_history();
    let (id, _) = history.open_side_question("which files did you change so far?");
    history.push_side_question_text(id, "So far I changed three files.");
    history.finish_side_question(
        id,
        Ok(Some(crate::runtime::SideAnswer {
            question: "which files did you change so far?".to_owned(),
            text: String::new(),
            usage: None,
            provider: "anthropic".to_owned(),
            model: "claude-opus-4-5".to_owned(),
        })),
    );
    history.close_side_question();
    history.open_side_question_picker();
    sections.push(("/btw history list · 110×36", render(&history, 110, 36)));

    let mut long = with_history();
    let (id, _) = long.open_side_question("walk me through the retry logic");
    long.push_side_question_text(
        id,
        &(1..=14)
            .map(|step| format!("{step}. Step {step} of the retry loop, explained in a sentence."))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    long.finish_side_question(
        id,
        Ok(Some(crate::runtime::SideAnswer {
            question: "walk me through the retry logic".to_owned(),
            text: String::new(),
            usage: None,
            provider: "anthropic".to_owned(),
            model: "claude-opus-4-5".to_owned(),
        })),
    );
    long.reopen_side_question(id);
    sections.push((
        "/btw long answer, scrollable · 110×32",
        render(&long, 110, 32),
    ));

    let mut autocomplete = base_app();
    autocomplete.quiet_startup = true;
    append_user_transcript_message(&mut autocomplete.transcript, "hello", "");
    stream_text(&mut autocomplete, 0, "Hi! What would you like to work on?");
    autocomplete.prompt = "/mo".to_owned();
    autocomplete.cursor = 3;
    autocomplete.prompt_autocomplete_menu = Some(PromptAutocompleteMenu {
        items: [
            ("/model", "Select the model"),
            ("/mode", "Switch the permission mode"),
            ("/move", "Move the session to another folder"),
        ]
        .into_iter()
        .map(|(label, description)| PromptAutocompleteItem {
            value: label.to_owned(),
            label: label.to_owned(),
            description: description.to_owned(),
            is_directory: false,
        })
        .collect(),
        selected: 0,
    });
    sections.push((
        "Slash autocomplete · 110×24",
        render(&autocomplete, 110, 24),
    ));

    let mut permission = conversation_app();
    permission.state = RunState::AwaitingInteraction;
    permission.prompt.clear();
    permission.cursor = 0;
    permission
        .pending_interactions
        .push_back(UiInteractionRequest::Remote {
            deferred: false,
            id: 3,
            kind: InteractionKind::Permission {
                reason: None,
                prefix_rule: None,
                tool_name: "bash".to_owned(),
                input: json!({ "command": "rm -rf target/debug/incremental" }),
                requested_by: None,
                owner_only: false,
            },
        });
    sections.push(("Permission prompt · 110×30", render(&permission, 110, 30)));

    let mut question = conversation_app();
    question.state = RunState::AwaitingInteraction;
    question.prompt.clear();
    question.cursor = 0;
    question.interaction_choice = 1;
    question
        .pending_interactions
        .push_back(UiInteractionRequest::Remote {
            deferred: false,
            id: 4,
            kind: InteractionKind::Question {
                question: "Which entry point should the runner use?".to_owned(),
                choices: vec!["src/main.rs".to_owned(), "src/lib.rs".to_owned()],
                questions: Vec::new(),
                target: None,
            },
        });
    sections.push(("Question with choices · 110×30", render(&question, 110, 30)));

    let mut streaming = conversation_app();
    streaming.streaming_tool_calls.insert(
        7,
        StreamingToolCall {
            id: "t9".to_owned(),
            name: "bash".to_owned(),
            arguments: "{\"command\":\"cargo clippy -p vanora --all-ta".to_owned(),
            complete: false,
        },
    );
    sections.push((
        "Tool call being written · 110×24",
        render(&streaming, 110, 24),
    ));
    let written = streaming
        .streaming_tool_calls
        .get_mut(&7)
        .expect("the streamed call");
    written.arguments = "{\"command\":\"cargo clippy -p vanora --all-targets\"}".to_owned();
    written.complete = true;
    sections.push((
        "Tool call written, not yet run · 110×24",
        render(&streaming, 110, 24),
    ));

    let mut queued = conversation_app();
    queued.remote_queue_steering = vec!["Also check the Windows path handling".to_owned()];
    queued.remote_queue_follow_up = vec!["Then run clippy on the tui crate".to_owned()];
    sections.push((
        "Plan with queued messages · 110×34",
        render(&queued, 110, 34),
    ));

    let mut picker = conversation_app();
    picker.state = RunState::Editing;
    picker.prompt.clear();
    picker.cursor = 0;
    picker.model_picker = Some(super::frame_layout::model_picker_state(6));
    sections.push(("Model picker · 110×34", render(&picker, 110, 34)));

    crate::tui::widgets::status_line::TEST_SYMBOLS
        .with(|symbols| symbols.set(crate::tui::widgets::status_line::POWERLINE_SYMBOLS));
    sections.push((
        "Powerline glyphs (Oh My Posh font) · 110×20",
        render(&conversation_app(), 110, 20),
    ));
    crate::tui::widgets::status_line::TEST_SYMBOLS
        .with(|symbols| symbols.set(crate::tui::widgets::status_line::UNICODE_SYMBOLS));

    let narrow = conversation_app();
    sections.push(("Narrow · 64×40", render(&narrow, 64, 40)));

    let mut html = String::from(
        "<!doctype html><meta charset=utf-8><title>vanora tui preview</title><style>\
         body{background:#0b0c10;color:#ddd;font-family:system-ui;margin:24px}\
         h2{font-weight:500;font-size:15px;color:#aaa;margin:28px 0 8px}\
         .term{display:inline-block;padding:10px 12px;border-radius:8px;background:#16171d;\
         box-shadow:0 0 0 1px #2a2c36}\
         .row{white-space:pre;font-family:'CaskaydiaCove Nerd Font Mono','CaskaydiaMono Nerd Font','Cascadia Mono PL','Cascadia Mono','JetBrains Mono',Consolas,monospace;\
         font-size:13px;line-height:17px;height:17px}\
         .row span{display:inline-block}</style>",
    );
    let head = html.clone();
    for (index, (title, buffer)) in sections.iter().enumerate() {
        let section = format!(
            "<h2>{title}</h2><div class=term>{}</div>",
            buffer_html(buffer)
        );
        html.push_str(&section);
        let page = PathBuf::from(&dir).join(format!("frame-{index}.html"));
        std::fs::write(&page, format!("{head}{section}")).expect("write preview frame");
    }
    let path = PathBuf::from(dir).join("tui-preview.html");
    std::fs::write(&path, html).expect("write preview");
    eprintln!("wrote {}", path.display());
}
