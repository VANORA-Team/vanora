//! Treat advertisements as route hints until the selected computer proves its identity.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    sync::{Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::time::timeout;

use super::{Controller, Device, Directory, RemotePeer, active_tag, relay_settings, resolve};
use crate::{
    protocol::lan::is_direct_ip,
    remote::{
        options::preferred_lan_ip,
        relay::{RelayPeers, RelaySettings},
    },
};

const SERVICE: &str = "_vanora._tcp.local.";
const BROWSE_TIME: Duration = Duration::from_millis(1200);
const MAX_ADDRESSES: usize = 64;
const CONCURRENCY: usize = 8;
/// Requests that start together do not all browse for the same device.
const BROWSE_PAUSE: Duration = Duration::from_secs(5);
/// How long a device that only Relay reaches is not looked for on the LAN
/// again, unless this computer changes to another network.
const LAN_RETRY: Duration = Duration::from_secs(300);

/// Until when a device counts as unreachable on the LAN, and the address of
/// this computer on that network. The wall clock goes on during sleep.
type Unreachable = BTreeMap<String, (SystemTime, Option<IpAddr>)>;

fn unreachable() -> MutexGuard<'static, Unreachable> {
    static DEVICES: Mutex<Unreachable> = Mutex::new(BTreeMap::new());
    DEVICES.lock().unwrap_or_else(|error| error.into_inner())
}

fn mark_unreachable(host_id: &str, time: Duration) {
    let mark = (SystemTime::now() + time, preferred_lan_ip());
    unreachable().insert(host_id.to_owned(), mark);
}

pub(super) fn retry_lan(host_id: &str) {
    unreachable().remove(host_id);
}

pub(super) fn recently_unreachable(host_id: &str) -> bool {
    let mut devices = unreachable();
    // A mark further ahead than any that is set comes from a changed clock.
    devices.retain(|_, (until, _)| {
        until
            .duration_since(SystemTime::now())
            .is_ok_and(|left| left <= LAN_RETRY)
    });
    devices
        .get(host_id)
        .is_some_and(|(_, network)| *network == preferred_lan_ip())
}

/// The LAN was not searched, because another request does that now or did it a
/// moment ago.
#[derive(Debug, thiserror::Error)]
#[error("no recent LAN response from {0}")]
struct AlreadySearched(String);

struct Browser(ServiceDaemon);

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

async fn browse(accept: impl Fn(&str) -> bool) -> BTreeSet<(String, SocketAddr)> {
    let mut addresses = BTreeSet::new();
    let Ok(browser) = ServiceDaemon::new().map(Browser) else {
        return addresses;
    };
    let Ok(events) = browser.0.browse(SERVICE) else {
        return addresses;
    };
    let _ = timeout(BROWSE_TIME, async {
        while let Ok(event) = events.recv_async().await {
            let ServiceEvent::ServiceResolved(service) = event else {
                continue;
            };
            let Some(id) = service.get_property_val_str("id") else {
                continue;
            };
            if service.get_property_val_str("v") != Some("1")
                || id.len() != 64
                || !id
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                || service.get_port() == 0
                || !accept(id)
            {
                continue;
            }
            for address in service.get_addresses() {
                let ip = address.to_ip_addr();
                if is_direct_ip(ip) {
                    addresses.insert((id.to_owned(), SocketAddr::new(ip, service.get_port())));
                    if addresses.len() >= MAX_ADDRESSES {
                        return;
                    }
                }
            }
        }
    })
    .await;
    addresses
}

type Connected = (Device, RemotePeer);
type Devices = BTreeMap<String, Device>;

async fn reachable(
    probes: impl Iterator<Item = impl Future<Output = Result<Connected>>>,
    budget: Duration,
) -> Devices {
    let probes = stream::iter(probes).buffer_unordered(CONCURRENCY);
    tokio::pin!(probes);
    let mut online = Devices::new();
    let _ = timeout(budget, async {
        while let Some(result) = probes.next().await {
            if let Ok((device, _client)) = result {
                online
                    .entry(device.host_id.clone())
                    .and_modify(|current| current.retain_addresses(&device))
                    .or_insert(device);
            }
        }
    })
    .await;
    online
}

impl Controller {
    async fn peers(&self, settings: Option<&RelaySettings>) -> RelayPeers {
        if let Some(settings) = settings
            && settings.uses_vanora_account()
            && self.key.is_some()
            && relay_settings().ok().as_ref() == Some(settings)
            && let Ok(Ok(peers)) = timeout(Duration::from_secs(4), settings.peers(resolve)).await
        {
            return peers;
        }
        RelayPeers::default()
    }

    async fn discover_lan(&self, known: &Devices) -> Devices {
        if self.key.is_none() && known.is_empty() {
            return Devices::new();
        }
        let mut addresses =
            browse(|id| id != self.host_id && (self.key.is_some() || known.contains_key(id))).await;
        for (id, device) in known {
            for address in &device.addresses {
                addresses.insert((id.clone(), *address));
            }
        }
        let probes = addresses
            .into_iter()
            .map(|(id, address)| async move { self.lan(&id, address).await });
        reachable(probes, Duration::from_secs(3)).await
    }

