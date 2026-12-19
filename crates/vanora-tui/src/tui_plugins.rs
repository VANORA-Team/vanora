//! Bridges local WebAssembly frontend plugins to the active Vanora tab and the framework panel.

mod script;
mod settings;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
};

use tokio::io::AsyncWrite;
use vanora_core::im::{ImConfig, setup as im_setup};
use vanora_core::runtime::{
    SessionImport, SessionSnapshot,
    plugins::{
        configure::{self as plugin_configure, Bindings as PluginBindings},
        discover_tui_wasm_plugins,
    },
    workspace_trust::WorkspaceTrustStore,
};
use vanora_core::wasm_host::SessionCtx;
use vanora_tui_sdk::{ComponentAddress, ListItem, Panel, PanelEvent, Widget};

use self::script::{
    Command, Control, Effect, MAX_RECENT_MESSAGES_LIMIT, Operation, OperationBindings, PanelView,
    PluginBlockedKind, Presentation, Request, Script,
};
pub(crate) use self::settings::SettingsControl;
use self::settings::SettingsPage;
use crate::{
    run::{ImControl, ImTest},
    slash_commands::{CommandAccess, find_command, slash_input},
    *,
};

#[cfg(test)]
pub(crate) use self::script::{Operation as HostOperation, Request as HostRequest};

const MAX_PENDING: usize = 8;
const MAX_SESSIONS: usize = 200;
const MAX_HOST_MODELS: usize = 256;
const MAX_RECENT_MESSAGES_BYTES: usize = 64 * 1024;
const MAX_REMOTE_SESSION_JSONL_BYTES: usize = 64 * 1024 * 1024;
static NEXT_PANEL: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub(crate) struct Catalog {
    /// The user configuration directory Wasm discovery read, when plugins are enabled.
    ///
    /// `/im --guide` needs it to read an installed package's verified manifest, even
    /// though that path never loads a Wasm plugin. `--no-plugins` leaves it unset.
    user_config_dir: Option<PathBuf>,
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
        let (entries, errors) = discover_tui_wasm_plugins(&PluginLoadConfig {
            workspace,
            user_config_dir,
            settings: &settings,
            cli_plugins,
            workspace_trusted,
            trust_project,
        });
        let mut diagnostics: Vec<_> = errors.into_iter().map(|error| error.to_string()).collect();
        let mut catalog = Self {
            user_config_dir: Some(user_config_dir.to_path_buf()),
            ..Self::default()
        };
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
    /// The user configuration directory `/im --guide` reads installed packages from.
    ///
    /// [`bind`] copies it from the catalog whether or not any Wasm command was found.
    /// `--no-plugins` builds `Catalog::default()`, so the guide stays unavailable then.
    user_config_dir: Option<PathBuf>,
    catalog: Option<Arc<Catalog>>,
    context: SessionCtx,
    panel: Option<OpenPanel>,
    /// The local Core's IM account control, when the event loop has wired it.
    im_control: Option<(ImControl, Option<PathBuf>)>,
    /// The local Core's test-message control, wired with `im_control`.
    im_test: Option<ImTest>,
}

/// The user configuration directory `/im --guide` reads installed packages from.
pub(crate) fn user_config_dir(app: &App) -> Option<&Path> {
    app.tui_plugins.user_config_dir.as_deref()
}

/// Give TUI plugins the same local IM account control `/im` uses.
///
/// `run.rs` calls this once per event-loop turn so a panel opened before the
/// control was wired still gains it. The callback never receives credentials
/// or a path from plugin params: the tool directory comes from the CLI.
///
/// The event loop in `run.rs` owns the callback; it calls this setter once the
/// event loop is ready to share it with plugin operations.
#[allow(dead_code)]
pub(crate) fn set_im_control(
    app: &mut App,
    control: ImControl,
    test: ImTest,
    tool_dir: Option<PathBuf>,
) {
    app.tui_plugins.im_control = Some((control, tool_dir));
    app.tui_plugins.im_test = Some(test);
}

fn app_im_control(app: &App) -> Option<(ImControl, Option<PathBuf>)> {
    app.tui_plugins
        .im_control
        .clone()
        .or_else(|| app.im_setup.as_ref()?.controller.clone())
}

/// Set the directory `/im --guide` reads installed packages from, without loading plugins.
#[cfg(test)]
pub(crate) fn set_user_config_dir(app: &mut App, directory: Option<PathBuf>) {
    app.tui_plugins.user_config_dir = directory;
}

