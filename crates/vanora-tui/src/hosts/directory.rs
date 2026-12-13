//! The host picker and My devices share the same device identities and saved aliases.

use uuid::Uuid;

use crate::widgets::text;
use vanora_core::remote::devices::discover_devices;

use super::*;

#[cfg(test)]
mod tests;

pub(crate) enum Update {
    Discovered(Uuid, Result<Vec<Device>, String>),
    Paired(Result<Device, String>),
    Managed(Uuid, Result<(), String>),
}

pub(super) fn available_name(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if base != "local" && !taken(base) {
        return base.to_owned();
    }
    (2..)
        .map(|index| format!("{base}-{index}"))
        .find(|name| !taken(name))
        .expect("a finite list always has an unused suffix")
}

pub(super) fn insert_device(profiles: &mut HostProfiles, device: Device) -> String {
    let alias = device_alias(profiles, &device, &HashMap::new());
    profiles.insert(alias.clone(), HostProfile::Device(Box::new(device)));
    alias
}

fn device_alias(
    profiles: &HostProfiles,
    device: &Device,
    reserved: &HashMap<String, String>,
) -> String {
    if let Some((alias, _)) = reserved.iter().find(|(_, id)| **id == device.host_id) {
        return alias.clone();
    }
    if let Some((alias, _)) = profiles.iter().find(|(_, profile)| {
        matches!(profile, HostProfile::Device(saved) if saved.host_id == device.host_id)
    }) {
        return alias.clone();
    }
    if let Some((alias, _)) = profiles.iter().find(|(_, profile)| {
        matches!(profile, HostProfile::Paired(saved) if saved.certificate() == device.certificate())
    }) {
        alias.clone()
    } else {
        let base = if vanora_core::remote::validate_pairing_name(&device.name).is_ok() {
            &device.name
        } else {
            "device"
        };
        let fingerprint: String = device.host_id.chars().take(12).collect();
        available_name(&format!("{base}-{fingerprint}"), |name| {
            profiles.contains_key(name) || reserved.contains_key(name)
        })
    }
}

pub(super) const EMPTY_HINT: &str =
    "Enable Remote on the other computer · Use the same account or pair";

pub(super) fn display_name(alias: &str, profiles: &HostProfiles) -> String {
    let Some(HostProfile::Device(device)) = profiles.get(alias) else {
        return alias.to_owned();
    };
    let name = sanitize_single_line(&device.name);
    let fingerprint: String = device.host_id.chars().take(12).collect();
    let generated = alias
        .rsplit_once('-')
        .is_some_and(|(_, suffix)| suffix == fingerprint);
    if !generated && alias != name {
        return format!("{name} [{alias}]");
    }
    let duplicate = profiles.iter().any(|(other, profile)| {
        other != alias
            && match profile {
                HostProfile::Device(other) => other.name == device.name,
                _ => *other == name,
            }
    });
    if duplicate {
        let short: String = fingerprint.chars().take(6).collect();
        format!("{name} [{short}]")
    } else {
        name
    }
}

pub(super) fn label(alias: &str, profiles: &HostProfiles) -> String {
    let Some(profile) = profiles.get(alias) else {
        return alias.to_owned();
    };
    match profile {
        HostProfile::Device(device) => {
            let status = if device.online { "Online" } else { "Offline" };
            format!("{} · {status}", display_name(alias, profiles))
        }
        HostProfile::Paired(_) => format!("{alias} · Paired"),
        HostProfile::Configured(_) => alias.to_owned(),
    }
}

pub(super) fn discover(
    request: Uuid,
    tab: usize,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let events = events.clone();
    tokio::spawn(async move {
        let result = discover_devices()
            .await
            .map_err(|error| format!("{error:#}"));
        let update = Update::Discovered(request, result);
        let _ = events.send((tab, UiEvent::HostDirectory(Box::new(update))));
    });
}

impl Hosts {
    fn remember_device(&mut self, device: Device) -> String {
        let alias = device_alias(&self.profiles, &device, &self.device_aliases);
        self.device_aliases
            .insert(alias.clone(), device.host_id.clone());
        self.profiles
            .insert(alias.clone(), HostProfile::Device(Box::new(device)));
        alias
    }

    fn refresh_autocomplete(&mut self) {
        self.autocomplete = autocomplete_items(
            &self.profiles,
            matches!(self.primary(), SessionMode::Local(_)),
        );
    }

