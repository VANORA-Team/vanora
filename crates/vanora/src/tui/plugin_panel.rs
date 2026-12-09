//! In-TUI management of local plugin packages and a connected Core catalog.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::runtime::plugins::{PluginLoadConfig, PluginManager};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use serde::Deserialize;

use super::*;

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
enum Target {
    Local(Box<LocalTarget>),
    Remote(RemoteServerClient),
}

#[derive(Clone)]
struct LocalTarget {
    workspace: PathBuf,
    config_dir: PathBuf,
    workspace_trusted: bool,
    plugin_paths: Option<Vec<PathBuf>>,
    manager: Option<Arc<PluginManager>>,
}

#[derive(Deserialize)]
struct PluginList {
    plugins: Vec<PluginRow>,
    #[serde(default)]
    errors: Vec<String>,
}

#[derive(Clone, Deserialize)]
struct PluginRow {
    id: String,
    version: String,
    enabled: bool,
    source: Option<String>,
    trusted: Option<bool>,
    state: Option<String>,
}

pub(crate) struct Snapshot {
    list: PluginList,
    commands: Option<Vec<PromptAutocompleteItem>>,
}

enum Operation {
    List,
    Reload,
    SetEnabled(PluginRow),
    Add(String),
    Remove(PluginRow),
}

enum PanelInput {
    Browse,
    Add(String),
    Remove(PluginRow),
}

pub(crate) struct Panel {
    target: Target,
    rows: Vec<PluginRow>,
    selected: usize,
    request: Option<u64>,
    status: String,
    input: PanelInput,
}

pub(crate) fn open(
    ctx: &mut slash_commands::CommandContext<'_>,
    prompt: &str,
    argument: &str,
) -> bool {
    let tab = &mut ctx.tabs[ctx.active_tab];
    clear_submitted_command(&mut tab.app, prompt);
    if !argument.trim().is_empty() {
        tab.app.status = "Use /plugins without arguments".to_owned();
        return true;
    }
    let target = match ctx.mode {
        SessionMode::Local(local) => {
            let Some(resources) = &tab.local_resources else {
                tab.app.status = "Plugin workspace is unavailable".to_owned();
                return true;
            };
            let config_dir = resources
                .agent_user_dir
                .parent()
                .unwrap_or(&resources.agent_user_dir);
            Target::Local(Box::new(LocalTarget {
                workspace: resources.directory.clone(),
                config_dir: config_dir.to_path_buf(),
                workspace_trusted: resources.workspace_trusted,
                plugin_paths: local.cli_plugins.clone(),
                manager: tab
                    .queue_control
                    .as_ref()
                    .and_then(|queue| queue.plugin_manager()),
            }))
        }
        SessionMode::Remote(remote) if matches!(remote.access, RemoteAccess::Owner) => {
            Target::Remote(remote.client.clone())
        }
        SessionMode::Remote(_) => {
            tab.app.status = "Managing Core plugins requires owner access".to_owned();
            return true;
        }
    };
    let mut panel = Panel {
        target,
        rows: Vec::new(),
        selected: 0,
        request: None,
        status: String::new(),
        input: PanelInput::Browse,
    };
    panel.request(Operation::List, tab.id, ctx.event_tx);
    tab.app.plugin_panel = Some(panel);
    true
}

impl Panel {
    pub(crate) fn diagnostic(&self) -> Option<&str> {
        (!self.status.is_empty()).then_some(&self.status)
    }
    pub(crate) fn package_input(&self) -> Option<&str> {
        match &self.input {
            PanelInput::Add(input) if self.request.is_none() => Some(input),
            _ => None,
        }
    }

    pub(crate) fn paste_package(&mut self, text: &str) {
        if self.request.is_none()
            && let PanelInput::Add(input) = &mut self.input
        {
            input.push_str(&sanitize_single_line(text));
        }
    }

    fn request(
        &mut self,
        operation: Operation,
        tab_id: usize,
        events: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        self.request = Some(request);
        self.status = "Updating plugins…".to_owned();
        let target = self.target.clone();
        let events = events.clone();
        tokio::spawn(async move {
            let result = target
                .run(operation)
                .await
                .map_err(|error| format!("{error:#}"));
            let _ = events.send((tab_id, UiEvent::PluginPanelLoaded(request, result)));
        });
    }
}

