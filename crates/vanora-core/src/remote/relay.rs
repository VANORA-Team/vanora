//! Core invitations and authenticated connections carried through a remote Relay.

mod pairing;
mod peers;
mod task_reports;
pub(super) mod tls;
mod transport;

use std::{env, future::Future, pin::Pin, sync::Arc};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::protocol::remote::{REDACTED_TOKEN, RelayUpdate};
use crate::remote::RemotePeer;
use transport::{Route, Task, peer_listener};

pub use pairing::{
    RelayInvitation, RelayInviteOptions, RelayPairingCode, RelayPairingDecision, RelayPairingGrant,
    RelayPairingRequest, RelayPendingDevice,
};
pub use peers::{RelayPeer, RelayPeers};
pub use task_reports::{
    AccountKeySource, InputRequestKind, InputRequestReport, TaskCompletionReport, TaskReport,
    TaskReports,
};
pub use transport::{RelayHost, RelayHostIdentity, RelayRemoteDisabled};
pub(crate) use transport::{Tunnel, TunnelKind, relay_carries_client, tunnel_finished};

const OFFICIAL_RELAY_URL: &str = "wss://relay.vanora.dev";

/// Resolve the current Vanora account credential for an official Relay connection.
pub type RelayAccountToken = fn() -> Pin<Box<dyn Future<Output = Result<String>> + Send>>;

/// The official Relay uses the local Vanora account. Custom Relays use a token
/// provisioned on each machine. Neither credential is included in invitations.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct RelaySettings {
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[cfg(test)]
    #[serde(skip)]
    test_account_addr: Option<std::net::SocketAddr>,
}

impl RelaySettings {
    pub fn from_env() -> Result<Self> {
        Self::from_configured_url(None)
    }

    /// Prefer a saved Relay URL and fall back to environment configuration.
    pub fn from_configured_url(url: Option<&str>) -> Result<Self> {
        let url = match url {
            Some(url) => service_url(url)?,
            None => match env::var("VANORA_RELAY_URL") {
                Ok(url) => service_url(&url)?,
                Err(env::VarError::NotPresent) => return Self::official(),
                Err(error) => return Err(error).context("read VANORA_RELAY_URL"),
            },
        };
        let token = match env::var("VANORA_RELAY_ACCESS_TOKEN") {
            Ok(token) => token,
            Err(env::VarError::NotPresent) if url == service_url(OFFICIAL_RELAY_URL)? => {
                return Self::official();
            }
            Err(error) => {
                return Err(error).context("set VANORA_RELAY_ACCESS_TOKEN for this Relay");
            }
        };
        Self::new(url.as_str(), token)
    }

