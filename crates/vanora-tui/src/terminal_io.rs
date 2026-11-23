//! Terminal I/O: the terminal session, restore, exit output, the external editor,
//! termination signals, input event draining, and hyperlink capability probing.

use super::*;

pub(crate) struct TerminalSession {
    pub(crate) terminal_io: TerminalIo,
}

#[derive(Clone)]
pub(crate) struct TerminalIo(pub(crate) Arc<Mutex<TerminalState>>);

#[derive(Default)]
pub(crate) struct TerminalState {
    pub(crate) restored: bool,
    pub(crate) tui_mode: preferences::TuiMode,
    /// Row history for `tuiMode=regular`; unused in fullscreen mode.
    pub(crate) main_screen: main_screen::MainScreenRenderer,
    pub(crate) terminal_focused: bool,
    pub(crate) keyboard_enhancement_pushed: bool,
    pub(crate) modify_other_keys_active: bool,
    // Bumped whenever the alternate screen is entered or left, so the frame
    // loop knows the terminal no longer shows the previous frame.
    pub(crate) generation: u64,
    // The OSC 7501 status, window title, and OSC 9;4 progress the terminal was
    // told last. They outlive the alternate screen, so the session clears and
    // re-reports them.
    pub(crate) program_status: ProgramStatusReporter,
}

impl TerminalIo {
    pub(crate) fn lock(&self) -> MutexGuard<'_, TerminalState> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn generation(&self) -> u64 {
        self.lock().generation
    }

    pub(crate) fn tui_mode(&self) -> preferences::TuiMode {
        self.lock().tui_mode
    }

    pub(crate) fn is_terminal_focused(&self) -> bool {
        self.lock().terminal_focused
    }

    pub(crate) fn set_terminal_focused(&self, focused: bool) {
        self.lock().terminal_focused = focused;
    }

    pub(crate) fn restore(&self) {
        let mut state = self.lock();
        if !state.restored {
            state.restored = true;
            let program_status = state.program_status.clear();
            if state.tui_mode == preferences::TuiMode::Regular {
                // Leave the shell prompt below the last main-screen frame. The
                // frame itself stays on screen and in scrollback.
                let finish = state.main_screen.finish();
                if !finish.is_empty() {
                    let mut stdout = io::stdout();
                    let _ = stdout.write_all(finish.as_bytes());
                    let _ = stdout.flush();
                }
            }
            restore_terminal(
                state.tui_mode,
                state.keyboard_enhancement_pushed,
                state.modify_other_keys_active,
                &program_status,
            );
            state.generation = state.generation.wrapping_add(1);
        }
    }
}

/// The mouse tracking modes fullscreen leaves on after crossterm's `EnableMouseCapture` outside a
/// terminal multiplexer: all-motion tracking (1003) reports every pointer move, which the hover
/// needs, while button-event tracking (1002) still reports drags and the wheel.
#[cfg(any(unix, test))]
const MOUSE_TRACKING_ALL_MOTION: &str = "\x1b[?1003h\x1b[?1002h";

/// The modes inside a terminal multiplexer, which forwards pointer reports to its own panes: button
/// drags and the wheel stay, and all-motion tracking stays off so pointing the mouse reports
/// nothing.
#[cfg(any(unix, test))]
const MOUSE_TRACKING_BUTTON_MOTION: &str = "\x1b[?1003l\x1b[?1002h";

/// The exit sequence that turns all-motion tracking off again before `DisableMouseCapture` drops
/// the remaining mouse modes.
#[cfg(any(unix, test))]
pub(crate) const MOUSE_TRACKING_OFF: &str = "\x1b[?1003l";

/// The mouse tracking sequence fullscreen writes after crossterm's `EnableMouseCapture`.
///
/// A bare terminal reports every pointer move (1003), which the scrollbar hover follows. Pi keeps
/// 1002 only under `tmux`, `zellij`, and `screen`, where every report is forwarded through the
/// multiplexer; this mirrors that choice.
#[cfg(any(unix, test))]
pub(crate) fn mouse_tracking_sequence(
    tmux: bool,
    zellij: bool,
    sty: bool,
    term: &str,
) -> &'static str {
    let multiplexed =
        tmux || zellij || sty || term.starts_with("tmux") || term.starts_with("screen");
    if multiplexed {
        MOUSE_TRACKING_BUTTON_MOTION
    } else {
        MOUSE_TRACKING_ALL_MOTION
    }
}

