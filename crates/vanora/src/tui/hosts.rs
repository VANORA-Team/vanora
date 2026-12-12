//! Named Vanora server connections available to the terminal frontend.

use std::{collections::BTreeMap, future::Future, pin::Pin, time::Duration};

use crate::client::{
    LanHostCredentials, LanPairingInvitation, RemoteServerHttpError,
    devices::{Device, RemoteSwitches, pair_device, saved_devices},
    relay::{
        RelayHostCredentials, RelayInvitation, RelayPairingDecision, RelayPendingDevice,
        RelaySettings,
    },
};
use crate::protocol::lan::INVITE_TTL_SECONDS;
use crate::protocol::workspace::{HostWorkspace, WorkspaceTrustStatus};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use super::{trust_prompt::WorkspaceTrustMode, *};

mod advanced;
pub(crate) mod devices;
pub(crate) mod directory;
pub(crate) use advanced::Advanced;
pub use advanced::RemoteOptions;

pub(crate) type HostProfiles = BTreeMap<String, HostProfile>;
pub type StartHost = fn(
    HostTransport,
    Option<PathBuf>,
) -> Pin<Box<dyn Future<Output = Result<PairingInvite>> + Send>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostTransport {
    Relay,
    Lan,
}

impl HostTransport {
    fn name(self) -> &'static str {
        match self {
            Self::Relay => "Relay",
            Self::Lan => "LAN",
        }
    }

    fn enabled(switches: RemoteSwitches) -> Option<Self> {
        switches.enabled.then_some(if switches.relay {
            Self::Relay
        } else {
            Self::Lan
        })
    }
}

pub enum PairingInvite {
    Relay {
        invitation: RelayInvitation,
        admin: RemoteServerClient,
    },
    Lan(LanPairingInvitation),
}

const REMOTE_PAIR: usize = 2;
pub(crate) const REMOTE_DEVICES: usize = REMOTE_PAIR + 1;
pub(crate) const REMOTE_ADVANCED: usize = REMOTE_DEVICES + 1;

pub(crate) struct HostInvitation {
    transport: HostTransport,
    name: String,
    code: String,
    qr: Option<PairingQr>,
    relay: Option<Box<RelayApproval>>,
}

struct RelayApproval {
    id: String,
    admin: RemoteServerClient,
    pending: Option<RelayPendingDevice>,
    responding: bool,
    _monitor: Option<tokio::sync::watch::Sender<()>>,
}

pub(crate) enum HostPicker {
    List(Box<directory::Picker>),
    RemoteMenu {
        selected: usize,
        switches: RemoteSwitches,
    },
    Switching {
        selected: usize,
    },
    PairedDevices(Box<devices::DeviceList>),
    Advanced(Box<Advanced>),
    Invitation {
        transport: Option<HostTransport>,
        input: String,
    },
    Pairing,
    StartingHost(HostTransport),
    HostError(HostTransport, String),
    ShowInvitation(HostInvitation),
    WorkspaceLoading {
        host: Arc<str>,
    },
    WorkspaceBrowser {
        host: Arc<str>,
        workspace: HostWorkspace,
        selected: usize,
    },
    WorkspacePath {
        host: Arc<str>,
        input: String,
    },
    WorkspaceTrustLoading {
        path: String,
    },
    WorkspaceTrust {
        host: Option<Arc<str>>,
        path: String,
        attached: bool,
        pending: Option<Box<session::PendingRemoteTab>>,
        mode: WorkspaceTrustMode,
        selected: bool,
    },
}

pub(crate) fn open_remote(app: &mut App, selected: usize) {
    match RemoteSwitches::load() {
        Ok(switches) => app.host_picker = Some(HostPicker::RemoteMenu { selected, switches }),
        Err(error) => {
            app.host_picker = None;
            app.report_diagnostic(
                &format!("Could not read Remote settings · {error:#}"),
                Duration::from_secs(5),
            );
        }
    }
}

pub(crate) fn set_switches(
    tab: &mut Tab,
    switches: RemoteSwitches,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let Some(HostPicker::RemoteMenu {
        selected,
        switches: current,
    }) = tab.app.host_picker
    else {
        return;
    };
    tab.app.host_picker = Some(HostPicker::Switching { selected });
    let directory = tab
        .local_resources
        .as_ref()
        .map(|local| local.directory.clone());
    let id = tab.id;
    let events = events.clone();
    tokio::spawn(async move {
        let result = async {
            let saved = RemoteSwitches::load()?;
            anyhow::ensure!(
                saved.enabled == current.enabled && saved.relay == current.relay,
                "Remote settings changed. Review the current settings and try again."
            );
            crate::cli::remote_control::set_remote_switches(switches, directory).await
        }
        .await
        .map_err(|error| format!("{error:#}"));
        let _ = events.send((id, UiEvent::RemoteSwitchesChanged(result)));
    });
}

pub(crate) enum HostWorkspaceAction {
    ReviewCurrent,
    Browse {
        host: Arc<str>,
        path: String,
        create: bool,
    },
    Open {
        host: Arc<str>,
        path: String,
        decision: Option<bool>,
    },
    TrustAttached {
        path: String,
        trusted: bool,
    },
    Resume {
        pending: Box<session::PendingRemoteTab>,
        trusted: bool,
    },
}

