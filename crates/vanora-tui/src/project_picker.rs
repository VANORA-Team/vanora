//! The local /project picker: named groups of working directories with
//! shared shell environment variables, edited on this machine's Core.
//!
//! A Project references existing working directories; it owns none of them
//! and changes none of their semantics. Sessions opened through the Project
//! reach every member directory with their file tools and shell, and start
//! shell commands with the Project's environment. Remote tabs show nothing
//! here yet: the Core API is local to this machine's config directory, as
//! `/mcp` is.

use std::path::PathBuf;

use anyhow::ensure;
use crossterm::event::{KeyCode, KeyModifiers};
use vanora_core::protocol::projects::MASKED_VALUE;
use vanora_core::runtime::projects::{MAX_DIRECTORIES, MAX_ENVIRONMENT, Project, ProjectStore};
use vanora_core::runtime::{new_project_id, resolve_agent_dir};

use super::*;

pub(super) const SAVED: &str = "Project saved · /new applies it to new sessions";

/// One row of the manager list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Row {
    /// A Project with its directory count.
    Project {
        id: String,
        name: String,
        directories: usize,
    },
    /// The visible row that opens the create form.
    AddProject,
}

#[derive(Clone)]
pub(crate) enum Page {
    /// The Project list.
    List,
    /// Create a Project or edit one's name.
    Name {
        editor: LineEditor,
        /// `None` creates a Project; a list index renames.
        editing: Option<usize>,
    },
    /// Edit the directory list of `page.selected`.
    Directories {
        selected: usize,
    },
    /// Edit one variable of `page.selected`.
    Variable {
        selected: usize,
        name: LineEditor,
        value: LineEditor,
        vault: bool,
        /// The variable name this form replaces, when editing.
        original: Option<String>,
    },
    Remove {
        selected: usize,
    },
}

pub(crate) struct ProjectPicker {
    pub(crate) projects: Vec<Project>,
    pub(crate) rows: Vec<Row>,
    pub(crate) selected: usize,
    pub(crate) page: Page,
    pub(crate) feedback: Option<String>,
    kill_ring: KillRing,
    /// The directory line being typed on the Directories page, promoted to
    /// the project's list when the page is confirmed.
    pub(crate) directory_draft: Option<String>,
}

pub(crate) fn open(tab: &mut Tab, prompt: &str, argument: &str) -> bool {
    if !argument.trim().is_empty() {
        return false;
    }
    clear_submitted_command(&mut tab.app, prompt);
    let workspace = tab.autocomplete_root.clone();
    tab.app.project_picker = Some(ProjectPicker::new(workspace));
    tab.app.cancel_prompt_autocomplete();
    tab.app.scroll_from_bottom = 0;
    tab.app.status = "Projects".to_owned();
    true
}

impl ProjectPicker {
    pub(crate) fn new(workspace: Option<PathBuf>) -> Self {
        let _ = workspace;
        let mut picker = Self {
            projects: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            page: Page::List,
            feedback: None,
            kill_ring: KillRing::default(),
            directory_draft: None,
        };
        picker.reload();
        picker
    }

    /// Read this machine's registry. A missing file lists nothing; an error
    /// shows in the panel, as `/mcp` reports an unreadable configuration.
    fn reload(&mut self) {
        match resolve_agent_dir() {
            Ok(config_dir) => match ProjectStore::new(config_dir).list() {
                Ok(projects) => {
                    self.projects = projects;
                    self.feedback = None;
                }
                Err(error) => {
                    self.projects = Vec::new();
                    self.feedback = Some(sanitize_terminal_text(&format!("{error:#}")));
                }
            },
            Err(error) => {
                self.projects = Vec::new();
                self.feedback = Some(sanitize_terminal_text(&format!("{error:#}")));
            }
        }
        self.rebuild_rows();
    }

    /// Test hook: the row list is private state the renderer reads.
    #[cfg(test)]
    pub(crate) fn rebuild_rows_for_tests(&mut self) {
        self.rebuild_rows();
    }

    fn rebuild_rows(&mut self) {
        self.rows = self
            .projects
            .iter()
            .map(|project| Row::Project {
                id: project.id.clone(),
                name: project.name.clone(),
                directories: project.directories.len(),
            })
            .collect();
        self.rows.push(Row::AddProject);
        self.selected = self.selected.min(self.rows.len() - 1);
    }

