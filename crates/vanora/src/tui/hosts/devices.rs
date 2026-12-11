//! Paired hosts saved by this controller and devices authorized by the local Core.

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

#[derive(PartialEq)]
enum Mode {
    Browse,
    Confirm,
    Revoking,
}

pub(crate) struct DeviceList {
    pub(crate) request: Uuid,
    pub(crate) selected: usize,
    outgoing: Vec<String>,
    incoming: Vec<PairedDevice>,
    incoming_status: String,
    admin: Option<RemoteServerClient>,
    mode: Mode,
    error: Option<String>,
}

impl DeviceList {
    fn new(hosts: Result<BTreeMap<String, PairedHost>>) -> Self {
        let outgoing = match hosts {
            Ok(hosts) if hosts.is_empty() => vec!["Outgoing · No paired hosts".into()],
            Ok(hosts) => hosts
                .into_keys()
                .map(|name| format!("Outgoing · {name}"))
                .collect(),
            Err(error) => vec![format!("Outgoing · Unavailable · {error:#}")],
        };
        Self {
            request: Uuid::new_v4(),
            selected: 0,
            outgoing,
            incoming: Vec::new(),
            incoming_status: "Incoming · Loading…".into(),
            admin: None,
            mode: Mode::Browse,
            error: None,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.outgoing.len() + self.incoming.len().max(1)
    }

    pub(crate) fn can_select(&self) -> bool {
        self.mode == Mode::Browse
    }

    fn incoming_at(&self, index: usize) -> Option<&PairedDevice> {
        self.incoming.get(index.checked_sub(self.outgoing.len())?)
    }

    pub(super) fn handle_key(&mut self, code: KeyCode) -> Action {
        match self.mode {
            Mode::Browse => match code {
                KeyCode::Up => self.selected = self.selected.saturating_sub(1),
                KeyCode::Down => self.selected = (self.selected + 1).min(self.len() - 1),
                KeyCode::Char('d' | 'D') | KeyCode::Enter
                    if self.incoming_at(self.selected).is_some() =>
                {
                    self.mode = Mode::Confirm;
                    self.error = None;
                }
                _ => {}
            },
            Mode::Confirm => match code {
                KeyCode::Char('y' | 'Y') => return Action::RevokePairedDevice,
                KeyCode::Esc | KeyCode::Char('n' | 'N') => self.mode = Mode::Browse,
                _ => {}
            },
            Mode::Revoking => {}
        }
        Action::None
    }

    pub(crate) fn update(&mut self, update: DeviceUpdate) {
        match update {
            DeviceUpdate::Loaded(Ok((admin, devices))) => {
                self.admin = Some(admin);
                self.incoming = devices;
                self.incoming_status = "Incoming · No authorized devices".into();
            }
            DeviceUpdate::Loaded(Err(error)) => {
                self.incoming_status = format!("Incoming · Unavailable · {error}");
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
        let mut lines = vec![Line::default(), row("accent", "── Paired devices ──")];
        let mut mouse_rows = Vec::new();
        let visible = max_rows
            .saturating_sub(4 + usize::from(self.error.is_some()))
            .clamp(1, self.len());
        let first = self.selected.saturating_sub(visible - 1);
        for index in first..first + visible {
            let label = if let Some(name) = self.outgoing.get(index) {
                name.clone()
            } else if let Some(device) = self.incoming_at(index) {
                let short_id: String = device.id.chars().take(8).collect();
                format!("Incoming · {} [{short_id}]", device.name)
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
            Mode::Browse => "↑/↓ select · Esc back",
            Mode::Confirm => "Revoke access? Y confirm · N cancel",
            Mode::Revoking => "Revoking device access…",
        };
        lines.push(row("dim", hint));
        lines.push(Line::default());
        HostPickerRows {
            lines,
            mouse_rows,
            feedback_rows: None,
        }
    }
}

pub(crate) fn open(
    local_pairing_admin: fn() -> Result<RemoteServerClient>,
    tab: &mut Tab,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let list = DeviceList::new(paired_hosts_database().and_then(|path| read_paired_hosts(&path)));
    let request = list.request;
    tab.app.host_picker = Some(HostPicker::PairedDevices(Box::new(list)));
    let events = events.clone();
    let tab_id = tab.id;
    tokio::spawn(async move {
        let result: Result<_> = async {
            let admin = local_pairing_admin()?;
            let devices = admin.list_lan_devices().await?;
            Ok((admin, devices))
        }
        .await;
        let update = DeviceUpdate::Loaded(result.map_err(|error| format!("{error:#}")));
        let _ = events.send((tab_id, UiEvent::PairedDevices(request, Box::new(update))));
    });
}

pub(crate) fn revoke(tab: &mut Tab, events: &mpsc::UnboundedSender<(usize, UiEvent)>) {
    let Some(HostPicker::PairedDevices(list)) = &mut tab.app.host_picker else {
        return;
    };
    if list.mode != Mode::Confirm {
        return;
    }
    let (Some(device), Some(admin)) = (list.incoming_at(list.selected), list.admin.clone()) else {
        return;
    };
    let id = device.id.clone();
    let request = list.request;
    list.mode = Mode::Revoking;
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
