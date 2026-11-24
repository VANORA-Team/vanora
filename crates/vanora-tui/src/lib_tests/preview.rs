//! Renders a handful of representative frames to an HTML gallery, so a change to the chrome can be
//! looked at in a browser instead of a terminal.
//!
//! Run with `VANORA_TUI_PREVIEW=<dir> cargo test -p vanora-tui preview_gallery -- --ignored`; the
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
        json!({"path": "/home/dev/code/vanora/crates/vanora-tui/src/widgets/footer.rs", "offset": 120, "limit": 40}),
        "fn footer_model_right(app: &App, stats_left_width: usize, width: usize) -> String {\n    if app.needs_login {\n        return sanitize_single_line(&app.model_label);\n    }\n    let thinking = match app.thinking_selection {",
        false,
        None,
    );
    tool(
        &mut app,
        "t2",
        "bash",
        json!({"command": "cargo test -p vanora-tui footer -- --quiet"}),
        "running 9 tests\n.........\ntest result: ok. 9 passed; 0 failed; 0 ignored",
        false,
        None,
    );
    app.handle_agent_event(AgentEvent::ToolCallStart {
        id: "t3".to_owned(),
        name: "edit".to_owned(),
        input: json!({"path": "/home/dev/code/vanora/crates/vanora-tui/src/widgets/footer.rs", "edits": []}),
        arguments_error: None,
    });
    app.handle_agent_event(AgentEvent::ToolCallPreview {
        id: "t3".to_owned(),
        details: json!({"editDiff": {
            "path": "crates/vanora-tui/src/widgets/footer.rs",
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
        json!({"path": "/home/dev/code/vanora/crates/vanora-tui/src/widgets/footer.rs", "edits": []}),
        "Successfully replaced 1 block in footer.rs.",
        false,
        Some(json!({"editDiff": {
            "path": "crates/vanora-tui/src/widgets/footer.rs",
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
        json!({"pattern": "MIN_GAP", "path": "crates/vanora-tui/src"}),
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
        output: " M crates/vanora-tui/src/widgets/footer.rs
?? notes.md"
            .to_owned(),
        is_error: true,
        cancelled: false,
        exit_code: Some(1),
        full_output_path: None,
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
        input: json!({"command": "cargo test -p vanora-tui"}),
        arguments_error: None,
    });
    app.handle_agent_event(AgentEvent::ToolCallOutput {
        id: "t5".to_owned(),
        delta: "   Compiling vanora-tui v0.1.0\n    Finished test profile in 41.2s\n     Running unittests src/lib.rs\n".to_owned(),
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
    app.session_usage = Some(SessionUsageTotals {
        input: 48_200,
        output: 6_150,
        cache_read: 212_000,
        cache_write: 18_400,
        cost: 0.4821,
    });
    app.last_cache_hit_rate = Some(76.4);
    let first_token = Instant::now();
    app.token_speed.start();
    app.token_speed.first_token(first_token);
    app.token_speed
        .finish(1_240, first_token + Duration::from_secs(20));
    app.plan_quota = Some(vanora_core::PlanQuota {
        plan: Some("plus".to_owned()),
        windows: vec![
            vanora_core::PlanQuotaWindow {
                used_percent: 23.0,
                window_minutes: Some(300),
                resets_at: None,
            },
            vanora_core::PlanQuotaWindow {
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

    let conversation = conversation_app();
    sections.push((
        "Conversation, running · 110×56",
        render(&conversation, 110, 56),
    ));

    let mut usage = conversation_app();
    usage.state = RunState::Editing;
    usage.show_usage = true;
    usage.prompt.clear();
    usage.cursor = 0;
    sections.push(("Usage page · 110×30", render(&usage, 110, 30)));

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
            id: 3,
            kind: InteractionKind::Permission {
                tool_name: "bash".to_owned(),
                input: json!({ "command": "rm -rf target/debug/incremental" }),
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
            id: 4,
            kind: InteractionKind::Question {
                question: "Which entry point should the runner use?".to_owned(),
                choices: vec!["src/main.rs".to_owned(), "src/lib.rs".to_owned()],
            },
        });
    sections.push(("Question with choices · 110×30", render(&question, 110, 30)));

    let mut streaming = conversation_app();
    streaming.streaming_tool_calls.insert(
        7,
        StreamingToolCall {
            id: "t9".to_owned(),
            name: "bash".to_owned(),
            arguments: "{\"command\"".to_owned(),
        },
    );
    sections.push(("Streaming tool call · 110×24", render(&streaming, 110, 24)));

    let mut picker = conversation_app();
    picker.state = RunState::Editing;
    picker.prompt.clear();
    picker.cursor = 0;
    picker.model_picker = Some(super::frame_layout::model_picker_state(6));
    sections.push(("Model picker · 110×34", render(&picker, 110, 34)));

    crate::widgets::status_line::TEST_SYMBOLS
        .with(|symbols| symbols.set(crate::widgets::status_line::POWERLINE_SYMBOLS));
    sections.push((
        "Powerline glyphs (Oh My Posh font) · 110×20",
        render(&conversation_app(), 110, 20),
    ));
    crate::widgets::status_line::TEST_SYMBOLS
        .with(|symbols| symbols.set(crate::widgets::status_line::UNICODE_SYMBOLS));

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