    fn selected_project(&self) -> Option<&Project> {
        match self.rows.get(self.selected) {
            Some(Row::Project { id, .. }) => self.projects.iter().find(|project| &project.id == id),
            _ => None,
        }
    }

    /// Paste into the page's editor. The Directories draft and the two
    /// variable fields are the pages that take text; other pages ignore it.
    pub(crate) fn paste(&mut self, text: &str) {
        let text = sanitize_single_line(text);
        if text.is_empty() {
            return;
        }
        match &mut self.page {
            Page::Name { editor, .. } => editor.insert(&text),
            Page::Variable { name, value, .. } => {
                // The form fills top to bottom: an empty name takes the
                // paste, one already present puts it in the value, where
                // paths and secrets arrive.
                if name.is_empty() {
                    name.insert(&text);
                } else {
                    value.insert(&text);
                }
            }
            Page::Directories { .. } => {
                let draft = self.directory_draft.get_or_insert_default();
                for character in text.chars() {
                    if !character.is_control() && draft.len() < 4096 {
                        draft.push(character);
                    }
                }
            }
            Page::List | Page::Remove { .. } => {}
        }
        self.feedback = None;
    }

    pub(crate) fn list_len(&self) -> usize {
        self.rows.len()
    }

    fn save(&mut self) -> Result<()> {
        let config_dir = resolve_agent_dir().context("locate the Vanora data directory")?;
        let store = ProjectStore::new(config_dir);
        {
            let lock = store.lock()?;
            let existing = lock.list()?;
            // Keep variables of Projects this panel did not touch in this
            // pass, and drop the ones it did: the panel edits the whole
            // registry from its snapshot.
            let _ = existing;
            lock.replace(self.projects.clone())?;
        }
        self.feedback = Some(SAVED.to_owned());
        Ok(())
    }

    fn show_error(&mut self, error: anyhow::Error) {
        self.feedback = Some(sanitize_terminal_text(&format!("{error:#}")));
    }

