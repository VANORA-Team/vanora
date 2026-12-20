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

/// The port paired devices reach a Core on unless the Remote settings name one.
pub const DEFAULT_LAN_PORT: u16 = 7717;

/// Where a Core listens for paired devices while Remote is on: the address the
/// Remote settings name, or else every active private address on
/// [`DEFAULT_LAN_PORT`], the one the default route uses first.
pub fn lan_listen_addresses(options: &RemoteOptions) -> Result<Vec<SocketAddr>> {
    if let Some(address) = options.listen_address()? {
        anyhow::ensure!(
            is_direct_ip(address.ip()),
            "the Remote listen address {address} is not a private address"
        );
        return Ok(vec![address]);
    }
    default_lan_addresses()
}

/// Every active private address on [`DEFAULT_LAN_PORT`], the one the default
/// route uses first.
pub fn default_lan_addresses() -> Result<Vec<SocketAddr>> {
    let interfaces = if_addrs::get_if_addrs().context("list host interfaces")?;
    let (primary, others) = select_lan_addresses(
        interfaces
            .iter()
            .filter(|item| item.is_oper_up())
            .map(|item| item.ip()),
        preferred_lan_ip(),
    )?;
    Ok(std::iter::once(primary)
        .chain(others)
        .map(|ip| SocketAddr::new(ip, DEFAULT_LAN_PORT))
        .collect())
}

fn preferred_lan_ip() -> Option<IpAddr> {
    // A UDP connect selects the route without sending any datagram.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().ok()?.ip())
}

fn select_lan_addresses(
    interfaces: impl Iterator<Item = IpAddr>,
    preferred: Option<IpAddr>,
) -> Result<(IpAddr, Vec<IpAddr>)> {
    let mut addresses = interfaces
        .filter(|ip| crate::protocol::lan::is_lan_ip(*ip))
        .collect::<Vec<_>>();
    let primary = addresses
        .iter()
        .copied()
        .min_by_key(|ip| {
            let link_local = matches!(ip, IpAddr::V4(ip) if ip.is_link_local());
            (Some(*ip) != preferred, link_local, ip.is_ipv6())
        })
        .context("no active private address was found for LAN pairing")?;
    addresses.retain(|ip| *ip != primary);
    addresses.sort_unstable();
    addresses.dedup();
    Ok((primary, addresses))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_lan_addresses_are_used_even_when_a_tunnel_owns_the_default_route() -> Result<()> {
        let wifi = IpAddr::from([192, 168, 1, 20]);
        let ethernet = IpAddr::from([10, 1, 2, 3]);
        let tunnel = IpAddr::from([198, 18, 0, 1]);
        let local = IpAddr::from([169, 254, 1, 2]);
        let ula = "fd00::1234".parse()?;
        let excluded = [
            tunnel,
            IpAddr::from([127, 0, 0, 1]),
            IpAddr::from([100, 64, 1, 2]),
            "2001:db8::1".parse()?,
        ];
        let addresses = [local, ula, wifi, ethernet, wifi]
            .into_iter()
            .chain(excluded);
        let (primary, extra) = select_lan_addresses(addresses.clone(), Some(tunnel))?;
        assert_eq!(primary, wifi);
        assert_eq!(extra, [ethernet, local, ula]);
        let (primary, extra) = select_lan_addresses(addresses, Some(ethernet))?;
        assert_eq!(primary, ethernet);
        assert_eq!(extra, [local, wifi, ula]);
        assert!(select_lan_addresses(excluded.into_iter(), Some(wifi)).is_err());
        Ok(())
    }
}