pub(crate) fn handle_picker_key(app: &mut App, key: KeyEvent) -> Option<Action> {
    let picker = app.host_picker.as_mut()?;
    if key.code == KeyCode::Esc && !matches!(picker, HostPicker::WorkspaceTrust { .. }) {
        if let HostPicker::PairedDevices(list) = picker {
            if !list.can_select() {
                return Some(list.handle_key(key.code));
            }
            open_remote(app, REMOTE_DEVICES);
        } else if let HostPicker::Advanced(form) = picker {
            if form.interface_picker.take().is_some() {
                return Some(Action::None);
            }
            open_remote(app, REMOTE_ADVANCED);
        } else if matches!(
            picker,
            HostPicker::ShowInvitation(_)
                | HostPicker::Invitation { .. }
                | HostPicker::HostError(..)
        ) {
            open_remote(app, REMOTE_PAIR);
        } else if !matches!(
            picker,
            HostPicker::Pairing
                | HostPicker::Switching { .. }
                | HostPicker::StartingHost(_)
                | HostPicker::WorkspaceLoading { .. }
        ) {
            app.host_picker = None;
        }
        return Some(Action::None);
    }
    if key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !matches!(
            picker,
            HostPicker::Advanced(_)
                | HostPicker::WorkspacePath { .. }
                | HostPicker::WorkspaceTrust { .. }
        )
    {
        return None;
    }
    match picker {
        HostPicker::List(list) => {
            let action = list.handle_key(key.code);
            if matches!(action, Action::OpenHost(_) | Action::HostWorkspace(_)) {
                app.host_picker = None;
            }
            return Some(action);
        }
        HostPicker::RemoteMenu { selected, switches } => match key.code {
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => *selected = (*selected + 1).min(REMOTE_ADVANCED),
            KeyCode::Enter if *selected == 0 => {
                return Some(Action::SetRemoteSwitches(RemoteSwitches {
                    enabled: !switches.enabled,
                    relay: false,
                }));
            }
            KeyCode::Enter if *selected == 1 => {
                if switches.enabled {
                    return Some(Action::SetRemoteSwitches(RemoteSwitches {
                        enabled: true,
                        relay: !switches.relay,
                    }));
                }
                app.set_flash("Turn on Remote first", Duration::from_secs(3));
            }
            KeyCode::Enter if *selected == REMOTE_DEVICES => {
                return Some(Action::OpenPairedDevices);
            }
            KeyCode::Enter if *selected == REMOTE_ADVANCED => {
                app.host_picker = Some(HostPicker::Advanced(Box::new(Advanced::open())));
                app.feedback_focused = false;
            }
            KeyCode::Enter => {
                app.host_picker = Some(HostPicker::Invitation {
                    transport: HostTransport::enabled(*switches),
                    input: String::new(),
                });
            }
            _ => {}
        },
        HostPicker::PairedDevices(list) => return Some(list.handle_key(key.code)),
        HostPicker::Advanced(form) => match key.code {
            _ if form.handle_interface_key(key.code) => {}
            _ if app
                .keymap
                .current()
                .matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) =>
            {
                return Some(Action::PasteClipboard);
            }
            KeyCode::Up | KeyCode::BackTab => {
                form.selected = form.selected.checked_sub(1).unwrap_or(Advanced::SAVE);
            }
            KeyCode::Down | KeyCode::Tab => {
                form.selected = (form.selected + 1) % (Advanced::SAVE + 1)
            }
            KeyCode::Enter if form.selected == Advanced::INTERFACE => form.open_interfaces(),
            KeyCode::Enter => match form.save() {
                Ok(()) => {
                    app.status = "Remote settings saved".into();
                    open_remote(app, REMOTE_ADVANCED);
                    if let Some(HostPicker::RemoteMenu { switches, .. }) = app.host_picker
                        && switches.enabled
                    {
                        return Some(Action::SetRemoteSwitches(switches));
                    }
                }
                Err(error) => form.error = Some(format!("{error:#}")),
            },
            _ if let Some(editor) = form.editor()
                && edit_query_line(
                    editor,
                    &mut app.prompt_kill_ring,
                    &app.keymap.current(),
                    &key,
                ) =>
            {
                form.error = None;
            }
            _ => {}
        },
        HostPicker::Invitation { transport, input } => match key.code {
            _ if app
                .keymap
                .current()
                .matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) =>
            {
                return Some(Action::PasteClipboard);
            }
            KeyCode::Enter if !input.trim().is_empty() => {
                return Some(Action::PairHost(std::mem::take(input)));
            }
            KeyCode::Enter => {
                if let Some(transport) = transport {
                    return Some(Action::StartHost(*transport));
                }
                app.set_flash("Turn on Remote to show a code", Duration::from_secs(3));
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && (ch.is_ascii_graphic() || ch == ' ')
                    && input.len() < 8192 =>
            {
                input.push(ch)
            }
            _ => {}
        },
        HostPicker::ShowInvitation(invitation) => match key.code {
            KeyCode::Char('c' | 'C') => {
                return Some(Action::CopyPairingInvitation(
                    invitation.transport,
                    invitation.code.clone(),
                ));
            }
            KeyCode::Char('r' | 'R') => return Some(Action::StartHost(invitation.transport)),
            KeyCode::Enter | KeyCode::Backspace
                if invitation
                    .relay
                    .as_ref()
                    .is_some_and(|relay| relay.pending.is_some() && !relay.responding) =>
            {
                return Some(Action::DecideRelayPairing(key.code == KeyCode::Enter));
            }
            _ => {}
        },
        HostPicker::HostError(transport, _) if matches!(key.code, KeyCode::Char('r' | 'R')) => {
            return Some(Action::StartHost(*transport));
        }
        HostPicker::HostError(..) => {}
        HostPicker::Pairing | HostPicker::Switching { .. } | HostPicker::StartingHost(_) => {}
        HostPicker::WorkspaceLoading { .. } | HostPicker::WorkspaceTrustLoading { .. } => {}
        HostPicker::WorkspaceBrowser {
            host,
            workspace,
            selected,
        } => {
            let parent_rows = usize::from(workspace.parent.is_some());
            match key.code {
                KeyCode::Up => *selected = selected.saturating_sub(1),
                KeyCode::Down => {
                    *selected = (*selected + 1).min(workspace.directories.len() + parent_rows)
                }
                KeyCode::Char('p' | 'P') => {
                    app.host_picker = Some(HostPicker::WorkspacePath {
                        host: host.clone(),
                        input: String::new(),
                    });
                }
                KeyCode::Enter if *selected == 0 => {
                    let host = host.clone();
                    let path = workspace.path.clone();
                    if workspace.trusted.is_some() {
                        return Some(Action::HostWorkspace(HostWorkspaceAction::Open {
                            host,
                            path,
                            decision: None,
                        }));
                    }
                    app.host_picker = Some(HostPicker::WorkspaceTrust {
                        host: Some(host),
                        path,
                        attached: false,
                        pending: None,
                        mode: WorkspaceTrustMode::Open,
                        selected: false,
                    });
                }
                KeyCode::Enter => {
                    let path = if *selected == 1 && workspace.parent.is_some() {
                        workspace.parent.clone()
                    } else {
                        workspace
                            .directories
                            .get(*selected - parent_rows - 1)
                            .map(|item| item.path.clone())
                    };
                    if let Some(path) = path {
                        return Some(Action::HostWorkspace(HostWorkspaceAction::Browse {
                            host: host.clone(),
                            path,
                            create: false,
                        }));
                    }
                }
                _ => {}
            }
        }
        HostPicker::WorkspacePath { host, input } => match key.code {
            _ if app
                .keymap
                .current()
                .matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) =>
            {
                return Some(Action::PasteClipboard);
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Enter | KeyCode::Char('n')
                if !input.trim().is_empty()
                    && (key.code == KeyCode::Enter
                        || key.modifiers.contains(KeyModifiers::CONTROL)) =>
            {
                return Some(Action::HostWorkspace(HostWorkspaceAction::Browse {
                    host: host.clone(),
                    path: input.trim().to_owned(),
                    create: key.code != KeyCode::Enter,
                }));
            }
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && input.len() < 8192 =>
            {
                input.push(ch);
            }
            _ => {}
        },
        HostPicker::WorkspaceTrust {
            host,
            path,
            attached,
            pending,
            mode,
            selected,
        } => {
            if trust_prompt::workspace_cancel(key) {
                // Cancelling an open-time prompt for an already-attached remote
                // session must explicitly persist restricted mode instead of
                // dismissing the gate while leaving the session active.
                let restrict_path =
                    (*attached && matches!(mode, WorkspaceTrustMode::Open)).then(|| path.clone());
                let had_pending = pending.is_some();
                app.host_picker = None;
                if had_pending {
                    app.search_open = None;
                    app.status.clear();
                }
                return Some(match restrict_path {
                    Some(path) => Action::HostWorkspace(HostWorkspaceAction::TrustAttached {
                        path,
                        trusted: false,
                    }),
                    None => Action::None,
                });
            }
            if let Some(trusted) = trust_prompt::workspace_choice(key, selected) {
                if let Some(pending) = pending.take() {
                    app.host_picker = None;
                    return Some(Action::HostWorkspace(HostWorkspaceAction::Resume {
                        pending,
                        trusted,
                    }));
                }
                let path = path.clone();
                if *attached {
                    let unchanged = matches!(mode, WorkspaceTrustMode::Review(Some(saved)) if *saved == trusted);
                    app.host_picker = None;
                    if !unchanged {
                        return Some(Action::HostWorkspace(HostWorkspaceAction::TrustAttached {
                            path,
                            trusted,
                        }));
                    }
                } else if let Some(host) = host.clone() {
                    return Some(Action::HostWorkspace(HostWorkspaceAction::Open {
                        host,
                        path,
                        decision: Some(trusted),
                    }));
                }
            }
        }
    }
    Some(Action::None)
}

pub(crate) fn handle_picker_paste(app: &mut App, pasted: &str) -> bool {
    let Some(picker) = app.host_picker.as_mut() else {
        return false;
    };
    if let HostPicker::Invitation { input, .. } | HostPicker::WorkspacePath { input, .. } = picker {
        let pasted = pasted.trim();
        if pasted.len() <= 8192 {
            *input = pasted.to_owned();
        } else {
            app.status = "Pairing input is too large".to_owned();
        }
    } else if let HostPicker::Advanced(form) = picker
        && let Some(editor) = form.editor()
    {
        let pasted = pasted.trim();
        if editor.as_str().len().saturating_add(pasted.len()) <= 8192
            && !pasted.chars().any(char::is_control)
        {
            editor.insert(pasted);
            form.error = None;
        } else {
            form.error = Some("Paste a single line of up to 8192 bytes".into());
        }
    }
    true
}

#[derive(Default)]
pub(crate) struct HostPickerRows {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) feedback_rows: Option<std::ops::Range<usize>>,
    pub(crate) mouse_rows: Vec<(usize, PickerMouseRow)>,
}

