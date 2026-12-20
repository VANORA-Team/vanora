use super::*;

mod agents_sidebar;
mod ask_form;
mod frame_layout;
mod history_tabs;
mod key_dispatch;
mod model_pickers;
mod mouse_selection;
mod panel_rows;
mod runtime_status;
mod sessions;
mod settings_pickers;
mod side_question;
mod slash_commands;
mod status_band;
mod text_wrap;
mod transcript_cache;
mod transcript_content;
mod transcript_search;

fn init_test_theme() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = theme::initialize(Some("dark"));
    });
}

fn push_tool_call(transcript: &mut Transcript, call_id: &str, command: &str, output: &str) {
    transcript.record_tool_start(
        call_id.to_owned(),
        "bash".to_owned(),
        json!({ "command": command }),
    );
    transcript.record_tool_end(call_id, output.to_owned(), false, Some(120), None);
}

fn test_png_base64() -> String {
    use image::ImageEncoder;
    let mut buffer = image::RgbaImage::new(6, 4);
    for (x, y, pixel) in buffer.enumerate_pixels_mut() {
        *pixel = image::Rgba([(x * 40) as u8, (y * 60) as u8, 128, 255]);
    }
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(buffer.as_raw(), 6, 4, image::ExtendedColorType::Rgba8)
        .expect("encode test png");
    STANDARD.encode(bytes)
}

fn strip_ansi(text: &str) -> String {
    let mut visible = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(length) = terminal_escape_sequence_len(rest) {
            rest = &rest[length..];
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("non-empty text has a grapheme");
        visible.push_str(grapheme);
        rest = &rest[grapheme.len()..];
    }
    visible
}

fn question_interaction() -> UiInteractionRequest {
    UiInteractionRequest::Remote {
        deferred: false,
        id: 1,
        kind: InteractionKind::Question {
            question: "Continue?".to_owned(),
            choices: Vec::new(),
            questions: Vec::new(),
            target: None,
        },
    }
}

fn test_local_session(directory: &std::path::Path) -> vanora_core::runtime::AgentSession {
    vanora_core::runtime::AgentSession::new(vanora_core::runtime::RunConfig {
        provider: "openai".parse().unwrap(),
        api: None,
        model: "gpt-4o-mini".into(),
        api_key: "test-key".into(),
        api_key_override: None,
        base_url_override: None,
        base_url: None,
        google_cloud_project: None,
        google_cloud_location: None,
        tool_dir: directory.to_path_buf(),
        workspace_trusted: true,
        no_context_files: true,
        system_prompt: None,
        append_system_prompt: Vec::new(),
        agent_user_dir: directory.join("user-agents"),
        agent_project_dir: directory.join("project-agents"),
        request_options: Default::default(),
        thinking_selection: ThinkingSelection::Unspecified,
        permission_mode: Default::default(),
        permission_preset: None,
        sandbox_mode: None,
        approval_policy: None,
        auto_review: None,
        tool_execution_mode: Default::default(),
        mcp: Default::default(),
        scoped_models: Vec::new(),
        auto_resize_images: true,
    })
    .unwrap()
}

fn test_app() -> App {
    init_test_theme();
    App::new("test-provider", None, "test-model", String::new(), None)
}

fn test_app_with_active_goal() -> App {
    let mut app = test_app();
    app.goal_state
        .execute(&serde_json::json!({
            "action": "set",
            "title": "Ship /goal",
            "description": "Add a TUI slash command for the session goal",
            "success_criteria": "cargo test --package vanora passes",
            "verification": "Open /goal and read the panel",
            "constraints": "No new dependencies"
        }))
        .expect("goal set");
    app.goal_state
        .execute(&serde_json::json!({
            "action": "update",
            "progress": "Panel wired"
        }))
        .expect("goal update");
    app
}

fn session_picker_with(
    items: Vec<SessionPickerItem>,
    current_dir: Option<PathBuf>,
) -> SessionPicker {
    SessionPicker::new(items, current_dir, None)
}

fn session_item(id: SessionId, name: &str, cwd: Option<&str>) -> SessionPickerItem {
    SessionPickerItem {
        id,
        name: name.to_owned(),
        display_name: None,
        entries: 1,
        cwd: cwd.map(PathBuf::from),
        last_message_at_ms: None,
        path: None,
        parent_session: None,
    }
}