pub(crate) fn bind(tab: &mut Tab, catalog: &Arc<Catalog>) {
    // `/im --guide` reads an installed package's manifest; it never runs a plugin.
    tab.app.tui_plugins.user_config_dir = catalog.user_config_dir.clone();
    if catalog.is_empty() {
        return;
    }
    let context = Origin::new(tab).context;
    tab.app.tui_plugins.context = context;
    if tab
        .app
        .tui_plugins
        .catalog
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, catalog))
    {
        return;
    }
    tab.app.tui_plugins.catalog = Some(Arc::clone(catalog));
    refresh_settings_contributions(&mut tab.app);
}

pub(crate) fn unload(app: &mut App) {
    app.tui_plugins = TabPlugins::default();
    refresh_settings_contributions(app);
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

pub(crate) struct SettingsContribution {
    command: String,
    pub(crate) label: String,
    pub(crate) description: String,
}

pub(crate) fn settings_contributions(app: &App) -> Vec<SettingsContribution> {
    let mut rows = available_commands(app)
        .filter_map(|command| {
            let label = sanitize_single_line(command.settings_label.as_deref()?);
            (!label.is_empty()).then(|| SettingsContribution {
                command: command.name.clone(),
                label,
                description: sanitize_single_line(&command.description),
            })
        })
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| (&left.label, &left.command).cmp(&(&right.label, &right.command)));
    rows
}