pub(crate) fn render_picker(app: &App, width: u16, max_rows: usize) -> HostPickerRows {
    use crate::tui::widgets::text;
    let Some(picker) = &app.host_picker else {
        return HostPickerRows::default();
    };
    let width = usize::from(width);
    let row = |token, value: &str| {
        Line::from(text::span(theme::fg(token), text::clip_text(value, width)))
    };
    let mut rows = vec![Line::default(), row("accent", "── Hosts ──")];
    let mut feedback_rows = None;
    let mut mouse_rows = Vec::new();
    match picker {
        HostPicker::List(list) => return list.render(width, max_rows),
        HostPicker::RemoteMenu { selected, switches } => {
            rows[1] = row("accent", "── Remote · This computer ──");
            let labels = [
                if switches.enabled {
                    "Remote    On · LAN"
                } else {
                    "Remote    Off"
                },
                if !switches.enabled {
                    "  Relay   Off · Requires Remote"
                } else if switches.relay {
                    "  Relay   On"
                } else {
                    "  Relay   Off"
                },
                "Pair a device…",
                "My devices…",
                "Advanced…",
            ];
            let menu_rows = labels.len();
            let visible = max_rows.saturating_sub(rows.len() + 1).clamp(1, menu_rows);
            for (index, label) in labels
                .into_iter()
                .enumerate()
                .skip(
                    selected
                        .saturating_sub(visible - 1)
                        .min(menu_rows - visible),
                )
                .take(visible)
            {
                let (token, prefix) = if index == *selected {
                    ("accent", "› ")
                } else {
                    ("text", "  ")
                };
                mouse_rows.push((
                    rows.len(),
                    PickerMouseRow {
                        target: PickerMouseTarget::Remote,
                        item: index,
                        activate: PickerMouseActivate::Immediate,
                    },
                ));
                rows.push(row(token, &format!("{prefix}{label}")));
            }
            let hint = match selected {
                0 if switches.enabled => "Enter turn off access · Pairings and running tasks stay",
                0 => "Enter turn on Remote over LAN · Esc close",
                1 if !switches.enabled => "Turn on Remote first · Esc close",
                1 => "Enter toggle Relay · Choose a Relay URL in Advanced",
                _ => "↑/↓ select · Enter open · Esc close",
            };
            rows.push(row("dim", hint));
        }
        HostPicker::Switching { .. } => rows.push(row("text", "Applying Remote settings…")),
        HostPicker::PairedDevices(list) => return list.render(width, max_rows),
        HostPicker::Advanced(form) if let Some(picker) = &form.interface_picker => {
            rows[1] = row("accent", "── Listen interface ──");
            let total = picker.interfaces.len() + 1;
            let visible = max_rows.saturating_sub(rows.len() + 1).clamp(1, total);
            let first = picker
                .selected
                .saturating_sub(visible - 1)
                .min(total - visible);
            let labels = std::iter::once(advanced::ALL_LAN.to_owned()).chain(
                picker.interfaces.iter().map(|item| {
                    let address = item.address.map_or_else(
                        || "No active private IP".to_owned(),
                        |address| address.to_string(),
                    );
                    format!("{}  {address}", sanitize_single_line(&item.name))
                }),
            );
            for (index, label) in labels.enumerate().skip(first).take(visible) {
                mouse_rows.push((
                    rows.len(),
                    PickerMouseRow {
                        target: PickerMouseTarget::RemoteInterfaces,
                        item: index,
                        activate: PickerMouseActivate::Immediate,
                    },
                ));
                let (token, prefix) = if index == picker.selected {
                    ("accent", "› ")
                } else {
                    ("text", "  ")
                };
                let check = if picker.checked(index) { "[x]" } else { "[ ]" };
                rows.push(row(token, &format!("{prefix}{check} {label}")));
            }
            let hint = if picker.selected == 0 {
                "↑/↓ select · Enter use all LAN interfaces · Esc back"
            } else {
                "↑/↓ select · Enter use only this interface · Esc back"
            };
            rows.push(row("dim", hint));
        }
        HostPicker::Advanced(form) => {
            rows[1] = row("accent", "── Advanced ──");
            let form_rows = Advanced::SAVE + 1;
            let visible = max_rows.saturating_sub(rows.len() + 1).clamp(1, form_rows);
            let first = form
                .selected
                .saturating_sub(visible - 1)
                .min(form_rows - visible);
            for index in first..first + visible {
                mouse_rows.push((
                    rows.len(),
                    PickerMouseRow {
                        target: PickerMouseTarget::RemoteAdvanced,
                        item: index,
                        activate: if index >= Advanced::INTERFACE {
                            PickerMouseActivate::Immediate
                        } else {
                            PickerMouseActivate::FocusField
                        },
                    },
                ));
                let selected = index == form.selected;
                let prefix = if selected { "› " } else { "  " };
                if let Some((label, placeholder, input)) = form.field(index) {
                    let label = format!("{prefix}{label:<15} ");
                    let available = width.saturating_sub(display_width(&label));
                    if selected && available > 0 {
                        let (before, cursor, after) =
                            crate::tui::widgets::overlays::query_line_window(input, available);
                        let mut spans = vec![
                            text::span(theme::fg("accent"), label),
                            text::span(theme::fg("text"), before),
                            text::span(theme::fg("text").add_modifier(Modifier::REVERSED), cursor),
                            text::span(theme::fg("text"), after),
                        ];
                        if input.is_empty() {
                            spans.push(text::span(
                                theme::fg("dim"),
                                text::clip_text(placeholder, available.saturating_sub(1)),
                            ));
                        }
                        rows.push(Line::from(spans));
                    } else {
                        let value = if input.is_empty() {
                            placeholder
                        } else {
                            input.as_str()
                        };
                        rows.push(row(
                            "text",
                            &format!("{label}{}", sanitize_single_line(value)),
                        ));
                    }
                } else if index == Advanced::INTERFACE {
                    rows.push(row(
                        if selected { "accent" } else { "text" },
                        &format!(
                            "{prefix}Listen interface  {}  ▸",
                            sanitize_single_line(&form.listen_label())
                        ),
                    ));
                } else {
                    rows.push(row(
                        if selected { "accent" } else { "text" },
                        &format!("{prefix}Save"),
                    ));
                }
            }
            if let Some(error) = &form.error {
                let first = rows.len();
                rows.extend(
                    text::wrap_lines(&[Line::raw(sanitize_single_line(error))], width)
                        .into_iter()
                        .take(max_rows.saturating_sub(rows.len() + 1).max(1)),
                );
                feedback_rows = Some(first..rows.len());
                if rows.len() < max_rows {
                    rows.push(row("dim", &feedback::inline_selection_hint(app)));
                }
            } else {
                let action = if form.selected == Advanced::INTERFACE {
                    "choose interface"
                } else {
                    "save"
                };
                rows.push(row(
                    "dim",
                    &format!("Tab next · Enter {action} · Esc cancel"),
                ));
            }
        }
        HostPicker::Invitation { transport, input } => {
            rows[1] = row("accent", "── Pair a device ──");
            if input.trim().is_empty() {
                rows.push(row(
                    "text",
                    "Type or paste the other computer’s pairing code",
                ));
                rows.push(row(
                    "dim",
                    if transport.is_some() {
                        "Enter show this computer’s code · Esc back"
                    } else {
                        "Turn on Remote to show this computer’s code · Esc back"
                    },
                ));
            } else {
                if input.len() <= 24
                    && input
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b' '))
                {
                    rows.push(row("text", &format!("Pairing code  {input}")));
                } else {
                    rows.push(row("text", "Invitation ready"));
                }
                rows.push(row("dim", "Enter pair · Backspace edit · Esc cancel"));
            }
        }
        HostPicker::Pairing => rows.push(row("text", "Pairing device…")),
        HostPicker::StartingHost(transport) => rows.push(row(
            "text",
            &format!("Creating pairing code · {}…", transport.name()),
        )),
        HostPicker::HostError(transport, error) => {
            rows.push(row(
                "accent",
                &format!("Could not create {} invitation", transport.name()),
            ));
            let first = rows.len();
            let message = error
                .lines()
                .map(|line| Line::raw(line.to_owned()))
                .collect::<Vec<_>>();
            let available = max_rows.saturating_sub(rows.len() + 1);
            rows.extend(
                text::wrap_lines(&message, width)
                    .into_iter()
                    .take(available),
            );
            feedback_rows = Some(first..rows.len());
            let escape = if app.feedback_focused {
                "deselect"
            } else {
                "close"
            };
            rows.push(row(
                "dim",
                &format!(
                    "{} · R retry · Esc {escape}",
                    feedback::inline_selection_hint(app)
                ),
            ));
        }
        HostPicker::WorkspaceLoading { host } => {
            rows.push(row("text", &format!("Opening workspace on {host}…")));
        }
        HostPicker::WorkspaceBrowser {
            host,
            workspace,
            selected,
        } => {
            rows[1] = row("accent", &format!("── Workspaces on {host} ──"));
            if max_rows > rows.len() + 1 {
                rows.push(row("text", &sanitize_single_line(&workspace.path)));
            }
            let mut items = vec!["Open this workspace"];
            if workspace.parent.is_some() {
                items.push("..");
            }
            items.extend(workspace.directories.iter().map(|item| item.name.as_str()));
            let visible = max_rows.saturating_sub(rows.len()).clamp(1, 6);
            for (index, item) in items
                .into_iter()
                .enumerate()
                .skip(selected.saturating_sub(visible - 1))
                .take(visible)
            {
                let (token, prefix) = if index == *selected {
                    ("accent", "› ")
                } else {
                    ("text", "  ")
                };
                rows.push(row(
                    token,
                    &format!("{prefix}{}", sanitize_single_line(item)),
                ));
            }
            rows.push(row(
                "dim",
                "↑/↓ select · Enter open · P enter absolute path · Esc close",
            ));
        }
        HostPicker::WorkspacePath { host, input } => {
            rows[1] = row("accent", &format!("── Workspace path on {host} ──"));
            rows.push(row("text", &format!("› {}", sanitize_single_line(input))));
            rows.push(row(
                "dim",
                "Enter browse · Ctrl+N create directory · Esc close",
            ));
        }
        HostPicker::WorkspaceTrustLoading { .. } => {
            rows.push(row("text", "Checking workspace trust…"));
        }
        HostPicker::WorkspaceTrust { .. } | HostPicker::ShowInvitation(_) => {
            return HostPickerRows::default();
        }
    }
    rows.push(Line::default());
    HostPickerRows {
        lines: rows,
        feedback_rows,
        mouse_rows,
    }
}

