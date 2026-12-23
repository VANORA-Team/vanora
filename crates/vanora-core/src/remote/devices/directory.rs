//! Device selection, local pairing and authenticated connections to a single host.

mod discovery;
mod store;
#[cfg(test)]
mod tests;

use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::remote::{
    LanInvitation, RemotePeer,
    lan::endpoint_address,
    lan_discovery::LanPairingLink,
    options::preferred_lan_ip,
    relay::{self, RelayPairingCode, RelaySettings},
};
use crate::runtime::account_device_key;

use super::{
    DeviceInfo, authenticate, config_dir, device_info, local_identity, relay_settings, resolve,
};
use discovery::recently_unreachable;
use store::{Directory, account_tag};

const LAN_TIMEOUT: Duration = Duration::from_secs(2);
const RELAY_TIMEOUT: Duration = Duration::from_secs(10);
/// A known Relay route that needs longer than this for one answer is replaced.
const RELAY_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const UNAUTHENTICATED: &str = "device-discovery";
const MAX_SAVED_ADDRESSES: usize = 4;

#[derive(Clone, Deserialize, Serialize)]
pub struct Device {
    pub host_id: String,
    pub name: String,
    #[serde(skip)]
    pub online: bool,
    pub relay_url: Option<String>,
    certificate: String,
    #[serde(default)]
    addresses: Vec<SocketAddr>,
    #[serde(skip)]
    account_tag: Option<String>,
}

impl Device {
    fn from_info(info: DeviceInfo, address: Option<SocketAddr>) -> Result<Self> {
        let relay_url = info
            .relay_url
            .as_deref()
            .map(relay::service_url)
            .transpose()?
            .map(String::from);
        Ok(Self {
            host_id: info.host_id,
            name: info.name,
            online: true,
            relay_url,
            certificate: info.certificate,
            addresses: address.into_iter().collect(),
            account_tag: None,
        })
    }

    pub fn certificate(&self) -> &str {
        &self.certificate
    }

    /// First saved LAN address, if any, for display in paired-host lists.
    pub fn address_hint(&self) -> Option<String> {
        self.addresses.first().map(ToString::to_string)
    }

    pub fn client(&self) -> Result<RemotePeer> {
        RemotePeer::for_device(self.clone())
    }

    fn retain_addresses(&mut self, previous: &Self) {
        for address in &previous.addresses {
            if self.addresses.len() >= MAX_SAVED_ADDRESSES {
                break;
            }
            if !self.addresses.contains(address) {
                self.addresses.push(*address);
            }
        }
    }

    fn matches_relay(&self, settings: &RelaySettings) -> bool {
        self.relay_url.as_deref() == Some(settings.url())
    }

    fn can_route(&self, settings: &RelaySettings, manually_paired: bool) -> bool {
        self.matches_relay(settings)
            && (manually_paired || settings.uses_vanora_account() && self.account_tag.is_some())
    }

    fn offline_disable_available(&self) -> bool {
        self.account_tag.is_some()
            && relay_settings().is_ok_and(|settings| {
                settings.uses_vanora_account() && self.matches_relay(&settings)
            })
    }

    pub fn can_disable(&self) -> bool {
        self.online || self.offline_disable_available()
    }

    pub async fn disable(&self) -> Result<()> {
        let controller = Controller::load()?;
        let current = controller.selected(&self.host_id)?;
        let client = if self.online || !current.offline_disable_available() {
            match controller.connect(&current, false).await {
                Ok(client) => Some(client),
                Err(error) if !current.offline_disable_available() => {
                    return Err(error.context("offline device can only be forgotten locally"));
                }
                Err(_) => None,
            }
        } else {
            None
        };
        if let Some(client) = client {
            client.disable_remote().await?;
        } else {
            ensure!(
                current.account_tag == active_tag(),
                "Vanora account changed while connecting to the device"
            );
            RelaySettings::official()?
                .disable_peer(&current.host_id, resolve)
                .await?;
        }
        Directory::update(|saved| saved.withdraw(current.account_tag.as_deref(), &current.host_id))
    }

    pub fn forget(&self) -> Result<()> {
        Directory::update(|saved| saved.forget(self))
    }