#[cfg(unix)]
fn terminal_mouse_tracking_sequence() -> &'static str {
    mouse_tracking_sequence(
        env::var_os("TMUX").is_some(),
        env::var_os("ZELLIJ").is_some(),
        env::var_os("STY").is_some(),
        &env::var("TERM").unwrap_or_default().to_ascii_lowercase(),
    )
}

impl TerminalSession {
    pub(crate) fn enter(tui_mode: preferences::TuiMode) -> Result<Self> {
        terminal::enable_raw_mode().context("enable terminal raw mode")?;
        let session = Self {
            terminal_io: TerminalIo(Arc::new(Mutex::new(TerminalState {
                tui_mode,
                ..TerminalState::default()
            }))),
        };
        if let Err(error) = session.enter_modes() {
            session.terminal_io.restore();
            return Err(error);
        }
        Ok(session)
    }

    pub(crate) fn reenter(&self) -> Result<()> {
        terminal::enable_raw_mode().context("enable terminal raw mode")?;
        if let Err(error) = self.enter_modes() {
            self.terminal_io.restore();
            return Err(error);
        }
        Ok(())
    }

    fn enter_modes(&self) -> Result<()> {
        let mut stdout = io::stdout();
        #[cfg(unix)]
        let mut keyboard_enhancement_pushed = false;
        #[cfg(not(unix))]
        let keyboard_enhancement_pushed = false;
        #[cfg(unix)]
        let mut modify_other_keys_active = false;
        #[cfg(not(unix))]
        let modify_other_keys_active = false;
        // Crossterm only emits Event::Paste after bracketed paste mode is enabled.
        // Without it, a multi-line clipboard paste can arrive as ordinary keys,
        // where Enter would submit the prompt one line at a time.
        let tui_mode = self.terminal_io.tui_mode();
        let show_hardware_cursor = preferences::current().show_hardware_cursor;
        // The main screen keeps scrollback, so regular mode never enters the
        // alternate screen and never captures the mouse; the terminal's own
        // wheel scrolling moves the scrollback instead. It always hides the
        // hardware cursor because `draw` paints the fake cursor into the frame.
        let enter_result = if tui_mode == preferences::TuiMode::Regular {
            execute!(stdout, Hide, EnableBracketedPaste, Print("\x1b[?1004h"))
        } else {
            match show_hardware_cursor {
                true => {
                    execute!(
                        stdout,
                        EnterAlternateScreen,
                        EnableBracketedPaste,
                        EnableMouseCapture,
                        Print("\x1b[?1004h")
                    )
                }
                false => {
                    execute!(
                        stdout,
                        EnterAlternateScreen,
                        Hide,
                        EnableBracketedPaste,
                        EnableMouseCapture,
                        Print("\x1b[?1004h")
                    )
                }
            }
        };
        if let Err(error) = enter_result {
            restore_terminal(
                tui_mode,
                keyboard_enhancement_pushed,
                modify_other_keys_active,
                &[],
            );
            return Err(error).context("enter alternate screen");
        }
        #[cfg(unix)]
        {
            // Keep Shift modifiers intact for existing TUI key bindings while
            // requesting unambiguous keys and press/repeat/release event kinds.
            // Kitty terminals ignore unsupported progressive-enhancement flags.
            if let Err(error) = execute!(
                stdout,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                )
            ) {
                restore_terminal(tui_mode, false, modify_other_keys_active, &[]);
                return Err(error).context("enable enhanced terminal keyboard input");
            }
            keyboard_enhancement_pushed = true;
            // Crossterm's query uses the same Kitty flags reply + DA sentinel as
            // Pi, while retaining unrelated input events in its event reader.
            // Query after pushing so a supported terminal reports the active
            // flags. Fall back to xterm modifyOtherKeys only when the query
            // confirms Kitty is unsupported; a timeout leaves input mode alone.
            if matches!(terminal::supports_keyboard_enhancement(), Ok(false)) {
                if let Err(error) = execute!(stdout, Print("\x1b[>4;2m")) {
                    restore_terminal(tui_mode, keyboard_enhancement_pushed, false, &[]);
                    return Err(error).context("enable modifyOtherKeys fallback");
                }
                modify_other_keys_active = true;
            }
        }
        #[cfg(unix)]
        // EnableMouseCapture turns on normal tracking (1000), button-event tracking (1002) and
        // all-motion tracking (1003). Fullscreen keeps drag and wheel reports and adds every
        // pointer move outside a multiplexer, which is what the scrollbar hover reads; inside one
        // the tracking stops at button drags, because a multiplexer forwards each report to its
        // own panes. Main-screen mode leaves the mouse to the terminal so its wheel and selection
        // operate on the scrollback.
        if tui_mode == preferences::TuiMode::Fullscreen
            && let Err(error) = execute!(stdout, Print(terminal_mouse_tracking_sequence()))
        {
            restore_terminal(
                tui_mode,
                keyboard_enhancement_pushed,
                modify_other_keys_active,
                &[],
            );
            return Err(error).context("enable pointer-motion tracking for the scrollbar hover");
        }
        let mut state = self.terminal_io.lock();
        state.restored = false;
        state.terminal_focused = true;
        state.keyboard_enhancement_pushed = keyboard_enhancement_pushed;
        state.modify_other_keys_active = modify_other_keys_active;
        state.generation = state.generation.wrapping_add(1);
        // Suspend and the external editor release the terminal, which clears the
        // status and title; report them again now that the screen is ours.
        for sequence in state.program_status.replay() {
            write!(stdout, "{sequence}").context("report terminal program status")?;
        }
        stdout.flush().context("flush terminal program status")?;
        Ok(())
    }

    pub(crate) fn terminal_io(&self) -> TerminalIo {
        self.terminal_io.clone()
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.terminal_io.restore();
    }
}