pub(crate) fn review_attached_workspace(app: &mut App, host: Option<Arc<str>>, path: &str) {
    app.host_picker = Some(HostPicker::WorkspaceTrust {
        host,
        path: path.to_owned(),
        attached: true,
        pending: None,
        mode: WorkspaceTrustMode::Open,
        selected: false,
    });
}

pub(crate) fn review_pending_workspace(app: &mut App, pending: Box<session::PendingRemoteTab>) {
    if let Some((host, path)) = pending.workspace_review() {
        app.host_picker = Some(HostPicker::WorkspaceTrust {
            host,
            path: path.to_owned(),
            attached: false,
            pending: Some(pending),
            mode: WorkspaceTrustMode::Open,
            selected: false,
        });
    }
}

pub(crate) fn begin_hosting(
    start_host: StartHost,
    transport: HostTransport,
    requester: &mut Tab,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    requester.app.host_picker = Some(HostPicker::StartingHost(transport));
    let directory = requester
        .local_resources
        .as_ref()
        .map(|local| local.directory.clone());
    let id = requester.id;
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let result = start_host(transport, directory)
            .await
            .map_err(|error| format!("{error:#}"));
        let relay = match &result {
            Ok(PairingInvite::Relay { invitation, admin }) => {
                Some((invitation.id.clone(), admin.clone()))
            }
            _ => None,
        };
        let (monitor, watcher) = match &relay {
            Some(_) => {
                let (monitor, watcher) = tokio::sync::watch::channel(());
                (Some(monitor), Some(watcher))
            }
            None => (None, None),
        };
        if event_tx
            .send((
                id,
                UiEvent::HostInvitationCreated(transport, result, monitor),
            ))
            .is_err()
        {
            return;
        }
        if let Some(((invitation_id, admin), mut watcher)) = relay.zip(watcher) {
            let poll = async {
                let mut previous = None;
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    if let Ok(device) = admin.pending_relay_pairing(Some(&invitation_id)).await
                        && device != previous
                    {
                        previous = device.clone();
                        if event_tx
                            .send((
                                id,
                                UiEvent::RelayPairingPending {
                                    invitation_id: invitation_id.clone(),
                                    device,
                                },
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            };
            tokio::select! {
                _ = watcher.changed() => {}
                _ = tokio::time::timeout(Duration::from_secs(INVITE_TTL_SECONDS), poll) => {}
            }
        }
    });
}

pub(crate) fn finish_hosting(
    app: &mut App,
    transport: HostTransport,
    result: std::result::Result<PairingInvite, String>,
    monitor: Option<tokio::sync::watch::Sender<()>>,
) {
    let invitation = result.map(|pairing| match pairing {
        PairingInvite::Lan(pairing) => {
            let code = pairing.pairing_code.to_string();
            HostInvitation {
                transport: HostTransport::Lan,
                name: pairing.invitation.name,
                qr: PairingQr::new(&code),
                code,
                relay: None,
            }
        }
        PairingInvite::Relay { invitation, admin } => HostInvitation {
            transport: HostTransport::Relay,
            name: invitation.name,
            qr: PairingQr::new(&invitation.code),
            code: invitation.code,
            relay: Some(Box::new(RelayApproval {
                id: invitation.id,
                admin,
                pending: None,
                responding: false,
                _monitor: monitor,
            })),
        },
    });
    match invitation {
        Ok(invitation) => {
            app.status = match invitation.transport {
                HostTransport::Lan => format!("Hosting {} on the local network", invitation.name),
                HostTransport::Relay => format!("Hosting {} on LAN and Relay", invitation.name),
            };
            app.host_picker = Some(HostPicker::ShowInvitation(invitation));
        }
        Err(error) => {
            app.status = format!("Could not create {} invitation", transport.name());
            app.host_picker = Some(HostPicker::HostError(
                transport,
                sanitize_terminal_text(&error),
            ));
        }
    }
}

fn relay_approval(app: &mut App) -> Option<&mut RelayApproval> {
    let Some(HostPicker::ShowInvitation(invite)) = &mut app.host_picker else {
        return None;
    };
    invite.relay.as_deref_mut()
}

pub(crate) fn show_relay_pending(
    app: &mut App,
    invitation_id: String,
    device: Option<RelayPendingDevice>,
) {
    if let Some(relay) = relay_approval(app).filter(|relay| relay.id == invitation_id) {
        relay.pending = device;
    }
}

pub(crate) fn decide_relay_pairing(
    requester: &mut Tab,
    approve: bool,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let Some(relay) = relay_approval(&mut requester.app) else {
        return;
    };
    let Some(device) = relay.pending.as_ref().filter(|_| !relay.responding) else {
        return;
    };
    let request = RelayPairingDecision {
        id: device.id.clone(),
        approve,
    };
    relay.responding = true;
    let id = requester.id;
    let client = relay.admin.clone();
    let invitation_id = relay.id.clone();
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let result = client
            .decide_relay_pairing(&request)
            .await
            .map(|()| approve)
            .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((
            id,
            UiEvent::RelayPairingDecided {
                invitation_id,
                result,
            },
        ));
    });
}

pub(crate) fn finish_relay_decision(
    app: &mut App,
    invitation_id: String,
    result: std::result::Result<bool, String>,
) {
    if let Some(relay) = relay_approval(app).filter(|relay| relay.id == invitation_id) {
        relay.responding = false;
        if result.is_ok() {
            relay.pending = None;
        }
        let status = match result {
            Ok(true) => "Relay device approved".to_owned(),
            Ok(false) => "Relay device declined".to_owned(),
            Err(error) => format!(
                "Could not respond to the Relay device: {}",
                sanitize_terminal_text(&error)
            ),
        };
        app.set_flash(status, Duration::from_secs(4));
    }
}

pub(crate) fn draw_invitation(app: &App, frame: &mut Frame) -> bool {
    let Some(HostPicker::ShowInvitation(invite)) = &app.host_picker else {
        return false;
    };
    use ratatui::style::{Color, Style};
    let area = frame.area();
    paint_line(
        frame,
        0,
        Line::styled(
            format!("Pair a device · {}", sanitize_single_line(&invite.name)),
            theme::fg("accent"),
        ),
    );
    paint_line(
        frame,
        1,
        Line::raw(format!(
            "Single use · Expires after {} minutes",
            INVITE_TTL_SECONDS / 60
        )),
    );
    paint_line(
        frame,
        2,
        Line::styled(
            format!("Pairing code  {}", invite.code),
            theme::fg("accent"),
        ),
    );
    paint_line(
        frame,
        3,
        Line::styled("C copy code · R regenerate · Esc back", theme::fg("dim")),
    );
    if let Some(relay) = &invite.relay
        && let Some(device) = &relay.pending
    {
        // Keep the device and its controls visible even in a short terminal.
        let prompt_row = usize::from(area.height.saturating_sub(2).min(5));
        let name = sanitize_terminal_text(&device.name);
        let fingerprint = device.fingerprint.get(..16).unwrap_or(&device.fingerprint);
        paint_line(
            frame,
            prompt_row,
            Line::raw(format!("Pair with {name} ({fingerprint})?")),
        );
        let controls = if relay.responding {
            "Sending decision…"
        } else {
            "Enter approve · Backspace decline"
        };
        paint_line(
            frame,
            prompt_row + 1,
            Line::styled(controls, theme::fg("dim")),
        );
        paint_flash(frame, app);
        return true;
    }
    let qr_row = 5;
    let qr = invite
        .qr
        .as_ref()
        .and_then(|qr| qr.rows(usize::from(area.width)));
    if let Some(rows) = qr.filter(|rows| rows.len() + qr_row <= usize::from(area.height)) {
        let qr_style = Style::default()
            .fg(Color::Rgb(0, 0, 0))
            .bg(Color::Rgb(255, 255, 255));
        for (offset, row) in rows.into_iter().enumerate() {
            paint_line(frame, qr_row + offset, Line::styled(row, qr_style));
        }
    } else {
        paint_line(
            frame,
            qr_row,
            Line::raw("Enter the pairing code in /remote on the other device."),
        );
    }
    paint_flash(frame, app);
    true
}