    /// Connect to this device, over the `last` route if that still works.
    pub(crate) async fn connect(
        &self,
        last: Option<DeviceRoute>,
        prefer_relay: bool,
    ) -> Result<DeviceRoute> {
        let controller = Controller::load()?;
        let current = controller.selected(&self.host_id)?;
        let grounds = Grounds {
            account: controller.tag.clone(),
            pairing: controller.saved.token(&self.host_id).map(str::to_owned),
            relay: relay_settings().ok(),
            network: preferred_lan_ip(),
        };
        let via_relay = prefer_relay || recently_unreachable(&self.host_id);
        if let Some(last) = last
            && last.grounds == grounds
            && last.client.relay.is_some() == via_relay
            && last.answers().await
        {
            return Ok(last);
        }
        Ok(DeviceRoute {
            client: controller.connect(&current, prefer_relay).await?,
            grounds,
        })
    }

    /// Look for this device on the LAN again before Relay is used.
    pub(crate) fn retry_lan(&self) {
        discovery::retry_lan(&self.host_id);
    }
}

/// What a route to a device rests on. A route ends when any of it changes, as
/// after a sign-out or in another network.
#[derive(Clone, Eq, PartialEq)]
struct Grounds {
    account: Option<String>,
    pairing: Option<String>,
    relay: Option<RelaySettings>,
    network: Option<IpAddr>,
}

/// A verified way to a device, with the session that was opened over it.
#[derive(Clone)]
pub(crate) struct DeviceRoute {
    pub(crate) client: RemotePeer,
    grounds: Grounds,
}

impl DeviceRoute {
    /// Whether the device still answers over this route and accepts its
    /// session. This is one request, a new route takes several.
    async fn answers(&self) -> bool {
        let limit = if self.client.relay.is_some() {
            RELAY_CHECK_TIMEOUT
        } else {
            LAN_TIMEOUT
        };
        matches!(timeout(limit, self.client.route_access()).await, Ok(Ok(_)))
    }
}

fn active_tag() -> Option<String> {
    account_device_key()
        .ok()
        .flatten()
        .as_ref()
        .map(account_tag)
}

pub fn saved_devices() -> Result<Vec<Device>> {
    Ok(Directory::load()?
        .visible(active_tag().as_deref())
        .into_values()
        .collect())
}

struct Controller {
    host_id: String,
    seed: [u8; 32],
    key: Option<[u8; 32]>,
    tag: Option<String>,
    saved: Directory,
}

impl Controller {
    fn load() -> Result<Self> {
        let identity = local_identity()?;
        let key = account_device_key().ok().flatten();
        Ok(Self {
            host_id: identity.host_id()?,
            seed: identity.seed(),
            key,
            tag: key.as_ref().map(account_tag),
            saved: Directory::load()?,
        })
    }

    fn selected(&self, host_id: &str) -> Result<Device> {
        ensure!(host_id != self.host_id, "cannot connect to this computer");
        self.saved
            .visible(self.tag.as_deref())
            .remove(host_id)
            .context("device is no longer paired with this controller or account")
    }

    async fn authorize(
        &self,
        mut device: Device,
        client: RemotePeer,
        allow_account: bool,
    ) -> Result<(Device, RemotePeer)> {
        if allow_account
            && let Some(key) = self.key.as_ref()
            && let Ok(account) = authenticate(
                &client,
                &device.host_id,
                &device.certificate,
                key,
                &self.seed,
            )
            .await
            && account
                .route_access()
                .await
                .is_ok_and(|access| access.is_owner())
        {
            ensure!(self.tag == active_tag(), "Vanora account changed");
            device.account_tag.clone_from(&self.tag);
            return Ok((device, account));
        }
        let token = self
            .saved
            .token(&device.host_id)
            .context("device did not authenticate this account and has no manual pairing")?;
        let paired = client.with_bearer_token(token)?;
        paired.route_access().await?;
        Ok((device, paired))
    }

    async fn lan(&self, host_id: &str, address: SocketAddr) -> Result<(Device, RemotePeer)> {
        timeout(LAN_TIMEOUT, async {
            let info = super::probe(address).await?;
            ensure!(info.host_id == host_id, "LAN device identity changed");
            let device = Device::from_info(info, Some(address))?;
            let client = RemotePeer::with_lan_certificate(
                &format!("https://{address}"),
                UNAUTHENTICATED,
                &device.certificate,
            )?;
            self.authorize(device, client, true).await
        })
        .await
        .context("LAN device did not respond")?
    }

