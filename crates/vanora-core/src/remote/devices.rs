//! Persistent computer identity, local Remote switches and authenticated device discovery.

use std::{
    fs,
    future::Future,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::protocol::remote::{RemoteSettingsStatus, RemoteSettingsUpdate, RemoteSwitchesUpdate};

use super::{
    RemotePeer, RemoteServerHttpError, http_client_builder, read_json_with_limit,
    relay::{RelayHostIdentity, RelaySettings},
};

mod directory;
pub(crate) mod proof;

pub(crate) use directory::DeviceRoute;
pub use directory::{Device, discover_devices, pair_device, saved_devices};
use proof::{Authentication, Challenge, ChallengeRequest, DeviceInfo, Session};

pub use crate::protocol::remote::RemoteSwitches;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostTransport {
    Relay,
    Lan,
}

impl HostTransport {
    pub fn name(self) -> &'static str {
        match self {
            Self::Relay => "Relay",
            Self::Lan => "LAN",
        }
    }

    pub fn enabled(switches: RemoteSwitches) -> Option<Self> {
        switches.enabled.then_some(if switches.relay {
            Self::Relay
        } else {
            Self::Lan
        })
    }
}

pub enum PairingInvite {
    Relay {
        invitation: super::relay::RelayInvitation,
        admin: super::RemotePeer,
    },
    Lan(super::LanPairingInvitation),
}

impl RemoteSwitches {
    pub fn load() -> Result<Self> {
        Self::at(&config_dir()?)
    }

    pub(crate) fn at(directory: &Path) -> Result<Self> {
        Ok(RemoteProfile::at(directory)?.unwrap_or_default().switches)
    }

    /// Change the saved switches while no Core runs that could apply them. The
    /// rest of the saved Remote configuration stays.
    pub fn save(self) -> Result<()> {
        self.save_at(&config_dir()?)
    }

    pub(crate) fn save_at(self, directory: &Path) -> Result<()> {
        RemoteProfile {
            switches: self,
            ..RemoteProfile::saved(directory)
        }
        .save_at(directory)
    }
}