fn restore_terminal(
    tui_mode: preferences::TuiMode,
    _keyboard_enhancement_pushed: bool,
    modify_other_keys_active: bool,
    program_status: &[String],
) {
    let mut stdout = io::stdout();
    // Restore each terminal mode independently so one failed escape write does
    // not prevent the remaining best-effort cleanup actions.
    // The program status and title are terminal state rather than screen content,
    // so they are cleared here: leaving them behind would keep a stale "working"
    // marker in the tab and tmux titles after the TUI is gone.
    for sequence in program_status {
        let _ = write!(stdout, "{sequence}");
    }
    let _ = write!(stdout, "\x1b[?1004l");
    let _ = execute!(stdout, DisableBracketedPaste);
    if tui_mode == preferences::TuiMode::Fullscreen {
        // `DisableMouseCapture` already turns 1003 off; writing it first keeps the terminal from
        // reporting every pointer move even if the remaining mouse modes outlive a failed restore.
        #[cfg(unix)]
        let _ = execute!(stdout, Print(MOUSE_TRACKING_OFF));
        let _ = execute!(stdout, DisableMouseCapture);
    }
    #[cfg(unix)]
    if _keyboard_enhancement_pushed {
        // Pop before leaving the alternate screen; Kitty stores these flags
        // per screen and this preserves the terminal's previous state.
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    }
    if modify_other_keys_active {
        let _ = execute!(stdout, Print("\x1b[>4;0m"));
    }
    let _ = execute!(stdout, ResetColor);
    let _ = execute!(stdout, Show);
    if tui_mode == preferences::TuiMode::Fullscreen {
        let _ = execute!(stdout, LeaveAlternateScreen);
    }
    let _ = stdout.flush();
    let _ = terminal::disable_raw_mode();
}

