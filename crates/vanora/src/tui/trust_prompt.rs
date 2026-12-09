//! Workspace trust dialogs and the separate project plugin trust prompt.

use std::{
    collections::BTreeMap,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    style::Print,
    terminal::{self, Clear, ClearType},
};
use ratatui::{layout::Rect, style::Modifier, text::Line, widgets::Paragraph};
use vanora_tui_sdk::terminal_io::KeyboardSupport;
use vanora_tui_sdk::{ScreenMode, TerminalOptions, TerminalRuntime, TerminalSession};

use super::{sanitize_single_line, theme, widgets::text};

#[derive(Clone, Copy)]
pub(crate) enum WorkspaceTrustMode {
    Open,
    Review(Option<bool>),
}

pub(crate) struct WorkspaceTrustPrompt {
    pub(crate) workspace: PathBuf,
    pub(crate) answer: Option<tokio::sync::oneshot::Sender<bool>>,
    pub(crate) mode: WorkspaceTrustMode,
    pub(crate) selected: bool,
}

pub(crate) fn workspace_choice(key: KeyEvent, selected: &mut bool) -> Option<bool> {
    match prompt_key(key) {
        Some(PromptKey::MoveUp | PromptKey::Skip) => *selected = false,
        Some(PromptKey::MoveDown | PromptKey::Trust) => *selected = true,
        Some(PromptKey::Accept) => return Some(*selected),
        None => {}
    }
    None
}

pub(crate) fn workspace_cancel(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Esc | KeyCode::Char('c'))
        && prompt_key(key) == Some(PromptKey::Skip)
}

pub(crate) fn handle_workspace_key(app: &mut super::App, key: KeyEvent) -> bool {
    let Some(mut prompt) = app.local_workspace_trust.take() else {
        return false;
    };
    if workspace_cancel(key) {
        if let Some(answer) = prompt.answer {
            let _ = answer.send(false);
        }
    } else if let Some(trusted) = workspace_choice(key, &mut prompt.selected) {
        if let Some(answer) = prompt.answer {
            let _ = answer.send(trusted);
        } else if !matches!(prompt.mode, WorkspaceTrustMode::Review(Some(saved)) if saved == trusted)
        {
            let result = super::user_config_dir().and_then(|dir| {
                crate::runtime::workspace_trust::WorkspaceTrustStore::new(dir)
                    .set(&prompt.workspace, trusted)
            });
            let status = match result {
                Ok(_) if trusted => {
                    "Workspace trusted · Reopen the session to load project settings".into()
                }
                Ok(_) => "Workspace restricted · Reopen the session to apply the decision".into(),
                Err(error) => format!("Could not save workspace trust · {error:#}"),
            };
            app.status = sanitize_single_line(&status);
            app.set_flash(app.status.clone(), std::time::Duration::from_secs(5));
        }
    } else {
        app.local_workspace_trust = Some(prompt);
    }
    true
}

pub(crate) fn review_local_workspace(tab: &mut super::Tab) -> Result<()> {
    let resources = tab
        .local_resources
        .as_ref()
        .context("the working directory is unavailable")?;
    let status =
        crate::runtime::workspace_trust::WorkspaceTrustStore::new(super::user_config_dir()?)
            .status(&resources.directory)?;
    tab.app.local_workspace_trust = Some(WorkspaceTrustPrompt {
        workspace: status.workspace,
        answer: None,
        mode: WorkspaceTrustMode::Review(status.trusted),
        selected: status.trusted == Some(true),
    });
    Ok(())
}

