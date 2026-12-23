//! Local workspace trust management shared by the CLI and an interactive tab.

use crate::*;
use vanora_core::runtime::workspace_trust::{
    WorkspaceTrust, WorkspaceTrustStore, resolve_workspace,
};
use vanora_tui_sdk::{ListSelection, ScreenMode};

use super::{HitRows, framed, paint_rows, push_option, workspace_location};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Decision {
    Restrict,
    Trust,
    Forget,
}

struct Entry {
    status: WorkspaceTrust,
    label: String,
    missing: bool,
}

impl Entry {
    fn new(status: WorkspaceTrust, home: Option<&Path>) -> Self {
        let path = &status.workspace;
        let label = shorten_display_path(&path.to_string_lossy(), None, home);
        let missing = !resolve_workspace(path).is_ok_and(|resolved| resolved == *path);
        Self {
            status,
            label: sanitize_single_line(&label),
            missing,
        }
    }

    fn choices(&self) -> &'static [Decision] {
        use Decision::*;
        if self.missing {
            &[Forget]
        } else if self.status.trusted.is_none() {
            &[Restrict, Trust]
        } else {
            &[Restrict, Trust, Forget]
        }
    }
}

enum View {
    List,
    Add(LineEditor),
    Review { entry: Entry, choice: usize },
}

pub(crate) struct Manager {
    store: WorkspaceTrustStore,
    current: PathBuf,
    entries: Vec<Entry>,
    visible: Vec<usize>,
    filter: LineEditor,
    selected: usize,
    view: View,
    ring: KillRing,
    message: String,
    hits: RefCell<HitRows>,
}

impl Manager {
    pub(crate) fn new(store: WorkspaceTrustStore, directory: &Path) -> Result<Self> {
        let mut manager = Self {
            store,
            current: resolve_workspace(directory)?,
            entries: Vec::new(),
            visible: Vec::new(),
            filter: LineEditor::default(),
            selected: 0,
            view: View::List,
            ring: KillRing::default(),
            message: String::new(),
            hits: RefCell::default(),
        };
        manager.reload()?;
        Ok(manager)
    }

    fn reload(&mut self) -> Result<()> {
        let mut rows = self.store.list()?;
        // Always pin the current directory, even after its decision is forgotten.
        let current = rows
            .iter()
            .position(|row| row.workspace == self.current)
            .map(|i| rows.remove(i))
            .unwrap_or_else(|| WorkspaceTrust {
                workspace: self.current.clone(),
                trusted: None,
            });
        let home = home_dir();
        self.entries = std::iter::once(current)
            .chain(rows)
            .map(|row| Entry::new(row, home.as_deref()))
            .collect();
        self.refilter();
        Ok(())
    }