    pub fn official() -> Result<Self> {
        Ok(Self {
            url: service_url(OFFICIAL_RELAY_URL)?.to_string(),
            token: None,
            #[cfg(test)]
            test_account_addr: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn test_account(addr: std::net::SocketAddr) -> Self {
        assert!(addr.ip().is_loopback());
        Self {
            url: format!("ws://{addr}/"),
            token: None,
            test_account_addr: Some(addr),
        }
    }

    pub fn new(url: &str, token: String) -> Result<Self> {
        ensure!(
            (32..=512).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "Relay access token must contain 32 to 512 visible ASCII characters"
        );
        Ok(Self {
            url: service_url(url)?.to_string(),
            token: Some(token),
            #[cfg(test)]
            test_account_addr: None,
        })
    }

    pub fn uses_vanora_account(&self) -> bool {
        self.token.is_none()
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    fn checked_url(&self) -> Result<Url> {
        let url = service_url(&self.url)?;
        #[cfg(test)]
        if let Some(addr) = self.test_account_addr {
            ensure!(
                addr.ip().is_loopback() && self.url == format!("ws://{addr}/"),
                "invalid test Relay address"
            );
            return Ok(url);
        }
        ensure!(
            !self.uses_vanora_account() || url == service_url(OFFICIAL_RELAY_URL)?,
            "Vanora account login requires the official Relay"
        );
        Ok(url)
    }

    /// The settings an update asks for. `stored` is the Relay this Core used
    /// last: an update that names the same custom Relay without a new token
    /// keeps its token, since a client only ever sees it redacted.
    pub(crate) fn from_update(update: RelayUpdate, stored: Option<&Self>) -> Result<Self> {
        let url = service_url(&update.url)?;
        let stored = || {
            stored
                .filter(|relay| relay.token.is_some() && relay.url == url.as_str())
                .cloned()
                .context("no access token is stored for this Relay")
        };
        match update.token {
            Some(token) if token != REDACTED_TOKEN => Self::new(url.as_str(), token),
            Some(_) => stored(),
            None if url == service_url(OFFICIAL_RELAY_URL)? => Self::official(),
            None => stored(),
        }
    }

    /// Recheck values from the owner API before using their credentials.
    pub fn validate(mut self) -> Result<Self> {
        if let Some(token) = self.token {
            return Self::new(&self.url, token);
        }
        self.url = self.checked_url()?.to_string();
        Ok(self)
    }
}

impl From<&RelaySettings> for RelayUpdate {
    fn from(settings: &RelaySettings) -> Self {
        Self {
            url: settings.url.clone(),
            token: settings.token.clone(),
        }
    }
}

/// Normalize a Relay service root before storing or comparing it.
pub fn service_url(raw: &str) -> Result<Url> {
    let mut url = Url::parse(raw).context("parse Relay service URL")?;
    let (scheme, location) = raw.split_once("://").context("invalid Relay service URL")?;
    let authority = location.split(['/', '?', '#']).next().unwrap_or_default();
    ensure!(
        scheme.eq_ignore_ascii_case(url.scheme())
            && !authority.is_empty()
            && !authority.contains('@')
            && !raw.contains('\\')
            && !raw
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte == b' ')
            && url.query().is_none()
            && url.fragment().is_none(),
        "invalid Relay service URL"
    );
    let loopback = match url.host().context("Relay URL needs a hostname")? {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
    };
    let scheme = match url.scheme() {
        "wss" | "https" => "wss",
        "ws" | "http" if loopback => "ws",
        _ => bail!("Relay requires HTTPS or WSS outside loopback"),
    };
    url.set_scheme(scheme)
        .map_err(|()| anyhow::anyhow!("invalid Relay URL scheme"))?;
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    Ok(url)
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RelayHostCredentials {
    route: Route,
    device_seed: [u8; 32],
    certificate: String,
    bearer_token: String,
}

impl RelayHostCredentials {
    pub(crate) fn certificate(&self) -> &str {
        &self.certificate
    }

    pub(crate) fn parts(&self) -> (&str, &str, &[u8; 32], &str, &str) {
        (
            &self.route.host_id,
            &self.route.relay,
            &self.device_seed,
            &self.certificate,
            &self.bearer_token,
        )
    }

    /// Open a local forwarder to the paired host through its Relay.
    pub fn peer(
        &self,
        settings: &RelaySettings,
        resolve_account_token: RelayAccountToken,
    ) -> Result<RemotePeer> {
        relay_peer(
            &self.route,
            settings,
            &self.device_seed,
            &self.certificate,
            &self.bearer_token,
            resolve_account_token,
        )
    }

    #[doc(hidden)]
    pub fn client(
        &self,
        settings: &RelaySettings,
        resolve_account_token: RelayAccountToken,
    ) -> Result<RemotePeer> {
        self.peer(settings, resolve_account_token)
    }

    pub fn same_host(&self, other: &Self) -> bool {
        self.route.relay == other.route.relay
            && self.route.host_id == other.route.host_id
            && self.certificate == other.certificate
    }
}

pub(crate) struct Forwarder {
    _task: Task,
    pub(crate) authority: String,
    pub(crate) binding: String,
}

fn relay_peer(
    route: &Route,
    settings: &RelaySettings,
    device_seed: &[u8; 32],
    certificate: &str,
    token: &str,
    resolve_account_token: RelayAccountToken,
) -> Result<RemotePeer> {
    let tls = tls::pinned_loopback_tls(certificate)?;
    let (address, task) = peer_listener(route, settings, device_seed, resolve_account_token)?;
    let mut peer = RemotePeer::with_pairing_tls(&format!("https://{address}"), token, tls)?;
    peer.relay = Some(Arc::new(Forwarder {
        _task: task,
        authority: service_url(&route.relay)?.authority().to_owned(),
        binding: format!("{}/{}", route.relay, route.host_id),
    }));
    Ok(peer)
}

pub(crate) fn device_client(
    settings: &RelaySettings,
    host_id: &str,
    seed: &[u8; 32],
    certificate: &str,
    token: &str,
    resolve_account_token: RelayAccountToken,
) -> Result<RemotePeer> {
    let route = Route {
        relay: service_url(settings.url())?.to_string(),
        host_id: host_id.to_owned(),
    };
    relay_peer(
        &route,
        settings,
        seed,
        certificate,
        token,
        resolve_account_token,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_credentials_are_only_for_the_official_service_root() -> Result<()> {
        let official = serde_json::from_value::<RelaySettings>(
            serde_json::json!({"url": "wss://relay.vanora.dev"}),
        )?;
        official.validate()?;
        for url in [
            "wss://relay.vanora.dev.example.test/",
            "wss://relay.vanora.dev:8443/",
            "wss://relay.vanora.dev/custom",
        ] {
            let settings =
                serde_json::from_value::<RelaySettings>(serde_json::json!({"url": url}))?;
            assert!(
                settings.validate().is_err(),
                "accepted account login for {url}"
            );
        }
        Ok(())
    }
}
