//! Edit remote settings and choose a network interface.

use crate::{LineEditor, session::user_config_dir};
use anyhow::Result;
use crossterm::event::KeyCode;
use vanora_core::protocol::lan::is_lan_ip;
use vanora_core::remote::{
    RemoteOptions,
    options::{Listen, NetworkInterface, listening_interfaces},
    relay::service_url,
    validate_pairing_name,
};

const LABELS: [&str; 2] = ["Relay URL", "Hostname"];
const DEFAULTS: [&str; 2] = ["Default Relay", "System hostname"];
const DEFAULT_PORT: u16 = 7717;
pub(super) const ALL_LAN: &str = "All LAN interfaces";

pub(crate) struct Advanced {
    fields: [LineEditor; LABELS.len()],
    listen: Option<Listen>,
    relay_auto_approve_same_account: bool,
    pub(crate) interface_picker: Option<InterfacePicker>,
    pub(crate) selected: usize,
    pub(crate) error: Option<String>,
}

impl Advanced {
    pub(crate) const INTERFACE: usize = LABELS.len();
    pub(crate) const SAVE: usize = Self::INTERFACE + 1;

    pub(crate) fn open() -> Self {
        match RemoteOptions::load() {
            Ok(options) => Self::form(options, None),
            Err(error) => Self::form(RemoteOptions::default(), Some(format!("{error:#}"))),
        }
    }

    fn form(options: RemoteOptions, error: Option<String>) -> Self {
        Self {
            fields: [
                LineEditor::at_end(options.relay_url.unwrap_or_default()),
                LineEditor::at_end(options.hostname.unwrap_or_default()),
            ],
            listen: options.listen,
            relay_auto_approve_same_account: options.relay_auto_approve_same_account,
            interface_picker: None,
            selected: 0,
            error,
        }
    }

    pub(crate) fn input(&self) -> Option<(&'static str, &str)> {
        if self.interface_picker.is_some() {
            return None;
        }
        Some((
            LABELS.get(self.selected)?,
            self.fields[self.selected].as_str(),
        ))
    }

    pub(crate) fn editor(&mut self) -> Option<&mut LineEditor> {
        if self.interface_picker.is_some() {
            return None;
        }
        self.fields.get_mut(self.selected)
    }

    pub(crate) fn field(&self, index: usize) -> Option<(&'static str, &'static str, &LineEditor)> {
        let input = self.fields.get(index)?;
        Some((LABELS[index], DEFAULTS[index], input))
    }

    pub(crate) fn listen_label(&self) -> String {
        match &self.listen {
            Some(Listen::Interface {
                interface, label, ..
            }) => label.as_ref().unwrap_or(interface).clone(),
            Some(Listen::Address(address)) => address.to_string(),
            None => ALL_LAN.to_owned(),
        }
    }

    pub(crate) fn open_interfaces(&mut self) {
        match listening_interfaces() {
            Ok(interfaces) => {
                let current = match &self.listen {
                    Some(Listen::Interface { interface, .. }) => interfaces
                        .iter()
                        .position(|item| item.id == *interface)
                        .map(|index| index + 1),
                    Some(Listen::Address(address)) => interfaces
                        .iter()
                        .position(|item| item.address == Some(address.ip()))
                        .map(|index| index + 1),
                    None => Some(0),
                };
                self.interface_picker = Some(InterfacePicker {
                    interfaces,
                    selected: current.unwrap_or(0),
                    current,
                });
                self.error = None;
            }
            Err(error) => self.error = Some(format!("{error:#}")),
        }
    }

    pub(crate) fn handle_interface_key(&mut self, key: KeyCode) -> bool {
        let Some(picker) = self.interface_picker.as_mut() else {
            return false;
        };
        match key {
            KeyCode::Up => picker.selected = picker.selected.saturating_sub(1),
            KeyCode::Down => picker.selected = (picker.selected + 1).min(picker.interfaces.len()),
            KeyCode::Enter => self.apply_interface(),
            _ => {}
        }
        true
    }

    fn apply_interface(&mut self) {
        let Some(picker) = self.interface_picker.take() else {
            return;
        };
        let port = self.listen.as_ref().map_or(DEFAULT_PORT, Listen::port);
        self.listen = picker
            .selected
            .checked_sub(1)
            .and_then(|index| picker.interfaces.get(index))
            .map(|item| Listen::Interface {
                interface: item.id.clone(),
                label: Some(item.name.clone()),
                port,
            });
    }

    pub(crate) fn save(&self) -> Result<()> {
        let options = self.options()?;
        options.save(&user_config_dir()?)
    }

    fn options(&self) -> Result<RemoteOptions> {
        let [url, hostname] = self.fields.each_ref().map(|input| {
            let value = input.as_str().trim();
            (!value.is_empty()).then_some(value)
        });
        let relay_url = url.map(service_url).transpose()?.map(|url| url.to_string());
        if let Some(hostname) = hostname {
            validate_pairing_name(hostname)?;
        }
        Ok(RemoteOptions {
            relay_url,
            hostname: hostname.map(str::to_owned),
            relay_auto_approve_same_account: self.relay_auto_approve_same_account,
            listen: self.listen.clone(),
        })
    }
}

pub(crate) struct InterfacePicker {
    pub(crate) interfaces: Vec<NetworkInterface>,
    pub(crate) selected: usize,
    current: Option<usize>,
}

impl InterfacePicker {
    pub(super) fn checked(&self, index: usize) -> bool {
        self.current == Some(index)
            || (self.current == Some(0)
                && index != 0
                && self.interfaces[index - 1].address.is_some_and(is_lan_ip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    #[test]
    fn default_checks_all_lan_interfaces_and_manual_selection_limits_them() {
        let mut form = Advanced::form(RemoteOptions::default(), None);
        let interfaces = [
            ("Wi-Fi", Some(IpAddr::from([192, 168, 1, 2]))),
            ("Ethernet", Some(IpAddr::from([10, 0, 0, 2]))),
            ("Mesh VPN", Some(IpAddr::from([100, 64, 1, 2]))),
            ("Disconnected", None),
        ]
        .into_iter()
        .map(|(name, address)| NetworkInterface {
            id: name.into(),
            name: name.into(),
            address,
        })
        .collect();
        let picker = InterfacePicker {
            interfaces,
            selected: 1,
            current: Some(0),
        };
        assert!(picker.checked(0) && picker.checked(1) && picker.checked(2));
        assert!(!picker.checked(3) && !picker.checked(4));
        form.interface_picker = Some(picker);
        form.apply_interface();
        assert_eq!(form.listen_label(), "Wi-Fi");
    }

    #[test]
    fn existing_listen_address_survives_editing_other_remote_options() -> Result<()> {
        let saved = serde_json::from_str(r#"{"listen":"192.168.1.42:7800"}"#)?;
        let form = Advanced::form(saved, None);
        assert_eq!(form.listen_label(), "192.168.1.42:7800");
        assert_eq!(
            form.options()?.listen_address()?,
            Some("192.168.1.42:7800".parse()?)
        );
        Ok(())
    }
}
