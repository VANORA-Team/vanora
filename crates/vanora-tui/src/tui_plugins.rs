//! Bridges local frontend plugins to the active Vanora tab and the framework panel.

mod script;

use std::sync::atomic::{AtomicU64, Ordering};

use vanora_core::plugins::discover_tui_plugins;
use vanora_tui_sdk::{ComponentAddress, ListItem, Panel, PanelEvent, Widget};

use self::script::{
    Command, Control, Effect, Operation, PanelView, PluginBlockedKind, Request, Script,
};
use crate::{
    slash_commands::{CommandAccess, find_command, slash_input},
    *,
};

const MAX_PENDING: usize = 8;
const MAX_SESSIONS: usize = 200;
static NEXT_PANEL: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub(crate) struct Catalog {
    scripts: Vec<Script>,
    commands: HashMap<String, (usize, usize)>,
}

impl Catalog {
    pub(crate) fn load(
        workspace: &Path,
        user_config_dir: &Path,
        cli_plugins: &[PathBuf],
        workspace_trusted: bool,
        trust_project: bool,
    ) -> (Arc<Self>, Vec<String>) {
        let settings = if workspace_trusted {
            VanoraSettings::read_for_workspace(workspace, user_config_dir)
        } else {
            VanoraSettings::read_for_user(user_config_dir)
        };
        let (entries, errors) = discover_tui_plugins(&PluginLoadConfig {
            workspace,
            user_config_dir,
            settings: &settings,
            cli_plugins,
            workspace_trusted,
            trust_project,
        });
        let mut diagnostics: Vec<_> = errors.into_iter().map(|error| error.to_string()).collect();
        let mut catalog = Self::default();
        for entry in entries {
            let plugin = entry.plugin.to_string();
            let script = match Script::load(entry) {
                Ok(script) => script,
                Err(error) => {
                    diagnostics.push(format!("plugin {plugin}: {error:#}"));
                    continue;
                }
            };
            let index = catalog.scripts.len();
            for (command_index, command) in script.commands().iter().enumerate() {
                if find_command(&command.name).is_some()
                    || catalog.commands.contains_key(&command.name)
                {
                    diagnostics.push(format!(
                        "plugin {plugin}: duplicate command /{}",
                        command.name
                    ));
                    continue;
                }
                catalog
                    .commands
                    .insert(command.name.clone(), (index, command_index));
            }
            catalog.scripts.push(script);
        }
        (Arc::new(catalog), diagnostics)
    }

    fn command(&self, name: &str) -> Option<(&Script, &Command, usize)> {
        let &(index, command) = self.commands.get(name)?;
        let script = &self.scripts[index];
        Some((script, &script.commands()[command], index))
    }

    fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }
}

#[derive(Default)]
pub(crate) struct TabPlugins {
    catalog: Option<Arc<Catalog>>,
    context: Value,
    panel: Option<OpenPanel>,
}

pub(crate) fn bind(tab: &mut Tab, catalog: &Arc<Catalog>) {
    if catalog.is_empty()
        || tab
            .app
            .tui_plugins
            .catalog
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, catalog))
    {
        return;
    }
    let context = Origin::new(tab).context;
    tab.app.tui_plugins.catalog = Some(Arc::clone(catalog));
    tab.app.tui_plugins.context = context;
}

pub(crate) fn unload(app: &mut App) {
    app.tui_plugins = TabPlugins::default();
    app.cancel_prompt_autocomplete();
}

fn command<'a>(app: &'a App, name: &str) -> Option<(&'a Script, &'a Command, usize)> {
    if app
        .prompt_resource_items
        .iter()
        .any(|item| item.value == name)
    {
        return None;
    }
    app.tui_plugins.catalog.as_ref()?.command(name)
}

pub(crate) fn has_completion(app: &App, name: &str) -> bool {
    command(app, name).is_some_and(|(_, command, _)| command.has_completion)
}

pub(crate) fn available_commands(app: &App) -> impl Iterator<Item = &Command> {
    app.tui_plugins
        .catalog
        .iter()
        .flat_map(|catalog| catalog.commands.keys())
        .filter_map(move |name| command(app, name).map(|(_, command, _)| command))
        .filter(move |_| CommandAccess::from(app).allows_prompt_resources())
}

pub(crate) fn description(command: &Command) -> String {
    let description = sanitize_single_line(&command.description);
    if let Some(hint) = &command.argument_hint {
        format!("{} · {description}", sanitize_single_line(hint))
    } else {
        description
    }
}