pub(crate) fn workspace_rows(
    host: &str,
    path: &str,
    mode: WorkspaceTrustMode,
    selected: bool,
    restricted_on_escape: bool,
    width: u16,
) -> Vec<Line<'static>> {
    let inner = usize::from(width.clamp(6, 72)) - text::FRAME_COLUMNS;
    let mut body = vec![text::line(vec![
        text::span(theme::fg("muted"), sanitize_single_line(host)),
        text::plain("  ›  "),
        text::span(theme::fg("text"), sanitize_single_line(path)),
    ])];
    body = text::wrap_lines(&body, inner);
    if body.len() > 4 {
        let last = body
            .pop()
            .expect("wrapped directory has at least five rows");
        body.truncate(2);
        body.extend([Line::raw("…"), last]);
    }
    let (title, restricted, trusted, confirm) = match mode {
        WorkspaceTrustMode::Open => (
            "Trust this workspace?",
            "Open in restricted mode",
            "Trust and open",
            "Enter open",
        ),
        WorkspaceTrustMode::Review(saved) => {
            let state = match saved {
                Some(true) => "Trusted",
                Some(false) => "Restricted",
                None => "Unreviewed",
            };
            body.push(Line::styled(
                format!("Saved decision  {state}"),
                theme::fg("muted"),
            ));
            ("Workspace trust", "Restricted", "Trusted", "Enter save")
        }
    };
    body.push(Line::default());
    for (choice, label, explanation) in [
        (
            false,
            restricted,
            "Use your user-level settings for this folder.",
        ),
        (
            true,
            trusted,
            "Load this folder’s project settings and instructions.",
        ),
    ] {
        let active = choice == selected;
        let style = if active {
            theme::style(Some("accent"), Some("selectedBg")).add_modifier(Modifier::BOLD)
        } else {
            theme::fg("text")
        };
        let label = format!("{} {label}", if active { "›" } else { " " });
        let padding = " ".repeat(inner.saturating_sub(super::display_width(&label)));
        body.push(Line::styled(format!("{label}{padding}"), style));
        body.push(Line::styled(format!("  {explanation}"), theme::fg("muted")));
    }
    body.push(Line::default());
    let escape = if restricted_on_escape {
        "Esc restricted"
    } else {
        "Esc cancel"
    };
    body.push(Line::styled(
        format!("↑/↓ select · {confirm} · {escape}"),
        theme::fg("dim"),
    ));
    text::framed_box(
        vec![text::span(
            theme::fg("accent").add_modifier(Modifier::BOLD),
            title,
        )],
        &body,
        None,
        theme::fg("border"),
        None,
        inner,
    )
}

pub(crate) fn workspace_dialog_open(app: &super::App) -> bool {
    app.local_workspace_trust.is_some()
        || matches!(
            app.host_picker,
            Some(super::hosts::HostPicker::WorkspaceTrust { .. })
        )
}

pub(crate) fn draw_workspace_dialog(app: &super::App, frame: &mut ratatui::Frame<'_>) -> bool {
    if let Some(prompt) = &app.local_workspace_trust {
        paint_workspace_dialog(
            frame,
            "Local",
            &prompt.workspace.to_string_lossy(),
            prompt.mode,
            prompt.selected,
            prompt.answer.is_some(),
        );
    } else if let Some(super::hosts::HostPicker::WorkspaceTrust {
        host,
        path,
        attached,
        mode,
        selected,
        ..
    }) = &app.host_picker
    {
        let restricted_on_escape = *attached && matches!(mode, WorkspaceTrustMode::Open);
        paint_workspace_dialog(
            frame,
            host.as_deref().unwrap_or("Remote Core"),
            path,
            *mode,
            *selected,
            restricted_on_escape,
        );
    } else {
        return false;
    }
    true
}