/// The text a fullscreen exit prints after leaving the alternate screen. `rendered` is the
/// transcript or the banner, already rendered, for the outputs that print one.
pub(crate) fn fullscreen_exit_output_text(
    output: preferences::FullscreenExitOutput,
    rendered: Option<&str>,
    session_id: Option<&str>,
) -> String {
    match output {
        preferences::FullscreenExitOutput::Banner
        | preferences::FullscreenExitOutput::Transcript => rendered.unwrap_or_default().to_owned(),
        preferences::FullscreenExitOutput::ResumeHint => match session_id {
            Some(session_id) => format!("To resume this session: vanora --resume {session_id}"),
            None => "To resume a session: vanora --resume <session-id>".to_owned(),
        },
    }
}

/// The exit banner as ANSI rows `width` columns wide, painted through the same cells a frame uses
/// so its colours match the TUI's.
pub(crate) fn exit_banner_ansi(session_id: Option<&str>, width: u16) -> Vec<String> {
    let lines = widgets::header::exit_banner(session_id, usize::from(width));
    let height = u16::try_from(lines.len()).unwrap_or(u16::MAX).max(1);
    let mut buffer = ratatui::buffer::Buffer::empty(Rect::new(0, 0, width.max(1), height));
    for (row, line) in lines.iter().enumerate() {
        paint::paint_text_line(&mut buffer, u16::try_from(row).unwrap_or(u16::MAX), line);
    }
    main_screen::buffer_to_lines(&buffer)
}

/// The most document rows a fullscreen exit prints. A conversation can be thousands of rows, and
/// the exit dump only has to leave the tail in the terminal's scrollback.
pub(crate) const FULLSCREEN_EXIT_MAX_ROWS: usize = 200;

/// Render the active tab's transcript as ANSI rows for the fullscreen exit dump.
///
/// At most `FULLSCREEN_EXIT_MAX_ROWS` document rows are rendered: the dump keeps the end of the
/// conversation, where the work that just finished is, and a one-row notice says how many rows
/// before it were left out. A transcript that fits is rendered whole, notice-free.
pub(crate) fn fullscreen_transcript_ansi(app: &App, width: u16) -> Vec<String> {
    const CHUNK_ROWS: usize = 512;
    let width = width.max(1);
    let output_padding = app.output_pad.min(1);
    let output_width = usize::from(width).saturating_sub(output_padding * 2).max(1);
    let tool_details_key = app.keymap.current().display_keys(keymap::TOOLS_EXPAND);
    let request = TranscriptRenderRequest {
        expanded: &app.expanded_tool_details,
        all_tool_details_expanded: app.all_tool_details_expanded,
        focused: app.focused_tool_detail_id(),
        width: output_width,
        workspace_root: app.workspace_root.as_deref(),
        hide_thinking: !app.show_thinking_blocks,
        toggled_thinking: &app.toggled_thinking_runs,
        summary_cards_expanded: app.summary_cards_expanded,
        toggled_summary_cards: &app.toggled_summary_cards,
        tool_details_key: &tool_details_key,
    };
    let document_prefix = document_opening(app, output_width);
    // The rows printed on exit stay in the scrollback, so they are laid out at the width asked
    // for even when the frame loop was holding a layout through a resize.
    app.transcript.hold_layout_width(false);
    app.transcript.with_rendered(&request, |rendered| {
        let lines = TranscriptLines::with_cached(document_prefix, rendered, Vec::new());
        let total = lines.line_count();
        let omitted = total.saturating_sub(FULLSCREEN_EXIT_MAX_ROWS);
        let mut rows = Vec::with_capacity(total.min(FULLSCREEN_EXIT_MAX_ROWS) + 1);
        if omitted > 0 {
            rows.push(format!("[{omitted} earlier rows omitted]"));
        }
        let mut offset = omitted;
        while offset < total {
            let chunk_rows = (total - offset).min(CHUNK_ROWS);
            let height = u16::try_from(chunk_rows).unwrap_or(u16::MAX).max(1);
            let backend = ratatui::backend::TestBackend::new(width, height);
            let Some(mut terminal) = Terminal::new(backend).ok() else {
                return Vec::new();
            };
            if terminal
                .draw(|frame| {
                    for row in 0..chunk_rows {
                        let document_line = offset + row;
                        let pad = lines.row_pad(document_line, output_padding);
                        let mut line = lines.line(document_line).clone();
                        text::pad_output_row(&mut line, pad, usize::from(width));
                        paint_line(frame, row, line);
                    }
                })
                .is_err()
            {
                return Vec::new();
            }
            rows.extend(main_screen::buffer_to_lines(terminal.backend().buffer()));
            offset += chunk_rows;
        }
        while rows.last().is_some_and(|row| row.is_empty()) {
            rows.pop();
        }
        rows
    })
}