impl Target {
    async fn run(self, operation: Operation) -> Result<Snapshot> {
        match self {
            Self::Local(local) => local.run(operation).await,
            Self::Remote(client) => {
                let value = match operation {
                    Operation::List => client.server_plugins().await?,
                    Operation::Reload => client.reload_server_plugins().await?,
                    Operation::SetEnabled(row) => {
                        client
                            .set_server_plugin_enabled(&row.id, !row.enabled)
                            .await?;
                        client.server_plugins().await?
                    }
                    Operation::Add(_) | Operation::Remove(_) => {
                        bail!("Packages are managed on the Core host")
                    }
                };
                Ok(Snapshot {
                    list: serde_json::from_value(value)?,
                    commands: None,
                })
            }
        }
    }
}

impl LocalTarget {
    async fn run(&self, operation: Operation) -> Result<Snapshot> {
        let reloading = !matches!(operation, Operation::List);
        match operation {
            Operation::List | Operation::Reload => {}
            Operation::Add(source) => {
                self.cli("add", true, Some(&source)).await?;
            }
            Operation::Remove(row) => {
                self.cli(
                    "remove",
                    row.source.as_deref() == Some("project"),
                    Some(&row.id),
                )
                .await?;
            }
            Operation::SetEnabled(row) => {
                let command = if row.enabled { "disable" } else { "enable" };
                self.cli(
                    command,
                    row.source.as_deref() == Some("project"),
                    Some(&row.id),
                )
                .await?;
            }
        }
        let mut list: PluginList = serde_json::from_value(self.cli("list", false, None).await?)?;
        let mut commands = None;
        if reloading
            && let (Some(manager), Some(plugin_paths)) = (&self.manager, &self.plugin_paths)
        {
            let settings = if self.workspace_trusted {
                VanoraSettings::read_for_workspace(&self.workspace, &self.config_dir)
            } else {
                VanoraSettings::read_for_user(&self.config_dir)
            };
            let errors = manager
                .reload_from_config(&PluginLoadConfig {
                    workspace: &self.workspace,
                    user_config_dir: &self.config_dir,
                    settings: &settings,
                    cli_plugins: plugin_paths,
                    workspace_trusted: self.workspace_trusted,
                    trust_project: false,
                })
                .await;
            list.errors
                .extend(errors.into_iter().map(|error| error.to_string()));
            commands = Some(plugin_prompt_autocomplete_items(manager.commands()));
        }
        Ok(Snapshot { list, commands })
    }

    async fn cli(&self, action: &str, project: bool, argument: Option<&str>) -> Result<Value> {
        let mut command = tokio::process::Command::new(env::current_exe()?);
        command
            .args(["plugin", "--agent-dir"])
            .arg(&self.config_dir);
        command
            .arg(action)
            .arg("--workspace")
            .arg(&self.workspace)
            .arg("--json");
        if project {
            command.arg("--project");
        }
        if let Some(argument) = argument {
            command.arg("--").arg(argument);
        }
        let output = command
            .current_dir(&self.workspace)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .context("run Vanora plugin manager")?;
        if !output.status.success() {
            bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
        }
        serde_json::from_slice(&output.stdout).context("read plugin manager response")
    }
}

pub(crate) fn deliver(tab: &mut Tab, request: u64, result: std::result::Result<Snapshot, String>) {
    let Some(panel) = &mut tab.app.plugin_panel else {
        return;
    };
    if panel.request != Some(request) {
        return;
    }
    panel.request = None;
    match result {
        Ok(snapshot) => {
            let selected_id = panel.rows.get(panel.selected).map(|row| row.id.as_str());
            panel.selected = snapshot
                .list
                .plugins
                .iter()
                .position(|row| Some(row.id.as_str()) == selected_id)
                .unwrap_or_else(|| {
                    panel
                        .selected
                        .min(snapshot.list.plugins.len().saturating_sub(1))
                });
            panel.rows = snapshot.list.plugins;
            panel.status = snapshot
                .list
                .errors
                .first()
                .map_or_else(String::new, |error| sanitize_terminal_text(error));
            if let Some(commands) = snapshot.commands
                && let Some(resources) = &mut tab.local_resources
            {
                resources.plugin_commands = commands;
                tab.app.prompt_resource_items =
                    resources.autocomplete_items(tab.app.enable_skill_commands);
            }
        }
        Err(error) => panel.status = sanitize_terminal_text(&error),
    }
}