fn paint_workspace_dialog(
    frame: &mut ratatui::Frame<'_>,
    host: &str,
    path: &str,
    mode: WorkspaceTrustMode,
    selected: bool,
    restricted_on_escape: bool,
) {
    let area = frame.area();
    let width = area.width.min(72);
    let rows = workspace_rows(host, path, mode, selected, restricted_on_escape, width);
    let height = area
        .height
        .min(u16::try_from(rows.len()).unwrap_or(u16::MAX));
    let dialog = Rect::new(
        (area.width - width) / 2,
        (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Paragraph::new(rows), dialog);
}

/// Project plugins whose trusted hash is missing or does not match the
/// current contents of `<workspace>/.vanora/plugins`.
pub(crate) fn untrusted_project_plugins(
    workspace: &Path,
    trusted_plugins: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>> {
    Ok(crate::runtime::plugins::project_plugin_hashes(workspace)?
        .into_iter()
        .filter(|(name, hash)| trusted_plugins.get(name) != Some(hash))
        .collect())
}

/// The answer to the project plugin trust question.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TrustPromptChoice {
    Trust,
    Skip,
}

impl TrustPromptChoice {
    fn label(self) -> &'static str {
        match self {
            Self::Trust => "Trust",
            Self::Skip => "Skip",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PromptKey {
    MoveUp,
    MoveDown,
    Accept,
    Trust,
    Skip,
}

/// Maps a key press to a prompt action. Arrow keys move the highlighted
/// choice, Enter accepts it, `y` trusts, and `n`, Esc, or Ctrl+C skip.
fn prompt_key(key: KeyEvent) -> Option<PromptKey> {
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return None;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Some(PromptKey::Skip);
    }
    match key.code {
        KeyCode::Up => Some(PromptKey::MoveUp),
        KeyCode::Down => Some(PromptKey::MoveDown),
        KeyCode::Enter => Some(PromptKey::Accept),
        KeyCode::Esc => Some(PromptKey::Skip),
        KeyCode::Char('y' | 'Y') => Some(PromptKey::Trust),
        KeyCode::Char('n' | 'N') => Some(PromptKey::Skip),
        _ => None,
    }
}

/// Asks whether the listed project plugins should be trusted and loaded.
///
/// Non-TTY invocations skip the question without touching the terminal.
pub(crate) fn prompt(entries: &[(String, String)]) -> io::Result<TrustPromptChoice> {
    prompt_when(entries, || {
        io::stdout().is_terminal() && io::stdin().is_terminal()
    })
}

/// Ask before startup applies any settings from a workspace.
pub(crate) fn prompt_workspace(
    host: &str,
    path: &str,
    keyboard_support: KeyboardSupport,
) -> Result<bool> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(false);
    }
    let session = TerminalSession::enter_with_keyboard_support(
        TerminalOptions {
            mode: ScreenMode::Fullscreen,
            show_hardware_cursor: false,
            clear_on_shrink: true,
        },
        (),
        keyboard_support,
    )?;
    let terminal_io = session.terminal_io();
    let mut runtime = TerminalRuntime::new(&terminal_io)?;
    let mut selected = false;
    loop {
        runtime.draw(
            &terminal_io,
            terminal::size()?,
            |_| Vec::new(),
            |frame| {
                paint_workspace_dialog(frame, host, path, WorkspaceTrustMode::Open, selected, true);
            },
            |_| Vec::new(),
        )?;
        if let Event::Key(key) = event::read()? {
            if workspace_cancel(key) {
                return Ok(false);
            }
            if let Some(trusted) = workspace_choice(key, &mut selected) {
                return Ok(trusted);
            }
        }
    }
}

pub(crate) fn workspace_trust_action(tab: &mut super::Tab, argument: &str) {
    let result = (|| -> Result<_> {
        let resources = tab
            .local_resources
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the working directory is unavailable"))?;
        let store =
            crate::runtime::workspace_trust::WorkspaceTrustStore::new(super::user_config_dir()?);
        let current = resources.workspace_trusted;
        let status = match argument.trim() {
            "" | "status" => store.status(&resources.directory)?,
            "trust" => store.set(&resources.directory, true)?,
            "restrict" => store.set(&resources.directory, false)?,
            _ => anyhow::bail!("use /workspace-trust status, trust, or restrict"),
        };
        let label = if status.allows_project_resources() {
            "Trusted workspace"
        } else {
            "Restricted workspace"
        };
        let workspace = super::sanitize_terminal_text(&status.workspace.to_string_lossy());
        let suffix = if current != status.allows_project_resources() {
            " · Reopen the session to apply the decision"
        } else {
            ""
        };
        Ok(format!("{label} · {workspace}{suffix}"))
    })();
    let status = result.unwrap_or_else(|error| {
        super::sanitize_terminal_text(&format!("Workspace trust · {error:#}"))
    });
    if !argument.trim().is_empty() || tab.app.status != status {
        tab.app
            .set_flash(status.clone(), std::time::Duration::from_secs(5));
    }
    tab.app.status = status;
}

