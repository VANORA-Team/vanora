//! User settings for the Relay endpoint and the local Core listener.

use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    path::Path,
};

use crate::protocol::lan::is_direct_ip;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Preferences shared by the remote menu and the Core launcher.
#[derive(Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RemoteOptions {
    pub relay_url: Option<String>,
    pub hostname: Option<String>,
    #[serde(default)]
    pub relay_auto_approve_same_account: bool,
    pub listen: Option<Listen>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Listen {
    Interface {
        interface: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        port: u16,
    },
    Address(SocketAddr),
}

impl Listen {
    pub fn port(&self) -> u16 {
        match self {
            Self::Interface { port, .. } => *port,
            Self::Address(address) => address.port(),
        }
    }
}

impl RemoteOptions {
    pub fn load() -> Result<Self> {
        let path = crate::runtime::user_settings_path()?;
        crate::runtime::read_user_settings_value(&path, "remote")?
            .map(serde_json::from_value)
            .transpose()
            .map(Option::unwrap_or_default)
            .context("read remote settings")
    }

    /// Resolve an interface's current IP each time the Core starts.
    pub fn listen_address(&self) -> Result<Option<SocketAddr>> {
        match &self.listen {
            Some(Listen::Address(address)) => Ok(Some(*address)),
            Some(Listen::Interface {
                interface,
                label,
                port,
            }) => {
                let ip = listening_interfaces()?
                    .into_iter()
                    .find(|item| item.id == *interface)
                    .and_then(|item| item.address)
                    .with_context(|| {
                        format!(
                            "Listen interface {:?} has no active private IP address",
                            label.as_deref().unwrap_or(interface)
                        )
                    })?;
                Ok(Some(SocketAddr::new(ip, *port)))
            }
            None => Ok(None),
        }
    }

    pub fn save(&self, directory: &Path) -> Result<()> {
        let value = if self == &Self::default() {
            None
        } else {
            Some(serde_json::to_value(self)?)
        };
        crate::runtime::set_settings_value_at(&directory.join("settings.json"), "remote", value)
    }
}

pub struct NetworkInterface {
    pub id: String,
    pub name: String,
    pub address: Option<IpAddr>,
}

pub fn listening_interfaces() -> Result<Vec<NetworkInterface>> {
    let mut addresses = if_addrs::get_if_addrs().context("list network interfaces")?;
    addresses.retain(|item| !item.is_loopback());
    // Pick one stable address per interface, preferring IPv4 for direct pairing.
    // A link-local address should only win when the interface has no routed address.
    addresses.sort_unstable_by_key(|item| (item.is_link_local(), item.ip()));
    let mut interfaces = BTreeMap::new();
    for address in addresses {
        let ip = address.ip();
        let active = address.is_oper_up() && is_direct_ip(ip);
        // The Windows name is display text and can change, so use the adapter identifier.
        #[cfg(windows)]
        let id = address.adapter_name;
        #[cfg(not(windows))]
        let id = address.name.clone();
        let item = interfaces.entry(id.clone()).or_insert(NetworkInterface {
            id,
            name: address.name,
            address: None,
        });
        if active && item.address.is_none() {
            item.address = Some(ip);
        }
    }
    let mut interfaces: Vec<_> = interfaces.into_values().collect();
    interfaces.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    Ok(interfaces)
}
