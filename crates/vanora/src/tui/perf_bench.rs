//! Frame-cost measurements for a long session.
//!
//! These are ignored by default; run them in release mode to see where a frame spends its time:
//!
//! ```text
//! cargo test --release -p vanora perf_bench -- --ignored --nocapture --test-threads=1
//! ```

use super::*;
use crate::tui::run::append_submitted_prompt;
use std::time::Instant;

const WIDTH: u16 = 160;
const HEIGHT: u16 = 50;

fn init_theme() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = theme::initialize(Some("dark"));
    });
}

fn bench_tab(app: App) -> Tab {
    let (prompt_tx, _) = mpsc::unbounded_channel();
    let (queue_tx, _) = mpsc::unbounded_channel();
    let (dequeue_tx, _) = mpsc::unbounded_channel();
    let (setting_tx, _) = mpsc::unbounded_channel();
    let (cancel_tx, _) = tokio::sync::watch::channel(CancelCommand::Idle);
    Tab {
        id: 0,
        title: "bench".to_owned(),
        app,
        autocomplete_root: None,
        git_branch: None,
        session_reader: None,
        session_name_control: None,
        local_resources: None,
        session_store: None,
        session_id: None,
        bash_control: BashControlHandle::default(),
        queue_control: None,
        host: None,
        remote_session_id: None,
        remote_workspace: None,
        prompt_tx: Some(prompt_tx),
        queue_tx,
        dequeue_tx,
        setting_tx,
        remote_interaction_tx: None,
        cancel_tx,
        worker: None,
        interaction_worker: None,
    }
}

fn markdown_reply(turn: usize) -> String {
    format!(
        "## Step {turn}\n\nHere is what I found while reading the **module** and its `helpers`. \
         The change touches several files, so I will walk through them one at a time and explain \
         the reasoning behind each edit before running the tests again.\n\n\
         - first item with `code` and a [link](https://example.com/{turn})\n\
         - second item that is long enough to wrap across more than one row of the transcript \
           window at the default width\n\
         - third item\n\n\
         ```rust\nfn example_{turn}(value: usize) -> usize {{\n    let doubled = value * 2;\n    \
         doubled + {turn}\n}}\n```\n\n\
         | column | value |\n|---|---|\n| a | {turn} |\n| b | {} |\n\n\
         That should cover it.\n",
        turn * 2
    )
}