    fn refilter(&mut self) {
        let query = self.filter.trim().to_lowercase();
        self.visible = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                (query.is_empty()
                    || entry.label.to_lowercase().contains(&query)
                    || entry
                        .status
                        .workspace
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&query))
                .then_some(i)
            })
            .collect();
        self.selected = self.selected.min(self.visible.len());
    }

    pub(crate) fn paste_target(&self) -> BracketedPasteTarget {
        match self.view {
            View::List => BracketedPasteTarget::WorkspaceFilter,
            View::Add(_) => BracketedPasteTarget::WorkspacePath,
            View::Review { .. } => BracketedPasteTarget::Ignored,
        }
    }

    pub(crate) fn field(&self) -> Option<(&'static str, &LineEditor)> {
        match &self.view {
            View::List => Some(("Filter", &self.filter)),
            View::Add(path) => Some(("Path", path)),
            View::Review { .. } => None,
        }
    }

    pub(crate) fn paste(&mut self, text: &str) {
        let text = sanitize_single_line(text);
        match &mut self.view {
            View::List => {
                self.filter.insert(&text);
                self.selected = 0;
                self.refilter();
            }
            View::Add(path) => path.insert(&text),
            View::Review { .. } => return,
        }
        self.message.clear();
    }

    /// Closing an editor backs out one level. Only closing the list leaves the manager.
    pub(super) fn handle_key(&mut self, key: KeyEvent, keymap: &keymap::Keymap) -> bool {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return false;
        }
        let code = input::remap_selection_key(keymap, &key).code;
        self.message.clear();
        if code == KeyCode::Esc || super::workspace_cancel(key) {
            if matches!(self.view, View::List) {
                return true;
            }
            self.view = View::List;
        } else if code == KeyCode::Enter {
            if key.kind == KeyEventKind::Press
                && let Err(error) = self.confirm()
            {
                self.message = sanitize_single_line(&format!("{error:#}"));
            }
        } else {
            match &mut self.view {
                View::List => {
                    if matches!(
                        code,
                        KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
                    ) {
                        // The last selectable row adds a directory, even with no matches.
                        self.selected = moved(self.selected, self.visible.len() + 1, code);
                    } else if edit_query_line(&mut self.filter, &mut self.ring, keymap, &key) {
                        self.selected = 0;
                        self.refilter();
                    }
                }
                View::Add(path) => {
                    edit_query_line(path, &mut self.ring, keymap, &key);
                }
                View::Review { entry, choice } => {
                    *choice = moved(*choice, entry.choices().len(), code);
                }
            }
        }
        false
    }

    pub(crate) fn handle_mouse(&mut self, mouse: MouseEvent) {
        let clicked = self.hits.borrow().clicked(mouse);
        match &mut self.view {
            View::List => match mouse.kind {
                MouseEventKind::ScrollUp => self.selected = self.selected.saturating_sub(3),
                MouseEventKind::ScrollDown => {
                    self.selected = (self.selected + 3).min(self.visible.len())
                }
                _ => {
                    if let Some(index) = clicked.filter(|&i| i <= self.visible.len()) {
                        self.selected = index;
                        self.message.clear();
                        if let Err(error) = self.confirm() {
                            self.message = sanitize_single_line(&format!("{error:#}"));
                        }
                    }
                }
            },
            View::Review { entry, choice } => {
                // A click highlights a decision. Enter is still required to save it.
                if let Some(index) = clicked.filter(|&i| i < entry.choices().len()) {
                    *choice = index;
                }
            }
            View::Add(_) => {}
        }
    }

    fn confirm(&mut self) -> Result<()> {
        let status = match &self.view {
            View::List => {
                let Some(&index) = self.visible.get(self.selected) else {
                    let mut path = LineEditor::default();
                    if Path::new(self.filter.trim()).is_absolute() || self.filter.starts_with("~/")
                    {
                        path.insert(self.filter.trim());
                    }
                    self.view = View::Add(path);
                    return Ok(());
                };
                self.entries[index].status.clone()
            }
            View::Add(input) => {
                let path = Path::new(input.trim());
                let path = if let Ok(rest) = path.strip_prefix("~") {
                    home_dir().context("Home directory unavailable")?.join(rest)
                } else {
                    anyhow::ensure!(
                        path.is_absolute(),
                        "Use an absolute directory or start with ~/."
                    );
                    path.to_owned()
                };
                self.store.status(&path)?
            }
            View::Review { entry, choice } => {
                let decision = entry.choices()[*choice];
                let path = entry.status.workspace.clone();
                match decision {
                    Decision::Forget => self.store.forget(&path)?,
                    Decision::Trust | Decision::Restrict => {
                        self.store
                            .set_reviewed(&path, decision == Decision::Trust)?;
                    }
                }
                if self.selected == self.visible.len() {
                    self.filter = LineEditor::default();
                }
                self.view = View::List;
                self.reload()?;
                if let Some(index) = self
                    .visible
                    .iter()
                    .position(|&i| self.entries[i].status.workspace == path)
                {
                    self.selected = index;
                }
                self.message = match decision {
                    Decision::Forget => "Decision cleared · Ask again on next open",
                    _ if path == self.current => "Saved · Reopen the session to apply",
                    Decision::Trust => "Saved · Trusted",
                    Decision::Restrict => "Saved · Restricted",
                }
                .to_owned();
                return Ok(());
            }
        };
        let entry = Entry::new(status, home_dir().as_deref());
        let choice = usize::from(!entry.missing && entry.status.trusted == Some(true));
        self.view = View::Review { entry, choice };
        Ok(())
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, offset: (u16, u16)) {
        let mut targets = Vec::new();
        let width = frame.area().width.min(72);
        let inner = usize::from(width.max(6)) - text::FRAME_COLUMNS;
        let mut body = Vec::new();
        if let Some((label, editor)) = self.field() {
            let available = inner.saturating_sub(label.len() + 2).max(1);
            let (left, at, right) = widgets::overlays::query_line_window(editor, available);
            let tail = if editor.is_empty() {
                let hint = if matches!(self.view, View::List) {
                    "Type to filter…"
                } else {
                    "~/Code/project"
                };
                text::span(theme::fg("dim"), text::clip_text(hint, available - 1))
            } else {
                text::plain(right)
            };
            body.push(text::line(vec![
                text::span(theme::fg("accent"), format!("{label}  ")),
                text::plain(left),
                text::span(theme::fg("text").add_modifier(Modifier::REVERSED), at),
                tail,
            ]));
            body.push(Line::default());
        }
        let mut title = "Workspace trust";
        let mut meta = None;
        let hint = match &self.view {
            View::List => {
                let total = self.visible.len();
                let height = usize::from(frame.area().height);
                let window = height
                    .saturating_sub(10 + usize::from(!self.message.is_empty()))
                    .clamp(1, 14);
                let start = self
                    .selected
                    .saturating_sub(window / 2)
                    .min(total.saturating_sub(window));
                for (index, &i) in self.visible.iter().enumerate().skip(start).take(window) {
                    let entry = &self.entries[i];
                    let suffix = if entry.missing {
                        " (missing)"
                    } else if i == 0 {
                        " (current)"
                    } else {
                        ""
                    };
                    targets.push((body.len(), index));
                    body.push(list_row(
                        &entry.label,
                        suffix,
                        Some(&entry.status),
                        self.selected == index,
                        inner,
                    ));
                }
                if total == 0 {
                    body.push(Line::styled("No matching workspaces", theme::fg("muted")));
                }
                body.push(Line::default());
                targets.push((body.len(), total));
                body.push(list_row(
                    "+ Add workspace…",
                    "",
                    None,
                    self.selected == total,
                    inner,
                ));
                meta = Some(if total > window {
                    format!(
                        "Local · {}–{} of {total}",
                        start + 1,
                        (start + window).min(total)
                    )
                } else {
                    format!("Local · {total}")
                });
                if self.selected == total {
                    "↑/↓ select · Enter add · Esc close"
                } else {
                    "↑/↓ select · Enter edit · Esc close"
                }
            }
            View::Add(_) => {
                title = "Add workspace";
                body.push(Line::styled(
                    "Enter a local directory (absolute path or ~/…).",
                    theme::fg("muted"),
                ));
                "Enter review · Esc back"
            }
            View::Review { entry, choice } => {
                body =
                    workspace_location("Local", &entry.status.workspace.to_string_lossy(), inner);
                body.push(text::line(vec![
                    text::span(theme::fg("muted"), "Saved decision  "),
                    status_span(&entry.status),
                ]));
                body.push(Line::default());
                if entry.missing {
                    body.push(Line::styled(
                        "Directory missing or moved.",
                        theme::fg("warning"),
                    ));
                }
                for (i, decision) in entry.choices().iter().enumerate() {
                    let (label, description) = match decision {
                        Decision::Restrict => ("Restricted", "Use only your user settings."),
                        Decision::Trust => ("Trusted", "Load project settings and instructions."),
                        Decision::Forget => {
                            ("Forget decision", "Ask again next time. Keep all files.")
                        }
                    };
                    targets.push((body.len(), i));
                    push_option(&mut body, inner, i == *choice, label, description);
                }
                if entry.missing {
                    "Enter forget · Esc back"
                } else if entry.choices()[*choice] == Decision::Forget {
                    "↑/↓ select · Enter forget · Esc back"
                } else {
                    "↑/↓ select · Enter save · Esc back"
                }
            }
        };
        if !self.message.is_empty() {
            body.push(Line::styled(self.message.clone(), theme::fg("warning")));
        }
        body.push(Line::default());
        body.push(Line::styled(hint, theme::fg("dim")));
        let mut hits = paint_rows(frame, framed(title, &body, meta, inner, targets), width);
        hits.area.x += offset.0;
        hits.area.y += offset.1;
        self.hits.replace(hits);
    }
}

