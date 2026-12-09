//! The local /mcp picker edits the configuration used by the next session.

use crate::runtime::McpConfigFile;
use anyhow::ensure;
use serde_json::Map;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

const VISIBLE_SERVERS: usize = 7;
pub(super) const SAVED: &str = "MCP configuration saved · /new to load changes";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Scope {
    User,
    Project,
}

impl Scope {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::Project => "Project",
        }
    }
}

pub(crate) struct McpPicker {
    pub(super) scope: Scope,
    pub(super) workspace: Option<PathBuf>,
    pub(super) file: Option<McpConfigFile>,
    pub(super) servers: Option<Map<String, Value>>,
    pub(super) selected: usize,
    pub(super) page: Page,
    pub(super) feedback: Option<String>,
}

pub(super) enum Page {
    List,
    Edit(Box<ServerForm>),
    Remove,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Transport {
    Http,
    Stdio,
    Override,
}

impl Transport {
    pub(super) fn from_entry(value: &Value, scope: Scope) -> Self {
        let kind = value.get("type").and_then(Value::as_str);
        if value.get("url").and_then(Value::as_str).is_some()
            || matches!(kind, Some("http" | "streamable-http"))
        {
            Self::Http
        } else if scope == Scope::Project
            && ["type", "command", "url"]
                .iter()
                .all(|key| value.get(key).is_none())
        {
            Self::Override
        } else {
            Self::Stdio
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::Stdio => "stdio",
            Self::Override => "Override",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Field {
    Transport,
    Text(TextField),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TextField {
    Name,
    Url,
    Command,
    Args,
    Options,
}

impl TextField {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Url => "URL",
            Self::Command => "Command",
            Self::Args => "Args (JSON)",
            Self::Options => "More (JSON)",
        }
    }
}

pub(super) struct ServerForm {
    id: u64,
    pub(super) existing_name: Option<String>,
    pub(super) transport: Transport,
    pub(super) focus: usize,
    pub(super) fields: [LineEditor; 5],
    kill_ring: KillRing,
}

const TRANSPORT_KEYS: &[&str] = &["type", "url", "command", "args"];

impl ServerForm {
    fn new(entry: Option<(&str, &Value)>, scope: Scope) -> Self {
        static NEXT_FORM: AtomicU64 = AtomicU64::new(0);
        let mut form = Self {
            id: NEXT_FORM.fetch_add(1, Ordering::Relaxed),
            existing_name: None,
            transport: Transport::Http,
            focus: 0,
            fields: Default::default(),
            kill_ring: KillRing::default(),
        };
        if let Some((name, value)) = entry {
            form.existing_name = Some(name.to_owned());
            form.transport = Transport::from_entry(value, scope);
            for (field, key) in [(TextField::Url, "url"), (TextField::Command, "command")] {
                if let Some(text) = value.get(key).and_then(Value::as_str) {
                    form.fields[field as usize] = LineEditor::at_end(text);
                }
            }
            if let Some(args) = value.get("args") {
                form.fields[TextField::Args as usize] = LineEditor::at_end(args.to_string());
            }
            if let Some(options) = value.as_object() {
                let mut options = options.clone();
                options.retain(|key, _| !TRANSPORT_KEYS.contains(&key.as_str()));
                if !options.is_empty() {
                    form.fields[TextField::Options as usize] =
                        LineEditor::at_end(Value::Object(options).to_string());
                }
            }
        }
        form
    }

    pub(super) fn visible_fields(&self) -> Vec<Field> {
        let mut fields = Vec::new();
        if self.existing_name.is_none() {
            fields.push(Field::Text(TextField::Name));
        }
        fields.push(Field::Transport);
        match self.transport {
            Transport::Http => fields.push(Field::Text(TextField::Url)),
            Transport::Stdio => {
                fields.extend([
                    Field::Text(TextField::Command),
                    Field::Text(TextField::Args),
                ]);
            }
            Transport::Override => {}
        }
        fields.push(Field::Text(TextField::Options));
        fields
    }

    fn focused(&self) -> Field {
        self.visible_fields()[self.focus]
    }

    fn name(&self) -> &str {
        self.existing_name
            .as_deref()
            .unwrap_or_else(|| self.fields[TextField::Name as usize].trim())
    }

    fn value(&self, original: Option<&Value>) -> Result<Value> {
        let raw_options = self.fields[TextField::Options as usize].trim();
        let mut options: Map<String, Value> = if raw_options.is_empty() {
            Map::new()
        } else {
            serde_json::from_str(raw_options).context("More must be a JSON object")?
        };
        ensure!(
            !TRANSPORT_KEYS.iter().any(|key| options.contains_key(*key)),
            "Use the transport fields for type, URL, command and args"
        );
        match self.transport {
            Transport::Http => {
                let url = &self.fields[TextField::Url as usize].query;
                ensure!(!url.trim().is_empty(), "Enter an HTTP or HTTPS URL");
                set_transport_type(
                    &mut options,
                    original,
                    "url",
                    "http",
                    &["http", "streamable-http"],
                );
                options.insert("url".to_owned(), json!(url));
            }
            Transport::Stdio => {
                let command = &self.fields[TextField::Command as usize].query;
                ensure!(!command.trim().is_empty(), "Enter a command");
                let args = self.fields[TextField::Args as usize].trim();
                if !args.is_empty() {
                    let args: Vec<String> = serde_json::from_str(args)
                        .context("Args must be a JSON array of strings")?;
                    options.insert("args".to_owned(), json!(args));
                }
                set_transport_type(&mut options, original, "command", "stdio", &["stdio"]);
                options.insert("command".to_owned(), json!(command));
            }
            Transport::Override => {}
        }
        // Match the source order so saving an untouched form can be a no-op.
        let mut ordered = Map::new();
        if let Some(original) = original.and_then(Value::as_object) {
            for key in original.keys() {
                if let Some(value) = options.shift_remove(key) {
                    ordered.insert(key.clone(), value);
                }
            }
        }
        ordered.extend(options);
        Ok(Value::Object(ordered))
    }
}

fn set_transport_type(
    options: &mut Map<String, Value>,
    original: Option<&Value>,
    endpoint: &str,
    default: &str,
    aliases: &[&str],
) {
    if let Some(original) = original.filter(|value| value.get(endpoint).is_some()) {
        match original.get("type") {
            None => return,
            Some(value)
                if value.is_null()
                    || value.as_str().is_some_and(|kind| aliases.contains(&kind)) =>
            {
                options.insert("type".to_owned(), value.clone());
                return;
            }
            _ => {}
        }
    }
    options.insert("type".to_owned(), json!(default));
}

pub(super) fn open(tab: &mut Tab, prompt: &str, argument: &str) -> bool {
    let scope = match argument.trim() {
        "" | "user" => Scope::User,
        "project" => Scope::Project,
        _ => return false,
    };
    let workspace = tab
        .local_resources
        .as_ref()
        .map(|resources| resources.directory.clone());
    clear_submitted_command(&mut tab.app, prompt);
    tab.app.mcp_picker = Some(McpPicker::new(workspace, scope));
    tab.app.cancel_prompt_autocomplete();
    tab.app.scroll_from_bottom = 0;
    tab.app.status = "MCP configuration".to_owned();
    true
}

impl McpPicker {
    pub(super) fn diagnostic(&self) -> Option<&str> {
        self.feedback.as_deref().filter(|message| *message != SAVED)
    }
    fn new(workspace: Option<PathBuf>, scope: Scope) -> Self {
        let mut picker = Self {
            scope,
            workspace,
            file: None,
            servers: None,
            selected: 0,
            page: Page::List,
            feedback: None,
        };
        picker.load(scope);
        picker
    }

    fn load(&mut self, scope: Scope) {
        self.scope = scope;
        self.selected = 0;
        self.feedback = None;
        self.servers = None;
        self.file = None;
        let result = match scope {
            Scope::User => McpConfigFile::for_user(),
            Scope::Project => self
                .workspace
                .as_deref()
                .map(McpConfigFile::for_project)
                .context("No local workspace is available for this tab"),
        };
        match result {
            Ok(file) => {
                let servers = file.read_servers();
                self.file = Some(file);
                match servers {
                    Ok(servers) => self.servers = Some(servers),
                    Err(error) => self.show_error(error),
                }
            }
            Err(error) => self.show_error(error),
        }
    }

    pub(super) fn selected_entry(&self) -> Option<(&str, &Value)> {
        self.servers
            .as_ref()?
            .iter()
            .nth(self.selected)
            .map(|(name, value)| (name.as_str(), value))
    }

    pub(super) fn list_len(&self) -> usize {
        self.servers.as_ref().map_or(0, Map::len)
    }

    pub(super) fn visible_range(&self) -> std::ops::Range<usize> {
        let start = self.selected.saturating_sub(VISIBLE_SERVERS - 1);
        start..(start + VISIBLE_SERVERS).min(self.list_len())
    }

    fn show_error(&mut self, error: anyhow::Error) {
        self.feedback = Some(sanitize_terminal_text(&format!("{error:#}")));
    }

    fn update(
        &mut self,
        name: &str,
        original: Option<&Value>,
        replacement: Option<Value>,
    ) -> Result<()> {
        let file = self
            .file
            .as_ref()
            .context("MCP configuration is unavailable")?;
        let servers = file.update_server(name, original, replacement)?;
        self.selected = servers
            .keys()
            .position(|key| key == name)
            .unwrap_or_else(|| self.selected.min(servers.len().saturating_sub(1)));
        self.servers = Some(servers);
        self.page = Page::List;
        self.feedback = Some(SAVED.to_owned());
        Ok(())
    }

    fn save_form(&mut self) -> Result<()> {
        let Page::Edit(form) = &self.page else {
            return Ok(());
        };
        let name = form.name().to_owned();
        if form.existing_name.is_none() {
            ensure!(
                self.servers
                    .as_ref()
                    .is_none_or(|servers| !servers.contains_key(&name)),
                "An MCP server with this name already exists in this scope"
            );
        }
        let original = form
            .existing_name
            .as_ref()
            .and_then(|_| self.selected_entry().map(|(_, value)| value.clone()));
        self.update(
            &name,
            original.as_ref(),
            Some(form.value(original.as_ref())?),
        )
    }

    fn enable_or_disable(&mut self) -> Result<()> {
        let Some((name, original)) = self.selected_entry() else {
            return Ok(());
        };
        let name = name.to_owned();
        let original = original.clone();
        let mut value = original.clone();
        let enabled = enabled_setting(&value, self.scope) != Some(true);
        value
            .as_object_mut()
            .context("MCP server configuration must be an object")?
            .insert("enabled".to_owned(), json!(enabled));
        self.update(&name, Some(&original), Some(value))
    }

    fn remove(&mut self) -> Result<()> {
        let Some((name, original)) = self.selected_entry() else {
            return Ok(());
        };
        let (name, original) = (name.to_owned(), original.clone());
        self.update(&name, Some(&original), None)
    }

    fn handle_key(&mut self, keymap: &keymap::Keymap, key: &KeyEvent) -> Result<bool> {
        if keymap.matches(key, keymap::SELECT_CANCEL)
            || (key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL)
        {
            if matches!(self.page, Page::List) {
                return Ok(false);
            }
            self.page = Page::List;
            self.feedback = None;
            return Ok(true);
        }
        let confirm = keymap.matches(key, keymap::SELECT_CONFIRM);
        let up = keymap.matches(key, keymap::SELECT_UP);
        let down = keymap.matches(key, keymap::SELECT_DOWN);
        let tab = keymap.matches(key, keymap::INPUT_TAB);
        match &mut self.page {
            Page::List => {
                if tab && self.workspace.is_some() {
                    self.load(match self.scope {
                        Scope::User => Scope::Project,
                        Scope::Project => Scope::User,
                    });
                } else if up {
                    self.selected = self.selected.saturating_sub(1);
                } else if down {
                    self.selected = (self.selected + 1).min(self.list_len().saturating_sub(1));
                } else if confirm && let Some(entry) = self.selected_entry() {
                    self.page = Page::Edit(Box::new(ServerForm::new(Some(entry), self.scope)));
                    self.feedback = None;
                } else if key.modifiers.is_empty() {
                    match key.code {
                        KeyCode::Char('a') if self.servers.is_some() => {
                            self.page = Page::Edit(Box::new(ServerForm::new(None, self.scope)));
                            self.feedback = None;
                        }
                        KeyCode::Char(' ') => self.enable_or_disable()?,
                        KeyCode::Delete if self.selected_entry().is_some() => {
                            self.page = Page::Remove;
                            self.feedback = None;
                        }
                        _ => {}
                    }
                }
            }
            Page::Remove if confirm => self.remove()?,
            Page::Remove => {}
            Page::Edit(_)
                if key.code == KeyCode::Char('s') && key.modifiers == KeyModifiers::CONTROL =>
            {
                self.save_form()?;
            }
            Page::Edit(form) => {
                let field_count = form.visible_fields().len();
                if up || key.code == KeyCode::BackTab {
                    form.focus = (form.focus + field_count - 1) % field_count;
                } else if down || tab || confirm {
                    form.focus = (form.focus + 1) % field_count;
                } else {
                    match form.focused() {
                        Field::Transport => {
                            let choices = if self.scope == Scope::Project {
                                &[Transport::Http, Transport::Stdio, Transport::Override][..]
                            } else {
                                &[Transport::Http, Transport::Stdio][..]
                            };
                            let index = choices
                                .iter()
                                .position(|choice| *choice == form.transport)
                                .unwrap_or(0);
                            let next = match key.code {
                                KeyCode::Left => index + choices.len() - 1,
                                KeyCode::Right | KeyCode::Char(' ') => index + 1,
                                _ => index,
                            };
                            form.transport = choices[next % choices.len()];
                        }
                        Field::Text(field) => {
                            edit_query_line(
                                &mut form.fields[field as usize],
                                &mut form.kill_ring,
                                keymap,
                                key,
                            );
                        }
                    }
                }
            }
        }
        Ok(true)
    }
}

pub(super) fn enabled_setting(value: &Value, scope: Scope) -> Option<bool> {
    value
        .get("enabled")
        .and_then(Value::as_bool)
        .or_else(|| (Transport::from_entry(value, scope) != Transport::Override).then_some(true))
}

pub(super) fn handle_key(app: &mut App, key: &KeyEvent) -> bool {
    let Some(mut picker) = app.mcp_picker.take() else {
        return false;
    };
    match picker.handle_key(&app.keymap.current(), key) {
        Ok(false) => {
            app.status = match picker.feedback.as_deref() {
                Some(SAVED) => SAVED,
                _ => "MCP configuration closed",
            }
            .to_owned();
            return true;
        }
        Ok(true) => {}
        Err(error) => picker.show_error(error),
    }
    app.mcp_picker = Some(picker);
    true
}

pub(super) fn clipboard_field(app: &App) -> Option<(u64, TextField, &str)> {
    let Page::Edit(form) = &app.mcp_picker.as_ref()?.page else {
        return None;
    };
    let Field::Text(field) = form.focused() else {
        return None;
    };
    Some((form.id, field, &form.fields[field as usize]))
}

pub(super) fn paste(app: &mut App, text: &str) {
    if let Some(picker) = app.mcp_picker.as_mut()
        && let Page::Edit(form) = &mut picker.page
        && let Field::Text(field) = form.focused()
    {
        form.fields[field as usize].insert(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_targets_the_focused_form_and_field() {
        let workspace = tempfile::tempdir().unwrap();
        let mut app = App::new("test", None, "test", String::new(), None);
        app.mcp_picker = Some(McpPicker::new(
            Some(workspace.path().to_path_buf()),
            Scope::Project,
        ));
        app.set_prompt("background draft".to_owned());
        let press = |app: &mut App, code| {
            input::handle_key(app, KeyEvent::new(code, KeyModifiers::NONE), 80);
        };
        assert_eq!(clipboard_paste_target(&app), None);
        press(&mut app, KeyCode::Char('a'));
        let name = clipboard_paste_target(&app).unwrap();
        let paste = |app: &mut App, target, text: &str| {
            apply_clipboard_paste(app, target, ClipboardPayload::Text(text.to_owned()));
        };
        paste(&mut app, name.clone(), "docs");
        assert_eq!(focused_clipboard_text(&app), Some(("Name", "docs".into())));

        press(&mut app, KeyCode::Tab);
        assert_eq!(clipboard_paste_target(&app), None);
        press(&mut app, KeyCode::Tab);
        let url = clipboard_paste_target(&app).unwrap();
        paste(&mut app, name.clone(), "stale name");
        assert_eq!(focused_clipboard_text(&app), Some(("URL", "".into())));
        paste(&mut app, url, "https://example.test/mcp");
        assert_eq!(
            focused_clipboard_text(&app),
            Some(("URL", "https://example.test/mcp".into()))
        );

        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('a'));
        paste(&mut app, name, "stale form");
        assert_eq!(focused_clipboard_text(&app), Some(("Name", "".into())));
        assert_eq!(app.prompt, "background draft");
    }

    #[test]
    fn rendered_error_remains_complete_and_copy_feedback_keeps_it_visible() {
        use ratatui::{Terminal, backend::TestBackend};

        widgets::init_test_theme();
        let workspace = tempfile::tempdir().unwrap();
        let mut app = App::new("test", None, "test", String::new(), None);
        app.status = "MCP configuration".to_owned();
        let mut picker = McpPicker::new(Some(workspace.path().to_path_buf()), Scope::Project);
        let error = "validation failed\n".to_owned() + &"extended details ".repeat(40);
        picker.show_error(anyhow::anyhow!("{error}"));
        app.mcp_picker = Some(picker);
        let mut terminal = Terminal::new(TestBackend::new(28, 14)).unwrap();
        let mut feedback = None;
        terminal
            .draw(|frame| {
                feedback = crate::tui::feedback::draw(frame, &app, 0, &DrawnRows::default())
            })
            .unwrap();
        let feedback = feedback.unwrap();
        assert_eq!(feedback.text, error);
        assert!(usize::from(feedback.area.width) <= 28);
        app.handle_worker_event(UiEvent::ClipboardCopyFinished {
            text: feedback.text,
            truncated: false,
            attempt: ClipboardCopyAttempt::SystemWritten,
            source: ClipboardCopySource::Feedback,
        });
        assert_eq!(app.status, "MCP configuration");
        assert_eq!(
            app.mcp_picker.as_ref().unwrap().diagnostic(),
            Some(error.as_str())
        );
        assert!(app.flash.is_some());
    }

    #[test]
    fn adding_and_toggling_a_project_override_uses_the_picker_and_file() {
        widgets::init_test_theme();
        let workspace = tempfile::tempdir().unwrap();
        let mut app = App::new("test", None, "test", String::new(), None);
        app.mcp_picker = Some(McpPicker::new(
            Some(workspace.path().to_path_buf()),
            Scope::Project,
        ));
        app.set_prompt("preserved draft".to_owned());
        let press = |app: &mut App, code, modifiers| {
            assert!(matches!(
                input::handle_key(app, KeyEvent::new(code, modifiers), 80),
                Action::None
            ));
        };
        let key = |app: &mut App, code| press(app, code, KeyModifiers::NONE);
        let save = |app: &mut App| press(app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        let file = McpConfigFile::for_project(workspace.path());

        key(&mut app, KeyCode::Char('a'));
        assert!(!route_bracketed_paste(&mut app, "docs"));
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Tab);
        assert!(!route_bracketed_paste(
            &mut app,
            "{\"exposure\":\n\"deferred\"}"
        ));
        save(&mut app);
        assert_eq!(
            file.read_servers().unwrap()["docs"],
            json!({"exposure": "deferred"})
        );

        let rows = widgets::overlays::transcript_overlay(&app, 80);
        assert!(
            rows.iter()
                .any(|row| row.to_string().contains("Override · Inherited"))
        );
        key(&mut app, KeyCode::Char(' '));
        assert_eq!(file.read_servers().unwrap()["docs"]["enabled"], true);
        key(&mut app, KeyCode::Char(' '));
        assert_eq!(file.read_servers().unwrap()["docs"]["enabled"], false);
        let rows = widgets::overlays::transcript_overlay(&app, 80);
        assert!(
            rows.iter()
                .any(|row| row.to_string().contains("Override · Disabled"))
        );

        key(&mut app, KeyCode::Delete);
        key(&mut app, KeyCode::Esc);
        assert!(file.read_servers().unwrap().contains_key("docs"));
        key(&mut app, KeyCode::Delete);
        key(&mut app, KeyCode::Enter);
        assert!(file.read_servers().unwrap().is_empty());
        assert_eq!(app.prompt, "preserved draft");
    }

    #[test]
    fn editing_an_existing_server_preserves_native_fields_and_transport_alias() {
        let original = json!({
            "type": "streamable-http",
            "url": "https://example.com/mcp",
            "headers": {"Authorization": "Bearer ${DOCS_TOKEN}"},
            "toolExposure": {"docs-*": "deferred", "*": "hidden"},
            "custom": {"extra": true}
        });
        let mut form = ServerForm::new(Some(("docs", &original)), Scope::User);
        assert_eq!(
            form.value(Some(&original)).unwrap().to_string(),
            original.to_string()
        );
        form.fields[TextField::Url as usize] = LineEditor::at_end("https://example.org/mcp");
        let edited = form.value(Some(&original)).unwrap();
        assert_eq!(edited["type"], "streamable-http");
        assert_eq!(edited["headers"], original["headers"]);
        assert_eq!(edited["toolExposure"], original["toolExposure"]);
        assert_eq!(edited["custom"], original["custom"]);
    }
}