fn refresh_settings_contributions(app: &mut App) {
    if app.settings_picker.is_some() {
        let contributions = settings_contributions(app);
        if let Some(picker) = &mut app.settings_picker {
            picker.set_contributions(contributions);
        }
    }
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
    let view_only = app.is_view_only();
    let Some(catalog) = app.tui_plugins.catalog.clone() else {
        return Vec::new();
    };
    if app
        .prompt_resource_items
        .iter()
        .any(|item| item.value == name)
    {
        return Vec::new();
    }
    let Some((script, command_meta, _)) = catalog.command(name) else {
        return Vec::new();
    };
    if !command_meta.has_completion {
        return Vec::new();
    }
    let mut ctx = app.tui_plugins.context.clone();
    if view_only {
        ctx.view_only = true;
    }
    match script.complete(name, preceding, prefix, &ctx) {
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
                ..Default::default()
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
    if command(&tab.app, name).is_none() {
        return false;
    }
    clear_submitted_command(&mut tab.app, prompt);
    execute_command(tab, mode, name, prompt[end..].trim(), event_tx)
}

pub(crate) fn execute_settings(
    tab: &mut Tab,
    mode: &SessionMode,
    index: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let Some(row) = tab
        .app
        .settings_picker
        .as_ref()
        .and_then(|picker| picker.contributions.get(index))
    else {
        return;
    };
    let name = row.command.clone();
    if command(&tab.app, &name).is_none_or(|(_, metadata, _)| metadata.settings_label.is_none())
        || !execute_command(tab, mode, &name, "", event_tx)
    {
        tab.app.status = "Plugin setting is unavailable".to_owned();
    }
}

fn execute_command(
    tab: &mut Tab,
    mode: &SessionMode,
    name: &str,
    arguments: &str,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> bool {
    let Some((has_arg_hint, script_index, catalog)) =
        command(&tab.app, name).and_then(|(_, metadata, idx)| {
            Some((
                metadata.argument_hint.is_some(),
                idx,
                tab.app.tui_plugins.catalog.clone()?,
            ))
        })
    else {
        return false;
    };
    tab.app.cancel_prompt_autocomplete();

    if !CommandAccess::from(&tab.app).allows_prompt_resources() {
        tab.app.status = format!("/{name} is available in an idle, writable session");
        return true;
    }
    if !has_arg_hint && !arguments.is_empty() {
        tab.app.status = format!("Use /{name} without arguments");
        return true;
    }

    let origin = Origin::new(tab);
    let script = &catalog.scripts[script_index];
    let result = script
        .execute(name, arguments, &origin.context)
        .and_then(|effect| {
            let status = effect.status.as_deref().map(sanitize_single_line);
            if effect.close {
                return Ok((None, effect.draft_insert, status));
            }
            let Effect {
                panel,
                state,
                requests,
                draft_insert,
                ..
            } = effect;
            let panel = match panel {
                Some(view) => {
                    let client = match mode {
                        SessionMode::Local(_) => SessionClient::Local(tab.session_store.clone()),
                        SessionMode::Remote(remote) => SessionClient::Remote(remote.peer.clone()),
                    };
                    let host = HostContext::capture(
                        tab,
                        mode,
                        catalog.scripts[script_index].plugin.to_string(),
                        origin.context.cwd.clone(),
                    );
                    let client = SessionSource { client, host };
                    let mut panel = OpenPanel::new(
                        name,
                        script_index,
                        origin,
                        client,
                        event_tx.clone(),
                        view,
                        state,
                    );
                    panel.start_requests(requests, app_im_control(&tab.app))?;
                    Some(panel)
                }
                None if requests.is_empty() => None,
                None => bail!("open a panel before requesting a client operation"),
            };
            Ok((panel, draft_insert, status))
        });

    match result {
        Ok((panel, draft_insert, status)) => {
            tab.app.tui_plugins.panel = panel;
            if let Some(draft) = draft_insert.as_deref() {
                insert_draft_text(&mut tab.app, draft);
            }
            if let Some(status) = status {
                tab.app.status = status;
            }
        }
        Err(error) => tab.app.status = failure(name, &error),
    }
    true
}

pub(crate) fn is_open(app: &App) -> bool {
    app.tui_plugins.panel.is_some()
}

pub(crate) fn with_clipboard_input<T>(
    app: &App,
    read: impl FnOnce(ComponentAddress, &str) -> T,
) -> Option<T> {
    let open = app.tui_plugins.panel.as_ref()?;
    let panel = open.panel.borrow();
    if let Some(page) = &open.settings {
        let id = panel.focused()?;
        let value = page.editor(id)?;
        return Some(read(panel.address(id)?, value));
    }
    let (address, value) = panel.focused_input()?;
    Some(read(address, value))
}

/// Terminal program status when an open TUI plugin panel explicitly declares `blockedKind`.
pub(crate) fn blocked_status(app: &App) -> Option<ProgramStatus> {
    let panel = app.tui_plugins.panel.as_ref()?;
    let kind = panel.blocked_kind?;
    Some(ProgramStatus::blocked(kind, Some(&panel.title)))
}

pub(crate) fn is_popup_open(app: &App) -> bool {
    app.tui_plugins
        .panel
        .as_ref()
        .is_some_and(|panel| panel.settings.is_none())
}

pub(crate) fn with_settings_page<T>(
    app: &App,
    render: impl FnOnce(&str, &[SettingsControl], Option<&str>) -> T,
) -> Option<T> {
    let panel = app.tui_plugins.panel.as_ref()?;
    let page = panel.settings.as_ref()?;
    Some(render(
        &panel.title,
        &page.controls,
        panel.panel.borrow().focused(),
    ))
}

/// Renders the cached popup widget tree without invoking any Wasm plugin exports.
pub(crate) fn draw(app: &App, frame: &mut Frame<'_>) {
    if let Some(panel) = app.tui_plugins.panel.as_ref()
        && panel.settings.is_none()
    {
        let viewport = crate::draw::frame_viewport(app, frame.area());
        panel.panel.borrow_mut().draw(frame, viewport);
    }
}

pub(crate) fn cancel(app: &mut App) {
    if let Some(panel) = app.tui_plugins.panel.take() {
        apply(app, panel, json!({"kind":"cancel"}), true, true);
    }
}

pub(crate) fn dispatch(app: &mut App, event: &Event) -> bool {
    dispatch_with_tab_row(app, event, 0)
}

pub(crate) fn dispatch_with_tab_row(app: &mut App, event: &Event, tab_strip_row: u16) -> bool {
    dispatch_with_picker_hits(app, event, tab_strip_row, &PickerMouseHits::default())
}

pub(crate) fn dispatch_with_picker_hits(
    app: &mut App,
    event: &Event,
    tab_strip_row: u16,
    hits: &PickerMouseHits,
) -> bool {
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
    let panel_event = if let Some(page) = &mut panel.settings {
        page.dispatch(panel.panel.get_mut(), app, event, hits)
    } else {
        panel.panel.get_mut().dispatch(event)
    };
    if let Some(event) = panel_event {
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
        apply(app, panel, event, cancel, true);
    } else {
        app.tui_plugins.panel = Some(panel);
    }
    true
}

fn apply(app: &mut App, mut panel: OpenPanel, event: Value, cancel: bool, user_initiated: bool) {
    let Some(catalog) = app.tui_plugins.catalog.clone() else {
        return;
    };
    let script = &catalog.scripts[panel.script];
    let mut ctx = panel.origin.context.clone();
    if app.is_view_only() {
        ctx.view_only = true;
    }
    let command_name = panel.command.clone();
    let result = script
        .event(&command_name, &event, &panel.state, &ctx, user_initiated)
        .and_then(|effect| {
            let closing = effect.close || (cancel && effect.panel.is_none());
            if !closing {
                if let Some(state) = effect.state {
                    panel.state = state;
                }
                if let Some(view) = effect.panel {
                    panel.replace_view(view);
                    panel.pending.retain(|_, pending| {
                        let mounted = panel.panel.get_mut().accepts(&pending.address);
                        if !mounted {
                            pending.task.abort();
                        }
                        mounted
                    });
                }
                panel.start_requests(effect.requests, app_im_control(app))?;
            }
            Ok((!closing, effect.draft_insert, effect.status))
        });
    match result {
        Ok((keep_open, draft_insert, status)) => {
            if let Some(draft) = draft_insert.as_deref() {
                insert_draft_text(app, draft);
            }
            if let Some(status) = status.as_deref() {
                app.status = sanitize_single_line(status);
            }
            if keep_open {
                app.tui_plugins.panel = Some(panel);
            }
        }
        Err(error) => app.status = failure(&command_name, &error),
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
    apply(app, panel, event, false, false);
}

fn sanitize_draft_text(raw: &str) -> String {
    let mut clean = String::with_capacity(raw.len());
    let mut cursor = 0;
    while cursor < raw.len() {
        let rest = &raw[cursor..];
        if let Some(escape_len) = terminal_escape_sequence_len(rest) {
            cursor += escape_len;
            continue;
        }
        if rest.starts_with("\r\n") {
            clean.push('\n');
            cursor += 2;
            continue;
        }
        let ch = rest
            .chars()
            .next()
            .expect("cursor stays on UTF-8 char boundary");
        match ch {
            '\r' | '\n' => clean.push('\n'),
            '\t' => clean.push_str("    "),
            c if !c.is_control() => clean.push(c),
            _ => {}
        }
        cursor += ch.len_utf8();
    }
    clean
}

fn insert_draft_text(app: &mut App, raw: &str) {
    let sanitized = sanitize_draft_text(raw);
    if !sanitized.is_empty() {
        app.insert_prompt_paste(&sanitized);
    }
}

struct Origin {
    tab: usize,
    session: Option<String>,
    context: SessionCtx,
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
            .map(|resources| resources.directory.to_string_lossy().into_owned())
            .or_else(|| {
                tab.app
                    .workspace_root
                    .as_ref()
                    .map(|root| root.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        Self {
            tab: tab.id,
            context: SessionCtx {
                session_id: session.clone().unwrap_or_default(),
                cwd,
                host_id: Some(host.to_owned()),
                view_only: tab.app.is_view_only(),
            },
            session,
        }
    }
}

struct BoundedAsyncWriter<W> {
    inner: W,
    written: usize,
    limit: usize,
}

impl<W> BoundedAsyncWriter<W> {
    fn new(inner: W, limit: usize) -> Self {
        Self {
            inner,
            written: 0,
            limit,
        }
    }

    fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for BoundedAsyncWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.written.saturating_add(buf.len()) > self.limit {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "session export exceeds size limit",
            )));
        }
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                self.written += n;
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[derive(Clone)]
enum SessionClient {
    Local(Option<SessionStore>),
    Remote(RemotePeer),
}

#[derive(Clone)]
struct SessionSource {
    client: SessionClient,
    host: HostContext,
}

/// What a TUI plugin operation may read about its host.
///
/// Paths and the IM control come from the tab and the CLI; operation params
/// never select a directory, executable, or credential.
#[derive(Clone)]
pub(crate) struct HostContext {
    pub(crate) plugin: String,
    pub(crate) user_config_dir: Option<PathBuf>,
    pub(crate) im_path: PathBuf,
    pub(crate) cwd: String,
    pub(crate) workspace_root: Option<PathBuf>,
    pub(crate) models: Vec<String>,
    pub(crate) model: Option<String>,
    pub(crate) local: Option<LocalHost>,
    pub(crate) im_control: Option<(ImControl, Option<PathBuf>)>,
    pub(crate) im_test: Option<ImTest>,
}

/// The parts of a local tab a plugin operation may need to reload.
#[derive(Clone)]
pub(crate) struct LocalHost {
    pub(crate) workspace: PathBuf,
    pub(crate) workspace_trusted: bool,
    pub(crate) settings: Arc<VanoraSettings>,
    pub(crate) manager: Arc<PluginManager>,
    pub(crate) cli_plugins: Option<Vec<PathBuf>>,
}

impl HostContext {
    fn capture(tab: &Tab, mode: &SessionMode, plugin: String, cwd: String) -> Self {
        let user_config_dir = tab.app.tui_plugins.user_config_dir.clone().or_else(|| {
            let SessionMode::Local(local) = mode else {
                return None;
            };
            local
                .settings
                .agent_user_dir
                .parent()
                .map(Path::to_path_buf)
        });
        let local = match mode {
            SessionMode::Local(local) => Some(LocalHost {
                workspace: local.settings.tool_dir.clone(),
                workspace_trusted: local.settings.workspace_trusted,
                settings: Arc::clone(&local.settings.settings),
                manager: Arc::clone(&local.settings.plugins),
                cli_plugins: local.cli_plugins.clone(),
            }),
            SessionMode::Remote(_) => None,
        };
        let mut models = Vec::new();
        for item in &tab.app.model_autocomplete_items {
            let value = item.value.trim();
            if value.is_empty() || models.iter().any(|seen| seen == value) {
                continue;
            }
            models.push(value.to_owned());
            if models.len() == MAX_HOST_MODELS {
                break;
            }
        }
        let model = tab
            .app
            .current_model_value
            .clone()
            .filter(|model| !model.trim().is_empty());
        Self {
            plugin,
            user_config_dir,
            im_path: ImConfig::default_path(),
            cwd,
            workspace_root: tab.app.workspace_root.clone(),
            models,
            model,
            local,
            im_control: app_im_control(&tab.app),
            im_test: tab.app.tui_plugins.im_test,
        }
    }

    fn with_im_control(mut self, control: Option<(ImControl, Option<PathBuf>)>) -> Self {
        if control.is_some() {
            self.im_control = control;
        }
        self
    }

    /// Run one plugin host operation. Only the three host operations reach this
    /// method; session reads stay in [`SessionSource`].
    pub(crate) async fn run(&self, operation: Operation) -> Result<Value> {
        match operation {
            Operation::PluginSetup => self.setup().await,
            Operation::PluginApply { config, bindings } => {
                self.apply(config, bindings).await?;
                let mut result = self.setup().await?;
                result
                    .as_object_mut()
                    .context("plugin setup response is not an object")?
                    .insert("applied".to_owned(), json!(true));
                Ok(result)
            }
            Operation::TestMessage { service, text } => {
                Ok(self.test_message(&service, &text).await)
            }
            Operation::ListSessions | Operation::GetSession | Operation::RecentMessages { .. } => {
                bail!("operation is not a plugin host operation")
            }
        }
    }

    async fn setup(&self) -> Result<Value> {
        let config = self.read_config().await?;
        let channels = self.channels().await?;
        let workspaces = self.workspaces();
        let mut response = json!({
            "config": config,
            "channels": channels,
            "workspaces": workspaces,
            "dashboard": Value::Null,
        });
        let object = response
            .as_object_mut()
            .context("plugin setup response is not an object")?;
        if !self.models.is_empty() {
            object.insert("models".to_owned(), json!(self.models));
        }
        if let Some(model) = &self.model {
            object.insert("model".to_owned(), json!(model));
        }
        Ok(response)
    }

    async fn read_config(&self) -> Result<Value> {
        let directory = self
            .user_config_dir
            .clone()
            .context("the plugin configuration directory is unavailable")?;
        let plugin = self.plugin.clone();
        tokio::task::spawn_blocking(move || plugin_configure::read(&directory, &plugin)).await?
    }

    async fn channels(&self) -> Result<Value> {
        let path = self.im_path.clone();
        let mut channels = tokio::task::spawn_blocking(move || inspect_channels(&path)).await?;
        let Some(status) = self.account_status().await else {
            return Ok(Value::Array(channels));
        };
        for channel in &mut channels {
            let Some(name) = channel.get("name").and_then(Value::as_str) else {
                continue;
            };
            if let Some(state) = status.get(name) {
                channel["status"] = json!(state);
            }
        }
        Ok(Value::Array(channels))
    }

    async fn account_status(&self) -> Option<BTreeMap<String, String>> {
        // The daemon's account map belongs to the machine this tab runs on.
        self.local.as_ref()?;
        let (control, tool_dir) = self.im_control.as_ref()?;
        (*control)(false, tool_dir.clone()).await.ok()
    }

    fn workspaces(&self) -> Vec<Value> {
        let store = self
            .user_config_dir
            .as_ref()
            .map(|directory| WorkspaceTrustStore::new(directory.clone()));
        let mut rows: Vec<(PathBuf, Option<bool>)> = store
            .as_ref()
            .and_then(|store| store.list().ok())
            .unwrap_or_default()
            .into_iter()
            .map(|trust| (trust.workspace, trust.trusted))
            .collect();
        let mut current: Vec<PathBuf> = Vec::new();
        if !self.cwd.trim().is_empty() {
            current.push(PathBuf::from(&self.cwd));
        }
        if let Some(root) = &self.workspace_root
            && !current.iter().any(|path| path == root)
        {
            current.push(root.clone());
        }
        for path in &current {
            if let Some(row) = rows
                .iter_mut()
                .find(|(candidate, _)| candidate.as_path() == path.as_path())
            {
                row.1 = row.1.or_else(|| {
                    store
                        .as_ref()
                        .and_then(|store| store.status(path).ok())
                        .and_then(|status| status.trusted)
                });
            } else {
                let trusted = store
                    .as_ref()
                    .and_then(|store| store.status(path).ok())
                    .and_then(|status| status.trusted);
                rows.push((path.clone(), trusted));
            }
        }
        rows.into_iter()
            .map(|(path, trusted)| {
                json!({
                    "cwd": path.to_string_lossy(),
                    "trusted": trusted.unwrap_or(false),
                    "current": current.contains(&path),
                })
            })
            .collect()
    }

    async fn apply(&self, config: Value, bindings: Option<OperationBindings>) -> Result<()> {
        let directory = self
            .user_config_dir
            .clone()
            .context("the plugin configuration directory is unavailable")?;
        let plugin = self.plugin.clone();
        let platform_bindings = bindings.as_ref().map(|bindings| PluginBindings {
            service: bindings.service.clone(),
            channels: bindings.channels.clone(),
        });
        let changed_bindings = platform_bindings.is_some();
        let settings_dir = directory.clone();
        tokio::task::spawn_blocking(move || {
            plugin_configure::apply(&settings_dir, &plugin, config, platform_bindings)
        })
        .await??;

        if let Some(local) = &self.local {
            if let Some(plugin_paths) = &local.cli_plugins {
                let load = PluginLoadConfig {
                    workspace: &local.workspace,
                    user_config_dir: &directory,
                    settings: local.settings.as_ref(),
                    cli_plugins: plugin_paths,
                    workspace_trusted: local.workspace_trusted,
                    trust_project: false,
                };
                let _ = local.manager.reload_from_config(&load).await;
            }
            if changed_bindings {
                let (control, tool_dir) = self
                    .im_control
                    .as_ref()
                    .context("the local IM account control is unavailable")?;
                (*control)(true, tool_dir.clone()).await?;
            }
        }
        Ok(())
    }

    async fn test_message(&self, service: &str, text: &str) -> Value {
        if self.local.is_none() {
            return json!({
                "sent": 0,
                "reason": "test messages are only delivered from a local tab",
            });
        }
        let path = self.im_path.clone();
        let service_name = service.to_owned();
        let bound = tokio::task::spawn_blocking(move || {
            im_setup::inspect(&path)
                .channels
                .into_iter()
                .filter(|channel| {
                    channel.enabled
                        && channel.agent_service.as_deref() == Some(service_name.as_str())
                })
                .map(|channel| (channel.name, channel.managed))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        if bound.is_empty() {
            return json!({
                "sent": 0,
                "reason": format!("no enabled channel is bound to service {service}"),
            });
        }
        // The daemon owns these adapter connections. A second connection here
        // would compete with it for the same bot, so delivery goes through it.
        let Some(test) = self.im_test else {
            return json!({
                "sent": 0,
                "reason": "the local IM test-message control is unavailable",
            });
        };
        match test(service.to_owned(), text.to_owned()).await {
            Ok(result) => result,
            Err(error) => json!({ "sent": 0, "reason": format!("{error:#}") }),
        }
    }
}

/// A channel's per-service assignments from the IM configuration.
#[derive(Default)]
struct ChannelServices {
    presentation: Option<String>,
    behavior: Option<String>,
}

fn inspect_channels(path: &Path) -> Vec<Value> {
    let existing = im_setup::inspect(path);
    let services = im_channel_services(path);
    existing
        .channels
        .into_iter()
        .map(|channel| {
            let extra = services.get(&channel.name);
            let platform = channel
                .adapter
                .clone()
                .unwrap_or_else(|| channel.name.clone());
            let service = channel.agent_service.clone();
            let presentation = extra.and_then(|entry| entry.presentation.clone());
            let behavior = extra.and_then(|entry| entry.behavior.clone());
            json!({
                "name": channel.name,
                "platform": platform,
                "service": service.clone(),
                "agentService": service,
                "presentationService": presentation,
                "behaviorService": behavior,
                "enabled": channel.enabled,
                "managed": channel.managed,
                "status": Value::Null,
            })
        })
        .collect()
}

fn im_channel_services(path: &Path) -> BTreeMap<String, ChannelServices> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return BTreeMap::new();
    };
    value["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|channel| {
            let name = channel["name"].as_str()?.to_owned();
            Some((
                name,
                ChannelServices {
                    presentation: channel["presentationService"].as_str().map(str::to_owned),
                    behavior: channel["behaviorService"].as_str().map(str::to_owned),
                },
            ))
        })
        .collect()
}

impl SessionSource {
    fn host_with_control(mut self, control: Option<(ImControl, Option<PathBuf>)>) -> Self {
        self.host = self.host.with_im_control(control);
        self
    }

    async fn execute(self, operation: Operation, current: Option<String>) -> Result<Value> {
        match operation {
            Operation::PluginSetup => self.host.run(Operation::PluginSetup).await,
            Operation::PluginApply { config, bindings } => {
                let response = self
                    .host
                    .run(Operation::PluginApply { config, bindings })
                    .await?;
                if let SessionClient::Remote(peer) = &self.client {
                    peer.reload_server_plugins().await?;
                }
                Ok(response)
            }
            Operation::TestMessage { service, text } => {
                self.host
                    .run(Operation::TestMessage { service, text })
                    .await
            }
            Operation::GetSession | Operation::ListSessions => {
                let only_current = matches!(&operation, Operation::GetSession);
                if only_current && current.is_none() {
                    bail!("the current session has no persisted ID");
                }
                let include = |id: &str| !only_current || current.as_deref() == Some(id);
                let mut rows: Vec<Value> = match self.client {
                    SessionClient::Local(store) => {
                        // This blocking iterator only reads summaries. A cancelled panel stops awaiting it.
                        let rows = tokio::task::spawn_blocking(move || {
                            store.map(|store| store.list_sessions()).transpose()
                        })
                        .await??
                        .unwrap_or_default();
                        rows.into_iter()
                            .filter_map(|row| {
                                let id = row.id.to_string();
                                include(&id).then(|| {
                                    json!({
                                        "id": id,
                                        "name": row.display_name,
                                        "entryCount": row.entry_count,
                                    })
                                })
                            })
                            .take(MAX_SESSIONS)
                            .collect()
                    }
                    SessionClient::Remote(peer) => peer
                        .list_session_summaries()
                        .await?
                        .into_iter()
                        .filter(|row| include(&row.session_id))
                        .take(MAX_SESSIONS)
                        .map(|row| {
                            json!({
                                "id": row.session_id,
                                "name": row.session_name,
                                "entryCount": row.entry_count,
                            })
                        })
                        .collect(),
                };
                if only_current {
                    Ok(rows.pop().unwrap_or_else(|| json!({"id": current})))
                } else {
                    Ok(Value::Array(rows))
                }
            }
            Operation::RecentMessages { limit } => {
                let Some(session_id) = current else {
                    bail!("the current session has no persisted ID");
                };
                let snapshot = self.load_snapshot(&session_id).await?;
                recent_messages_from_snapshot(&snapshot, limit)
            }
        }
    }

    async fn load_snapshot(self, session_id: &str) -> Result<SessionSnapshot> {
        match self.client {
            SessionClient::Local(store) => {
                let store = store.context("local session store is unavailable")?;
                let parsed: SessionId = session_id.parse().context("invalid local session ID")?;
                Ok(tokio::task::spawn_blocking(move || store.load(parsed)).await??)
            }
            SessionClient::Remote(peer) => {
                use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};

                let file = tokio::task::spawn_blocking(tempfile::tempfile).await??;
                let mut writer = BoundedAsyncWriter::new(
                    tokio::fs::File::from_std(file),
                    MAX_REMOTE_SESSION_JSONL_BYTES,
                );
                peer.download_session_jsonl(session_id, &mut writer).await?;
                let mut file = writer.into_inner();
                file.flush().await?;
                file.rewind().await?;
                let std_file = file.into_std().await;
                tokio::task::spawn_blocking(move || {
                    Ok(SessionImport::read_jsonl(std_file)?.into_snapshot())
                })
                .await?
            }
        }
    }
}

fn floor_utf8_boundary(text: &str, max_bytes: usize) -> usize {
    if max_bytes >= text.len() {
        return text.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn extract_assistant_visible_text(payload: &Value) -> Option<String> {
    let blocks = payload
        .get("replay")
        .and_then(|replay| replay.get("content"))
        .or_else(|| payload.get("content"))
        .and_then(Value::as_array);
    if let Some(blocks) = blocks.filter(|items| !items.is_empty()) {
        let mut parts = Vec::new();
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = block.get("text").and_then(Value::as_str)
            {
                let clean = sanitize_terminal_text(text);
                if !clean.trim().is_empty() {
                    parts.push(clean);
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
        return None;
    }
    payload
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| payload.as_str())
        .map(sanitize_terminal_text)
        .filter(|clean| !clean.trim().is_empty())
}

fn recent_messages_from_snapshot(snapshot: &SessionSnapshot, limit: usize) -> Result<Value> {
    let max_items = limit.min(MAX_RECENT_MESSAGES_LIMIT);
    if max_items == 0 {
        return Ok(Value::Array(Vec::new()));
    }
    let branch = snapshot.active_branch()?;
    let mut visible: Vec<(&'static str, String)> = Vec::new();
    for entry in branch {
        if entry.kind != "message" {
            continue;
        }
        let Some(kind) = entry.data.get("type").and_then(Value::as_str) else {
            continue;
        };
        let payload = entry.data.get("payload");
        match kind {
            "user" | "user_with_images" | "user_at" => {
                if entry
                    .data
                    .get(vanora_core::runtime::RPC_BASH_DATA_FIELD)
                    .is_some()
                    || entry
                        .data
                        .get("vanoraRpcBash")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    continue;
                }
                let raw = payload.and_then(Value::as_str).or_else(|| {
                    payload
                        .and_then(|value| value.get("text"))
                        .and_then(Value::as_str)
                });
                if let Some(raw) = raw {
                    let clean = sanitize_terminal_text(raw);
                    if !clean.trim().is_empty() && parse_skill_message(&clean).is_none() {
                        visible.push(("user", clean));
                    }
                }
            }
            "assistant" => {
                if let Some(payload) = payload
                    && let Some(clean) = extract_assistant_visible_text(payload)
                {
                    visible.push(("assistant", clean));
                }
            }
            _ => {}
        }
    }

    let mut remaining_bytes = MAX_RECENT_MESSAGES_BYTES;
    let mut selected = Vec::new();
    for (role, text) in visible.into_iter().rev().take(max_items) {
        if remaining_bytes == 0 {
            break;
        }
        let bounded_text = if text.len() <= remaining_bytes {
            remaining_bytes -= text.len();
            text
        } else {
            let cut = floor_utf8_boundary(&text, remaining_bytes);
            remaining_bytes = 0;
            if cut == 0 {
                break;
            }
            text[..cut].to_owned()
        };
        selected.push(json!({
            "role": role,
            "text": bounded_text,
        }));
    }
    selected.reverse();
    Ok(Value::Array(selected))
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
    settings: Option<SettingsPage>,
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
        let settings = (view.presentation == Presentation::Settings)
            .then(|| SettingsPage::new(&view.controls, None));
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
            settings,
            title,
            blocked_kind,
            state: state.unwrap_or(Value::Null),
            pending: HashMap::new(),
        }
    }

    fn replace_view(&mut self, view: PanelView) {
        let previous = if self.title == view.title {
            self.settings.as_ref()
        } else {
            None
        };
        self.settings = (view.presentation == Presentation::Settings)
            .then(|| SettingsPage::new(&view.controls, previous));
        let focus = view.focus.clone();
        self.title = view.title.clone();
        self.blocked_kind = view.blocked_kind.map(Into::into);
        self.panel.get_mut().replace(panel_widget(view));
        if let Some(focus) = focus {
            self.panel.get_mut().focus(&focus);
        }
    }

    fn start_requests(
        &mut self,
        requests: Vec<Request>,
        im_control: Option<(ImControl, Option<PathBuf>)>,
    ) -> Result<()> {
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
            let timeout = request.operation.timeout();
            let client = self.client.clone().host_with_control(im_control.clone());
            let event_tx = self.event_tx.clone();
            let task = tokio::spawn(async move {
                let result = time::timeout(timeout, client.execute(request.operation, session))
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
    let body = Widget::column(build_widgets(view.controls, false));
    match view.presentation {
        // Keep the same component mounts for focus and client operations. The dock paints the page.
        Presentation::Settings => body,
        Presentation::Popup => Widget::popup(sanitize_single_line(&view.title), 72, 18, body)
            .style(theme::fg("border")),
    }
}

fn build_widgets(controls: Vec<Control>, in_row: bool) -> Vec<Widget> {
    let mut children = Vec::new();
    for control in controls {
        match control {
            Control::Text { text } => {
                children.push(Widget::text(sanitize_terminal_text(&text)).style(theme::fg("text")))
            }
            Control::Input { id, label, value } => {
                let input = Widget::input(id, sanitize_single_line(&value))
                    .style(theme::fg("text"))
                    .highlight_style(theme::fg("accent").add_modifier(Modifier::REVERSED));
                if label.is_empty() {
                    children.push(input);
                } else {
                    let label_widget =
                        Widget::text(sanitize_single_line(&label)).style(theme::fg("muted"));
                    if in_row {
                        children.push(Widget::column(vec![label_widget, input]));
                    } else {
                        children.push(label_widget);
                        children.push(input);
                    }
                }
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
            Control::Row { children: nested } => {
                children.push(Widget::row(build_widgets(nested, true)));
            }
            Control::Column { children: nested } => {
                children.push(Widget::column(build_widgets(nested, false)));
            }
        }
    }
    children
}