fn moved(index: usize, count: usize, code: KeyCode) -> usize {
    match code {
        KeyCode::Up if index == 0 => count - 1,
        KeyCode::Down if index + 1 == count => 0,
        _ => ListSelection::new(index, count)
            .moved(code, 10)
            .unwrap_or(index),
    }
}

fn status_span(status: &WorkspaceTrust) -> Span<'static> {
    match status.trusted {
        Some(true) => text::span(theme::fg("success"), "Trusted"),
        Some(false) => text::span(theme::fg("warning"), "Restricted"),
        None => text::span(theme::fg("muted"), "Unreviewed"),
    }
}

fn list_row(
    name: &str,
    suffix: &str,
    status: Option<&WorkspaceTrust>,
    active: bool,
    inner: usize,
) -> Line<'static> {
    let style = if active {
        theme::style(Some("accent"), Some("selectedBg")).add_modifier(Modifier::BOLD)
    } else {
        theme::fg("text")
    };
    let marker = if active { "› " } else { "  " };
    let status = status.map(status_span).unwrap_or_default();
    let room = inner.saturating_sub(2 + status.width());
    let suffix = if room < suffix.len() + 6 { "" } else { suffix };
    let name = widgets::status_line::truncate_left(name, room.saturating_sub(suffix.len() + 1));
    let padding = " ".repeat(room.saturating_sub(display_width(&name) + suffix.len()));
    text::line(vec![
        text::span(style, format!("{marker}{name}{suffix}{padding}")),
        status,
    ])
    .style(style)
}