pub(crate) struct Hosts {
    profiles: HostProfiles,
    device_aliases: HashMap<String, String>,
    purposes: BTreeMap<String, String>,
    primary_host: Option<Arc<str>>,
    primary_mode: SessionMode,
    modes: HashMap<Option<Arc<str>>, SessionMode>,
    pending: HashSet<(Arc<str>, Arc<str>)>,
    pub(crate) autocomplete: Arc<[PromptAutocompleteItem]>,
}

fn host_purposes_path() -> Result<PathBuf> {
    Ok(user_config_dir()?.join("host-purposes.json"))
}

fn load_host_purposes() -> Result<BTreeMap<String, String>> {
    match File::open(host_purposes_path()?) {
        Ok(file) => serde_json::from_reader(file).context("read Host purposes"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

impl Hosts {
    pub(crate) fn new(profiles: HostProfiles, primary: &Tab, mode: SessionMode) -> Self {
        let autocomplete = autocomplete_items(&profiles, matches!(mode, SessionMode::Local(_)));
        Self {
            device_aliases: profiles
                .iter()
                .filter_map(|(alias, profile)| match profile {
                    HostProfile::Device(device) => Some((alias.clone(), device.host_id.clone())),
                    _ => None,
                })
                .collect(),
            profiles,
            purposes: load_host_purposes().unwrap_or_default(),
            primary_host: primary.host.clone(),
            primary_mode: mode,
            modes: HashMap::new(),
            pending: HashSet::new(),
            autocomplete,
        }
    }

    pub(crate) fn mode(&self, tab: &Tab) -> &SessionMode {
        if tab.host == self.primary_host {
            &self.primary_mode
        } else {
            self.modes.get(&tab.host).unwrap_or(&self.primary_mode)
        }
    }

    pub(crate) fn mode_mut(&mut self, tab: &Tab) -> &mut SessionMode {
        if tab.host == self.primary_host {
            &mut self.primary_mode
        } else {
            self.modes
                .get_mut(&tab.host)
                .unwrap_or(&mut self.primary_mode)
        }
    }

    pub(crate) fn primary(&self) -> &SessionMode {
        &self.primary_mode
    }

    pub(crate) fn client_for(&self, name: &str) -> Result<RemoteServerClient> {
        let profile = self
            .profiles
            .get(name)
            .with_context(|| format!("unknown Host {name:?}"))?;
        if !matches!(profile, HostProfile::Configured(_)) {
            return profile.client(name);
        }
        if self.primary_host.as_deref() == Some(name)
            && let SessionMode::Remote(remote) = &self.primary_mode
        {
            return Ok(remote.client.clone());
        }
        if let Some(SessionMode::Remote(remote)) = self.modes.get(&Some(Arc::from(name))) {
            return Ok(remote.client.clone());
        }
        profile.client(name)
    }

    pub(crate) fn purpose(&self, name: &str) -> Option<&str> {
        self.purposes.get(name).map(String::as_str)
    }

    pub(crate) fn set_purpose(&mut self, name: &str, purpose: &str) -> Result<()> {
        anyhow::ensure!(self.profiles.contains_key(name), "unknown Host {name:?}");
        anyhow::ensure!(
            purpose.len() <= 240,
            "Host purpose must be at most 240 bytes"
        );
        let path = host_purposes_path()?;
        let parent = path.parent().context("missing Host purpose directory")?;
        std::fs::create_dir_all(parent)?;
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        let mut purposes = load_host_purposes()?;
        if purpose.is_empty() {
            purposes.remove(name);
        } else {
            purposes.insert(name.to_owned(), purpose.to_owned());
        }
        let temporary = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(temporary.as_file(), &purposes)?;
        temporary.as_file().sync_all()?;
        temporary.persist(path)?;
        self.purposes = purposes;
        Ok(())
    }

    pub(crate) async fn open(
        &mut self,
        name: String,
        tabs: &mut Vec<Tab>,
        active: &mut usize,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        if name.is_empty() {
            let tab = &mut tabs[*active];
            tab.app.cancel_prompt_autocomplete();
            let can_review = tab.local_resources.is_some()
                || (tab.remote_workspace.is_some()
                    && matches!(self.mode(tab), SessionMode::Remote(remote)
                    if remote.access.session_id().is_none()));
            let mut list = directory::Picker::new(
                self.autocomplete.iter().map(|item| item.value.clone()),
                can_review,
            );
            list.refresh(self, tab.id, event_tx);
            tab.app.host_picker = Some(HostPicker::List(Box::new(list)));
            return;
        }
        let (name, path) = name
            .split_once(char::is_whitespace)
            .map_or((name.as_str(), None), |(name, path)| {
                (name, Some(path.trim()))
            });
        if name == "local" && matches!(self.primary(), SessionMode::Local(_)) {
            if let Some(selected) = tabs.iter().position(|tab| {
                tab.app.state != RunState::Unavailable && tab.remote_session_id.is_none()
            }) {
                *active = selected;
                reset_double_key_timers(&mut tabs[selected].app);
                return;
            }
            match self
                .primary()
                .create_tab(*next_tab_id, None, event_tx.clone())
                .await
            {
                Ok(mut tab) => {
                    tab.app.host_autocomplete_items = Arc::clone(&self.autocomplete);
                    tabs.push(tab);
                    *active = tabs.len() - 1;
                    *next_tab_id += 1;
                }
                Err(error) => {
                    tabs[*active].app.status = format!("Could not open local session · {error:#}")
                }
            }
            return;
        }
        let tab = &mut tabs[*active];
        let path = path
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                (tab.host.as_deref() == Some(name))
                    .then(|| tab.remote_workspace.as_deref().map(str::to_owned))
                    .flatten()
            });
        self.browse_workspace(Arc::from(name), path, false, tab, event_tx);
    }

    fn browse_workspace(
        &self,
        name: Arc<str>,
        path: Option<String>,
        create: bool,
        requester: &mut Tab,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        let client = match self.client_for(&name) {
            Ok(client) => client,
            Err(error) => {
                requester
                    .app
                    .report_diagnostic(&format!("{error:#}"), Duration::from_secs(4));
                return;
            }
        };
        requester.app.host_picker = Some(HostPicker::WorkspaceLoading { host: name.clone() });
        let id = requester.id;
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let result = match (create, path.as_deref()) {
                (true, Some(path)) => client.create_host_workspace(path).await,
                _ => client.host_workspace(path.as_deref()).await,
            }
            .map_err(|error| format!("{error:#}"));
            let _ = event_tx.send((id, UiEvent::HostWorkspaceBrowsed { name, path, result }));
        });
    }

    pub(crate) fn workspace_action(
        &mut self,
        action: HostWorkspaceAction,
        tabs: &mut [Tab],
        active: &mut usize,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        match action {
            HostWorkspaceAction::ReviewCurrent => {
                let tab = &mut tabs[*active];
                match self.mode(tab) {
                    SessionMode::Local(_) => {
                        if let Err(error) = trust_prompt::review_local_workspace(tab) {
                            tab.app.status =
                                sanitize_single_line(&format!("Workspace trust · {error:#}"));
                        }
                    }
                    SessionMode::Remote(remote) => review_remote_workspace(tab, remote, event_tx),
                }
            }
            HostWorkspaceAction::Browse { host, path, create } => {
                self.browse_workspace(host, Some(path), create, &mut tabs[*active], event_tx);
            }
            HostWorkspaceAction::Open {
                host,
                path,
                decision,
            } => {
                let requester = &mut tabs[*active];
                requester.app.host_picker = None;
                if decision.is_none()
                    && let Some(selected) = matching_workspace_tab(tabs, &host, &path)
                {
                    *active = selected;
                    reset_double_key_timers(&mut tabs[selected].app);
                    return;
                }
                let requester = &mut tabs[*active];
                let client = match self.client_for(&host) {
                    Ok(client) => client,
                    Err(error) => {
                        requester.app.status = sanitize_single_line(&format!("{error:#}"));
                        return;
                    }
                };
                let path: Arc<str> = Arc::from(path);
                if self.pending.insert((host.clone(), path.clone())) {
                    requester.app.status = format!("Connecting to {host}…");
                    request_host_tab(
                        client,
                        host,
                        path,
                        decision,
                        requester,
                        *next_tab_id,
                        event_tx.clone(),
                    );
                    *next_tab_id += 1;
                }
            }
            HostWorkspaceAction::TrustAttached { path, trusted } => {
                if let SessionMode::Remote(remote) = self.mode(&tabs[*active]) {
                    set_remote_workspace_trust(
                        &mut tabs[*active],
                        &remote.client,
                        path,
                        Some(trusted),
                        event_tx,
                    );
                }
            }
            HostWorkspaceAction::Resume { pending, trusted } => {
                pending.confirm(trusted, tabs[*active].id, event_tx.clone());
            }
        }
    }

    pub(crate) fn finish_open(
        &mut self,
        workspace: (Arc<str>, Arc<str>),
        requester: usize,
        result: std::result::Result<ConnectedRemoteTab, String>,
        tabs: &mut Vec<Tab>,
        active: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        self.pending.remove(&workspace);
        let (name, path) = workspace;
        let connecting = format!("Connecting to {name}…");
        let requester_is_active = tabs[*active].id == requester
            && tabs[*active].app.host_picker.is_none()
            && tabs[*active].app.status == connecting;
        if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester)
            && tab.app.status == connecting
        {
            tab.app.status = match &result {
                Ok(_) => format!("Connected to {name}"),
                Err(error) => format!(
                    "Could not connect to {name} · {}",
                    sanitize_terminal_text(error)
                ),
            };
        }
        let managed = result.as_ref().ok().and_then(|connected| {
            connected
                .managed_task_id
                .as_ref()
                .map(|id| (id, connected.connection.session_id()))
        });
        let existing = if let Some((_, session)) = managed {
            tabs.iter()
                .position(|tab| tab.is_remote_session(Some(&name), session))
        } else {
            matching_workspace_tab(tabs, &name, &path)
        };
        if let Some(selected) = existing {
            if let Some((id, _)) = managed {
                tabs[selected].app.host_tasks.managed_task_id = Some(id.clone());
            }
            if requester_is_active {
                *active = selected;
                reset_double_key_timers(&mut tabs[selected].app);
            }
            return;
        }
        if let Ok(ConnectedRemoteTab {
            id,
            remote,
            connection,
            workspace,
            managed_task_id,
            ..
        }) = result
        {
            let mut tab =
                Tab::new_remote(id, connection, &remote, workspace, None, event_tx.clone());
            tab.app.host_tasks.managed_task_id = managed_task_id;
            tab.app.host_autocomplete_items = Arc::clone(&self.autocomplete);
            let host_key = Some(name);
            if host_key == self.primary_host {
                self.primary_mode = SessionMode::Remote(Box::new(remote));
            } else {
                self.modes
                    .insert(host_key, SessionMode::Remote(Box::new(remote)));
            }
            tabs.push(tab);
            if requester_is_active {
                *active = tabs.len() - 1;
            }
        }
    }

    pub(crate) fn begin_pair(
        &self,
        link: String,
        requester: &mut Tab,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        requester.app.host_picker = Some(HostPicker::Pairing);
        requester.app.status = "Pairing device…".into();
        let id = requester.id;
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let device = gethostname::gethostname().to_string_lossy().into_owned();
            let result = pair_device(link.trim(), device).await.map_err(|error| {
                if error
                    .downcast_ref::<RemoteServerHttpError>()
                    .is_some_and(|error| error.status() == 401)
                {
                    "Invitation is no longer valid. Ask the host for a fresh invitation.".to_owned()
                } else {
                    format!("{error:#}")
                }
            });
            let _ = event_tx.send((
                id,
                UiEvent::HostDirectory(Box::new(directory::Update::Paired(result))),
            ));
        });
    }
}

