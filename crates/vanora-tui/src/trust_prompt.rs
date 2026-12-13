//! Workspace trust dialogs and the separate project plugin trust prompt.

use std::{
    collections::BTreeMap,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use crossterm::{
    cursor,
    event::{
        self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute,
    style::Print,
    terminal::{self, Clear, ClearType},
};
use ratatui::{layout::Rect, style::Modifier, text::Line, widgets::Paragraph};
use vanora_tui_sdk::terminal_io::KeyboardSupport;
use vanora_tui_sdk::{ScreenMode, TerminalOptions, TerminalRuntime, TerminalSession};

use super::{sanitize_single_line, theme, widgets::text};

pub(crate) mod manager;

#[derive(Clone, Copy)]
pub(crate) enum WorkspaceTrustMode {
    Startup,
    Open,
    Review(Option<bool>),
}

pub(crate) enum WorkspaceTrustPrompt {
    Open {
        workspace: PathBuf,
        answer: tokio::sync::oneshot::Sender<bool>,
        selected: bool,
    },
    Manage(Box<manager::Manager>),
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
    let Some(prompt) = &mut app.local_workspace_trust else {
        return false;
    };
    match prompt {
        WorkspaceTrustPrompt::Manage(manager) => {
            if manager.handle_key(key, &app.keymap.current()) {
                app.local_workspace_trust = None;
            }
        }
        WorkspaceTrustPrompt::Open { selected, .. } => {
            let decision = if workspace_cancel(key) {
                Some(false)
            } else {
                workspace_choice(key, selected)
            };
            if let Some(trusted) = decision
                && let Some(WorkspaceTrustPrompt::Open { answer, .. }) =
                    app.local_workspace_trust.take()
            {
                let _ = answer.send(trusted);
            }
        }
    }
    true
}

pub(crate) fn review_local_workspace(tab: &mut super::Tab) -> Result<()> {
    let resources = tab
        .local_resources
        .as_ref()
        .context("the working directory is unavailable")?;
    let store =
        vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(super::user_config_dir()?);
    let manager = manager::Manager::new(store, &resources.directory)?;
    tab.app.local_workspace_trust = Some(WorkspaceTrustPrompt::Manage(Box::new(manager)));
    Ok(())
}

/// Button locations are collected while laying out the same rows that reach the
/// terminal. Long directories and narrow screens can wrap above a choice.
#[derive(Default)]
struct HitRows {
    area: Rect,
    rows: Vec<(usize, usize)>,
}

impl HitRows {
    fn clicked(&self, mouse: MouseEvent) -> Option<usize> {
        if mouse.kind != MouseEventKind::Down(MouseButton::Left)
            || !self.area.contains((mouse.column, mouse.row).into())
        {
            return None;
        }
        let row = usize::from(mouse.row - self.area.y);
        self.rows
            .iter()
            .find_map(|&(y, index)| (y == row).then_some(index))
    }
}

struct Dialog {
    rows: Vec<Line<'static>>,
    hits: HitRows,
}

fn workspace_rows(
    host: &str,
    path: &str,
    mode: WorkspaceTrustMode,
    selected: Option<bool>,
    restricted_on_escape: bool,
    width: u16,
) -> Dialog {
    let mut targets = Vec::new();
    let inner = usize::from(width.clamp(6, 72)) - text::FRAME_COLUMNS;
    let mut body = workspace_location(host, path, inner);
    let (title, restricted, trusted, confirm) = match mode {
        WorkspaceTrustMode::Startup | WorkspaceTrustMode::Open => (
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
        targets.push((body.len(), usize::from(choice)));
        let active = Some(choice) == selected;
        push_option(&mut body, inner, active, label, explanation);
    }
    body.push(Line::default());
    let escape = if matches!(mode, WorkspaceTrustMode::Startup) {
        "Esc exit"
    } else if restricted_on_escape {
        "Esc restricted"
    } else {
        "Esc cancel"
    };
    body.push(Line::styled(
        if selected.is_none() {
            "↑/↓ select · Enter / Esc exit without saving".to_owned()
        } else {
            format!("↑/↓ select · {confirm} · {escape}")
        },
        theme::fg("dim"),
    ));
    framed(title, &body, None, inner, targets)
}

fn workspace_location(host: &str, path: &str, inner: usize) -> Vec<Line<'static>> {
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
    body
}

fn push_option(
    body: &mut Vec<Line<'static>>,
    inner: usize,
    active: bool,
    label: &str,
    explanation: &str,
) {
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

fn framed(
    title: &'static str,
    body: &[Line<'static>],
    meta: Option<String>,
    inner: usize,
    mut targets: Vec<(usize, usize)>,
) -> Dialog {
    let mut previous = 0;
    let mut screen_row = 1;
    for (row, _) in &mut targets {
        screen_row += text::wrap_lines(&body[previous..*row], inner).len();
        previous = *row;
        *row = screen_row;
    }
    let rows = text::framed_box(
        vec![text::span(
            theme::fg("accent").add_modifier(Modifier::BOLD),
            title,
        )],
        body,
        meta.map(|value| text::span(theme::fg("dim"), value)),
        theme::fg("border"),
        None,
        inner,
    );
    Dialog {
        rows,
        hits: HitRows {
            area: Rect::default(),
            rows: targets,
        },
    }
}

pub(crate) fn workspace_dialog_open(app: &super::App) -> bool {
    app.local_workspace_trust.is_some()
        || matches!(
            app.host_picker,
            Some(super::hosts::HostPicker::WorkspaceTrust { .. })
        )
}

pub(crate) fn draw_workspace_dialog(
    app: &super::App,
    frame: &mut ratatui::Frame<'_>,
    offset: (u16, u16),
) -> bool {
    if let Some(prompt) = &app.local_workspace_trust {
        match prompt {
            WorkspaceTrustPrompt::Manage(manager) => manager.draw(frame, offset),
            WorkspaceTrustPrompt::Open {
                workspace,
                selected,
                ..
            } => {
                paint_workspace_dialog(
                    frame,
                    "Local",
                    &workspace.to_string_lossy(),
                    WorkspaceTrustMode::Open,
                    Some(*selected),
                    true,
                );
            }
        }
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
            Some(*selected),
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
    selected: Option<bool>,
    restricted_on_escape: bool,
) -> HitRows {
    let area = frame.area();
    let width = area.width.min(72);
    let rows = workspace_rows(host, path, mode, selected, restricted_on_escape, width);
    paint_rows(frame, rows, width)
}

fn paint_rows(frame: &mut ratatui::Frame<'_>, contents: Dialog, width: u16) -> HitRows {
    let Dialog { rows, mut hits } = contents;
    let area = frame.area();
    let height = area
        .height
        .min(u16::try_from(rows.len()).unwrap_or(u16::MAX));
    let dialog = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Paragraph::new(rows), dialog);
    hits.area = dialog;
    hits
}

/// Project plugins whose trusted hash is missing or does not match the
/// current contents of `<workspace>/.vanora/plugins`.
pub(crate) fn untrusted_project_plugins(
    workspace: &Path,
    trusted_plugins: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>> {
    Ok(
        vanora_core::runtime::plugins::project_plugin_hashes(workspace)?
            .into_iter()
            .filter(|(name, hash)| trusted_plugins.get(name) != Some(hash))
            .collect(),
    )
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

/// Only an explicit decision may be saved. Returning `None` stops startup before
/// the session opens, including when a pending resume would load project settings.
pub(crate) fn prompt_workspace(
    host: &str,
    path: &str,
    keyboard_support: KeyboardSupport,
) -> Result<Option<bool>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(None);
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
    let mut selected = None;
    let mut hits = HitRows::default();
    loop {
        runtime.draw(
            &terminal_io,
            terminal::size()?,
            |_| Vec::new(),
            |frame| {
                hits = paint_workspace_dialog(
                    frame,
                    host,
                    path,
                    WorkspaceTrustMode::Startup,
                    selected,
                    false,
                );
            },
            |_| Vec::new(),
        )?;
        let event = event::read()?;
        if let Event::Mouse(mouse) = event
            && let Some(index) = hits.clicked(mouse)
        {
            selected = Some(index == 1);
        }
        if let Event::Key(key) = event {
            if workspace_cancel(key) {
                return Ok(None);
            }
            match prompt_key(key) {
                // From the empty selection Down starts at the top and Up wraps to the bottom.
                Some(PromptKey::MoveDown) => selected = Some(!selected.unwrap_or(true)),
                Some(PromptKey::MoveUp) => selected = Some(!selected.unwrap_or(false)),
                Some(PromptKey::Skip) => selected = Some(false),
                Some(PromptKey::Trust) => selected = Some(true),
                Some(PromptKey::Accept) => return Ok(selected),
                None => {}
            }
        }
    }
}

pub(crate) fn workspace_trust_action(tab: &mut super::Tab, argument: &str) {
    if argument.trim().is_empty() {
        if let Err(error) = review_local_workspace(tab) {
            tab.app.status = sanitize_single_line(&format!("Workspace trust · {error:#}"));
        }
        return;
    }
    let result = (|| -> Result<_> {
        let resources = tab
            .local_resources
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the working directory is unavailable"))?;
        let store = vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(
            super::user_config_dir()?,
        );
        let current = resources.workspace_trusted;
        let status = match argument.trim() {
            "status" => store.status(&resources.directory)?,
            "trust" => store.set(&resources.directory, true)?,
            "restrict" => store.set(&resources.directory, false)?,
            _ => anyhow::bail!("use /workspace-trust status, trust, or restrict"),
        };
        let label = match status.trusted {
            Some(true) => "Trusted workspace",
            Some(false) => "Restricted workspace",
            None => "Unreviewed workspace",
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
    tab.app
        .set_flash(status.clone(), std::time::Duration::from_secs(5));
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
        let wasm = vanora_core::wasm_host::build_json_scripted_component(
            &vanora_core::wasm_host::ScriptedPluginSpec::new(),
        )
        .unwrap();
        fs::write(directory.join("plugin.wasm"), wasm).unwrap();
    }

    fn project_hashes(workspace: &Path) -> Vec<(String, String)> {
        vanora_core::runtime::plugins::project_plugin_hashes(workspace).unwrap()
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
        let current = project_hashes(workspace.path());

        // A stale hash and a missing hash trust nothing of the current project plugins.
        for trusted in [
            BTreeMap::from([(String::from("project"), String::from("sha256:stale"))]),
            BTreeMap::new(),
        ] {
            assert_eq!(
                untrusted_project_plugins(workspace.path(), &trusted).unwrap(),
                current,
                "trusted hashes: {trusted:?}"
            );
        }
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
        assert_eq!(
            workspace_choice(key(KeyCode::Enter), &mut selected),
            Some(true)
        );
        assert!(workspace_cancel(key(KeyCode::Esc)));
    }

    #[test]
    fn workspace_trust_manager_edits_the_filtered_directory_and_forgets_missing_paths() -> Result<()>
    {
        use crate::{paste::route_bracketed_paste, widgets::equivalence::test_app};
        use KeyCode::{Down, Enter, Esc, Up};
        use vanora_core::runtime::workspace_trust::WorkspaceTrustStore;

        let temp = tempfile::tempdir()?;
        let store = WorkspaceTrustStore::new(temp.path().join("config"));
        let current = temp.path().join("current");
        let other = temp.path().join("other-project");
        fs::create_dir(&current)?;
        fs::create_dir(&other)?;
        let saved = store.set(&current, false)?;
        let mut app = test_app();
        let open = || -> Result<_> {
            Ok(Some(WorkspaceTrustPrompt::Manage(Box::new(
                manager::Manager::new(store.clone(), &current)?,
            ))))
        };
        let press = |app: &mut super::super::App, keys: &[KeyCode]| {
            for &code in keys {
                handle_workspace_key(app, KeyEvent::new(code, KeyModifiers::NONE));
            }
        };
        app.local_workspace_trust = open()?;
        press(&mut app, &[Down, Enter]);
        route_bracketed_paste(&mut app, &other.to_string_lossy());
        press(&mut app, &[Enter, Down]);
        assert_eq!(store.status(&other)?.trusted, None);
        press(&mut app, &[Enter]);
        assert_eq!(store.status(&other)?.trusted, Some(true));
        route_bracketed_paste(&mut app, "other-project");
        press(&mut app, &[Enter, Up, Esc]);
        assert_eq!(store.status(&other)?.trusted, Some(true));
        press(&mut app, &[Enter, Up, Enter, Esc]);
        assert_eq!(store.status(&other)?.trusted, Some(false));

        fs::remove_dir(&other)?;
        app.local_workspace_trust = open()?;
        press(&mut app, &[Down, Enter, Enter]);
        assert_eq!(store.list()?, [saved]);
        Ok(())
    }

    #[test]
    fn workspace_trust_panel_shows_host_directory_and_saved_decision() {
        crate::widgets::init_test_theme();
        let Dialog { rows, .. } = workspace_rows(
            "build-win",
            r"C:\work\engine",
            WorkspaceTrustMode::Review(Some(false)),
            Some(false),
            false,
            44,
        );
        assert!(rows.iter().all(|row| super::text::line_width(row) <= 44));
        assert!(
            rows.iter().any(|row| row.to_string().starts_with("│ ›")),
            "the selected row is marked with ›: {rows:#?}"
        );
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
        assert!(text.contains("evil [31m"));
        assert!(text.contains("]52;c;AAAA plugin"));
    }
}