/// A tab the resume tests move between tabs; nothing sends on its channels.
fn test_tab(id: usize) -> Tab {
    let (prompt_tx, _) = mpsc::unbounded_channel();
    let (queue_tx, _) = mpsc::unbounded_channel();
    let (dequeue_tx, _) = mpsc::unbounded_channel();
    let (setting_tx, _) = mpsc::unbounded_channel();
    let (cancel_tx, _) = tokio::sync::watch::channel(CancelCommand::Idle);
    Tab {
        id,
        title: format!("Tab {id}"),
        app: test_app(),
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

/// Paints one transcript window the way the fullscreen body does: `output_pad` columns of
/// padding on each side, rows wrapped to the width between them.
fn draw_transcript_window(
    app: &App,
    body: &[Line<'static>],
    width: u16,
    height: u16,
    output_rows: usize,
    output_pad: usize,
) -> ratatui::buffer::Buffer {
    draw_transcript_window_with(
        app,
        body,
        width,
        height,
        output_rows,
        output_pad,
        false,
        ImageProtocol::Off,
    )
    .0
}

/// `draw_transcript_window` with a drag-selection flag and one image protocol, with the hit
/// rows the paint reported beside the buffer.
#[allow(clippy::too_many_arguments)] // Mirrors the paint inputs; test-only helper.
fn draw_transcript_window_with(
    app: &App,
    body: &[Line<'static>],
    width: u16,
    height: u16,
    output_rows: usize,
    output_pad: usize,
    selectable: bool,
    image_protocol: ImageProtocol,
) -> (ratatui::buffer::Buffer, TranscriptHitRows) {
    let lines = TranscriptLines::from_text(
        Vec::new(),
        text::wrap_lines(
            body,
            transcript_output_width(usize::from(width), output_pad, app.scrollbar_mode),
        ),
    );
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, height)).expect("test terminal");
    let mut frame = terminal.get_frame();
    let hits = draw_transcript_lines(
        &mut frame,
        app,
        &lines,
        None,
        TranscriptWindow {
            start_row: 0,
            rows: output_rows,
            left_pad: output_pad,
            image_cell_size: image_protocol.is_enabled().then(ImageCellSize::default),
            selectable,
            outer_width: None,
            viewport_offset: (0, 0),
        },
    );
    (frame.buffer_mut().clone(), hits)
}

fn mouse_event(kind: MouseEventKind, row: u16, column: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn drag_selection(anchor: (usize, u16), cursor: (usize, u16)) -> TranscriptSelection {
    TranscriptSelection {
        source: [None, None],
        anchor: TranscriptCell {
            document_row: anchor.0,
            column: anchor.1,
        },
        cursor: TranscriptCell {
            document_row: cursor.0,
            column: cursor.1,
        },
        dragged: true,
    }
}

/// Selectable transcript rows whose text already carries the window's left pad, the way a
/// painted transcript reports them.
fn selection_rows(rows: &[&str], left_pad: u16, width: u16) -> TranscriptRows {
    TranscriptRows {
        first_row: 4,
        first_line: 4,
        left_pad,
        width,
        rows: rows.iter().map(|row| (*row).to_owned()).collect(),
        ..Default::default()
    }
}

/// The open transcript search.
fn search(app: &App) -> &TranscriptSearch {
    app.search.as_ref().expect("the search stays open")
}

/// One search occurrence covering columns `start..end` of `row`.
fn search_match(row: usize, start: usize, end: usize) -> TranscriptSearchMatch {
    TranscriptSearchMatch {
        segments: vec![SearchSegment { row, start, end }],
    }
}

/// One search occurrence starting at column 0 of `row`.
fn search_match_on_row(row: usize) -> TranscriptSearchMatch {
    search_match(row, 0, 1)
}

/// A frame of `height` rows at 80 columns, as one string per row, with what `draw` reported.
fn draw_rows(app: &App, tabs: &[Tab], width: u16, height: u16) -> (Vec<String>, DrawnRows) {
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, height)).expect("test terminal");
    let mut frame = terminal.get_frame();
    let drawn = draw(app, tabs, 0, &mut frame, ImageProtocol::Off);
    (frame_rows(frame.buffer_mut(), width, height), drawn)
}

/// The cells `draw` paints for `app`, so a test can assert the style of a composited row.
fn draw_frame_buffer(app: &App, tabs: &[Tab], width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, height)).expect("test terminal");
    let mut frame = terminal.get_frame();
    draw(app, tabs, 0, &mut frame, ImageProtocol::Off);
    frame.buffer_mut().clone()
}

/// Paints `app` as tab `active` of `tabs` and hands each frame back the way the frame loop does,
/// until nothing is left to settle: an open search's matches, and a pending anchor's jump.
fn settle_frames(app: &mut App, tabs: &[Tab], active: usize, width: u16, height: u16) {
    let mut painted = conversation::PaintedScroll::default();
    for _ in 0..4 {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height))
            .expect("test terminal");
        let mut frame = terminal.get_frame();
        let mut rows = draw(app, tabs, active, &mut frame, ImageProtocol::Off);
        if !conversation::after_frame(app, &mut rows, &mut painted) {
            break;
        }
    }
}

/// An app whose transcript is long enough to scroll a 24-row window.
fn scrollable_app() -> App {
    let mut app = test_app();
    app.state = RunState::Editing;
    let history = (0..40)
        .map(|index| format!("history row {index}\n"))
        .collect::<String>();
    app.transcript.push_str(&history);
    app
}

fn column_symbols(buffer: &ratatui::buffer::Buffer, column: u16) -> String {
    (0..buffer.area.height)
        .map(|row| buffer[(column, row)].symbol())
        .collect()
}

/// Every row of `buffer` as text, one entry per screen row.
fn frame_rows(buffer: &ratatui::buffer::Buffer, width: u16, height: u16) -> Vec<String> {
    (0..height)
        .map(|row| {
            (0..width)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
        })
        .collect()
}

fn row_symbols(buffer: &ratatui::buffer::Buffer, row: u16) -> String {
    (0..buffer.area.width)
        .map(|column| buffer[(column, row)].symbol())
        .collect()
}