fn matching_workspace_tab(tabs: &[Tab], host: &str, path: &str) -> Option<usize> {
    tabs.iter().position(|tab| {
        tab.app.state != RunState::Unavailable
            && tab.host.as_deref() == Some(host)
            && tab.remote_workspace.as_deref() == Some(path)
    })
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfiguredHost {
    url: String,
    token_env: String,
}

#[derive(Clone)]
pub(crate) enum HostProfile {
    Configured(ConfiguredHost),
    Paired(PairedHost),
    Device(Box<Device>),
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum PairedHost {
    Lan(LanHostCredentials),
    Relay(RelayHostCredentials),
}

impl PairedHost {
    fn client(&self) -> Result<RemoteServerClient> {
        match self {
            Self::Lan(credentials) => credentials.client(),
            Self::Relay(credentials) => {
                let switches = RemoteSwitches::load()?;
                anyhow::ensure!(
                    switches.enabled && switches.relay,
                    "Turn on Relay in /remote to connect to this paired host"
                );
                let options = RemoteOptions::load()?;
                let settings = RelaySettings::from_configured_url(options.relay_url.as_deref())?;
                credentials.client(&settings, || {
                    Box::pin(crate::runtime::resolve_vanora_relay_token())
                })
            }
        }
    }

    fn certificate(&self) -> &str {
        match self {
            Self::Lan(credentials) => credentials.certificate(),
            Self::Relay(credentials) => credentials.certificate(),
        }
    }
}

pub(crate) fn load_profiles() -> Result<HostProfiles> {
    let path = match env::var_os("VANORA_HOSTS_PATH").filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => user_config_dir()?.join("hosts.json"),
    };
    let manual: BTreeMap<String, ConfiguredHost> = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("read host profiles from {}", path.display()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    for (name, profile) in &manual {
        anyhow::ensure!(
            name != "local"
                && (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "invalid host name {name:?} in {}",
            path.display()
        );
        anyhow::ensure!(
            !profile.token_env.is_empty()
                && profile
                    .token_env
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "host {name:?} needs an environment variable name for token_env"
        );
    }
    let mut profiles: HostProfiles = manual
        .into_iter()
        .map(|(name, profile)| (name, HostProfile::Configured(profile)))
        .collect();
    let mut certificates = HashSet::new();
    for (name, credentials) in read_paired_hosts(&paired_hosts_path()?)? {
        if certificates.insert(credentials.certificate().to_owned()) {
            let alias = directory::available_name(&name, |name| profiles.contains_key(name));
            profiles.insert(alias, HostProfile::Paired(credentials));
        }
    }
    for device in saved_devices()? {
        directory::insert_device(&mut profiles, device);
    }
    Ok(profiles)
}

fn paired_hosts_path() -> Result<PathBuf> {
    Ok(user_config_dir()?.join("paired-hosts.json"))
}

fn read_paired_hosts(path: &Path) -> Result<BTreeMap<String, PairedHost>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("read paired hosts at {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

fn forget_paired_host(certificate: &str) -> Result<()> {
    use std::io::Write as _;
    let path = paired_hosts_path()?;
    if !path.try_exists()? {
        return Ok(());
    }
    let directory = path.parent().context("missing paired host directory")?;
    std::fs::create_dir_all(directory)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut hosts = read_paired_hosts(&path)?;
    let count = hosts.len();
    hosts.retain(|_, credentials| credentials.certificate() != certificate);
    if hosts.len() == count {
        return Ok(());
    }
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut staged, &hosts)?;
    staged.write_all(b"\n")?;
    staged.as_file().sync_all()?;
    staged.persist(&path).context("forget paired host")?;
    Ok(())
}

pub(crate) async fn pair_relay_host_from_cli(link: &str, device: String) -> Result<String> {
    let paired = pair_device(link.trim(), device).await?;
    Ok(directory::insert_device(&mut load_profiles()?, paired))
}

fn validate_host_url(raw: &str) -> Result<()> {
    let url = Url::parse(raw).context("parse host URL")?;
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(domain)) => domain == "localhost",
        None => false,
    };
    anyhow::ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "host URL must use HTTPS (HTTP is accepted on loopback)"
    );
    Ok(())
}