fn prompt_when(
    entries: &[(String, String)],
    interactive: impl FnOnce() -> bool,
) -> io::Result<TrustPromptChoice> {
    if !interactive() {
        return Ok(TrustPromptChoice::Skip);
    }
    let mut stdout = io::stdout();
    write_heading(&mut stdout, entries)?;
    writeln!(stdout)?;
    stdout.flush()?;
    terminal::enable_raw_mode()?;
    let outcome = read_choice(&mut stdout);
    let restored = terminal::disable_raw_mode();
    stdout.write_all(b"\r\n")?;
    stdout.flush()?;
    restored?;
    outcome
}

fn write_heading(stdout: &mut impl Write, entries: &[(String, String)]) -> io::Result<()> {
    writeln!(stdout, "Project plugins:")?;
    for (name, _) in entries {
        writeln!(stdout, "  {}", sanitize_single_line(name))?;
    }
    writeln!(stdout)?;
    write!(
        stdout,
        "Trust and load project plugins for this session and future sessions? [y/N]"
    )
}

fn read_choice(stdout: &mut impl Write) -> io::Result<TrustPromptChoice> {
    let mut choice = TrustPromptChoice::Skip;
    draw_choice(stdout, choice)?;
    loop {
        let Event::Key(key) = event::read()? else {
            continue;
        };
        match prompt_key(key) {
            Some(PromptKey::MoveUp) if choice != TrustPromptChoice::Trust => {
                choice = TrustPromptChoice::Trust;
                draw_choice(stdout, choice)?;
            }
            Some(PromptKey::MoveDown) if choice != TrustPromptChoice::Skip => {
                choice = TrustPromptChoice::Skip;
                draw_choice(stdout, choice)?;
            }
            Some(PromptKey::Accept) => return Ok(choice),
            Some(PromptKey::Trust) => return Ok(TrustPromptChoice::Trust),
            Some(PromptKey::Skip) => return Ok(TrustPromptChoice::Skip),
            _ => {}
        }
    }
}

