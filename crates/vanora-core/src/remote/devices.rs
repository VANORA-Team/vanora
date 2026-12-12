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
use serde::{Deserialize, Serialize};

use super::{
    RemoteServerClient, http_client_builder, read_json_with_limit,
    relay::{RelayHostIdentity, RelaySettings},
};

mod directory;
pub(crate) mod proof;

pub(crate) use directory::{Device, discover_devices, pair_device, saved_devices};
use proof::{Authentication, Challenge, ChallengeRequest, DeviceInfo, Session};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct RemoteSwitches {
    pub enabled: bool,
    pub relay: bool,
}

impl RemoteSwitches {
    pub(crate) fn load() -> Result<Self> {
        Self::at(&config_dir()?)
    }

    pub(crate) fn at(directory: &Path) -> Result<Self> {
        Ok(RemoteProfile::at(directory)?.unwrap_or_default().switches)
    }

    pub(crate) fn save(self) -> Result<()> {
        RemoteProfile {
            switches: self,
            ..Default::default()
        }
        .save_at(&config_dir()?)
    }
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct RemoteProfile {
    #[serde(flatten)]
    pub switches: RemoteSwitches,
    pub name: Option<String>,
    pub relay_url: Option<String>,
    #[serde(default)]
    pub static_token: bool,
}

impl RemoteProfile {
    pub(crate) fn at(directory: &Path) -> Result<Option<Self>> {
        match fs::read(directory.join("remote-switches.json")) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn relay_settings(&self) -> Result<RelaySettings> {
        ensure!(
            self.switches.enabled && self.switches.relay,
            "Relay is off on this computer"
        );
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
        staged.persist(directory.join("remote-switches.json"))?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RemoteUpdate {
    pub switches: RemoteSwitches,
    pub name: String,
    pub settings: Option<RelaySettings>,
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
    identity_at(&config_dir()?.join("grants.relay-identity.json"))
}

pub(crate) fn identity_at(path: &Path) -> Result<RelayHostIdentity> {
    match fs::read(path) {
        Ok(saved) => return Ok(serde_json::from_slice(&saved)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let identity = RelayHostIdentity::generate()?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(file.as_file_mut(), &identity)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(identity),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(serde_json::from_slice(&fs::read(path)?)?)
        }
        Err(error) => Err(error.into()),
    }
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

pub(crate) async fn device_info(client: &RemoteServerClient) -> Result<DeviceInfo> {
    let url = client.endpoint(&["v2", "remote", "device"])?;
    checked_info(client.http.get(url).send().await?).await
}

async fn checked_info(response: reqwest::Response) -> Result<DeviceInfo> {
    let info: DeviceInfo = read_json_with_limit(response.error_for_status()?, 16384).await?;
    info.verify()?;
    Ok(info)
}

pub(crate) async fn authenticate(
    client: &RemoteServerClient,
    host_id: &str,
    certificate: &str,
    key: &[u8; 32],
    seed: &[u8; 32],
) -> Result<RemoteServerClient> {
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

impl RemoteServerClient {
    pub(crate) async fn set_remote_switches(
        &self,
        switches: RemoteSwitches,
        name: String,
        settings: Option<RelaySettings>,
    ) -> Result<()> {
        let url = self.endpoint(&["v2", "remote", "settings"])?;
        self.send_request(self.http.put(url).json(&RemoteUpdate {
            switches,
            name,
            settings,
        }))
        .await
        .context("change Remote settings")?;
        Ok(())
    }

    pub async fn disable_remote(&self) -> Result<()> {
        let url = self.endpoint(&["v2", "remote", "disable"])?;
        self.send_request(self.http.post(url)).await?;
        Ok(())
    }
}