/// pi's shutdown line: the exact local command that resumes the active session.
pub(crate) fn exit_resume_hint(session_id: Option<&str>) -> Option<String> {
    session_id.map(|session_id| format!("To resume this session: vanora --resume {session_id}"))
}

pub(crate) fn print_resume_hint(session_id: Option<&str>) {
    let Some(hint) = exit_resume_hint(session_id) else {
        return;
    };
    let mut stdout = io::stdout();
    let _ = stdout.write_all(hint.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

/// Print the configured fullscreen exit output. The caller must already have
/// left the alternate screen.
pub(crate) fn print_fullscreen_exit_output(app: &App, session_id: Option<&str>, width: u16) {
    let output = preferences::current().fullscreen_exit_output;
    let rendered = match output {
        preferences::FullscreenExitOutput::Banner => {
            Some(exit_banner_ansi(session_id, width).join("\n"))
        }
        preferences::FullscreenExitOutput::Transcript => {
            Some(fullscreen_transcript_ansi(app, width).join("\n"))
        }
        preferences::FullscreenExitOutput::ResumeHint => None,
    };
    let text = fullscreen_exit_output_text(output, rendered.as_deref(), session_id);
    if text.is_empty() {
        return;
    }
    let mut stdout = io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

fn external_editor_command() -> String {
    env::var("VISUAL")
        .ok()
        .filter(|command| !command.trim().is_empty())
        .or_else(|| {
            env::var("EDITOR")
                .ok()
                .filter(|command| !command.trim().is_empty())
        })
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "notepad".to_owned()
            } else {
                "nano".to_owned()
            }
        })
}

fn external_editor_status(command: &str, path: &Path) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        // `cmd` does not read the C runtime's escapes: with `/s /c` it drops
        // the first and last quote of the rest of its command line and runs
        // what is between them verbatim. Rust's quoting would have turned the
        // path's quotes into `\"`, which reached the editor as part of the
        // file name and split a path with a space in two.
        let shell = env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        std::process::Command::new(shell)
            .raw_arg(format!("/d /s /c \"{command} \"{}\"\"", path.display()))
            .status()
    }
    #[cfg(not(windows))]
    {
        let mut parts = command.split_whitespace();
        let program = parts.next().unwrap_or(command);
        std::process::Command::new(program)
            .args(parts)
            .arg(path)
            .status()
    }
}

