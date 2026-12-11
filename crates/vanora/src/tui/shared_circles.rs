//! Manage circle membership, workspace publication, and remote tasks from the TUI.

mod menus;

use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::ensure;
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    client::relay::{
        CircleAuthority, CircleClient, CircleDevice, CircleList, CircleMember, CircleSummary,
        relay_workspace_settings,
    },
    protocol::shared_circle::{CircleTaskRequest, SharedCircleTask},
};

use super::*;

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub(crate) struct Device {
    pub(super) circle: CircleSummary,
    pub(super) info: CircleDevice,
    account: Uuid,
}

impl Device {
    pub(super) fn new(circle: CircleSummary, info: CircleDevice, account: Uuid) -> Self {
        Self {
            circle,
            info,
            account,
        }
    }
}

#[derive(Clone)]
enum Screen {
    Circles,
    RelayWorkspaces,
    AddDevice {
        circle: CircleSummary,
        account: Uuid,
        member_count: usize,
    },
    Circle {
        circle: CircleSummary,
        account: Uuid,
    },
    Member {
        circle: CircleSummary,
        account: Uuid,
        member: CircleMember,
    },
    Device(Device),
    Task {
        device: Device,
        id: Uuid,
    },
    Invitation(String),
}

enum Choice {
    Open(Screen),
    Edit(Edit),
    Confirm(&'static str, Change),
    Copy(&'static str, String),
    Refresh,
}

struct Row {
    text: String,
    choice: Choice,
}

struct Menu {
    screen: Screen,
    title: String,
    details: Vec<String>,
    rows: Vec<Row>,
    selected: usize,
    scroll: u16,
}

#[derive(Clone)]
enum Edit {
    Create,
    Join,
    RelayWorkspaces {
        paths: String,
        return_to: Box<Screen>,
    },
    Publish {
        circle: CircleSummary,
        account: Uuid,
        member_count: usize,
        follow_relay_workspaces: bool,
    },
    Run {
        device: Device,
        workspace: Uuid,
    },
}

struct Field {
    label: &'static str,
    text: LineEditor,
    multiline: bool,
}

struct Form {
    id: u64,
    title: &'static str,
    fields: Vec<Field>,
    selected: usize,
    edit: Edit,
    task_id: Option<Uuid>,
}

#[derive(Clone)]
enum Change {
    Create(String),
    Join(String),
    Invite(Uuid),
    SetRelayWorkspaces {
        paths: String,
        return_to: Box<Screen>,
    },
    Remove {
        circle: CircleSummary,
        account: Uuid,
        member: Uuid,
    },
    Publish {
        circle: CircleSummary,
        account: Uuid,
        name: String,
        paths: Option<String>,
    },
    Withdraw(Device),
    Task {
        device: Device,
        operation: CircleTaskRequest,
    },
}

enum Request {
    Load(Screen),
    Apply(Change),
}

#[derive(Clone, Copy)]
enum Navigation {
    Push,
    Replace,
    Root,
    Parent,
}

pub(crate) struct Completion {
    menu: Menu,
    navigation: Navigation,
    notice: &'static str,
}

struct PresenceWatch {
    circle: Uuid,
    abort: tokio::task::AbortHandle,
}

impl Drop for PresenceWatch {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

pub(crate) struct Panel {
    authority: CircleAuthority,
    workspace: PathBuf,
    menus: Vec<Menu>,
    form: Option<Form>,
    confirmation: Option<(&'static str, Change)>,
    request: Option<(u64, bool)>,
    status: String,
    presence: Option<PresenceWatch>,
    presence_dirty: bool,
}

pub(crate) fn slash_open(
    ctx: &mut slash_commands::CommandContext<'_>,
    prompt: &str,
    args: &str,
) -> bool {
    let tab = &mut ctx.tabs[ctx.active_tab];
    clear_submitted_command(&mut tab.app, prompt);
    open(tab, args, ctx.event_tx);
    true
}

fn open(tab: &mut Tab, args: &str, events: &mpsc::UnboundedSender<(usize, UiEvent)>) {
    let args = args.trim();
    let (relay, file) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let file = file.trim().trim_matches('"');
    let authority = match CircleAuthority::new(
        (!relay.is_empty()).then_some(relay),
        (!file.is_empty()).then(|| PathBuf::from(file)),
    ) {
        Ok(authority) => authority,
        Err(error) => {
            tab.app.status = format!("{error:#}");
            return;
        }
    };
    tab.app.circle_authority = Some(authority.clone());
    tab.app.host_picker = None;
    open_panel(tab, authority, Screen::Circles, events);
}

pub(super) fn authority(app: &App) -> Result<CircleAuthority> {
    match &app.circle_authority {
        Some(authority) => Ok(authority.clone()),
        None => CircleAuthority::new(None, None),
    }
}

pub(super) fn open_device(
    tab: &mut Tab,
    device: Device,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    match authority(&tab.app) {
        Ok(authority) => open_panel(tab, authority, Screen::Device(device), events),
        Err(error) => tab.app.status = format!("{error:#}"),
    }
}

fn open_panel(
    tab: &mut Tab,
    authority: CircleAuthority,
    screen: Screen,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let workspace = tab
        .local_resources
        .as_ref()
        .map(|local| local.directory.clone())
        .map_or_else(env::current_dir, Ok);
    let workspace = match workspace {
        Ok(workspace) => workspace,
        Err(error) => {
            tab.app.status = format!("{error:#}");
            return;
        }
    };
    tab.app.feedback_focused = false;
    let title = match &screen {
        Screen::Device(device) => device.title(),
        _ => "Device circles".into(),
    };
    let mut menu = Menu::new(screen.clone(), title);
    menu.row("Refresh", Choice::Refresh);
    let mut panel = Panel {
        authority,
        workspace,
        menus: vec![menu],
        form: None,
        confirmation: None,
        request: None,
        status: String::new(),
        presence: None,
        presence_dirty: false,
    };
    panel.request(Request::Load(screen), Navigation::Replace, tab.id, events);
    tab.app.shared_circles = Some(Box::new(panel));
}

impl Panel {
    fn menu(&self) -> &Menu {
        self.menus.last().expect("the circle panel has a root menu")
    }

    fn menu_mut(&mut self) -> &mut Menu {
        self.menus
            .last_mut()
            .expect("the circle panel has a root menu")
    }

    pub(crate) fn paste_target(&self) -> Option<(u64, usize)> {
        let form = self.form.as_ref().filter(|_| self.request.is_none())?;
        Some((form.id, form.selected))
    }

    pub(crate) fn paste(&mut self, text: &str) {
        if self.request.is_none()
            && let Some(form) = &mut self.form
        {
            let field = &mut form.fields[form.selected];
            let text = normalize_bracketed_paste(text);
            if field.multiline {
                field.text.insert(&sanitize_terminal_text(&text));
            } else {
                field.text.insert(&sanitize_single_line(&text));
            }
        }
    }

    pub(crate) fn report_copy(&mut self, status: &str) {
        self.status = sanitize_single_line(status);
    }

    fn watch_presence(&mut self, tab: usize, events: &mpsc::UnboundedSender<(usize, UiEvent)>) {
        let circle = match &self.menu().screen {
            Screen::Circle { circle, .. } | Screen::AddDevice { circle, .. } => Some(circle.id),
            Screen::Device(device) => Some(device.circle.id),
            _ => None,
        };
        if self.presence.as_ref().map(|watch| watch.circle) == circle {
            return;
        }
        self.presence_dirty = false;
        self.presence = circle.map(|circle| {
            let authority = self.authority.clone();
            let events = events.clone();
            let task = tokio::spawn(async move {
                loop {
                    if let Ok(client) = authority.connect().await
                        && let Ok(mut stream) = client.events(circle).await
                    {
                        while matches!(stream.next().await, Ok(true)) {
                            if events
                                .send((tab, UiEvent::CirclePresenceChanged(circle)))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            });
            PresenceWatch {
                circle,
                abort: task.abort_handle(),
            }
        });
    }

    fn refresh_presence(&mut self, tab: usize, events: &mpsc::UnboundedSender<(usize, UiEvent)>) {
        if self.presence_dirty
            && self.request.is_none()
            && self.form.is_none()
            && self.confirmation.is_none()
        {
            self.presence_dirty = false;
            self.request(
                Request::Load(self.menu().screen.clone()),
                Navigation::Replace,
                tab,
                events,
            );
        }
    }

    fn request(
        &mut self,
        action: Request,
        navigation: Navigation,
        tab: usize,
        events: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        self.request = Some((request, matches!(action, Request::Load(_))));
        self.status = match action {
            Request::Load(_) => "Loading…",
            Request::Apply(_) => "Updating…",
        }
        .to_owned();
        let authority = self.authority.clone();
        let workspace = self.workspace.clone();
        let events = events.clone();
        tokio::spawn(async move {
            let result = run_request(action, navigation, &authority, &workspace)
                .await
                .map_err(|error| format!("{error:#}"));
            let _ = events.send((tab, UiEvent::SharedCircles(request, Box::new(result))));
        });
    }
}

pub(crate) fn presence_changed(
    tab: &mut Tab,
    circle: Uuid,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    if let Some(panel) = &mut tab.app.shared_circles
        && panel
            .presence
            .as_ref()
            .is_some_and(|watch| watch.circle == circle)
    {
        panel.presence_dirty = true;
        panel.refresh_presence(tab.id, events);
    }
}

pub(crate) fn deliver(
    tab: &mut Tab,
    request: u64,
    result: Result<Completion, String>,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let Some(panel) = tab
        .app
        .shared_circles
        .as_mut()
        .filter(|panel| panel.request.is_some_and(|(pending, _)| pending == request))
    else {
        return;
    };
    panel.request = None;
    panel.confirmation = None;
    match result {
        Ok(Completion {
            mut menu,
            navigation,
            notice,
        }) => {
            panel.form = None;
            match navigation {
                Navigation::Push => panel.menus.push(menu),
                Navigation::Replace => {
                    let previous = panel.menu_mut();
                    menu.selected = previous.selected.min(menu.rows.len().saturating_sub(1));
                    *previous = menu;
                }
                Navigation::Root => panel.menus = vec![menu],
                Navigation::Parent => {
                    if panel.menus.len() > 1 {
                        panel.menus.pop();
                    }
                    *panel.menu_mut() = menu;
                }
            }
            panel.status = notice.to_owned();
        }
        Err(error) => {
            panel.status = sanitize_single_line(&error);
        }
    }
    panel.watch_presence(tab.id, events);
    panel.refresh_presence(tab.id, events);
}

pub(crate) fn dispatch(
    tab: &mut Tab,
    event: &Event,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> bool {
    let Some(panel) = &mut tab.app.shared_circles else {
        return false;
    };
    let Event::Key(key) = event else {
        if let Event::Paste(text) = event {
            panel.paste(text);
        }
        return matches!(event, Event::Mouse(_) | Event::Paste(_));
    };
    if key.kind == KeyEventKind::Release {
        return true;
    }
    let keymap = tab.app.keymap.current();
    if keymap.matches(key, keymap::CLIPBOARD_PASTE_IMAGE) && panel.paste_target().is_some() {
        request_clipboard_paste(&mut tab.app, tab.id, events);
        return true;
    }
    let back = keymap.matches(key, keymap::SELECT_CANCEL);
    let enter = keymap.matches(key, keymap::SELECT_CONFIRM);
    if let Some((_, can_back)) = panel.request {
        if back && can_back {
            panel.request = None;
            panel.status.clear();
            if panel.menus.len() == 1 {
                tab.app.shared_circles = None;
            }
        }
        return true;
    }
    let mut request = None;
    if panel.confirmation.is_some() {
        if back {
            panel.confirmation = None;
        } else if enter && let Some((_, change)) = panel.confirmation.take() {
            request = Some((Request::Apply(change), Navigation::Replace));
        }
    } else if let Some(form) = &mut panel.form {
        if back {
            panel.form = None;
            panel.status.clear();
        } else if keymap.matches(key, keymap::INPUT_TAB) {
            form.selected = (form.selected + 1) % form.fields.len();
        } else if enter {
            if form.selected + 1 < form.fields.len() {
                form.selected += 1;
            } else {
                match form.change() {
                    Ok(change @ Change::Publish { paths: None, .. })
                        if matches!(
                            form.edit,
                            Edit::Publish {
                                member_count,
                                ..
                            } if member_count > 1
                        ) =>
                    {
                        panel.confirmation = Some((
                            "Other members in this circle will be able to access all default folders allowed on this device. Add device?",
                            change,
                        ));
                    }
                    Ok(change) => request = Some((Request::Apply(change), Navigation::Replace)),
                    Err(error) => panel.status = error.to_string(),
                }
            }
        } else {
            form.edit_key(*key, &keymap);
        }
    } else if back {
        if panel.menus.len() == 1 {
            tab.app.shared_circles = None;
        } else {
            panel.menus.pop();
            panel.status.clear();
            panel.watch_presence(tab.id, events);
        }
        return true;
    } else if keymap.matches(key, keymap::SELECT_UP) {
        let menu = panel.menu_mut();
        menu.selected = menu.selected.saturating_sub(1);
    } else if keymap.matches(key, keymap::SELECT_DOWN) {
        let menu = panel.menu_mut();
        menu.selected = (menu.selected + 1).min(menu.rows.len().saturating_sub(1));
    } else if keymap.matches(key, keymap::SELECT_PAGE_UP) {
        let menu = panel.menu_mut();
        if matches!(menu.screen, Screen::Task { .. }) {
            menu.scroll = menu.scroll.saturating_sub(4);
        } else {
            menu.selected = menu.selected.saturating_sub(8);
        }
    } else if keymap.matches(key, keymap::SELECT_PAGE_DOWN) {
        let menu = panel.menu_mut();
        if matches!(menu.screen, Screen::Task { .. }) {
            menu.scroll = menu.scroll.saturating_add(4);
        } else {
            menu.selected = (menu.selected + 8).min(menu.rows.len().saturating_sub(1));
        }
    } else if enter {
        let menu = panel.menu();
        if let Some(row) = menu.rows.get(menu.selected) {
            match &row.choice {
                Choice::Open(screen) => {
                    request = Some((Request::Load(screen.clone()), Navigation::Push))
                }
                Choice::Edit(edit) => panel.form = Some(Form::new(edit.clone(), &panel.workspace)),
                Choice::Confirm(label, change) => {
                    panel.confirmation = Some((label, change.clone()))
                }
                Choice::Copy(label, text) => {
                    let text = text.clone();
                    spawn_clipboard_copy(
                        events,
                        tab.id,
                        text,
                        false,
                        ClipboardCopySource::SharedCircle(label),
                    );
                    panel.status = format!("Copy requested for {label}");
                }
                Choice::Refresh => {
                    request = Some((Request::Load(menu.screen.clone()), Navigation::Replace))
                }
            }
        }
    }
    if let Some((request, navigation)) = request {
        panel.request(request, navigation, tab.id, events);
    } else {
        panel.refresh_presence(tab.id, events);
    }
    true
}

impl Form {
    fn new(edit: Edit, workspace: &Path) -> Self {
        let field = |label, text: String, multiline| Field {
            label,
            text: LineEditor::at_end(text),
            multiline,
        };
        let (title, fields) = match &edit {
            Edit::Create => (
                "Create circle",
                vec![field("Circle name", String::new(), false)],
            ),
            Edit::Join => (
                "Join circle",
                vec![field("Invitation code", String::new(), false)],
            ),
            Edit::RelayWorkspaces { paths, .. } => (
                "Device default folders",
                vec![field(
                    "Default allowed folders · one path per line",
                    paths.clone(),
                    true,
                )],
            ),
            Edit::Publish {
                follow_relay_workspaces,
                ..
            } => {
                let mut fields = vec![field(
                    "Device name",
                    gethostname::gethostname().to_string_lossy().into_owned(),
                    false,
                )];
                if !follow_relay_workspaces {
                    fields.push(field(
                        "Folders to share · one path per line",
                        workspace.display().to_string(),
                        true,
                    ));
                }
                ("Add this device", fields)
            }
            Edit::Run { .. } => (
                "Run remote task",
                vec![field("Prompt", String::new(), true)],
            ),
        };
        let task_id = matches!(edit, Edit::Run { .. }).then(Uuid::new_v4);
        Self {
            id: NEXT_REQUEST.fetch_add(1, Ordering::Relaxed),
            title,
            fields,
            selected: 0,
            edit,
            task_id,
        }
    }

    fn change(&self) -> Result<Change> {
        let first = self.fields[0].text.trim();
        ensure!(
            !first.is_empty() || matches!(self.edit, Edit::RelayWorkspaces { .. }),
            "Enter {}",
            self.fields[0].label.to_lowercase()
        );
        Ok(match &self.edit {
            Edit::Create => Change::Create(first.to_owned()),
            Edit::Join => Change::Join(first.to_owned()),
            Edit::RelayWorkspaces { return_to, .. } => Change::SetRelayWorkspaces {
                paths: first.to_owned(),
                return_to: return_to.clone(),
            },
            Edit::Publish {
                circle,
                account,
                follow_relay_workspaces,
                ..
            } => {
                let paths = if *follow_relay_workspaces {
                    None
                } else {
                    let paths = self.fields[1].text.trim();
                    ensure!(!paths.is_empty(), "Enter at least one folder path");
                    Some(paths.to_owned())
                };
                Change::Publish {
                    circle: circle.clone(),
                    account: *account,
                    name: first.to_owned(),
                    paths,
                }
            }
            Edit::Run { device, workspace } => Change::Task {
                device: device.clone(),
                operation: CircleTaskRequest::Run {
                    workspace_id: *workspace,
                    task_id: self.task_id.expect("the task form owns a task ID"),
                    prompt: first.to_owned(),
                },
            },
        })
    }

    fn edit_key(&mut self, key: KeyEvent, keymap: &keymap::Keymap) {
        let field = &mut self.fields[self.selected];
        let text = &mut field.text;
        if field.multiline && keymap.matches(&key, keymap::INPUT_NEW_LINE) {
            text.insert("\n");
        } else if keymap.matches(&key, keymap::EDITOR_CURSOR_LEFT) {
            text.move_left();
        } else if keymap.matches(&key, keymap::EDITOR_CURSOR_RIGHT) {
            text.move_right();
        } else if keymap.matches(&key, keymap::EDITOR_CURSOR_LINE_START) {
            text.set_cursor(0);
        } else if keymap.matches(&key, keymap::EDITOR_CURSOR_LINE_END) {
            text.set_cursor(usize::MAX);
        } else if keymap.matches(&key, keymap::EDITOR_DELETE_CHAR_BACKWARD) {
            text.delete_backward();
        } else if keymap.matches(&key, keymap::EDITOR_DELETE_CHAR_FORWARD) {
            text.delete_forward();
        } else if let KeyCode::Char(ch) = key.code
            && !ch.is_control()
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            text.insert(ch.encode_utf8(&mut [0; 4]));
        }
    }
}

async fn run_request(
    request: Request,
    navigation: Navigation,
    authority: &CircleAuthority,
    workspace: &Path,
) -> Result<Completion> {
    let client = authority.connect().await?;
    let change = match request {
        Request::Load(screen) => {
            return Ok(Completion {
                menu: menus::load(screen, &client, workspace).await?,
                navigation,
                notice: "",
            });
        }
        Request::Apply(change) => change,
    };
    let root = "circles";
    let (next, navigation, notice) = match change {
        Change::Create(name) => {
            client
                .request(Method::POST, &[root], Some(json!({ "name": name })))
                .await?;
            (Screen::Circles, Navigation::Root, "Circle created")
        }
        Change::Join(invitation) => {
            client
                .request(
                    Method::POST,
                    &[root, "join"],
                    Some(json!({ "invitation": invitation })),
                )
                .await?;
            (Screen::Circles, Navigation::Root, "Joined circle")
        }
        Change::SetRelayWorkspaces { paths, return_to } => {
            let core = crate::cli::start_circle_core(workspace).await?;
            relay_workspace_settings(&core, Some(publication_paths(workspace, &paths)?)).await?;
            (*return_to, Navigation::Replace, "Default folders saved")
        }
        Change::Invite(circle) => {
            let value = client.invite(circle, None).await?;
            let code = value["invitation"]
                .as_str()
                .context("Relay did not return an invitation")?;
            (
                Screen::Invitation(code.to_owned()),
                Navigation::Push,
                "Invitation created",
            )
        }
        Change::Remove {
            circle,
            account,
            member,
        } => {
            client
                .request(
                    Method::DELETE,
                    &[root, &circle.id.to_string(), "members", &member.to_string()],
                    None,
                )
                .await?;
            if account == member {
                (Screen::Circles, Navigation::Root, "Left circle")
            } else {
                (
                    Screen::Circle { circle, account },
                    Navigation::Parent,
                    "Removed member",
                )
            }
        }
        Change::Publish {
            circle,
            account,
            name,
            paths,
        } => {
            let workspaces = paths
                .as_deref()
                .map(|paths| publication_paths(workspace, paths))
                .transpose()?
                .unwrap_or(Value::Null);
            let core = crate::cli::start_circle_core(workspace).await?;
            client
                .publish(&core, circle.id, &name, workspaces, Some(authority))
                .await?;
            (
                Screen::Circle { circle, account },
                Navigation::Parent,
                "Device added to circle",
            )
        }
        Change::Withdraw(device) => {
            client
                .request(
                    Method::DELETE,
                    &[
                        root,
                        &device.circle.id.to_string(),
                        "devices",
                        &device.info.host_id,
                    ],
                    None,
                )
                .await?;
            (
                Screen::Circle {
                    circle: device.circle,
                    account: device.account,
                },
                Navigation::Parent,
                "Device withdrawn",
            )
        }
        Change::Task { device, operation } => {
            let core = crate::cli::start_circle_core(workspace).await?;
            let value = client
                .device_request(&core, device.circle.id, &device.info.host_id, &operation)
                .await?;
            let task: SharedCircleTask = serde_json::from_value(value)?;
            let (navigation, notice) = match operation {
                CircleTaskRequest::Run { .. } => (Navigation::Push, "Task submitted"),
                _ => (Navigation::Replace, "Task canceled"),
            };
            return Ok(Completion {
                menu: menus::task_menu(device, task),
                navigation,
                notice,
            });
        }
    };
    let menu = menus::load(next.clone(), &client, workspace)
        .await
        .unwrap_or_else(|error| {
            let mut menu = Menu::new(next, "Device circles");
            menu.details.push(format!("Could not reload: {error:#}"));
            menu.row("Refresh", Choice::Refresh);
            menu
        });
    Ok(Completion {
        menu,
        navigation,
        notice,
    })
}

fn publication_paths(base: &Path, input: &str) -> Result<Value> {
    let paths = input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let path = base.join(line.trim_matches('"'));
            crate::runtime::workspace_trust::resolve_workspace(&path)
                .with_context(|| format!("open workspace {}", path.display()))
        })
        .collect::<Result<BTreeSet<_>>>()?;
    ensure!(paths.len() <= 64, "Choose up to 64 directories");
    let selections = paths
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| name.len() <= 128 && !name.chars().any(char::is_control))
                .unwrap_or("Workspace");
            let path = path.to_str().context("Workspace directory must be UTF-8")?;
            Ok(json!({ "name": name, "path": path }))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Value::Array(selections))
}

pub(crate) fn draw(app: &App, frame: &mut Frame<'_>) {
    let Some(panel) = &app.shared_circles else {
        return;
    };
    let bounds = draw::frame_viewport(frame.area());
    let width = bounds.width.min(94);
    let height = bounds.height.min(25);
    if width < 4 || height < 4 {
        return;
    }
    let area = Rect::new(
        bounds.x + (bounds.width - width) / 2,
        bounds.y + (bounds.height - height) / 2,
        width,
        height,
    );
    let title = panel
        .form
        .as_ref()
        .map_or(panel.menu().title.as_str(), |form| form.title);
    let block = Block::bordered()
        .title(format!(" {} ", sanitize_single_line(title)))
        .border_style(theme::style(Some("accent"), None));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let keys = app.keymap.current();
    let key = |action| {
        keys.action_keys(action)
            .into_iter()
            .next()
            .unwrap_or_else(|| "unbound".to_owned())
    };
    let enter = key(keymap::SELECT_CONFIRM);
    let back = key(keymap::SELECT_CANCEL);
    let footer = if panel.confirmation.is_some() {
        format!("{back} Keep · {enter} Confirm")
    } else if let Some(form) = &panel.form {
        let mut footer = format!("{back} Back · {enter} Continue");
        if form.fields.len() > 1 {
            footer.push_str(&format!(" · {} Next field", key(keymap::INPUT_TAB)));
        }
        if form.fields[form.selected].multiline {
            footer.push_str(&format!(" · {} New line", key(keymap::INPUT_NEW_LINE)));
        }
        footer
    } else if panel.menu().rows.is_empty() {
        format!("{back} Back")
    } else {
        format!(
            "{back} Back · {enter} Open · {}/{} Select",
            key(keymap::SELECT_UP),
            key(keymap::SELECT_DOWN)
        )
    };
    let footer_style = theme::style(Some("muted"), None);
    let content = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(2),
    );
    if inner.height >= 2 {
        frame.render_widget(
            Paragraph::new(panel.status.as_str()),
            Rect::new(inner.x, inner.bottom() - 2, inner.width, 1),
        );
        frame.render_widget(
            Paragraph::new(footer).style(footer_style),
            Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        );
    }
    if let Some((label, _)) = panel.confirmation {
        frame.render_widget(Paragraph::new(label).wrap(Wrap { trim: true }), content);
    } else if let Some(form) = &panel.form {
        let mut lines = Vec::new();
        if let Edit::Publish {
            follow_relay_workspaces,
            ..
        } = form.edit
        {
            let hint = if follow_relay_workspaces {
                "Uses this device's default allowed folders and updates automatically."
            } else {
                "Replaces the folders shared by this device in this circle."
            };
            lines.push(Line::styled(hint, footer_style));
        }
        for (index, field) in form.fields.iter().enumerate() {
            let active = index == form.selected;
            let style = theme::style(Some(if active { "accent" } else { "text" }), None);
            lines.push(Line::styled(
                format!("{} {}", if active { "›" } else { " " }, field.label),
                style,
            ));
            let start = if active {
                field.text.cursor.saturating_sub(200)
            } else {
                0
            };
            let mut text = String::new();
            for (index, grapheme) in field.text.graphemes(true).enumerate().skip(start).take(400) {
                if active && index == field.text.cursor {
                    text.push('▏');
                }
                text.push_str(grapheme);
            }
            if active && field.text.cursor == field.text.graphemes(true).count() {
                text.push('▏');
            }
            lines.extend(
                sanitize_terminal_text(&text)
                    .split('\n')
                    .map(|line| Line::from(format!("  {line}"))),
            );
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), content);
    } else {
        let menu = panel.menu();
        let detail: Vec<_> = menu
            .details
            .iter()
            .flat_map(|text| {
                sanitize_terminal_text(text)
                    .split('\n')
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .map(Line::from)
            .collect();
        let detail = widgets::text::wrap_lines(&detail, usize::from(content.width));
        let detail_height = detail.len().min(usize::from(content.height / 2));
        if detail_height > 0 {
            let scroll = usize::from(menu.scroll).min(detail.len() - detail_height);
            frame.render_widget(
                Paragraph::new(
                    detail
                        .into_iter()
                        .skip(scroll)
                        .take(detail_height)
                        .collect::<Vec<_>>(),
                ),
                Rect::new(content.x, content.y, content.width, detail_height as u16),
            );
        }
        let rows = menu
            .rows
            .iter()
            .map(|row| ListItem::new(sanitize_single_line(&row.text)));
        let list = List::new(rows)
            .highlight_symbol("› ")
            .highlight_style(theme::style(Some("accent"), None));
        let mut state =
            ListState::default().with_selected((!menu.rows.is_empty()).then_some(menu.selected));
        frame.render_stateful_widget(
            list,
            Rect::new(
                content.x,
                content.y + detail_height as u16,
                content.width,
                content.height.saturating_sub(detail_height as u16),
            ),
            &mut state,
        );
    }
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;

    use super::*;

    #[tokio::test]
    async fn shared_circle_home_displays_the_oauth_username() {
        use axum::{Json, Router, routing::get};
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

        let account = Uuid::new_v4();
        let circle = Uuid::new_v4();
        let router = Router::new().route(
            "/circles",
            get(move || async move {
                Json(json!({
                    "accountId": account,
                    "circles": [{"id": circle, "name": "Team", "ownerAccountId": account}],
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let workspace = tempfile::tempdir().unwrap();
        let token_file = workspace.path().join("access-token");
        let claims = URL_SAFE_NO_PAD.encode(
            br#"{"sub":"oauth-user-id","sid":"oauth-session","preferred_username":"alex"}"#,
        );
        std::fs::write(&token_file, format!("header.{claims}.signature")).unwrap();
        let authority = CircleAuthority::new(Some(&relay), Some(token_file.clone())).unwrap();
        let client = authority.connect().await.unwrap();

        let menu = menus::load(Screen::Circles, &client, workspace.path())
            .await
            .unwrap();
        assert_eq!(menu.details, ["Your username  alex"]);
        assert_eq!(menu.rows[0].text, "Team");
        assert!(
            menu.rows
                .iter()
                .all(|row| !matches!(row.choice, Choice::Copy(..)))
        );

        std::fs::write(token_file, "opaque-access-token").unwrap();
        let client = authority.connect().await.unwrap();
        let menu = menus::load(Screen::Circles, &client, workspace.path())
            .await
            .unwrap();
        assert!(menu.details.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn shared_circle_members_can_invite_remove_the_creator_and_leave() {
        use axum::{
            Json, Router,
            extract::Path as RoutePath,
            http::StatusCode,
            routing::{delete, get, post},
        };

        let circle = Uuid::new_v4();
        let creator = Uuid::new_v4();
        let member = Uuid::new_v4();
        let legacy_member = Uuid::new_v4();
        let (removed_tx, mut removed_rx) = mpsc::unbounded_channel();
        let router = Router::new()
            .route(
                "/circles",
                get(move || async move {
                    Json(json!({
                        "accountId": member,
                        "circles": [{"id": circle, "name": "Team", "ownerAccountId": creator}],
                    }))
                }),
            )
            .route(
                "/circles/{circle}/members",
                get(move || async move {
                    Json(json!([
                        {"accountId": creator, "oauthUserId": "creator-sub", "username": "alex"},
                        {"accountId": member, "oauthUserId": "member-sub", "username": "robin"},
                        {"accountId": legacy_member, "oauthUserId": "legacy-sub"},
                    ]))
                }),
            )
            .route(
                "/circles/{circle}/members/{account}",
                delete(move |RoutePath(ids): RoutePath<(Uuid, Uuid)>| async move {
                    removed_tx.send(ids).unwrap();
                    StatusCode::NO_CONTENT
                }),
            )
            .route(
                "/circles/{circle}/invitations",
                post(move |RoutePath(id): RoutePath<Uuid>| async move {
                    assert_eq!(id, circle);
                    Json(json!({"invitation": "one-use-code"}))
                }),
            )
            .route("/circles/{circle}/devices", get(async || Json(json!([]))))
            .route(
                "/circles/{circle}/tickets",
                post(async || Json(json!({"bearerToken": "test-discovery-ticket"}))),
            )
            .route("/peers", get(async || Json(json!({"peers": []}))));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let workspace = tempfile::tempdir().unwrap();
        let token_file = workspace.path().join("access-token");
        std::fs::write(&token_file, "opaque-access-token").unwrap();
        let authority = CircleAuthority::new(Some(&relay), Some(token_file)).unwrap();
        let client = authority.connect().await.unwrap();
        let home = menus::load(Screen::Circles, &client, workspace.path())
            .await
            .unwrap();
        let Choice::Open(screen) = &home.rows[0].choice else {
            panic!("expected circle details");
        };
        let menu = menus::load(screen.clone(), &client, workspace.path())
            .await
            .unwrap();

        assert!(menu.rows.iter().any(|row| row.text == "Add this device…"));
        assert!(menu.rows.iter().any(|row| row.text == "robin · You"));
        assert!(menu.rows.iter().any(|row| row.text == "Member"));
        let invitation = menu
            .rows
            .iter()
            .find(|row| row.text == "Generate invitation code…")
            .unwrap();
        let leave = menu
            .rows
            .iter()
            .find(|row| row.text == "Leave circle…")
            .unwrap();
        let creator_row = menu.rows.iter().find(|row| row.text == "alex").unwrap();
        let Choice::Open(screen) = &creator_row.choice else {
            panic!("expected member details");
        };
        let details = menus::load(screen.clone(), &client, workspace.path())
            .await
            .unwrap();
        assert_eq!(details.details, ["Username  alex"]);
        let apply = async |row: &Row| {
            let Choice::Confirm(_, change) = &row.choice else {
                panic!("expected a confirmation for {}", row.text);
            };
            run_request(
                Request::Apply(change.clone()),
                Navigation::Push,
                &authority,
                workspace.path(),
            )
            .await
            .unwrap()
        };

        let invitation = apply(invitation).await;
        assert!(
            matches!(&invitation.menu.screen, Screen::Invitation(code) if code == "one-use-code")
        );
        let removed = apply(&details.rows[0]).await;
        assert!(matches!(removed.navigation, Navigation::Parent));
        assert_eq!(removed_rx.try_recv().unwrap(), (circle, creator));
        let left = apply(leave).await;
        assert!(matches!(left.navigation, Navigation::Root));
        assert_eq!(removed_rx.try_recv().unwrap(), (circle, member));
        server.abort();
    }

    #[test]
    fn shared_circle_task_draft_uses_one_id_per_form() {
        let account = Uuid::new_v4();
        let device = Device {
            circle: CircleSummary {
                id: Uuid::new_v4(),
                name: "Team".to_owned(),
            },
            account,
            info: CircleDevice {
                host_id: "a".repeat(64),
                name: "Build host".to_owned(),
                owner_account_id: account,
                online: true,
                workspace_ids: None,
            },
        };
        let edit = Edit::Run {
            device,
            workspace: Uuid::new_v4(),
        };
        let mut form = Form::new(edit.clone(), Path::new("."));
        let mut next_form = Form::new(edit, Path::new("."));
        let task_id = |form: &Form| match form.change().unwrap() {
            Change::Task {
                operation:
                    CircleTaskRequest::Run {
                        task_id, prompt, ..
                    },
                ..
            } => {
                assert_eq!(prompt, "Check logs");
                task_id
            }
            _ => panic!("expected a task submission"),
        };
        form.fields[0].text.insert("Check logs");
        next_form.fields[0].text.insert("Check logs");
        assert_eq!(task_id(&form), task_id(&form));
        assert_ne!(task_id(&form), task_id(&next_form));
    }

    #[test]
    fn shared_circle_panel_keeps_selection_visible_in_a_short_terminal() {
        widgets::init_test_theme();
        let mut app = App::new("test", None, "test", String::new(), None);
        let mut menu = Menu::new(Screen::Circles, "Device circles");
        menu.details.push("Your username".into());
        for index in 0..18 {
            menu.row(format!("Circle {index}"), Choice::Refresh);
        }
        menu.selected = menu.rows.len() - 1;
        app.shared_circles = Some(Box::new(Panel {
            authority: CircleAuthority::new(None, None).unwrap(),
            workspace: PathBuf::from("."),
            menus: vec![menu],
            form: None,
            confirmation: None,
            request: None,
            status: String::new(),
            presence: None,
            presence_dirty: false,
        }));
        let mut terminal = Terminal::new(TestBackend::new(48, 11)).unwrap();
        terminal.draw(|frame| draw(&app, frame)).unwrap();
        let content = terminal.backend().buffer().content();
        let painted: String = content.iter().map(|cell| cell.symbol()).collect();
        assert!(painted.contains("Device circles"));
        assert!(painted.contains("› Circle 17"));
        assert!(painted.contains("Back"));
    }

    #[test]
    fn add_device_menu_adapts_to_device_default_folders() {
        let account = Uuid::new_v4();
        let circle = CircleSummary {
            id: Uuid::new_v4(),
            name: "Dev".to_owned(),
        };
        let unset = menus::build_add_device_menu(circle.clone(), account, 1, None, Path::new("."));
        assert_eq!(
            unset
                .rows
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            [
                "Choose folders for this circle…",
                "Set device default folders first…",
            ]
        );

        let configured = menus::build_add_device_menu(
            circle.clone(),
            account,
            2,
            Some(vec![
                crate::protocol::shared_circle::SharedWorkspacePublication {
                    id: Uuid::new_v4(),
                    name: "app".to_owned(),
                    path: "/work/app".to_owned(),
                },
                crate::protocol::shared_circle::SharedWorkspacePublication {
                    id: Uuid::new_v4(),
                    name: "relay".to_owned(),
                    path: "/work/relay".to_owned(),
                },
            ]),
            Path::new("."),
        );
        assert_eq!(
            configured
                .rows
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            [
                "Use device default (2 folders)…",
                "Choose specific folders for this circle…",
                "Edit device default folders…",
            ]
        );

        let paused = menus::build_add_device_menu(circle, account, 1, Some(vec![]), Path::new("."));
        assert_eq!(paused.rows[0].text, "Edit device default folders…");
    }
}