    pub(crate) fn update_directory(&mut self, requester: usize, update: Update, tabs: &mut [Tab]) {
        let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester) else {
            return;
        };
        let app = &mut tab.app;
        match update {
            Update::Discovered(request, result) => {
                let current = match &app.host_picker {
                    Some(HostPicker::List(list)) => list.request == Some(request),
                    Some(HostPicker::PairedDevices(list)) => list.awaiting_discovery(request),
                    _ => false,
                };
                if !current {
                    return;
                }
                let error = match result {
                    Ok(devices) => {
                        let visible: HashSet<_> =
                            devices.iter().map(|device| &device.host_id).collect();
                        self.profiles.retain(|_, profile| {
                            !matches!(profile, HostProfile::Device(device) if !visible.contains(&device.host_id))
                        });
                        for device in devices {
                            self.remember_device(device);
                        }
                        self.refresh_autocomplete();
                        None
                    }
                    Err(error) => Some(format!(
                        "Discovery failed · {}",
                        sanitize_single_line(&error)
                    )),
                };
                match &mut app.host_picker {
                    Some(HostPicker::List(list)) => {
                        list.request = None;
                        list.notice = error;
                        list.sync(self);
                    }
                    Some(HostPicker::PairedDevices(list)) => list.discovered(&self.profiles, error),
                    _ => {}
                }
            }
            Update::Paired(result) => match result {
                Ok(device) => {
                    let alias = self.remember_device(device);
                    let name = display_name(&alias, &self.profiles);
                    self.refresh_autocomplete();
                    if matches!(app.host_picker, Some(HostPicker::Pairing)) {
                        open_remote(app, REMOTE_DEVICES);
                    }
                    app.status = format!("Paired with {name} · Use /host to open a workspace");
                    app.set_flash(app.status.clone(), Duration::from_secs(5));
                }
                Err(error) => {
                    if matches!(app.host_picker, Some(HostPicker::Pairing)) {
                        app.host_picker = Some(HostPicker::Invitation {
                            transport: RemoteSwitches::load().ok().and_then(HostTransport::enabled),
                            input: String::new(),
                        });
                    }
                    app.report_diagnostic(
                        &format!("Could not pair device · {error}"),
                        Duration::from_secs(5),
                    );
                }
            },
            Update::Managed(request, result) => {
                if let Some(HostPicker::PairedDevices(list)) = &mut app.host_picker
                    && list.request == request
                {
                    list.managed(&mut self.profiles, result);
                    self.refresh_autocomplete();
                }
            }
        }
        for tab in tabs {
            tab.app.host_autocomplete_items = Arc::clone(&self.autocomplete);
        }
    }
}

pub(crate) struct Picker {
    rows: Vec<Row>,
    pub(crate) selected: usize,
    request: Option<Uuid>,
    notice: Option<String>,
}

struct Row {
    name: Option<String>,
    label: String,
}

impl Picker {
    pub(crate) fn new(names: impl IntoIterator<Item = String>, can_review: bool) -> Self {
        let rows = names
            .into_iter()
            .map(|name| Row {
                label: name.clone(),
                name: Some(name),
            })
            .chain(can_review.then(|| Row {
                name: None,
                label: "Workspace trust…".into(),
            }))
            .collect();
        Self {
            rows,
            selected: 0,
            request: None,
            notice: None,
        }
    }

    pub(super) fn refresh(
        &mut self,
        hosts: &Hosts,
        tab: usize,
        events: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        self.sync(hosts);
        let request = Uuid::new_v4();
        self.request = Some(request);
        discover(request, tab, events);
    }

    fn sync(&mut self, hosts: &Hosts) {
        let can_review = self.rows.last().is_some_and(|row| row.name.is_none());
        let mut next = Self::new(
            hosts.autocomplete.iter().map(|item| item.value.clone()),
            can_review,
        );
        for row in &mut next.rows {
            if let Some(name) = &row.name {
                row.label = label(name, &hosts.profiles);
            }
        }
        self.selected = self
            .rows
            .get(self.selected)
            .and_then(|old| next.rows.iter().position(|row| row.name == old.name))
            .unwrap_or_default();
        self.rows = next.rows;
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn handle_key(&mut self, code: KeyCode) -> Action {
        match code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.len().saturating_sub(1)),
            KeyCode::Enter if let Some(row) = self.rows.get(self.selected) => {
                return match &row.name {
                    Some(name) => Action::OpenHost(name.clone()),
                    None => Action::HostWorkspace(HostWorkspaceAction::ReviewCurrent),
                };
            }
            _ => {}
        }
        Action::None
    }

    pub(super) fn render(&self, width: usize, max_rows: usize) -> HostPickerRows {
        let row = |token, value: &str| {
            Line::from(text::span(theme::fg(token), text::clip_text(value, width)))
        };
        let mut output = HostPickerRows::default();
        output
            .lines
            .extend([Line::default(), row("accent", "── Hosts ──")]);
        let notice = if self.request.is_some() {
            Some("Looking for devices…")
        } else {
            self.notice.as_deref()
        };
        let footer_rows = 1 + usize::from(notice.is_some() && max_rows >= 5);
        let visible = max_rows
            .saturating_sub(output.lines.len() + footer_rows)
            .clamp(1, 7);
        let first = self.selected.saturating_sub(visible - 1);
        for (index, entry) in self.rows.iter().enumerate().skip(first).take(visible) {
            let (token, prefix) = if index == self.selected {
                ("accent", "› ")
            } else {
                ("text", "  ")
            };
            output.mouse_rows.push((
                output.lines.len(),
                PickerMouseRow {
                    target: PickerMouseTarget::Hosts,
                    item: index,
                    activate: PickerMouseActivate::Immediate,
                },
            ));
            output.lines.push(row(
                token,
                &format!("{prefix}{}", sanitize_single_line(&entry.label)),
            ));
        }
        if let Some(notice) = notice
            && (footer_rows > 1 || self.rows.is_empty())
        {
            output.lines.push(row("dim", notice));
        }
        let footer = if self.request.is_none()
            && !self
                .rows
                .iter()
                .any(|row| row.name.as_deref().is_some_and(|name| name != "local"))
        {
            EMPTY_HINT
        } else {
            "↑/↓ select · Enter open · Esc close"
        };
        output.lines.push(row("dim", footer));
        output
    }
}