    async fn relay(
        &self,
        host_id: &str,
        certificate: &str,
        settings: &RelaySettings,
    ) -> Result<(Device, RemotePeer)> {
        ensure!(
            settings.uses_vanora_account() || self.saved.token(host_id).is_some(),
            "static Relay connections require a manual pairing"
        );
        timeout(RELAY_TIMEOUT, async {
            let client = relay::device_client(
                settings,
                host_id,
                &self.seed,
                certificate,
                UNAUTHENTICATED,
                resolve,
            )?;
            let info = device_info(&client).await?;
            ensure!(
                info.host_id == host_id && info.certificate == certificate,
                "Relay device identity changed"
            );
            let device = Device::from_info(info, None)?;
            ensure!(device.matches_relay(settings), "device changed Relays");
            self.authorize(device, client, settings.uses_vanora_account())
                .await
        })
        .await
        .context("Relay device did not respond")?
    }
}

pub async fn discover_devices() -> Result<Vec<Device>> {
    static BACKFILL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    if matches!(account_device_key(), Ok(None)) {
        let _ = timeout(Duration::from_secs(3), async {
            let _guard = BACKFILL.lock().await;
            crate::runtime::ensure_account_device_key().await
        })
        .await;
    }
    Controller::load()?.discover().await
}

async fn prepare_lan(
    input: &str,
    identity: &relay::RelayHostIdentity,
) -> Result<(Device, LanInvitation)> {
    let invitation = LanInvitation::from_pairing_input(input).await?;
    let address = endpoint_address(&invitation.url)?;
    let client = RemotePeer::with_lan_certificate(
        &invitation.url,
        UNAUTHENTICATED,
        &invitation.certificate,
    )?;
    let info = timeout(LAN_TIMEOUT, device_info(&client)).await??;
    ensure!(
        info.certificate == invitation.certificate,
        "LAN invitation certificate does not match the device"
    );
    ensure!(
        info.host_id != identity.host_id()?,
        "cannot pair this computer with itself"
    );
    let device = Device::from_info(info, Some(address))?;
    Ok((device, invitation))
}

async fn redeem_relay(
    code: RelayPairingCode,
    name: String,
    seed: [u8; 32],
    settings: RelaySettings,
) -> Result<(Device, String)> {
    let (_, grant) = code.pair_with_seed(&settings, name, resolve, seed).await?;
    let (host_id, relay, _, certificate, token) = grant.parts();
    let client = grant.peer(&settings, resolve)?;
    let info = device_info(&client).await?;
    ensure!(
        info.host_id == host_id && info.certificate == certificate,
        "Relay invitation does not match the device"
    );
    let device = Device::from_info(info, None)?;
    ensure!(
        device.relay_url.as_deref() == Some(relay),
        "Relay invitation uses a different service"
    );
    Ok((device, token.to_owned()))
}

fn pairing_code(input: &str) -> Result<Option<RelayPairingCode>> {
    if input.starts_with("vanora-lan:") {
        return Ok(None);
    }
    let code = if LanPairingLink::parse(input).transpose()?.is_some() {
        input.rsplit_once(':').context("missing pairing code")?.1
    } else {
        input
    };
    Ok(Some(RelayPairingCode::parse(code)?))
}

pub async fn pair_device(input: &str, device_name: String) -> Result<Device> {
    let input = input.trim();
    let identity = local_identity()?;
    let code = pairing_code(input)?;
    let (device, token) = match prepare_lan(input, &identity).await {
        Ok((device, invitation)) => {
            let grant = invitation
                .pair_with_seed(device_name, &identity.seed())
                .await?;
            (device, grant.parts().2.to_owned())
        }
        Err(error) => {
            let (Some(code), Ok(settings)) = (code, relay_settings()) else {
                return Err(error);
            };
            redeem_relay(code, device_name, identity.seed(), settings).await?
        }
    };
    ensure!(
        device.host_id != identity.host_id()?,
        "cannot pair this computer with itself"
    );
    let tag = active_tag();
    Directory::update(|saved| {
        let mut device = device;
        if let Some(previous) = saved.visible(tag.as_deref()).get(&device.host_id) {
            device.retain_addresses(previous);
        }
        saved.pair(device, token)
    })
}