/// The Remote configuration saved in `remote-switches.json`.
#[derive(Default, Deserialize, Serialize)]
pub(crate) struct RemoteProfile {
    #[serde(flatten)]
    pub switches: RemoteSwitches,
    pub name: Option<String>,
    /// The Relay used last. It stays while Relay is off.
    pub relay_url: Option<String>,
    /// Whether that Relay uses an access token, which is never saved here.
    #[serde(default)]
    pub static_token: bool,
    /// The user's STUN servers; absent for the Core default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stun_servers: Option<Vec<String>>,
    /// Fields another version of Vanora saved.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

impl RemoteProfile {
    pub(crate) fn at(directory: &Path) -> Result<Option<Self>> {
        match fs::read(directory.join("remote-switches.json")) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// What is saved now, to change some of it and save it again. A file that
    /// cannot be read is replaced.
    pub(crate) fn saved(directory: &Path) -> Self {
        Self::at(directory).ok().flatten().unwrap_or_default()
    }

    pub(crate) fn relay_settings(&self) -> Result<RelaySettings> {
        ensure!(
            self.switches.enabled && self.switches.relay,
            "Relay is off on this computer"
        );
        self.last_relay()
    }

    /// The Relay used last, whether or not Relay is on now. The token of a
    /// custom Relay comes from the environment.
    pub(crate) fn last_relay(&self) -> Result<RelaySettings> {
        let settings = RelaySettings::from_configured_url(self.relay_url.as_deref())?;
        ensure!(
            settings.uses_vanora_account() != self.static_token,
            "Relay authentication changed, configure Relay again"
        );
        Ok(settings)
    }

    pub(crate) fn save_at(&self, directory: &Path) -> Result<()> {
        fs::create_dir_all(directory)?;
        let staged = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(staged.as_file(), self)?;
        staged.as_file().sync_all()?;
        crate::file_replace::persist(staged, &directory.join("remote-switches.json"))?;
        Ok(())
    }
}

pub(crate) fn resolve() -> Pin<Box<dyn Future<Output = Result<String>> + Send>> {
    Box::pin(crate::runtime::resolve_vanora_relay_token())
}

fn config_dir() -> Result<PathBuf> {
    Ok(crate::runtime::resolve_agent_dir()?)
}

fn relay_settings() -> Result<RelaySettings> {
    RemoteProfile::at(&config_dir()?)?
        .unwrap_or_default()
        .relay_settings()
}

fn local_identity() -> Result<RelayHostIdentity> {
    identity_at(&crate::runtime::storage::state::path(&config_dir()?))
}

pub(crate) fn identity_at(path: &Path) -> anyhow::Result<RelayHostIdentity> {
    let mut connection = crate::runtime::storage::state::open(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let saved = transaction
        .query_row(
            "SELECT identity FROM relay_identity WHERE id = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(saved) = saved {
        return Ok(serde_json::from_str(&saved)?);
    }
    let identity = RelayHostIdentity::generate()?;
    transaction.execute(
        "INSERT INTO relay_identity (id, identity) VALUES (1, ?1)",
        [serde_json::to_string(&identity)?],
    )?;
    transaction.commit()?;
    Ok(identity)
}

async fn probe(address: SocketAddr) -> Result<DeviceInfo> {
    ensure!(
        crate::protocol::lan::is_direct_ip(address.ip()) && address.port() != 0,
        "Invalid LAN address"
    );
    let client = http_client_builder()
        .no_proxy()
        .danger_accept_invalid_certs(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()?;
    let response = client
        .get(format!("https://{address}/v2/remote/device"))
        .send()
        .await?;
    checked_info(response).await
}

pub(crate) async fn device_info(client: &RemotePeer) -> Result<DeviceInfo> {
    let url = client.endpoint(&["v2", "remote", "device"])?;
    checked_info(client.http.get(url).send().await?).await
}

async fn checked_info(response: reqwest::Response) -> Result<DeviceInfo> {
    let info: DeviceInfo = read_json_with_limit(response.error_for_status()?, 16384).await?;
    info.verify()?;
    Ok(info)
}

pub(crate) async fn authenticate(
    client: &RemotePeer,
    host_id: &str,
    certificate: &str,
    key: &[u8; 32],
    seed: &[u8; 32],
) -> Result<RemotePeer> {
    let request = ChallengeRequest::new(seed)?;
    let url = client.endpoint(&["v2", "remote", "challenge"])?;
    let response = client
        .http
        .post(url)
        .json(&request)
        .send()
        .await?
        .error_for_status()?;
    let challenge: Challenge = read_json_with_limit(response, 1024).await?;
    let answer = Authentication::answer(&request, challenge, host_id, certificate, key, seed)?;
    let url = client.endpoint(&["v2", "remote", "authenticate"])?;
    let response = client
        .http
        .post(url)
        .json(&answer)
        .send()
        .await?
        .error_for_status()?;
    let session: Session = read_json_with_limit(response, 1024).await?;
    client.with_bearer_token(session.bearer_token)
}

impl RemotePeer {
    /// Read the Core's Remote settings and transport status.
    ///
    /// The decoder is forward-compatible. Older Cores may omit newer status
    /// fields and newer Cores may return fields an older client does not know.
    pub async fn remote_settings(&self) -> Result<RemoteSettingsStatus> {
        let url = self.endpoint(&["v2", "remote", "settings"])?;
        self.get_json(self.http.get(url)).await
    }

    /// Check whether a failed switch update reached a Core predating the Remote API.
    pub async fn legacy_remote_settings(&self, error: &anyhow::Error) -> bool {
        let not_found = |error: &anyhow::Error| {
            error
                .downcast_ref::<RemoteServerHttpError>()
                .is_some_and(|http| http.status() == 404)
        };
        // Current Cores also hide settings from non-local callers. Verify owner-only
        // LAN administration works and the authenticated device route is missing too.
        if !not_found(error) || self.list_lan_devices().await.is_err() {
            return false;
        }
        let Ok(url) = self.endpoint(&["v2", "remote", "device"]) else {
            return false;
        };
        self.send_request(self.http.get(url))
            .await
            .is_err_and(|error| not_found(&error))
    }

    /// Change the Core's Remote settings. Fields the update leaves out keep
    /// their values; see [`RemoteSettingsUpdate`].
    pub async fn update_remote_settings(&self, update: &RemoteSettingsUpdate) -> Result<()> {
        let url = self.endpoint(&["v2", "remote", "settings"])?;
        self.send_request(self.http.put(url).json(update))
            .await
            .context("change Remote settings")?;
        Ok(())
    }

    /// Turn Remote on under `name`, with `relay` as its Relay if any. The P2P
    /// and STUN settings are left out, so they stay as another client set them.
    pub async fn enable_remote(&self, name: String, relay: Option<&RelaySettings>) -> Result<()> {
        self.update_remote_settings(&RemoteSettingsUpdate {
            switches: RemoteSwitchesUpdate {
                enabled: Some(true),
                relay: Some(relay.is_some()),
                p2p: None,
            },
            name: Some(name),
            settings: Some(relay.map(Into::into)),
            stun: None,
        })
        .await
    }

    /// Turn Remote off. The Core keeps its name, Relay and STUN servers.
    pub async fn disable_remote(&self) -> Result<()> {
        let url = self.endpoint(&["v2", "remote", "disable"])?;
        self.send_request(self.http.post(url)).await?;
        Ok(())
    }
}