pub(crate) fn complete(
    app: &mut App,
    name: &str,
    preceding: &str,
    prefix: &str,
) -> Vec<PromptAutocompleteItem> {
    let Some((script, command, _)) = command(app, name) else {
        return Vec::new();
    };
    if !command.has_completion {
        return Vec::new();
    }
    match script.complete(name, preceding, prefix, &app.tui_plugins.context) {
        Ok(items) => rank_prompt_autocomplete_items(
            prefix,
            items.into_iter().map(|item| PromptAutocompleteItem {
                label: item
                    .label
                    .map_or_else(|| item.value.clone(), |label| sanitize_single_line(&label)),
                description: item
                    .description
                    .map_or_else(String::new, |text| sanitize_single_line(&text)),
                value: item.value,
                is_directory: false,
            }),
        ),
        Err(error) => {
            app.status = failure(name, &error);
            Vec::new()
        }
    }
}

fn failure(name: &str, error: &anyhow::Error) -> String {
    format!(
        "/{name} plugin: {}",
        sanitize_single_line(&format!("{error:#}"))
    )
}

pub(crate) fn execute(
    tab: &mut Tab,
    mode: &SessionMode,
    prompt: &str,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> bool {
    let Some((name, end)) = slash_input(prompt) else {
        return false;
    };
    let Some((script, metadata, script_index)) = command(&tab.app, name) else {
        return false;
    };
    let arguments = prompt[end..].trim();
    if !CommandAccess::from(&tab.app).allows_prompt_resources() {
        tab.app.status = format!("/{name} is available in an idle, writable session");
    } else if metadata.argument_hint.is_none() && !arguments.is_empty() {
        tab.app.status = format!("Use /{name} without arguments");
    } else {
        let origin = Origin::new(tab);
        let result = script.execute(name, arguments, &origin.context);
        match result.and_then(|effect| {
            let status = effect.status.as_deref().map(sanitize_single_line);
            if effect.close {
                return Ok((None, status));
            }
            let Effect {
                panel,
                state,
                requests,
                ..
            } = effect;
            let panel = match panel {
                Some(view) => {
                    let client = match mode {
                        SessionMode::Local(_) => SessionSource::Local(tab.session_store.clone()),
                        SessionMode::Remote(remote) => SessionSource::Remote(remote.client.clone()),
                    };
                    let mut panel = OpenPanel::new(
                        name,
                        script_index,
                        origin,
                        client,
                        event_tx.clone(),
                        view,
                        state,
                    );
                    panel.start_requests(requests)?;
                    Some(panel)
                }
                None if requests.is_empty() => None,
                None => bail!("open a panel before requesting a client operation"),
            };
            Ok((panel, status))
        }) {
            Ok((panel, status)) => {
                tab.app.tui_plugins.panel = panel;
                if let Some(status) = status {
                    tab.app.status = status;
                }
            }
            Err(error) => tab.app.status = failure(name, &error),
        }
    }
    clear_submitted_command(&mut tab.app, prompt);
    tab.app.cancel_prompt_autocomplete();
    true
}

pub(crate) fn is_open(app: &App) -> bool {
    app.tui_plugins.panel.is_some()
}

/// Terminal program status when an open TUI plugin panel explicitly declares `blockedKind`.
pub(crate) fn blocked_status(app: &App) -> Option<ProgramStatus> {
    let panel = app.tui_plugins.panel.as_ref()?;
    let kind = panel.blocked_kind?;
    Some(ProgramStatus::blocked(kind, Some(&panel.title)))
}

pub(crate) fn draw(app: &App, frame: &mut Frame<'_>) {
    if let Some(panel) = app.tui_plugins.panel.as_ref() {
        let viewport = crate::draw::frame_viewport(frame.area());
        panel.panel.borrow_mut().draw(frame, viewport);
    }
}

pub(crate) fn dispatch(app: &mut App, event: &Event) -> bool {
    dispatch_with_tab_row(app, event, 0)
}

pub(crate) fn dispatch_with_tab_row(app: &mut App, event: &Event, tab_strip_row: u16) -> bool {
    let Some(mut panel) = app.tui_plugins.panel.take() else {
        return false;
    };
    match event {
        Event::Key(key)
            if (key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL)
                || [keymap::TAB_NEXT, keymap::TAB_PREVIOUS, keymap::TAB_CLOSE]
                    .iter()
                    .any(|action| app.keymap.current().matches(key, action)) =>
        {
            app.tui_plugins.panel = Some(panel);
            return false;
        }
        Event::Mouse(mouse)
            if mouse.row == tab_strip_row
                && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) =>
        {
            app.tui_plugins.panel = Some(panel);
            return false;
        }
        Event::Key(_) | Event::Mouse(_) | Event::Paste(_) => {}
        _ => {
            app.tui_plugins.panel = Some(panel);
            return false;
        }
    }
    if let Some(event) = panel.panel.get_mut().dispatch(event) {
        let (event, cancel) = match event {
            PanelEvent::Changed { id, value } => {
                (json!({"kind":"change","id":id,"value":value}), false)
            }
            PanelEvent::Selected { id, index, item } => (
                json!({"kind":"select","id":id,"index":index,"item":item}),
                false,
            ),
            PanelEvent::Submitted { id, value } => {
                (json!({"kind":"submit","id":id,"value":value}), false)
            }
            PanelEvent::Cancel => (json!({"kind":"cancel"}), true),
        };
        apply(app, panel, event, cancel);
    } else {
        app.tui_plugins.panel = Some(panel);
    }
    true
}

