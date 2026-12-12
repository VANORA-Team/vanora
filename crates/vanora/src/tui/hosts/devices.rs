//! Manage saved and discovered hosts and devices authorized by the local Core.

use crate::protocol::lan::PairedDevice;
use uuid::Uuid;

use super::*;

#[cfg(test)]
mod tests;

pub(crate) enum DeviceUpdate {
    Loaded(Result<(RemoteServerClient, Vec<PairedDevice>), String>),
    Revoked {
        id: String,
        result: Result<(), String>,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Change {
    Disable,
    Forget,
    Revoke,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Browse,
    Choose(Change),
    Confirm(Change),
    Applying(Change),
}

#[derive(Clone)]
struct Outgoing {
    alias: String,
    label: String,
    profile: HostProfile,
    can_disable: bool,
}

impl Outgoing {
    async fn disable(&self) -> Result<()> {
        match &self.profile {
            HostProfile::Device(device) if device.can_disable() => device.disable().await,
            HostProfile::Paired(credentials) => credentials.client()?.disable_remote().await,
            _ => bail!("Offline devices without Relay can only be forgotten locally"),
        }
    }

    fn forget(&self) -> Result<()> {
        match &self.profile {
            HostProfile::Device(device) => {
                forget_paired_host(device.certificate())?;
                device.forget()
            }
            HostProfile::Paired(credentials) => forget_paired_host(credentials.certificate()),
            HostProfile::Configured(_) => bail!("Edit the named host in hosts.json"),
        }
    }
}

fn outgoing(profiles: &HostProfiles) -> Vec<Outgoing> {
    profiles
        .iter()
        .filter_map(|(alias, profile)| {
            let can_disable = match profile {
                HostProfile::Device(device) => device.can_disable(),
                HostProfile::Paired(PairedHost::Lan(_)) => true,
                HostProfile::Paired(PairedHost::Relay(_)) => {
                    RemoteSwitches::load().is_ok_and(|switches| switches.enabled && switches.relay)
                }
                HostProfile::Configured(_) => return None,
            };
            Some(Outgoing {
                alias: alias.clone(),
                label: directory::label(alias, profiles),
                profile: profile.clone(),
                can_disable,
            })
        })
        .collect()
}

pub(crate) struct DeviceList {
    pub(crate) request: Uuid,
    pub(crate) selected: usize,
    outgoing: Vec<Outgoing>,
    discovering: bool,
    incoming: Vec<PairedDevice>,
    incoming_status: String,
    admin: Option<RemoteServerClient>,
    mode: Mode,
    error: Option<String>,
}

impl DeviceList {
    fn new(profiles: &HostProfiles) -> Self {
        Self {
            request: Uuid::new_v4(),
            selected: 0,
            outgoing: outgoing(profiles),
            discovering: true,
            incoming: Vec::new(),
            incoming_status: "Loading paired devices…".into(),
            admin: None,
            mode: Mode::Browse,
            error: None,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.outgoing.len().max(1) + self.incoming.len().max(1)
    }

    pub(crate) fn can_select(&self) -> bool {
        self.mode == Mode::Browse
    }

    pub(super) fn awaiting_discovery(&self, request: Uuid) -> bool {
        self.discovering && self.request == request
    }

    fn incoming_at(&self, index: usize) -> Option<&PairedDevice> {
        self.incoming
            .get(index.checked_sub(self.outgoing.len().max(1))?)
    }

    pub(super) fn discovered(&mut self, profiles: &HostProfiles, error: Option<String>) {
        self.discovering = false;
        if matches!(self.mode, Mode::Applying(Change::Disable | Change::Forget)) {
            return;
        }
        let next = outgoing(profiles);
        if let Some(index) = self.selected.checked_sub(self.outgoing.len().max(1)) {
            self.selected = next.len().max(1) + index;
        } else if let Some(selected) = self.outgoing.get(self.selected) {
            if let Some(index) = next.iter().position(|row| row.alias == selected.alias) {
                self.selected = index;
                if !next[index].can_disable
                    && matches!(
                        self.mode,
                        Mode::Choose(Change::Disable) | Mode::Confirm(Change::Disable)
                    )
                {
                    self.mode = Mode::Browse;
                }
            } else {
                self.selected = 0;
                self.mode = Mode::Browse;
            }
        }
        self.outgoing = next;
        self.error = error;
    }

    pub(super) fn managed(&mut self, profiles: &mut HostProfiles, result: Result<(), String>) {
        let Mode::Applying(change) = self.mode else {
            return;
        };
        self.mode = Mode::Browse;
        if let Err(error) = result {
            self.error = Some(error);
            return;
        }
        let Some(target) = self.outgoing.get(self.selected) else {
            return;
        };
        match change {
            Change::Disable => {
                if let Some(HostProfile::Device(device)) = profiles.get_mut(&target.alias) {
                    device.online = false;
                    device.relay_url = None;
                }
            }
            Change::Forget => {
                profiles.remove(&target.alias);
            }
            Change::Revoke => return,
        }
        self.discovered(profiles, None);
    }

    pub(super) fn handle_key(&mut self, code: KeyCode) -> Action {
        match self.mode {
            Mode::Browse => match code {
                KeyCode::Up => self.selected = self.selected.saturating_sub(1),
                KeyCode::Down => self.selected = (self.selected + 1).min(self.len() - 1),
                KeyCode::Enter if let Some(target) = self.outgoing.get(self.selected) => {
                    self.mode = Mode::Choose(if target.can_disable {
                        Change::Disable
                    } else {
                        Change::Forget
                    });
                    self.error = None;
                }
                KeyCode::Char('d' | 'D') | KeyCode::Enter
                    if self.incoming_at(self.selected).is_some() =>
                {
                    self.mode = Mode::Confirm(Change::Revoke);
                    self.error = None;
                }
                _ => {}
            },
            Mode::Choose(change) => match code {
                KeyCode::Left | KeyCode::Up if self.outgoing[self.selected].can_disable => {
                    self.mode = Mode::Choose(Change::Disable)
                }
                KeyCode::Right | KeyCode::Down => self.mode = Mode::Choose(Change::Forget),
                KeyCode::Enter => self.mode = Mode::Confirm(change),
                KeyCode::Esc => self.mode = Mode::Browse,
                _ => {}
            },
            Mode::Confirm(change) => match code {
                KeyCode::Char('y' | 'Y') => {
                    return if change == Change::Revoke {
                        Action::RevokePairedDevice
                    } else {
                        Action::ManageHost
                    };
                }
                KeyCode::Esc | KeyCode::Char('n' | 'N') => self.mode = Mode::Browse,
                _ => {}
            },
            Mode::Applying(_) => {}
        }
        Action::None
    }

    pub(crate) fn update(&mut self, update: DeviceUpdate) {
        match update {
            DeviceUpdate::Loaded(Ok((admin, devices))) => {
                self.admin = Some(admin);
                self.incoming = devices;
                self.incoming_status = "No devices paired yet".into();
            }
            DeviceUpdate::Loaded(Err(error)) => {
                self.incoming_status = error;
            }
            DeviceUpdate::Revoked { id, result } => {
                self.mode = Mode::Browse;
                match result {
                    Ok(()) => {
                        self.incoming.retain(|device| device.id != id);
                        self.selected = self.selected.min(self.len() - 1);
                    }
                    Err(error) => self.error = Some(format!("Could not revoke access · {error}")),
                }
            }
        }
    }

    pub(super) fn render(&self, width: usize, max_rows: usize) -> HostPickerRows {
        use crate::tui::widgets::text;
        let row = |token, value: &str| {
            Line::from(text::span(
                theme::fg(token),
                text::clip_text(&sanitize_single_line(value), width),
            ))
        };
        let mut lines = vec![Line::default()];
        let mut mouse_rows = Vec::new();
        let available = max_rows.saturating_sub(2 + usize::from(self.error.is_some()));
        if available >= 3 {
            lines.push(row("accent", "── My devices ──"));
        }
        let split = self.outgoing.len().max(1);
        let visible = available.saturating_sub(3).clamp(1, self.len());
        let first = self.selected.saturating_sub(visible - 1);
        for index in first..first + visible {
            if index == first || index == split {
                let heading = if index < split {
                    "Computers you can access"
                } else {
                    "Devices allowed to access this computer"
                };
                lines.push(row("dim", heading));
            }
            let label = if let Some(target) = self.outgoing.get(index) {
                target.label.clone()
            } else if index == 0 {
                if self.discovering {
                    "Looking for devices…".into()
                } else {
                    directory::EMPTY_HINT.into()
                }
            } else if let Some(device) = self.incoming_at(index) {
                if self
                    .incoming
                    .iter()
                    .any(|other| other.id != device.id && other.name == device.name)
                {
                    let short_id: String = device.id.chars().take(6).collect();
                    format!("{} [{short_id}]", device.name)
                } else {
                    device.name.clone()
                }
            } else {
                self.incoming_status.clone()
            };
            let (token, prefix) = if index == self.selected {
                ("accent", "› ")
            } else {
                ("text", "  ")
            };
            mouse_rows.push((
                lines.len(),
                PickerMouseRow {
                    target: PickerMouseTarget::PairedDevices,
                    item: index,
                    activate: PickerMouseActivate::Confirm,
                },
            ));
            lines.push(row(token, &format!("{prefix}{label}")));
        }
        if let Some(error) = &self.error {
            lines.push(row("error", error));
        }
        let hint = match self.mode {
            Mode::Browse if self.incoming_at(self.selected).is_some() => {
                "↑/↓ select · D revoke access · Esc back"
            }
            Mode::Browse if self.outgoing.get(self.selected).is_some() => {
                "↑/↓ select · Enter manage · /host to connect · Esc back"
            }
            Mode::Browse => "↑/↓ select · Esc back",
            Mode::Choose(Change::Disable) => {
                "› Turn off Remote   ·   Forget locally    ←/→ choose · Enter continue"
            }
            Mode::Choose(_) if self.outgoing[self.selected].can_disable => {
                "  Turn off Remote   · › Forget locally    ←/→ choose · Enter continue"
            }
            Mode::Choose(_) => "Offline · Enter forget on this computer · Esc back",
            Mode::Confirm(Change::Revoke) => "Revoke access? Y confirm · N cancel",
            Mode::Confirm(Change::Disable) => {
                "Turn off Remote on this device? Y confirm · N cancel"
            }
            Mode::Confirm(Change::Forget) => "Forget on this computer only? Y confirm · N cancel",
            Mode::Applying(Change::Revoke) => "Revoking device access…",
            Mode::Applying(Change::Disable) => "Turning off Remote…",
            Mode::Applying(Change::Forget) => "Forgetting device…",
        };
        lines.push(row("dim", hint));
        if lines.len() < max_rows {
            lines.push(Line::default());
        }
        HostPickerRows {
            lines,
            mouse_rows,
            feedback_rows: None,
        }
    }
}

impl Hosts {
    pub(crate) fn open_devices(
        &self,
        local_pairing_admin: fn() -> Result<RemoteServerClient>,
        tab: &mut Tab,
        events: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        let remote_off = matches!(
            &tab.app.host_picker,
            Some(HostPicker::RemoteMenu { switches, .. }) if !switches.enabled
        );
        let list = DeviceList::new(&self.profiles);
        let request = list.request;
        tab.app.host_picker = Some(HostPicker::PairedDevices(Box::new(list)));
        directory::discover(request, tab.id, events);
        let events = events.clone();
        let tab_id = tab.id;
        tokio::spawn(async move {
            let result = match local_pairing_admin() {
                Ok(admin) => admin
                    .list_lan_devices()
                    .await
                    .map(|devices| (admin, devices))
                    .map_err(|error| format!("Could not load paired devices · {error:#}")),
                Err(_) if remote_off => {
                    Err("Remote is off · Turn it on to view paired devices".into())
                }
                Err(error) => Err(format!("Could not load paired devices · {error:#}")),
            };
            let update = DeviceUpdate::Loaded(result);
            let _ = events.send((tab_id, UiEvent::PairedDevices(request, Box::new(update))));
        });
    }
}

pub(crate) fn manage(tab: &mut Tab, events: &mpsc::UnboundedSender<(usize, UiEvent)>) {
    let Some(HostPicker::PairedDevices(list)) = &mut tab.app.host_picker else {
        return;
    };
    let Mode::Confirm(change @ (Change::Disable | Change::Forget)) = list.mode else {
        return;
    };
    let Some(target) = list.outgoing.get(list.selected) else {
        return;
    };
    let target = target.clone();
    let request = list.request;
    list.mode = Mode::Applying(change);
    let events = events.clone();
    let tab_id = tab.id;
    tokio::spawn(async move {
        let result = async {
            if change == Change::Disable {
                target.disable().await
            } else {
                tokio::task::spawn_blocking(move || target.forget()).await?
            }
        }
        .await;
        let update =
            directory::Update::Managed(request, result.map_err(|error| format!("{error:#}")));
        let _ = events.send((tab_id, UiEvent::HostDirectory(Box::new(update))));
    });
}

pub(crate) fn revoke(tab: &mut Tab, events: &mpsc::UnboundedSender<(usize, UiEvent)>) {
    let Some(HostPicker::PairedDevices(list)) = &mut tab.app.host_picker else {
        return;
    };
    if list.mode != Mode::Confirm(Change::Revoke) {
        return;
    }
    let (Some(device), Some(admin)) = (list.incoming_at(list.selected), list.admin.clone()) else {
        return;
    };
    let id = device.id.clone();
    let request = list.request;
    list.mode = Mode::Applying(Change::Revoke);
    let events = events.clone();
    let tab_id = tab.id;
    tokio::spawn(async move {
        let result = match admin.revoke_lan_device(&id).await {
            Ok(()) => Ok(()),
            // The local Core returns 404 if another client already removed this grant.
            Err(error)
                if error
                    .downcast_ref::<RemoteServerHttpError>()
                    .is_some_and(|http| http.status() == 404) =>
            {
                Ok(())
            }
            Err(error) => Err(format!("{error:#}")),
        };
        let update = DeviceUpdate::Revoked { id, result };
        let _ = events.send((tab_id, UiEvent::PairedDevices(request, Box::new(update))));
    });
}