pub fn run_workspace_manager(store: WorkspaceTrustStore, directory: &Path) -> Result<()> {
    let mut manager = Manager::new(store, directory)?;
    let keyboard = theme::initialize_for_terminal(None)?;
    let keymap =
        keymap::KeymapCell::new(Some(user_config_dir()?.join("keybindings.json"))).current();
    let session = TerminalSession::enter_with_keyboard_support(
        TerminalOptions {
            mode: ScreenMode::Fullscreen,
            show_hardware_cursor: false,
            clear_on_shrink: true,
        },
        (),
        keyboard,
    )?;
    let io = session.terminal_io();
    let mut runtime = TerminalRuntime::new(&io)?;
    let mut pending =
        history_search::drain_pending_startup_events(terminal_colors::take_pending_input().into());
    loop {
        runtime.draw(
            &io,
            terminal::size()?,
            |_| Vec::new(),
            |frame| manager.draw(frame, (0, 0)),
            |_| Vec::new(),
        )?;
        let event = match pending.pop_front() {
            Some(event) => event,
            None => vanora_tui_sdk::terminal_io::read_event()?,
        };
        match event {
            Event::Key(key) if manager.handle_key(key, &keymap) => return Ok(()),
            Event::Paste(text) => manager.paste(&text),
            Event::Mouse(mouse) => manager.handle_mouse(mouse),
            _ => {}
        }
    }
}