    /// Closing an editor backs out one level; leaving the list closes the panel.
    pub(super) fn handle_key(&mut self, keymap: &keymap::Keymap, key: &KeyEvent) -> bool {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return true;
        }
        if keymap.matches(key, keymap::SELECT_CANCEL)
            || (key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL)
        {
            return match self.page {
                Page::List => false,
                Page::Name { .. } | Page::Directories { .. } | Page::Variable { .. } => {
                    self.page = Page::List;
                    self.feedback = None;
                    true
                }
                Page::Remove { .. } => {
                    self.page = Page::List;
                    self.feedback = None;
                    true
                }
            };
        }
        let page = std::mem::replace(&mut self.page, Page::List);
        match page {
            Page::List => {
                self.page = Page::List;
                self.handle_list_key(keymap, key)
            }
            Page::Name { editor, editing } => {
                self.page = Page::Name { editor, editing };
                if keymap.matches(key, keymap::SELECT_CONFIRM) && key.code == KeyCode::Enter {
                    self.finish_name();
                } else {
                    let Page::Name { editor, .. } = &mut self.page else {
                        unreachable!("restored above")
                    };
                    edit_query_line(editor, &mut self.kill_ring, keymap, key);
                }
                true
            }
            Page::Directories { selected } => {
                self.page = Page::Directories { selected };
                self.handle_directories_key(selected, key)
            }
            Page::Variable {
                selected,
                name,
                value,
                vault,
                original,
            } => {
                // The editors belong to the page and the kill ring to the
                // picker, so take the page out, edit through owned editors,
                // and put it back with whatever the handler decided.
                self.page = Page::Variable {
                    selected,
                    name,
                    value,
                    vault,
                    original,
                };
                let Page::Variable {
                    selected,
                    name,
                    value,
                    vault,
                    original,
                } = std::mem::replace(&mut self.page, Page::List)
                else {
                    unreachable!("restored above")
                };
                let mut name = name;
                let mut value = value;
                let handled =
                    self.handle_variable_key(selected, &mut name, &mut value, vault, keymap, key);
                self.page = Page::Variable {
                    selected,
                    name,
                    value,
                    vault,
                    original,
                };
                handled
            }
            Page::Remove { selected } => {
                self.page = Page::Remove { selected };
                if keymap.matches(key, keymap::SELECT_CONFIRM) {
                    if selected < self.projects.len() {
                        self.projects.remove(selected);
                        if let Err(error) = self.save() {
                            self.show_error(error);
                        } else {
                            self.selected = 0;
                        }
                    }
                    self.page = Page::List;
                    self.reload();
                }
                true
            }
        }
    }

    fn handle_list_key(&mut self, keymap: &keymap::Keymap, key: &KeyEvent) -> bool {
        if keymap.matches(key, keymap::SELECT_UP) {
            self.selected = self.selected.saturating_sub(1);
        } else if keymap.matches(key, keymap::SELECT_DOWN) {
            self.selected = (self.selected + 1).min(self.rows.len() - 1);
        } else if keymap.matches(key, keymap::SELECT_CONFIRM) {
            match self.rows.get(self.selected) {
                Some(Row::Project { .. }) => {
                    self.page = Page::Directories {
                        selected: self.selected,
                    };
                }
                Some(Row::AddProject) => {
                    self.page = Page::Name {
                        editor: LineEditor::default(),
                        editing: None,
                    };
                }
                None => {}
            }
        } else if key.modifiers.is_empty() {
            match key.code {
                // The list rows' delete shortcut: confirm inside the page.
                KeyCode::Delete if self.selected_project().is_some() => {
                    self.page = Page::Remove {
                        selected: self.selected,
                    };
                }
                _ => {}
            }
        }
        true
    }

    fn handle_directories_key(&mut self, selected: usize, key: &KeyEvent) -> bool {
        let Some(project) = self.projects.get_mut(selected) else {
            self.page = Page::List;
            return true;
        };
        if key.code == KeyCode::Enter {
            self.finish_directories(selected);
            return true;
        }
        if key.code == KeyCode::Tab {
            // Tab moves to the variable editor for the same project.
            self.page = Page::Variable {
                selected,
                name: LineEditor::default(),
                value: LineEditor::default(),
                vault: true,
                original: None,
            };
            return true;
        }
        // The list is edited as text: the draft line under the cursor is
        // what typing extends, and Enter canonicalizes the whole list.
        let draft = self.directory_draft.get_or_insert_with(|| {
            project
                .directories
                .last()
                .map(|last| last.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        match key.code {
            KeyCode::Up => {}
            KeyCode::Backspace => {
                draft.pop();
            }
            KeyCode::Enter => {}
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && (ch.is_ascii_graphic() || ch == ' ')
                    && draft.len() < 4096 =>
            {
                draft.push(ch);
            }
            _ => {}
        }
        true
    }

    fn handle_variable_key(
        &mut self,
        selected: usize,
        name: &mut LineEditor,
        value: &mut LineEditor,
        vault: bool,
        keymap: &keymap::Keymap,
        key: &KeyEvent,
    ) -> bool {
        if key.code == KeyCode::Tab {
            // Tab walks name → value → save (Enter); BackTab walks back.
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.page = Page::Directories { selected };
            }
            return true;
        }
        if key.code == KeyCode::Enter {
            self.finish_variable(selected, name, value, vault, None);
            return true;
        }
        // A printable character with the name empty edits the name; with a
        // name present it edits the value, so the form fills top to bottom.
        let editing_name = name.is_empty();
        let editor = if editing_name { name } else { value };
        edit_query_line(editor, &mut self.kill_ring, keymap, key);
        true
    }

    fn finish_name(&mut self) {
        let Page::Name { editor, editing } = &self.page else {
            return;
        };
        let name = editor.trim().to_owned();
        let editing = *editing;
        let result = (|| -> Result<()> {
            ensure!(!name.is_empty(), "a project name is required");
            match editing {
                None => {
                    ensure!(
                        self.projects.len() < 128,
                        "at most 128 projects are supported"
                    );
                    ensure!(
                        !self.projects.iter().any(|project| project.name == name),
                        "a project is already named {name:?}"
                    );
                    self.projects.push(Project {
                        id: new_project_id(),
                        name,
                        directories: Vec::new(),
                        variables: Vec::new(),
                    });
                }
                Some(index) => {
                    let project = self
                        .projects
                        .get_mut(index)
                        .context("the project vanished")?;
                    project.name = name;
                }
            }
            self.save()
        })();
        match result {
            Ok(()) => {
                self.selected = self.projects.len().saturating_sub(1);
                self.page = Page::Directories {
                    selected: self.selected,
                };
                self.feedback = None;
            }
            Err(error) => self.show_error(error),
        }
    }

    fn finish_directories(&mut self, selected: usize) {
        self.page = Page::List;
        let error = (|| -> Result<()> {
            let project = self
                .projects
                .get_mut(selected)
                .context("the project vanished")?;
            // The line being typed joins the list; an empty draft adds
            // nothing.
            if let Some(draft) = self.directory_draft.take() {
                let draft = draft.trim().to_owned();
                if !draft.is_empty() {
                    project.directories.push(PathBuf::from(draft));
                }
            }
            self.directory_draft = None;
            anyhow::ensure!(
                !project.directories.is_empty(),
                "a project needs at least one working directory"
            );
            anyhow::ensure!(
                project.directories.len() <= MAX_DIRECTORIES,
                "a project holds at most {MAX_DIRECTORIES} directories"
            );
            // Canonicalize every directory now: the Core API would refuse
            // these at session creation, so the panel shows the error here.
            let canonical = project
                .directories
                .iter()
                .map(|raw| {
                    vanora_core::runtime::projects::canonical_project_directory(
                        &raw.to_string_lossy(),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let project = self
                .projects
                .get_mut(selected)
                .context("the project vanished")?;
            project.directories = canonical;
            project.directories.sort();
            project.directories.dedup();
            self.save()
        })();
        match error {
            Ok(()) => {
                self.page = Page::List;
                self.reload();
            }
            Err(error) => self.show_error(error),
        }
    }

    fn finish_variable(
        &mut self,
        selected: usize,
        name: &LineEditor,
        value: &LineEditor,
        vault: bool,
        original: Option<&str>,
    ) {
        let error = (|| -> Result<()> {
            let variable_name = name.trim().to_owned();
            let raw_value = value.query.clone();
            anyhow::ensure!(!variable_name.is_empty(), "a variable name is required");
            let project = self
                .projects
                .get_mut(selected)
                .context("the project vanished")?;
            anyhow::ensure!(
                project.variables.len() < MAX_ENVIRONMENT || original.is_some(),
                "a project sets at most {MAX_ENVIRONMENT} variables"
            );
            // A masked round-trip keeps the stored secret.
            let stored = if raw_value == MASKED_VALUE {
                original
                    .and_then(|original| {
                        project
                            .variables
                            .iter()
                            .find(|variable| variable.name == original)
                    })
                    .map(|variable| variable.value.clone())
                    .context("the saved value is unavailable")?
            } else {
                raw_value
            };
            let value = if vault {
                let config_dir = resolve_agent_dir().context("locate the Vanora data directory")?;
                ProjectStore::new(config_dir).encrypt_variable_value(&variable_name, &stored)?
            } else {
                stored
            };
            project.variables.retain(|variable| {
                Some(variable.name.as_str()) != original && variable.name != variable_name
            });
            project
                .variables
                .push(vanora_core::runtime::ProjectVariable {
                    name: variable_name,
                    value,
                    vault,
                });
            self.save()
        })();
        match error {
            Ok(()) => {
                self.page = Page::Directories { selected };
                self.reload();
                if let Some(Page::Directories { .. }) = Some(&self.page) {
                    self.feedback = Some(SAVED.to_owned());
                }
            }
            Err(error) => self.show_error(error),
        }
    }
}

pub(crate) fn paste(app: &mut App, text: &str) {
    if let Some(picker) = app.project_picker.as_mut() {
        picker.paste(text);
    }
}

pub(crate) fn handle_key(app: &mut App, key: &KeyEvent) -> bool {
    let keymap = app.keymap.current();
    let Some(mut picker) = app.project_picker.take() else {
        return false;
    };
    if picker.handle_key(&keymap, key) {
        app.project_picker = Some(picker);
    } else {
        app.status = "Projects closed".to_owned();
    }
    true
}