    pub(super) async fn discover(&self) -> Result<Vec<Device>> {
        let mut known = self.saved.visible(self.tag.as_deref());
        known.remove(&self.host_id);
        let settings = relay_settings().ok();
        let (mut online, peers) =
            tokio::join!(self.discover_lan(&known), self.peers(settings.as_ref()));
        unreachable().retain(|id, _| !online.contains_key(id));
        if let Some(settings) = settings.as_ref()
            && relay_settings()
                .as_ref()
                .is_ok_and(|active| active == settings)
        {
            let mut candidates = BTreeMap::new();
            for (id, device) in &known {
                if device.matches_relay(settings) && self.saved.token(id).is_some() {
                    candidates.insert(id.clone(), device.certificate.clone());
                }
            }
            for peer in peers.peers {
                if peer.host_id != self.host_id {
                    candidates.insert(peer.host_id, peer.certificate);
                }
            }
            for id in &peers.disabled_host_ids {
                candidates.remove(id);
            }
            candidates.retain(|id, _| !online.contains_key(id));
            let probes = candidates.into_iter().map(|(id, certificate)| async move {
                self.relay(&id, &certificate, settings).await
            });
            online.extend(reachable(probes, Duration::from_secs(5)).await);
        }
        if self.tag != active_tag() {
            return super::saved_devices();
        }
        Directory::update(|saved| {
            for id in &peers.disabled_host_ids {
                saved.withdraw(self.tag.as_deref(), id);
            }
            for device in online.values() {
                saved.remember(device);
            }
            let mut visible = saved.visible(self.tag.as_deref());
            visible.remove(&self.host_id);
            for (id, device) in &mut visible {
                device.online = online.contains_key(id);
            }
            visible.into_values().collect()
        })
    }

    fn relay_can_route(&self, device: &Device) -> bool {
        relay_settings().is_ok_and(|settings| {
            device.can_route(&settings, self.saved.token(&device.host_id).is_some())
        })
    }

    async fn connect_lan(&self, device: &Device) -> Result<Connected> {
        let cached = stream::iter(device.addresses.clone())
            .map(|address| self.lan(&device.host_id, address))
            .buffer_unordered(CONCURRENCY)
            .filter_map(|result| std::future::ready(result.ok()));
        tokio::pin!(cached);
        if let Some(connected) = cached.next().await {
            return Ok(connected);
        }
        if self.relay_can_route(device) {
            if recently_unreachable(&device.host_id) {
                return Err(AlreadySearched(device.name.clone()).into());
            }
            mark_unreachable(&device.host_id, BROWSE_PAUSE);
        }
        let addresses = browse(|id| id == device.host_id)
            .await
            .into_iter()
            .filter(|(_, address)| !device.addresses.contains(address));
        let probes = stream::iter(addresses)
            .map(|(_, address)| self.lan(&device.host_id, address))
            .buffer_unordered(CONCURRENCY);
        tokio::pin!(probes);
        timeout(super::LAN_TIMEOUT, async {
            while let Some(result) = probes.next().await {
                if let Ok(connected) = result {
                    return Ok(connected);
                }
            }
            anyhow::bail!("no verified LAN connection to {}", device.name)
        })
        .await
        .context("LAN discovery timed out")?
    }

    async fn connect_relay(&self, device: &Device) -> Result<Connected> {
        let settings = relay_settings()?;
        let id = &device.host_id;
        let cached = device.can_route(&settings, self.saved.token(id).is_some());
        let attempt = if cached {
            self.relay(id, &device.certificate, &settings).await
        } else {
            Err(anyhow::anyhow!("no paired route on this Relay"))
        };
        if attempt.is_ok() || !settings.uses_vanora_account() || device.account_tag.is_none() {
            return attempt;
        }
        let peers = self.peers(Some(&settings)).await;
        if let Some(peer) = peers.peers.iter().find(|peer| {
            peer.host_id == device.host_id && (!cached || peer.certificate != device.certificate)
        }) {
            return self.relay(id, &peer.certificate, &settings).await;
        }
        attempt
    }

    pub(super) async fn connect(&self, device: &Device, prefer_relay: bool) -> Result<RemotePeer> {
        let id = &device.host_id;
        // Away from its LAN every address of the device would have to time out
        // before Relay gets its turn.
        let away = recently_unreachable(id) && self.relay_can_route(device);
        let relay_first = prefer_relay || away;
        let mut not_on_lan = false;
        let mut failure = None;
        for via_relay in [relay_first, !relay_first] {
            if via_relay && device.relay_url.is_none() && device.account_tag.is_none() {
                continue;
            }
            let result = if via_relay {
                self.connect_relay(device).await
            } else {
                self.connect_lan(device).await
            };
            match &result {
                Ok(_) if !via_relay => retry_lan(id),
                Ok(_) if not_on_lan => mark_unreachable(id, LAN_RETRY),
                Ok(_) => {}
                // Without Relay only the LAN is left, so look there again.
                Err(_) if via_relay => retry_lan(id),
                Err(error) => not_on_lan = !error.is::<AlreadySearched>(),
            }
            match result {
                Ok((mut current, client)) => {
                    current.retain_addresses(device);
                    if current.addresses != device.addresses
                        || current.certificate != device.certificate
                        || current.relay_url != device.relay_url
                        || current.name != device.name
                        || current.account_tag != device.account_tag
                    {
                        Directory::update(|saved| saved.remember(&current))?;
                    }
                    return Ok(client);
                }
                Err(error) => failure = Some(error),
            }
        }
        Err(failure.context("no route to the selected device")?)
    }
}