fn bash_output(turn: usize, call: usize, lines: usize) -> String {
    (0..lines)
        .map(|line| {
            format!(
                "turn {turn} call {call} line {line}: compiling crate-{line} v0.1.{line} (/work/crates/crate-{line})"
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Appends one finished agent turn: a prompt, a markdown reply, `tools` bash calls and a closing
/// paragraph.
fn append_turn(app: &mut App, turn: usize, tools: usize, output_lines: usize) {
    append_submitted_prompt(
        &mut app.transcript,
        &format!("Please look at task number {turn} and fix the failing tests in the module"),
        "",
    );
    app.handle_agent_event(AgentEvent::AgentStart);
    app.handle_agent_event(AgentEvent::TextDelta {
        text: markdown_reply(turn),
    });
    for call in 0..tools {
        let id = format!("call-{turn}-{call}");
        app.handle_agent_event(AgentEvent::ToolCallStart {
            id: id.clone(),
            name: "bash".to_owned(),
            input: json!({ "command": format!("cargo test -p crate-{call} --all-features") }),
            arguments_error: None,
        });
        app.handle_agent_event(AgentEvent::ToolCallEnd {
            id,
            name: "bash".to_owned(),
            content: bash_output(turn, call, output_lines),
            is_error: false,
            details: None,
            duration_ms: Some(1200),
        });
    }
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "All of the tests pass now.\n".to_owned(),
    });
    app.handle_agent_event(AgentEvent::AgentEnd);
}

fn long_session(turns: usize) -> Vec<Tab> {
    init_theme();
    let mut app = App::new("test-provider", None, "test-model", String::new(), None);
    for turn in 0..turns {
        append_turn(&mut app, turn, 3, 120);
    }
    vec![bench_tab(app)]
}

struct Bench {
    terminal: Terminal<ratatui::backend::TestBackend>,
}

impl Bench {
    fn new() -> Self {
        Self {
            terminal: Terminal::new(ratatui::backend::TestBackend::new(WIDTH, HEIGHT))
                .expect("bench terminal"),
        }
    }

    /// One frame the way the event loop paints it: `draw` into ratatui's buffer, then the diff.
    fn frame(&mut self, tabs: &mut [Tab]) -> DrawnRows {
        let mut drawn = None;
        self.terminal
            .draw(|frame| {
                drawn = Some(draw(&tabs[0].app, tabs, 0, frame, ImageProtocol::Off));
            })
            .expect("draw");
        let mut drawn = drawn.expect("frame drawn");
        // The loop hands the frame's report back to the app; the search reads its text from it.
        let app = &mut tabs[0].app;
        app.transcript_rows = drawn.painted_rows.max(1);
        if let Some(text) = drawn.transcript_text.take() {
            app.last_transcript_text = text;
        }
        app.document_rows = drawn.document_rows;
        drawn
    }
}

fn time<R>(label: &str, iterations: usize, mut f: impl FnMut(usize) -> R) {
    // One untimed pass settles the caches the measured frames are meant to reuse.
    let _ = f(0);
    let started = Instant::now();
    for iteration in 0..iterations {
        std::hint::black_box(f(iteration + 1));
    }
    let per = started.elapsed() / u32::try_from(iterations).unwrap_or(1);
    println!("{label:<52} {:>10.3} ms/frame", per.as_secs_f64() * 1000.0);
}

#[test]
#[ignore = "timing harness; run with --release --ignored --nocapture"]
fn perf_bench_frames() {
    let turns = std::env::var("VANORA_BENCH_TURNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(200usize);
    let started = Instant::now();
    let mut tabs = long_session(turns);
    println!(
        "session: {turns} turns, {} bytes of transcript, {} tool cards, built in {:?}",
        tabs[0].app.transcript.text.len(),
        tabs[0].app.transcript.tool_details.len(),
        started.elapsed()
    );
    let mut bench = Bench::new();
    let first = Instant::now();
    let drawn = bench.frame(&mut tabs);
    println!(
        "{:<52} {:>10.3} ms ({} document rows)",
        "first frame (full layout)",
        first.elapsed().as_secs_f64() * 1000.0,
        drawn.document_rows
    );

    time("idle repaint (spinner tick, nothing changed)", 50, |_| {
        bench.frame(&mut tabs)
    });

    time("scroll one row up per frame", 50, |iteration| {
        tabs[0].app.scroll_from_bottom = iteration;
        bench.frame(&mut tabs)
    });
    tabs[0].app.scroll_from_bottom = 0;

    time("streaming text delta per frame", 50, |iteration| {
        if iteration == 0 {
            tabs[0].app.handle_agent_event(AgentEvent::AgentStart);
        }
        tabs[0].app.handle_agent_event(AgentEvent::TextDelta {
            text: format!("word{iteration} and some more streamed text "),
        });
        bench.frame(&mut tabs)
    });
    tabs[0].app.handle_agent_event(AgentEvent::AgentEnd);

    time("streaming bash output per frame", 50, |iteration| {
        let id = "call-live".to_owned();
        if iteration == 0 {
            tabs[0].app.handle_agent_event(AgentEvent::ToolCallStart {
                id: id.clone(),
                name: "bash".to_owned(),
                input: json!({ "command": "cargo build" }),
                arguments_error: None,
            });
        }
        tabs[0].app.handle_agent_event(AgentEvent::ToolCallOutput {
            id,
            delta: format!("   Compiling crate-{iteration} v0.1.0\n"),
            truncated: false,
        });
        bench.frame(&mut tabs)
    });

    time("typing into the prompt per frame", 50, |iteration| {
        let app = &mut tabs[0].app;
        app.prompt.push(char::from(b'a' + (iteration % 26) as u8));
        app.cursor = app.prompt.len();
        bench.frame(&mut tabs)
    });
    tabs[0].app.prompt.clear();
    tabs[0].app.cursor = 0;

    let ids: Vec<u64> = tabs[0].app.transcript.tool_order.clone();
    time(
        "move tool focus per frame (full relayout)",
        10,
        |iteration| {
            tabs[0].app.tool_detail_focus = Some(ids.len() - 1 - (iteration % 8));
            bench.frame(&mut tabs)
        },
    );
    tabs[0].app.tool_detail_focus = None;

    time("toggle one tool card expanded per frame", 10, |iteration| {
        let id = ids[ids.len() - 1];
        if iteration % 2 == 0 {
            tabs[0].app.expanded_tool_details.insert(id);
        } else {
            tabs[0].app.expanded_tool_details.remove(&id);
        }
        bench.frame(&mut tabs)
    });
    tabs[0].app.expanded_tool_details.clear();

    let bottom = tabs[0].app.document_rows.saturating_sub(5);
    tabs[0].app.transcript_selection = Some(TranscriptSelection {
        anchor: TranscriptCell {
            document_row: bottom.saturating_sub(10),
            column: 0,
        },
        cursor: TranscriptCell {
            document_row: bottom,
            column: 10,
        },
        dragged: true,
    });
    time("drag selection repaint per frame", 50, |iteration| {
        if let Some(selection) = tabs[0].app.transcript_selection.as_mut() {
            selection.cursor.column = (iteration % 40) as u16;
        }
        bench.frame(&mut tabs)
    });
    tabs[0].app.transcript_selection = None;

    time("resize width per frame (full relayout)", 6, |iteration| {
        let width = if iteration % 2 == 0 { WIDTH } else { WIDTH - 1 };
        bench.terminal = Terminal::new(ratatui::backend::TestBackend::new(width, HEIGHT))
            .expect("bench terminal");
        bench.frame(&mut tabs)
    });
    bench = Bench::new();
    bench.frame(&mut tabs);

    tabs[0].app.search = Some(input::TranscriptSearch::new());
    bench.frame(&mut tabs);
    time("type into an open search per frame", 20, |iteration| {
        let app = &mut tabs[0].app;
        if let Some(search) = app.search.as_mut() {
            search.editor.query = if iteration % 2 == 0 {
                "crate-1".to_owned()
            } else {
                "crate-12".to_owned()
            };
        }
        input::refresh_transcript_search(app);
        bench.frame(&mut tabs)
    });
    time("repaint with an open search per frame", 20, |_| {
        bench.frame(&mut tabs)
    });
    tabs[0].app.search = None;
    bench.frame(&mut tabs);
}

/// Splits one full layout of a long session into its parts.
#[test]
#[ignore = "timing harness; run with --release --ignored --nocapture"]
fn perf_bench_layout_parts() {
    let tabs = long_session(200);
    let transcript = &tabs[0].app.transcript;
    let expanded = HashSet::new();
    let toggled = HashSet::new();
    let toggled_cards = HashSet::new();
    let request = TranscriptRenderRequest {
        expanded: &expanded,
        all_tool_details_expanded: false,
        focused: None,
        width: usize::from(WIDTH) - 2,
        workspace_root: None,
        hide_thinking: false,
        toggled_thinking: &toggled,
        summary_cards_expanded: false,
        toggled_summary_cards: &toggled_cards,
        tool_details_key: "ctrl+o",
    };
    let key = RenderKey::new(&request);
    time("build_render_cache (whole layout)", 5, |_| {
        transcript.build_render_cache(&key).blocks.len()
    });
    time("tool cards only (render_with_inset x all)", 5, |_| {
        transcript
            .tool_details
            .iter()
            .map(|(id, detail)| transcript.tool_card_rows(*id, detail, &key).len())
            .sum::<usize>()
    });
    let reply = markdown_reply(7);
    time("markdown_lines of one reply x200", 5, |_| {
        (0..200)
            .map(|_| {
                let mut layout = MarkdownLayout::default();
                widgets::markdown::markdown_lines(&reply, &mut layout, usize::from(WIDTH) - 2)
                    .lines
                    .len()
            })
            .sum::<usize>()
    });
    let cache = transcript.build_render_cache(&key);
    time("wrap + band every cached block", 5, |_| {
        cache
            .blocks
            .iter()
            .map(|block| {
                wrap_transcript_block_lines(&block.content, key.width, false)
                    .0
                    .len()
            })
            .sum::<usize>()
    });
    println!(
        "blocks: {}, content rows: {}",
        cache.blocks.len(),
        cache
            .blocks
            .iter()
            .map(|b| b.content.rows.len())
            .sum::<usize>()
    );
}

/// Streams into one block that never reaches a blank line, so the open tail grows every frame.
#[test]
#[ignore = "timing harness; run with --release --ignored --nocapture"]
fn perf_bench_streaming_tails() {
    let mut tabs = long_session(20);
    let mut bench = Bench::new();
    bench.frame(&mut tabs);

    tabs[0].app.handle_agent_event(AgentEvent::AgentStart);
    tabs[0].app.handle_agent_event(AgentEvent::TextDelta {
        text: "Here is the file:\n\n```rust\n".to_owned(),
    });
    for (label, lines) in [
        ("first 100 lines", 100usize),
        ("next 400 lines", 400),
        ("next 1000 lines", 1000),
    ] {
        let started = Instant::now();
        for line in 0..lines {
            tabs[0].app.handle_agent_event(AgentEvent::TextDelta {
                text: format!("    let value_{line} = compute(value_{line} + {line}); // note\n"),
            });
            bench.frame(&mut tabs);
        }
        let per = started.elapsed() / u32::try_from(lines).unwrap_or(1);
        println!(
            "{:<52} {:>10.3} ms/frame",
            format!("code fence stream, {label}"),
            per.as_secs_f64() * 1000.0
        );
    }
    tabs[0].app.handle_agent_event(AgentEvent::TextDelta {
        text: "```\n".to_owned(),
    });
    tabs[0].app.handle_agent_event(AgentEvent::AgentEnd);

    tabs[0].app.handle_agent_event(AgentEvent::AgentStart);
    tabs[0].app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ThinkingStart { content_index: 0 },
    });
    let started = Instant::now();
    let lines = 600usize;
    for line in 0..lines {
        tabs[0].app.handle_agent_event(AgentEvent::AssistantStream {
            event: AssistantStreamEvent::ThinkingDelta {
                content_index: 0,
                delta: format!("thinking about step {line} of the plan without a blank line, "),
            },
        });
        bench.frame(&mut tabs);
    }
    let per = started.elapsed() / u32::try_from(lines).unwrap_or(1);
    println!(
        "{:<52} {:>10.3} ms/frame",
        "thinking paragraph stream (600 deltas)",
        per.as_secs_f64() * 1000.0
    );
    tabs[0].app.handle_agent_event(AgentEvent::AgentEnd);

    let id = "call-big".to_owned();
    tabs[0].app.handle_agent_event(AgentEvent::ToolCallStart {
        id: id.clone(),
        name: "bash".to_owned(),
        input: json!({ "command": "cargo build --verbose" }),
        arguments_error: None,
    });
    for (label, lines) in [("first 200 lines", 200usize), ("next 1800 lines", 1800)] {
        let started = Instant::now();
        for line in 0..lines {
            tabs[0].app.handle_agent_event(AgentEvent::ToolCallOutput {
                id: id.clone(),
                delta: format!(
                    "   Compiling crate-{line} v0.1.{line} (/work/crates/crate-{line})\n"
                ),
                truncated: false,
            });
            bench.frame(&mut tabs);
        }
        let per = started.elapsed() / u32::try_from(lines).unwrap_or(1);
        println!(
            "{:<52} {:>10.3} ms/frame",
            format!("bash output stream, {label}"),
            per.as_secs_f64() * 1000.0
        );
    }
}
