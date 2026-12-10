//! Exit output, external editor, and terminal hyperlink capability probing.

use super::*;
#[cfg(test)]
pub(crate) use vanora_tui_sdk::terminal_io::{MAX_DRAINED_KEY_EVENTS, drain_terminal_events};
// The SDK writes the mouse tracking sequences only on Unix, and builds them only there: its own
// `cfg(test)` does not reach a dependent crate's tests.
#[cfg(all(test, unix))]
pub(crate) use vanora_tui_sdk::terminal_io::{MOUSE_TRACKING_OFF, mouse_tracking_sequence};
pub(crate) use vanora_tui_sdk::{
    TerminalEvents, TerminalOptions, TerminalRuntime, TerminalSession, TerminationSignal,
};

/// Quote a path argument for display in a copy-pasteable shell resume command.
fn shell_quote_arg(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'/' | b'\\' | b'.' | b'_' | b'-' | b':' | b'~')
        })
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Format the local CLI resume command, preserving `--agent-dir` when an
/// explicit agent directory override or environment variable is active.
pub(crate) fn format_resume_command(session_id: &str) -> String {
    if let Some(agent_dir) = crate::runtime::explicit_agent_dir() {
        let dir = shell_quote_arg(&agent_dir.to_string_lossy());
        format!("vanora --agent-dir {dir} --resume {session_id}")
    } else {
        format!("vanora --resume {session_id}")
    }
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
            Some(session_id) => format!(
                "To resume this session: {}",
                format_resume_command(session_id)
            ),
            None => format!(
                "To resume a session: {}",
                format_resume_command("<session-id>")
            ),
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
    let output_padding = crate::tui::draw::output_padding(app);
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
    session_id.map(|session_id| {
        format!(
            "To resume this session: {}",
            format_resume_command(session_id)
        )
    })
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
            .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
            .raw_arg(format!("/d /s /c \"{command} \"{}\"\"", path.display()))
            .status()
    }
    #[cfg(not(windows))]
    {
        let mut parts = command.split_whitespace();
        let program = parts.next().unwrap_or(command);
        std::process::Command::new(program)
            .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
            .args(parts)
            .arg(path)
            .status()
    }
}

fn create_external_editor_dir() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("vanora-editor-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

pub(crate) fn run_external_editor(
    app: &mut App,
    terminal: &TerminalSession<ProgramStatusReporter>,
) -> bool {
    if !prompt_editor_active(app) {
        app.status = "External editor is available while editing the prompt".to_owned();
        return false;
    }
    let command = external_editor_command();
    let directory = match create_external_editor_dir() {
        Ok(directory) => directory,
        Err(error) => {
            app.status = format!("Could not prepare the external editor: {error}");
            return false;
        }
    };
    let path = directory.path().join("prompt.md");
    let original = app.expanded_prompt();
    if let Err(error) = std::fs::write(&path, &original) {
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
    let reenter = terminal.reenter(preferences::current().show_hardware_cursor);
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
    drop(directory);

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

pub(crate) fn tmux_termfeatures_list_hyperlinks(output: &str) -> bool {
    output
        .split(',')
        .map(str::trim)
        .any(|feature| feature == "hyperlinks")
}

fn probe_tmux_hyperlinks() -> bool {
    use std::process::{Command, Stdio};

    let mut child = match Command::new("tmux")
        .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_editor_dir_uses_private_random_tempdir() {
        let dir = create_external_editor_dir().expect("create external editor tempdir");
        let path = dir.path().to_path_buf();
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .expect("tempdir name");
        assert!(name.starts_with("vanora-editor-"), "{name}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("tempdir metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "expected 0700 tempdir permissions");
        }
        drop(dir);
        assert!(!path.exists(), "tempdir should be removed on drop");
    }

    /// The editor gets the prompt file as one argument, without quotes in its
    /// name, even when the path has a space; `findstr` exits with 0 only when
    /// it opens the file and finds the text.
    #[cfg(windows)]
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