fn apply(app: &mut App, mut panel: OpenPanel, event: Value, cancel: bool) {
    let Some(catalog) = &app.tui_plugins.catalog else {
        return;
    };
    let script = &catalog.scripts[panel.script];
    let result = script
        .event(&panel.command, &event, &panel.origin.context, &panel.state)
        .and_then(|effect| {
            if let Some(status) = effect.status {
                app.status = sanitize_single_line(&status);
            }
            if effect.close || (cancel && effect.panel.is_none()) {
                return Ok(false);
            }
            if let Some(state) = effect.state {
                panel.state = state;
            }
            if let Some(view) = effect.panel {
                let focus = view.focus.clone();
                panel.title = view.title.clone();
                panel.blocked_kind = view.blocked_kind.map(Into::into);
                panel.panel.get_mut().replace(panel_widget(view));
                if let Some(focus) = focus {
                    panel.panel.get_mut().focus(&focus);
                }
                panel.pending.retain(|_, pending| {
                    let mounted = panel.panel.get_mut().accepts(&pending.address);
                    if !mounted {
                        pending.task.abort();
                    }
                    mounted
                });
            }
            panel.start_requests(effect.requests)?;
            Ok(true)
        });
    match result {
        Ok(true) => app.tui_plugins.panel = Some(panel),
        Ok(false) => {}
        Err(error) => app.status = failure(&panel.command, &error),
    }
}

pub(crate) struct ClientResult {
    instance: u64,
    sequence: u64,
    result: Result<Value, String>,
}

pub(crate) fn deliver(app: &mut App, message: ClientResult) {
    let Some(mut panel) = app.tui_plugins.panel.take() else {
        return;
    };
    if message.instance != panel.instance {
        app.tui_plugins.panel = Some(panel);
        return;
    }
    let Some(pending) = panel.pending.remove(&message.sequence) else {
        app.tui_plugins.panel = Some(panel);
        return;
    };
    let Some(result) = panel
        .panel
        .get_mut()
        .deliver(pending.address, message.result)
    else {
        app.tui_plugins.panel = Some(panel);
        return;
    };
    let event = match result.value {
        Ok(value) => json!({"kind":"result","id":pending.id,"ok":true,"value":value}),
        Err(error) => json!({"kind":"result","id":pending.id,"ok":false,"error":error}),
    };
    apply(app, panel, event, false);
}

struct Origin {
    tab: usize,
    session: Option<String>,
    context: Value,
}

impl Origin {
    fn new(tab: &Tab) -> Self {
        let remote = tab.remote_session_id.is_some();
        let session = tab
            .remote_session_id
            .clone()
            .or_else(|| tab.session_id.map(|id| id.to_string()));
        let host = tab
            .host
            .as_deref()
            .unwrap_or(if remote { "remote" } else { "local" });
        let cwd = tab
            .local_resources
            .as_ref()
            .map(|resources| resources.directory.to_string_lossy());
        Self {
            tab: tab.id,
            context: json!({
                "host": host, "sessionId": session, "remote": remote,
                "viewOnly": tab.app.is_view_only(), "cwd": cwd,
            }),
            session,
        }
    }
}

#[derive(Clone)]
enum SessionSource {
    Local(Option<SessionStore>),
    Remote(RemoteServerClient),
}

impl SessionSource {
    async fn execute(self, operation: Operation, current: Option<String>) -> Result<Value> {
        let only_current = matches!(operation, Operation::GetSession);
        if only_current && current.is_none() {
            bail!("the current session has no persisted ID");
        }
        let include = |id: &str| !only_current || current.as_deref() == Some(id);
        let mut rows: Vec<Value> = match self {
            Self::Local(store) => {
                // This blocking iterator only reads summaries. A cancelled panel stops awaiting it.
                let rows = tokio::task::spawn_blocking(move || {
                    store.map(|store| store.list_sessions()).transpose()
                }).await??.unwrap_or_default();
                rows.into_iter().filter_map(|row| {
                    let id = row.id.to_string();
                    include(&id).then(|| json!({"id": id, "name": row.display_name, "entryCount": row.entry_count}))
                }).take(MAX_SESSIONS).collect()
            }
            Self::Remote(client) => client.list_session_summaries().await?
                .into_iter().filter(|row| include(&row.session_id)).take(MAX_SESSIONS)
                .map(|row| json!({"id":row.session_id,"name":row.session_name,"entryCount":row.entry_count}))
                .collect(),
        };
        if only_current {
            Ok(rows.pop().unwrap_or_else(|| json!({"id": current})))
        } else {
            Ok(Value::Array(rows))
        }
    }
}