fn draw_choice(stdout: &mut impl Write, choice: TrustPromptChoice) -> io::Result<()> {
    execute!(
        stdout,
        cursor::MoveToColumn(0),
        Clear(ClearType::UntilNewLine),
        Print(format!("> {}  (Up/Down, Enter; y/n, Esc)", choice.label()))
    )
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs};

    use super::*;

    fn write_plugin(workspace: &Path, name: &str) {
        let directory = workspace.join(".vanora/plugins").join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("plugin.json"),
            serde_json::json!({
                "apiVersion": 2,
                "name": name,
                "version": "0.1.0",
                "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
            })
            .to_string(),
        )
        .unwrap();
        let wasm = crate::wasm_host::build_json_scripted_component(
            &crate::wasm_host::ScriptedPluginSpec::new(),
        )
        .unwrap();
        fs::write(directory.join("plugin.wasm"), wasm).unwrap();
    }

    fn project_hashes(workspace: &Path) -> Vec<(String, String)> {
        crate::runtime::plugins::project_plugin_hashes(workspace).unwrap()
    }

    #[test]
    fn matching_trusted_hash_is_not_untrusted() {
        let workspace = tempfile::tempdir().unwrap();
        write_plugin(workspace.path(), "project");
        let trusted = project_hashes(workspace.path())
            .into_iter()
            .collect::<BTreeMap<_, _>>();

        assert!(
            untrusted_project_plugins(workspace.path(), &trusted)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn changed_hash_is_untrusted() {
        let workspace = tempfile::tempdir().unwrap();
        write_plugin(workspace.path(), "project");
        let trusted = BTreeMap::from([(String::from("project"), String::from("sha256:stale"))]);

        assert_eq!(
            untrusted_project_plugins(workspace.path(), &trusted).unwrap(),
            project_hashes(workspace.path())
        );
    }

    #[test]
    fn missing_hash_is_untrusted() {
        let workspace = tempfile::tempdir().unwrap();
        write_plugin(workspace.path(), "project");

        assert_eq!(
            untrusted_project_plugins(workspace.path(), &BTreeMap::new()).unwrap(),
            project_hashes(workspace.path())
        );
    }

    #[test]
    fn workspace_without_project_plugins_has_nothing_untrusted() {
        let workspace = tempfile::tempdir().unwrap();

        assert!(
            untrusted_project_plugins(workspace.path(), &BTreeMap::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn workspace_trust_requires_confirming_the_selection() {
        let mut selected = false;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(
            workspace_choice(key(KeyCode::Enter), &mut selected),
            Some(false)
        );
        assert_eq!(workspace_choice(key(KeyCode::Down), &mut selected), None);
        assert!(selected);
        assert_eq!(
            workspace_choice(key(KeyCode::Enter), &mut selected),
            Some(true)
        );
        assert!(workspace_cancel(key(KeyCode::Esc)));
    }

    #[test]
    fn workspace_trust_panel_shows_host_directory_and_saved_decision() {
        crate::tui::widgets::init_test_theme();
        let rows = workspace_rows(
            "build-win",
            r"C:\work\engine",
            WorkspaceTrustMode::Review(Some(false)),
            false,
            false,
            44,
        );
        let text = rows
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("build-win"));
        assert!(text.contains(r"C:\work\engine"));
        assert!(text.contains("Saved decision  Restricted"));
        assert!(text.contains("› Restricted"));
        assert!(text.contains("Enter save"));
        assert!(rows.iter().all(|row| super::text::line_width(row) <= 44));
    }

    #[test]
    fn keys_map_to_prompt_actions() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        assert_eq!(prompt_key(key(KeyCode::Up)), Some(PromptKey::MoveUp));
        assert_eq!(prompt_key(key(KeyCode::Down)), Some(PromptKey::MoveDown));
        assert_eq!(prompt_key(key(KeyCode::Enter)), Some(PromptKey::Accept));
        assert_eq!(prompt_key(key(KeyCode::Esc)), Some(PromptKey::Skip));
        assert_eq!(prompt_key(key(KeyCode::Char('y'))), Some(PromptKey::Trust));
        assert_eq!(prompt_key(key(KeyCode::Char('Y'))), Some(PromptKey::Trust));
        assert_eq!(prompt_key(key(KeyCode::Char('n'))), Some(PromptKey::Skip));
        assert_eq!(prompt_key(key(KeyCode::Char('N'))), Some(PromptKey::Skip));
        assert_eq!(prompt_key(key(KeyCode::Char('x'))), None);
        assert_eq!(
            prompt_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(PromptKey::Skip)
        );

        let release = KeyEvent::new_with_kind(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert_eq!(prompt_key(release), None);
    }

    #[test]
    fn non_tty_invocation_skips_without_a_terminal() {
        assert_eq!(
            prompt_when(
                &[(String::from("project"), String::from("sha256:hash"))],
                || false
            )
            .unwrap(),
            TrustPromptChoice::Skip
        );
    }

    #[test]
    fn write_heading_sanitizes_untrusted_plugin_names() {
        let mut output = Vec::new();
        write_heading(
            &mut output,
            &[(
                String::from("evil\x1b[31m\nfake\x1b]52;c;AAAA\x07plugin"),
                String::from("sha256:hash"),
            )],
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(!text.contains('\x1b'));
        assert!(!text.contains('\x07'));
        assert!(text.contains("  evil [31m fake ]52;c;AAAA plugin\n"));
    }
}
