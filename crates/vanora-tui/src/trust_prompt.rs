//! First-run trust question for project plugins.
//!
//! The prompt runs before the alternate screen is entered so trusting a
//! project reads like a plain terminal question. Trusting writes the plugin
//! hashes to the user settings; skipping leaves project plugins unloaded.

use std::{
    collections::BTreeMap,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

use anyhow::Result;
use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    style::Print,
    terminal::{self, Clear, ClearType},
};
use ratatui::text::Line;

pub(crate) struct WorkspaceTrustPrompt {
    pub(crate) workspace: PathBuf,
    pub(crate) answer: tokio::sync::oneshot::Sender<bool>,
    pub(crate) selected: usize,
}

pub(crate) fn handle_workspace_key(app: &mut super::App, key: KeyEvent) -> bool {
    let Some(mut prompt) = app.local_workspace_trust.take() else {
        return false;
    };
    let answer = match prompt_key(key) {
        Some(PromptKey::MoveUp) => {
            prompt.selected = 0;
            None
        }
        Some(PromptKey::MoveDown) => {
            prompt.selected = 1;
            None
        }
        Some(PromptKey::Accept) => Some(prompt.selected == 0),
        Some(PromptKey::Trust) => Some(true),
        Some(PromptKey::Skip) => Some(false),
        None => None,
    };
    match answer {
        Some(trust) => {
            let _ = prompt.answer.send(trust);
        }
        None => app.local_workspace_trust = Some(prompt),
    }
    true
}

pub(crate) fn render_workspace_prompt(app: &super::App, width: u16) -> Vec<Line<'static>> {
    let Some(prompt) = app.local_workspace_trust.as_ref() else {
        return Vec::new();
    };
    let terminal_width = usize::from(width.max(1));
    let path = super::sanitize_terminal_text(&prompt.workspace.to_string_lossy());
    let mut lines = vec![
        Line::styled("Open local workspace", super::theme::fg("accent")),
        Line::raw(super::widgets::text::clip_text(&path, terminal_width)),
    ];
    for (index, label) in ["Trust workspace", "Open in restricted mode"]
        .into_iter()
        .enumerate()
    {
        let marker = if index == prompt.selected {
            "› "
        } else {
            "  "
        };
        lines.push(Line::raw(format!("{marker}{label}")));
    }
    lines.push(Line::styled(
        "↑/↓ select · Enter confirm",
        super::theme::fg("dim"),
    ));
    lines
}

/// Project plugins whose trusted hash is missing or does not match the
/// current contents of `<workspace>/.vanora/plugins`.
pub(crate) fn untrusted_project_plugins(
    workspace: &Path,
    trusted_plugins: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>> {
    Ok(vanora_core::plugins::project_plugin_hashes(workspace)?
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
pub(crate) fn prompt_workspace(workspace: &Path) -> io::Result<bool> {
    let mut stdout = io::stdout();
    writeln!(
        stdout,
        "Open workspace {}",
        super::sanitize_terminal_text(&workspace.to_string_lossy())
    )?;
    writeln!(
        stdout,
        "Trust this workspace to load its project settings and instructions?"
    )?;
    writeln!(
        stdout,
        "[y] Trust workspace  [n/Enter] Open in restricted mode"
    )?;
    stdout.flush()?;
    let mut choice = String::new();
    io::stdin().read_line(&mut choice)?;
    Ok(matches!(
        choice.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub(crate) fn workspace_trust_action(tab: &mut super::Tab, argument: &str) {
    let result = (|| -> Result<_> {
        let resources = tab
            .local_resources
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the working directory is unavailable"))?;
        let store =
            vanora_core::workspace_trust::WorkspaceTrustStore::new(super::user_config_dir()?);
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
        writeln!(stdout, "  {name}")?;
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
                "apiVersion": 1,
                "name": name,
                "version": "0.1.0",
                "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(directory.join("index.js"), "module.exports = 1;").unwrap();
    }

    fn project_hashes(workspace: &Path) -> Vec<(String, String)> {
        vanora_core::plugins::project_plugin_hashes(workspace).unwrap()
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
}