struct Pending {
    id: String,
    address: ComponentAddress,
    task: tokio::task::AbortHandle,
}

impl From<PluginBlockedKind> for BlockedKind {
    fn from(kind: PluginBlockedKind) -> Self {
        match kind {
            PluginBlockedKind::Permission => Self::Permission,
            PluginBlockedKind::Question => Self::Question,
            PluginBlockedKind::Login => Self::Login,
        }
    }
}

struct OpenPanel {
    instance: u64,
    sequence: u64,
    command: String,
    script: usize,
    origin: Origin,
    client: SessionSource,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    panel: RefCell<Panel>,
    title: String,
    blocked_kind: Option<BlockedKind>,
    state: Value,
    pending: HashMap<u64, Pending>,
}

impl OpenPanel {
    fn new(
        command: &str,
        script: usize,
        origin: Origin,
        client: SessionSource,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
        view: PanelView,
        state: Option<Value>,
    ) -> Self {
        let focus = view.focus.clone();
        let title = view.title.clone();
        let blocked_kind = view.blocked_kind.map(Into::into);
        let mut panel = Panel::new(panel_widget(view));
        if let Some(focus) = focus {
            panel.focus(&focus);
        }
        Self {
            instance: NEXT_PANEL.fetch_add(1, Ordering::Relaxed),
            sequence: 0,
            command: command.to_owned(),
            script,
            origin,
            client,
            event_tx,
            panel: RefCell::new(panel),
            title,
            blocked_kind,
            state: state.unwrap_or(Value::Null),
            pending: HashMap::new(),
        }
    }

    fn start_requests(&mut self, requests: Vec<Request>) -> Result<()> {
        if self.pending.len() + requests.len() > MAX_PENDING {
            bail!("too many pending client operations");
        }
        if requests.iter().any(|request| {
            self.pending
                .values()
                .any(|pending| pending.id == request.id)
        }) {
            bail!("a client operation with the same request ID is already pending");
        }
        for request in requests {
            let address = if let Some(component) = request.component {
                self.panel
                    .get_mut()
                    .address(&component)
                    .with_context(|| format!("unknown request component {component:?}"))?
            } else {
                self.panel.get_mut().root_address()
            };
            self.sequence += 1;
            let sequence = self.sequence;
            let instance = self.instance;
            let tab = self.origin.tab;
            let session = self.origin.session.clone();
            let client = self.client.clone();
            let event_tx = self.event_tx.clone();
            let task = tokio::spawn(async move {
                let result = time::timeout(
                    Duration::from_secs(15),
                    client.execute(request.operation, session),
                )
                .await
                .context("client operation timed out")
                .and_then(std::convert::identity)
                .map_err(|error| sanitize_single_line(&format!("{error:#}")));
                let _ = event_tx.send((
                    tab,
                    UiEvent::TuiPluginResult(Box::new(ClientResult {
                        instance,
                        sequence,
                        result,
                    })),
                ));
            });
            self.pending.insert(
                sequence,
                Pending {
                    id: request.id,
                    address,
                    task: task.abort_handle(),
                },
            );
        }
        Ok(())
    }
}

impl Drop for OpenPanel {
    fn drop(&mut self) {
        for pending in self.pending.values() {
            pending.task.abort();
        }
    }
}

fn panel_widget(view: PanelView) -> Widget {
    let mut children = Vec::new();
    for control in view.controls {
        match control {
            Control::Text { text } => {
                children.push(Widget::text(sanitize_terminal_text(&text)).style(theme::fg("text")))
            }
            Control::Input { id, label, value } => {
                if !label.is_empty() {
                    children
                        .push(Widget::text(sanitize_single_line(&label)).style(theme::fg("muted")));
                }
                children.push(
                    Widget::input(id, sanitize_single_line(&value))
                        .style(theme::fg("text"))
                        .highlight_style(theme::fg("accent").add_modifier(Modifier::REVERSED)),
                );
            }
            Control::List {
                id,
                items,
                selected,
            } => {
                let items = items
                    .into_iter()
                    .map(|item| ListItem::new(item.id, sanitize_single_line(&item.label)))
                    .collect();
                children.push(
                    Widget::list(id, items, selected.unwrap_or_default())
                        .style(theme::fg("text"))
                        .highlight_style(theme::fg("accent").add_modifier(Modifier::REVERSED)),
                );
            }
        }
    }
    Widget::popup(
        sanitize_single_line(&view.title),
        72,
        18,
        Widget::column(children),
    )
    .style(theme::fg("border"))
}