pub(crate) fn run_external_editor(app: &mut App, terminal: &TerminalSession) -> bool {
    if !prompt_editor_active(app) {
        app.status = "External editor is available while editing the prompt".to_owned();
        return false;
    }
    let command = external_editor_command();
    let directory = env::temp_dir().join(format!(
        "vanora-editor-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));
    let path = directory.join("prompt.md");
    let original = app.expanded_prompt();
    if let Err(error) =
        std::fs::create_dir_all(&directory).and_then(|()| std::fs::write(&path, &original))
    {
        app.status = format!("Could not prepare the external editor: {error}");
        return false;
    }

    terminal.terminal_io().restore();
    let mut stdout = io::stdout();
    let _ = writeln!(
        stdout,
        "Launching external editor: {command}\nVanora will resume when the editor exits."
    );
    let _ = stdout.flush();
    let status = external_editor_status(&command, &path);
    let reenter = terminal.reenter();
    let result = if let Err(error) = reenter {
        Err(format!(
            "Could not restore the terminal after the editor: {error:#}"
        ))
    } else {
        match status {
            Ok(status) if status.success() => match std::fs::read_to_string(&path) {
                Ok(content) => Ok(Some(content)),
                Err(error) => Err(format!("Could not read the edited prompt: {error}")),
            },
            Ok(status) => Err(format!(
                "External editor exited with {status}; prompt unchanged"
            )),
            Err(error) => Err(format!(
                "Could not launch external editor {command:?}: {error}"
            )),
        }
    };
    let _ = std::fs::remove_dir_all(&directory);

    match result {
        Ok(Some(content)) => {
            let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
            let content = content.strip_suffix('\n').unwrap_or(content);
            if content == original {
                app.status = "No prompt changes from external editor".to_owned();
                false
            } else {
                app.set_prompt(content.to_owned());
                app.status = "Updated prompt from external editor".to_owned();
                true
            }
        }
        Ok(None) => false,
        Err(message) => {
            app.status = message;
            false
        }
    }
}

pub(crate) struct TerminationSignal {
    #[cfg(unix)]
    pub(crate) interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    pub(crate) terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    pub(crate) hangup: tokio::signal::unix::Signal,
    #[cfg(unix)]
    pub(crate) quit: tokio::signal::unix::Signal,
    #[cfg(windows)]
    pub(crate) ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    pub(crate) ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    pub(crate) ctrl_close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    pub(crate) ctrl_logoff: tokio::signal::windows::CtrlLogoff,
    #[cfg(windows)]
    pub(crate) ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

impl TerminationSignal {
    pub(crate) fn new() -> Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                interrupt:
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                        .context("listen for SIGINT")?,
                terminate:
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .context("listen for SIGTERM")?,
                hangup: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
                    .context("listen for SIGHUP")?,
                quit: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::quit())
                    .context("listen for SIGQUIT")?,
            })
        }
        #[cfg(not(unix))]
        {
            #[cfg(windows)]
            {
                Ok(Self {
                    ctrl_c: tokio::signal::windows::ctrl_c().context("listen for Ctrl+C")?,
                    ctrl_break: tokio::signal::windows::ctrl_break()
                        .context("listen for Ctrl+Break")?,
                    ctrl_close: tokio::signal::windows::ctrl_close()
                        .context("listen for console close")?,
                    ctrl_logoff: tokio::signal::windows::ctrl_logoff()
                        .context("listen for logoff")?,
                    ctrl_shutdown: tokio::signal::windows::ctrl_shutdown()
                        .context("listen for system shutdown")?,
                })
            }
            #[cfg(not(windows))]
            {
                Ok(Self {})
            }
        }
    }

    pub(crate) async fn wait(mut self) -> Result<i32> {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => Ok(130),
                _ = self.terminate.recv() => Ok(143),
                _ = self.hangup.recv() => Ok(129),
                _ = self.quit.recv() => Ok(131),
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                _ = self.ctrl_c.recv() => Ok(130),
                _ = self.ctrl_break.recv() => Ok(131),
                _ = self.ctrl_close.recv() => Ok(1),
                _ = self.ctrl_logoff.recv() => Ok(1),
                _ = self.ctrl_shutdown.recv() => Ok(1),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            tokio::signal::ctrl_c()
                .await
                .context("listen for Ctrl+C")
                .map(|()| 130)
        }
    }
}