impl HostProfile {
    pub(crate) fn client(&self, name: &str) -> Result<RemoteServerClient> {
        match self {
            Self::Device(device) => device.client(),
            Self::Paired(credentials) => credentials.client(),
            Self::Configured(profile) => {
                validate_host_url(&profile.url).with_context(|| format!("host {name:?}"))?;
                let token = env::var(&profile.token_env)
                    .with_context(|| format!("read {} for host {name:?}", profile.token_env))?;
                RemoteServerClient::new(&profile.url, token)
                    .with_context(|| format!("host {name:?}"))
            }
        }
    }
}

pub(crate) fn autocomplete_items(
    profiles: &HostProfiles,
    has_local: bool,
) -> Arc<[PromptAutocompleteItem]> {
    has_local
        .then_some("local")
        .into_iter()
        .chain(profiles.keys().map(String::as_str))
        .map(|name| PromptAutocompleteItem {
            value: name.to_owned(),
            label: directory::display_name(name, profiles),
            description: String::new(),
            is_directory: false,
        })
        .collect::<Vec<_>>()
        .into()
}

pub(crate) fn request_host_tab(
    client: RemoteServerClient,
    name: Arc<str>,
    path: Arc<str>,
    decision: Option<bool>,
    requester: &Tab,
    tab_id: usize,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let requester_id = requester.id;
    let keymap = requester.app.keymap.clone();
    tokio::spawn(async move {
        let result = async {
            let remote =
                RemoteSessionMode::connect(client, Some(Arc::clone(&name)), keymap).await?;
            let workspace = if let Some(trusted) = decision {
                remote
                    .client
                    .set_host_workspace_trust(&path, trusted)
                    .await?
            } else {
                remote.client.host_workspace_trust(&path).await?
            };
            anyhow::ensure!(
                workspace.path == path.as_ref(),
                "workspace moved; reopen it by its actual path"
            );
            let session_id = if let Some(item) = remote
                .client
                .list_workspace_sessions(&path)
                .await?
                .into_iter()
                .next()
            {
                item.session_id
            } else {
                remote.client.create_workspace_session(&path).await?
            };
            let connection = remote
                .client
                .connect_session_with_subagents(&session_id, None)
                .await?;
            Ok::<_, anyhow::Error>(ConnectedRemoteTab {
                id: tab_id,
                remote,
                connection,
                workspace: Some(workspace),
                prefill: None,
                history_anchor: None,
                managed_task_id: None,
            })
        }
        .await
        .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((
            requester_id,
            UiEvent::HostTabOpened {
                name,
                path,
                result: Box::new(result),
            },
        ));
    });
}

pub(crate) fn finish_workspace_browse(
    app: &mut App,
    name: Arc<str>,
    path: Option<String>,
    result: std::result::Result<HostWorkspace, String>,
) {
    if !matches!(&app.host_picker, Some(HostPicker::WorkspaceLoading { host }) if host == &name) {
        return;
    }
    match result {
        Ok(workspace) => {
            app.host_picker = Some(HostPicker::WorkspaceBrowser {
                host: name,
                workspace,
                selected: 0,
            });
        }
        Err(error) => {
            app.host_picker = Some(HostPicker::WorkspacePath {
                host: name,
                input: path.unwrap_or_default(),
            });
            app.report_diagnostic(&error, Duration::from_secs(5));
        }
    }
}

fn review_remote_workspace(
    tab: &mut Tab,
    remote: &RemoteSessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let Some(path) = tab.remote_workspace.as_deref().map(str::to_owned) else {
        return;
    };
    if remote.access.session_id().is_some() {
        return;
    }
    let client = remote.client.clone();
    let host = remote.host.clone();
    let event_tx = event_tx.clone();
    let tab_id = tab.id;
    tab.app.host_picker = Some(HostPicker::WorkspaceTrustLoading { path: path.clone() });
    tokio::spawn(async move {
        let result = client
            .host_workspace_trust(&path)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((
            tab_id,
            UiEvent::HostWorkspaceTrustReview { host, path, result },
        ));
    });
}

pub(crate) fn finish_workspace_trust_review(
    app: &mut App,
    host: Option<Arc<str>>,
    path: String,
    result: std::result::Result<WorkspaceTrustStatus, String>,
) {
    if !matches!(&app.host_picker, Some(HostPicker::WorkspaceTrustLoading { path: pending }) if pending == &path)
    {
        return;
    }
    app.host_picker = None;
    match result {
        Ok(status) => {
            app.host_picker = Some(HostPicker::WorkspaceTrust {
                host,
                path: status.path,
                attached: true,
                pending: None,
                mode: WorkspaceTrustMode::Review(status.trusted),
                selected: status.trusted == Some(true),
            });
        }
        Err(error) => finish_workspace_trust(app, None, Err(error)),
    }
}

pub(crate) fn remote_workspace_trust_action(
    tab: &mut Tab,
    remote: &RemoteSessionMode,
    argument: &str,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let decision = match argument.trim() {
        "" | "status" => None,
        "trust" => Some(true),
        "restrict" => Some(false),
        _ => {
            tab.app.status = "Use /workspace-trust [status|trust|restrict]".to_owned();
            return;
        }
    };
    let Some(workspace) = tab.remote_workspace.as_deref() else {
        tab.app.status = "The remote workspace is unavailable".to_owned();
        return;
    };
    set_remote_workspace_trust(
        tab,
        &remote.client,
        workspace.to_owned(),
        decision,
        event_tx,
    );
}

fn set_remote_workspace_trust(
    tab: &mut Tab,
    client: &RemoteServerClient,
    path: String,
    decision: Option<bool>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let id = tab.id;
    let client = client.clone();
    let event_tx = event_tx.clone();
    tab.app.status = "Checking workspace trust on the Core host…".to_owned();
    tokio::spawn(async move {
        let result = match decision {
            Some(trusted) => client.set_host_workspace_trust(&path, trusted).await,
            None => client.host_workspace_trust(&path).await,
        }
        .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((id, UiEvent::HostWorkspaceTrustChanged { decision, result }));
    });
}