pub(crate) fn dispatch(
    tab: &mut Tab,
    event: &Event,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> bool {
    let Some(panel) = &mut tab.app.plugin_panel else {
        return false;
    };
    let Event::Key(key) = event else {
        if let Event::Paste(text) = event {
            panel.paste_package(text);
        }
        return matches!(event, Event::Mouse(_) | Event::Paste(_));
    };
    if key.kind == KeyEventKind::Release || panel.request.is_some() {
        return true;
    }
    let mut operation = None;
    match &mut panel.input {
        PanelInput::Add(input) => match key.code {
            KeyCode::Esc => panel.input = PanelInput::Browse,
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Enter if !input.trim().is_empty() => {
                operation = Some(Operation::Add(input.trim().to_owned()));
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                input.push(ch)
            }
            _ => {}
        },
        PanelInput::Remove(row) => match key.code {
            KeyCode::Char('y') => operation = Some(Operation::Remove(row.clone())),
            KeyCode::Esc | KeyCode::Char('n') => panel.input = PanelInput::Browse,
            _ => {}
        },
        PanelInput::Browse => {
            let local = matches!(panel.target, Target::Local(_));
            let row = panel.rows.get(panel.selected);
            let manageable = row.is_some_and(|row| {
                !local || matches!(row.source.as_deref(), Some("project" | "global"))
            });
            match key.code {
                KeyCode::Esc => {
                    tab.app.plugin_panel = None;
                    return true;
                }
                KeyCode::Up => panel.selected = panel.selected.saturating_sub(1),
                KeyCode::Down => {
                    panel.selected = (panel.selected + 1).min(panel.rows.len().saturating_sub(1))
                }
                KeyCode::Char('r') => operation = Some(Operation::Reload),
                KeyCode::Char('a') if local => panel.input = PanelInput::Add(String::new()),
                KeyCode::Enter if manageable => operation = row.cloned().map(Operation::SetEnabled),
                KeyCode::Delete if local && manageable => {
                    if let Some(row) = row {
                        panel.input = PanelInput::Remove(row.clone());
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(operation) = operation {
        panel.input = PanelInput::Browse;
        panel.request(operation, tab.id, events);
    }
    true
}

pub(crate) fn draw(panel: &Panel, frame: &mut Frame<'_>) {
    let bounds = crate::tui::draw::frame_viewport(frame.area());
    let width = bounds.width.min(76);
    let height = bounds.height.min(18);
    let area = Rect::new(
        bounds.x + (bounds.width - width) / 2,
        bounds.y + (bounds.height - height) / 2,
        width,
        height,
    );
    let local = matches!(panel.target, Target::Local(_));
    let mut lines = Vec::new();
    let shown = usize::from(height.saturating_sub(5));
    let start = panel.selected.saturating_sub(shown.saturating_sub(1));
    for (index, row) in panel.rows.iter().enumerate().skip(start).take(shown) {
        let selected = index == panel.selected;
        let state =
            row.state
                .as_deref()
                .unwrap_or(if row.enabled { "enabled" } else { "disabled" });
        let scope = row.source.as_deref().unwrap_or("Core");
        let trust = if row.trusted == Some(false) {
            " · untrusted"
        } else {
            ""
        };
        lines.push(Line::styled(
            format!(
                "{} {} {} · {scope} · {state}{trust}",
                if selected { '›' } else { ' ' },
                sanitize_single_line(&row.id),
                sanitize_single_line(&row.version)
            ),
            theme::style(Some(if selected { "accent" } else { "text" }), None),
        ));
    }
    if panel.rows.is_empty() && panel.request.is_none() {
        lines.push(Line::from("No plugins"));
    }
    lines.push(Line::from(
        panel
            .diagnostic()
            .map_or_else(String::new, sanitize_single_line),
    ));
    let hint = match &panel.input {
        PanelInput::Add(path) => format!("Project package path or URL · {path}▏"),
        PanelInput::Remove(row) => format!(
            "Remove {}? y to confirm · Esc to cancel",
            sanitize_single_line(&row.id)
        ),
        PanelInput::Browse if local => {
            "↑↓ Select · Enter Enable/disable · a Add · Del Remove · r Reload · Esc Close"
                .to_owned()
        }
        PanelInput::Browse => {
            "↑↓ Select · Enter Enable/disable · r Reload Core · Esc Close".to_owned()
        }
    };
    lines.push(Line::styled(hint, theme::style(Some("muted"), None)));
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::bordered()
                .title(if local { " Plugins " } else { " Core plugins " })
                .border_style(theme::style(Some("accent"), None)),
        ),
        area,
    );
}