/// The terminal events one loop iteration applies.
///
/// The startup palette bytes come first, then whatever a handler put back, then the events the
/// terminal already delivered. A key burst is drained as one batch so the loop applies the keys
/// that arrived before it paints once: pi reads a block of stdin and renders the result, and a
/// slow paint must not leave keys waiting in the tty after the user released the key. A pointer
/// drag is folded into its newest sample because the handlers place the pointer by position, and
/// a run of resizes into the last size for the same reason.
pub(crate) fn drain_terminal_events(
    deferred: &mut VecDeque<Event>,
    pending_input: &mut VecDeque<u8>,
    terminal_rx: &std::sync::mpsc::Receiver<Event>,
) -> Result<Vec<Event>> {
    let mut events = Vec::new();
    while let Some(event) = pending_input_event(pending_input) {
        let key = is_key_press(&event);
        events.push(event);
        if !key || events.len() >= MAX_DRAINED_KEY_EVENTS {
            return Ok(events);
        }
    }
    while let Some(event) = deferred.pop_front() {
        let key = is_key_press(&event);
        events.push(event);
        if !key || events.len() >= MAX_DRAINED_KEY_EVENTS {
            return Ok(events);
        }
    }
    while events.len() < MAX_DRAINED_KEY_EVENTS {
        let Ok(event) = terminal_rx.try_recv() else {
            break;
        };
        // A pointer that reports every cell would otherwise queue one frame per sample: a drag
        // would trail the pointer and keep moving after the button is released. The handlers
        // place the pointer by position, so only the newest sample is worth painting. A window
        // being resized reports every size it passes through, and each one lays the whole
        // transcript out again at its width, so only the size the terminal ends on is applied.
        if is_pointer_motion(&event) || matches!(event, Event::Resize(..)) {
            let mut latest = event;
            for _ in 0..MAX_COALESCED_EVENTS {
                let Ok(pending) = terminal_rx.try_recv() else {
                    break;
                };
                match coalesce_repeated_event(&latest, pending) {
                    Ok(newest) => latest = newest,
                    Err(queued_event) => {
                        deferred.push_front(queued_event);
                        break;
                    }
                }
            }
            events.push(latest);
            break;
        }
        let key = is_key_press(&event);
        events.push(event);
        if !key {
            break;
        }
    }
    Ok(events)
}

/// The most key presses one loop iteration applies before it paints.
pub(crate) const MAX_DRAINED_KEY_EVENTS: usize = 64;

/// Whether `event` is a key the prompt or a picker applies.
fn is_key_press(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key) if matches!(key.kind, crossterm::event::KeyEventKind::Press | crossterm::event::KeyEventKind::Repeat)
    )
}

/// The most motion samples or resizes one loop iteration folds into a single paint.
const MAX_COALESCED_EVENTS: usize = 256;

/// Whether `event` moves the pointer without changing the buttons or the wheel.
fn is_pointer_motion(event: &Event) -> bool {
    matches!(
        event,
        Event::Mouse(mouse)
            if matches!(
                mouse.kind,
                MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left)
            )
    )
}

/// Folds one waiting event into a batch of pointer motion or of resizes.
///
/// The newest motion sample replaces the one the batch kept, so a drag that reported ten cells
/// ends on the tenth, and the newest size replaces an older one. Any other event ends the batch and
/// goes back to the caller, which queues it for the next iteration: a press, a release, a key, or a
/// wheel step all change something the dropped samples could not.
fn coalesce_repeated_event(latest: &Event, pending: Event) -> std::result::Result<Event, Event> {
    let same_kind = if is_pointer_motion(latest) {
        is_pointer_motion(&pending)
    } else {
        matches!(latest, Event::Resize(..)) && matches!(pending, Event::Resize(..))
    };
    if same_kind { Ok(pending) } else { Err(pending) }
}

/// Turn bytes cached by the startup palette query back into the keys they
/// encode, so a key pressed while the terminal answered is not swallowed.
fn pending_input_event(pending: &mut VecDeque<u8>) -> Option<Event> {
    let first = *pending.front()?;
    let key = match first {
        b'\r' | b'\n' => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        }
        b'\t' => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)
        }
        0x7f => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
        }
        0x1b => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
        }
        0x00 => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)
        }
        0x01..=0x1a => {
            pending.pop_front();
            KeyEvent::new(
                KeyCode::Char(char::from(b'a' + first - 1)),
                KeyModifiers::CONTROL,
            )
        }
        0x1c..=0x1f => {
            pending.pop_front();
            KeyEvent::new(
                KeyCode::Char(char::from(b'4' + first - 0x1c)),
                KeyModifiers::CONTROL,
            )
        }
        _ => {
            let width = utf8_char_width(first);
            if pending.len() < width {
                pending.clear();
                return Some(Event::Key(KeyEvent::new(
                    KeyCode::Char('\u{FFFD}'),
                    KeyModifiers::NONE,
                )));
            }
            let bytes = pending.iter().copied().take(width).collect::<Vec<_>>();
            let decoded = std::str::from_utf8(&bytes).ok();
            for _ in 0..width {
                pending.pop_front();
            }
            let character = decoded
                .and_then(|text| text.chars().next())
                .unwrap_or('\u{FFFD}');
            let modifiers = if character.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            KeyEvent::new(KeyCode::Char(character), modifiers)
        }
    };
    Some(Event::Key(key))
}