pub(crate) fn finish_workspace_trust(
    app: &mut App,
    decision: Option<bool>,
    result: std::result::Result<WorkspaceTrustStatus, String>,
) {
    app.status = match result {
        Ok(status) => {
            let state = match (status.trusted, decision) {
                (Some(true), Some(_)) => {
                    "Trusted · Project resources load in new or reopened sessions"
                }
                (Some(true), None) => "Trusted workspace",
                (Some(false), _) => "Restricted workspace",
                (None, _) => "Workspace trust has not been reviewed",
            };
            format!("{state} · {}", sanitize_single_line(&status.path))
        }
        Err(error) => format!("Workspace trust · {}", sanitize_single_line(&error)),
    };
    app.set_flash(app.status.clone(), Duration::from_secs(5));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::LanInvitation;

    #[test]
    fn remote_menu_requires_remote_before_relay_and_enables_lan_first() {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        app.host_picker = Some(HostPicker::RemoteMenu {
            selected: 0,
            switches: RemoteSwitches::default(),
        });
        assert!(matches!(
            handle_picker_key(&mut app, enter),
            Some(Action::SetRemoteSwitches(RemoteSwitches {
                enabled: true,
                relay: false
            }))
        ));
        handle_picker_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(
            handle_picker_key(&mut app, enter),
            Some(Action::None)
        ));
        app.host_picker = Some(HostPicker::RemoteMenu {
            selected: 1,
            switches: RemoteSwitches {
                enabled: true,
                relay: false,
            },
        });
        assert!(matches!(
            handle_picker_key(&mut app, enter),
            Some(Action::SetRemoteSwitches(RemoteSwitches {
                enabled: true,
                relay: true
            }))
        ));
        app.host_picker = Some(HostPicker::RemoteMenu {
            selected: 0,
            switches: RemoteSwitches {
                enabled: true,
                relay: true,
            },
        });
        assert!(matches!(
            handle_picker_key(&mut app, enter),
            Some(Action::SetRemoteSwitches(RemoteSwitches {
                enabled: false,
                relay: false
            }))
        ));
    }

    #[test]
    fn pairing_uses_one_entry_and_the_enabled_transport() {
        crate::tui::widgets::init_test_theme();
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        for (enabled, relay, expected) in [
            (false, false, None),
            (true, false, Some(HostTransport::Lan)),
            (true, true, Some(HostTransport::Relay)),
        ] {
            app.host_picker = Some(HostPicker::RemoteMenu {
                selected: REMOTE_PAIR,
                switches: RemoteSwitches { enabled, relay },
            });
            let menu = render_picker(&app, 80, 10);
            assert_eq!(menu.lines[2 + REMOTE_PAIR].to_string(), "› Pair a device…");
            handle_picker_key(&mut app, enter);
            match handle_picker_key(&mut app, enter) {
                Some(Action::StartHost(transport)) => assert_eq!(Some(transport), expected),
                Some(Action::None) => assert_eq!(expected, None),
                _ => panic!("unexpected pairing action"),
            }
            assert!(handle_picker_paste(&mut app, "fixture-invitation"));
            assert!(
                matches!(handle_picker_key(&mut app, enter), Some(Action::PairHost(input)) if input == "fixture-invitation")
            );
        }
    }

    fn assert_pairing_qr(app: &App, code: &str) {
        let Some(HostPicker::ShowInvitation(invite)) = &app.host_picker else {
            panic!("missing invitation");
        };
        assert_eq!(
            invite.qr.as_ref().unwrap().rows(80),
            PairingQr::new(code).unwrap().rows(80)
        );
    }

    #[test]
    fn host_picker_copies_the_displayed_lan_code() {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        let code = "AAAA-AAAA-AAAA-AAAA-AAAA";
        finish_hosting(
            &mut app,
            HostTransport::Lan,
            Ok(PairingInvite::Lan(LanPairingInvitation {
                invitation: LanInvitation {
                    name: "test-host".into(),
                    url: "https://192.168.0.10:7717".into(),
                    certificate: "fixture".into(),
                    code: "0".repeat(64),
                },
                pairing_code: crate::client::LanPairingCode::parse(code).unwrap(),
            })),
            None,
        );
        assert_pairing_qr(&app, code);
        let action = handle_picker_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
        );
        assert!(
            matches!(action, Some(Action::CopyPairingInvitation(HostTransport::Lan, copied)) if copied == code)
        );
    }

    #[test]
    fn relay_code_and_pending_request_fit_a_short_terminal() {
        use ratatui::{Terminal, backend::TestBackend};

        crate::tui::widgets::init_test_theme();
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        let code = "AAAA-AAAA-AAAA-AAAA-AAAA";
        finish_hosting(
            &mut app,
            HostTransport::Relay,
            Ok(PairingInvite::Relay {
                invitation: RelayInvitation {
                    id: "fixture-invitation".into(),
                    name: "fixture-host".into(),
                    code: code.into(),
                },
                admin: RemoteServerClient::new("http://127.0.0.1:7717", "fixture").unwrap(),
            }),
            None,
        );
        assert_pairing_qr(&app, code);
        let device = RelayPendingDevice {
            id: "fixture-request".into(),
            name: "fixture-device".into(),
            fingerprint: "a".repeat(64),
        };
        show_relay_pending(&mut app, "fixture-invitation".into(), Some(device));
        for height in [5, 18] {
            let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
            terminal
                .draw(|frame| assert!(draw_invitation(&app, frame)))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let rows = buffer
                .content()
                .chunks(80)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>();
            assert!(rows.iter().any(|row| row.contains(code)));
            assert!(rows.iter().any(|row| row.contains("fixture-device")));
            assert!(rows.iter().any(|row| row.contains("Backspace decline")));
        }
        for (key, approve) in [(KeyCode::Enter, true), (KeyCode::Backspace, false)] {
            assert!(matches!(
                handle_picker_key(&mut app, KeyEvent::new(key, KeyModifiers::NONE)),
                Some(Action::DecideRelayPairing(decision)) if decision == approve
            ));
        }
    }

    #[test]
    fn host_picker_keeps_pairing_errors_visible_and_can_retry() {
        crate::tui::widgets::init_test_theme();
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        let message = "Pairing codes require an updated background Core";
        finish_hosting(&mut app, HostTransport::Lan, Err(message.to_owned()), None);
        let panel = render_picker(&app, 80, usize::MAX);
        assert!(
            panel
                .lines
                .iter()
                .any(|line| line.to_string().contains(message))
        );
        let action = handle_picker_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
        );
        assert!(matches!(
            action,
            Some(Action::StartHost(HostTransport::Lan))
        ));
    }

    #[test]
    fn permits_authenticated_profiles_over_https_or_loopback() {
        assert!(validate_host_url("https://example.test/vanora").is_ok());
        assert!(validate_host_url("http://[::1]:7717").is_ok());
        assert!(validate_host_url("http://localhost:7717").is_ok());
        assert!(validate_host_url("http://example.test/vanora").is_err());
    }

    #[test]
    fn workspace_picker_preserves_host_paths_and_requires_a_trust_choice() {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        let name = Arc::<str>::from("windows");
        let directory = r"D:\Projects\Build Tools";
        app.host_picker = Some(HostPicker::WorkspacePath {
            host: name.clone(),
            input: String::new(),
        });
        assert!(handle_picker_paste(&mut app, directory));
        let browse = handle_picker_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            browse,
            Some(Action::HostWorkspace(HostWorkspaceAction::Browse { host, path, create: false }))
                if host == name && path == directory
        ));

        app.host_picker = Some(HostPicker::WorkspaceLoading { host: name.clone() });
        finish_workspace_browse(
            &mut app,
            name.clone(),
            None,
            Ok(HostWorkspace {
                path: directory.to_owned(),
                parent: Some(r"D:\Projects".to_owned()),
                directories: Vec::new(),
                trusted: None,
            }),
        );
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            handle_picker_key(&mut app, enter),
            Some(Action::None)
        ));
        let open = handle_picker_key(&mut app, enter);
        assert!(matches!(
            open,
            Some(Action::HostWorkspace(HostWorkspaceAction::Open { host, path, decision: Some(false) }))
                if host == name && path == directory
        ));
    }

    #[test]
    fn remote_workspace_error_keeps_its_details_for_copying() {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        let name = Arc::<str>::from("build-host");
        app.host_picker = Some(HostPicker::WorkspaceLoading { host: name.clone() });
        let error = "Could not browse workspace\nCaused by: permission denied";

        finish_workspace_browse(&mut app, name, None, Err(error.to_owned()));

        assert_eq!(app.status, error);
        assert_eq!(
            app.flash.as_ref().unwrap().message,
            "Could not browse workspace Caused by: permission denied"
        );
    }

    #[test]
    fn cancelling_attached_workspace_trust_prompt_restricts_the_workspace() {
        for cancel_key in [
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut app = App::new("test-provider", None, "test-model", String::new(), None);
            review_attached_workspace(&mut app, Some(Arc::from("build-host")), "/srv/project");
            let action = handle_picker_key(&mut app, cancel_key);
            assert!(app.host_picker.is_none());
            assert!(matches!(
                action,
                Some(Action::HostWorkspace(HostWorkspaceAction::TrustAttached {
                    ref path,
                    trusted: false,
                })) if path == "/srv/project"
            ));
        }
    }

    #[test]
    fn cancelling_unopened_workspace_trust_prompt_cancels_opening() {
        for cancel_key in [
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut app = App::new("test-provider", None, "test-model", String::new(), None);
            app.host_picker = Some(HostPicker::WorkspaceTrust {
                host: Some(Arc::from("build-host")),
                path: "/srv/project".to_owned(),
                attached: false,
                pending: None,
                mode: WorkspaceTrustMode::Open,
                selected: true,
            });
            let action = handle_picker_key(&mut app, cancel_key);
            assert!(app.host_picker.is_none());
            assert!(matches!(action, Some(Action::None)));
        }
    }

    #[test]
    fn cancelling_pending_workspace_trust_prompt_clears_search_open_and_loading_status() {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        app.search_open = Some(crate::tui::history_search::HistoryPick {
            session_id: crate::runtime::SessionId::new(),
            entry_id: crate::runtime::EntryId::new(),
            query: "hello".to_owned(),
        });
        app.status = "Opening session...".to_owned();
        review_pending_workspace(
            &mut app,
            Box::new(session::PendingRemoteTab::for_test("/srv/project")),
        );
        let action = handle_picker_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(action, Some(Action::None)));
        assert!(app.host_picker.is_none());
        assert!(
            app.search_open.is_none(),
            "cancelling pending trust prompt must clear stale search_open"
        );
        assert!(
            app.status.is_empty(),
            "cancelling pending trust prompt must clear loading status"
        );
    }
}