fn utf8_char_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if (0xc0..=0xdf).contains(&first) {
        2
    } else if (0xe0..=0xef).contains(&first) {
        3
    } else if (0xf0..=0xf7).contains(&first) {
        4
    } else {
        1
    }
}

pub(crate) fn tmux_termfeatures_list_hyperlinks(output: &str) -> bool {
    output
        .split(',')
        .map(str::trim)
        .any(|feature| feature == "hyperlinks")
}

fn probe_tmux_hyperlinks() -> bool {
    use std::process::{Command, Stdio};

    let mut child = match Command::new("tmux")
        .args(["display-message", "-p", "#{client_termfeatures}"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
    let mut output = String::new();
    if stdout.read_to_string(&mut output).is_err() {
        return false;
    }
    tmux_termfeatures_list_hyperlinks(&output)
}

pub(crate) fn hyperlink_capability(
    pi_hyperlinks: Option<&str>,
    term_program: &str,
    terminal_emulator: &str,
    term: &str,
    in_tmux: bool,
    tmux_probe: impl FnOnce() -> bool,
) -> bool {
    match pi_hyperlinks {
        Some("1") => return true,
        Some("0") => return false,
        _ => {}
    }
    let term_program = term_program.to_ascii_lowercase();
    let terminal_emulator = terminal_emulator.to_ascii_lowercase();
    let term = term.to_ascii_lowercase();
    if in_tmux || term.starts_with("tmux") {
        return tmux_probe();
    }
    if term.starts_with("screen") {
        return false;
    }
    terminal_hyperlink_capability_from_names(&term_program, &terminal_emulator, &term)
}

fn terminal_hyperlink_capability_from_names(
    term_program: &str,
    terminal_emulator: &str,
    term: &str,
) -> bool {
    if term_program == "herdr"
        || term_program == "rex"
        || term_program == "kitty"
        || term_program == "ghostty"
        || term_program == "wezterm"
        || term_program == "warpterminal"
        || term_program == "iterm.app"
        || term_program == "vscode"
        || term_program == "zed"
        || term_program == "alacritty"
    {
        return true;
    }
    if env::var_os("KITTY_WINDOW_ID").is_some()
        || env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
        || env::var_os("WEZTERM_PANE").is_some()
        || env::var_os("WARP_SESSION_ID").is_some()
        || env::var_os("WARP_TERMINAL_SESSION_UUID").is_some()
        || env::var_os("ITERM_SESSION_ID").is_some()
        || env::var_os("WT_SESSION").is_some()
        || env::var_os("ALACRITTY_WINDOW_ID").is_some()
    {
        return true;
    }
    term.starts_with("alacritty")
        || term.starts_with("ghostty")
        || terminal_emulator == "jetbrains-jediterm"
}

pub(crate) fn terminal_supports_hyperlinks() -> bool {
    static HYPERLINKS: OnceLock<bool> = OnceLock::new();
    *HYPERLINKS.get_or_init(|| {
        hyperlink_capability(
            env::var("PI_HYPERLINKS").ok().as_deref(),
            &env::var("TERM_PROGRAM").unwrap_or_default(),
            &env::var("TERMINAL_EMULATOR").unwrap_or_default(),
            &env::var("TERM").unwrap_or_default(),
            env::var_os("TMUX").is_some(),
            probe_tmux_hyperlinks,
        )
    })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// The editor gets the prompt file as one argument, without quotes in its
    /// name, even when the path has a space; `findstr` exits with 0 only when
    /// it opens the file and finds the text.
    #[test]
    fn the_external_editor_gets_the_prompt_path_as_one_argument() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("with space");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("prompt.md");
        std::fs::write(&path, "hello editor\n").unwrap();
        let status = external_editor_status("findstr /c:editor", &path).unwrap();
        assert!(status.success(), "{status}");
    }
}
