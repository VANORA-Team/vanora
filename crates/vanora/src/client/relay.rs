//! Core invitations and authenticated connections carried through a remote Relay.

mod pairing;
mod shared_circle;
mod tls;
mod transport;

use std::{env, future::Future, pin::Pin, sync::Arc};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::client::RemoteServerClient;
use transport::{Route, Task, client_listener};

pub use pairing::{
    RelayInvitation, RelayInviteOptions, RelayPairingCode, RelayPairingDecision, RelayPairingGrant,
    RelayPairingRequest, RelayPendingDevice,
};
pub(crate) use shared_circle::{
    CircleAuthority, CircleClient, CircleDevice, CircleList, CircleMember, CircleSummary,
    relay_workspace_settings,
};
pub use transport::{RelayHost, RelayHostIdentity};
pub(crate) use transport::{Task as SharedRelayTask, shared_host};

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

    fn official() -> Result<Self> {
        Ok(Self {
            url: service_url(OFFICIAL_RELAY_URL)?.to_string(),
            token: None,
        })
    }

    pub fn new(url: &str, token: String) -> Result<Self> {
        ensure!(
            (32..=512).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "Relay access token must contain 32 to 512 visible ASCII characters"
        );
        Ok(Self {
            url: service_url(url)?.to_string(),
            token: Some(token),
        })
    }

    pub fn uses_vanora_account(&self) -> bool {
        self.token.is_none()
    }

    /// Recheck values from the owner API before using their credentials.
    pub fn validate(self) -> Result<Self> {
        if let Some(token) = self.token {
            return Self::new(&self.url, token);
        }
        ensure!(
            service_url(&self.url)? == service_url(OFFICIAL_RELAY_URL)?,
            "Vanora account login requires the official Relay"
        );
        Self::official()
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
    pub fn client(
        &self,
        settings: &RelaySettings,
        resolve_account_token: RelayAccountToken,
    ) -> Result<RemoteServerClient> {
        relay_client(
            &self.route,
            settings,
            &self.device_seed,
            &self.certificate,
            &self.bearer_token,
            resolve_account_token,
        )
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

fn relay_client(
    route: &Route,
    settings: &RelaySettings,
    device_seed: &[u8; 32],
    certificate: &str,
    token: &str,
    resolve_account_token: RelayAccountToken,
) -> Result<RemoteServerClient> {
    let tls = tls::pinned_loopback_tls(certificate)?;
    let (address, task) = client_listener(route, settings, device_seed, resolve_account_token)?;
    let mut client =
        RemoteServerClient::with_pairing_tls(&format!("https://{address}"), token, tls)?;
    client.relay = Some(Arc::new(Forwarder {
        _task: task,
        authority: service_url(&route.relay)?.authority().to_owned(),
        binding: format!("{}/{}", route.relay, route.host_id),
    }));
    Ok(client)
}

pub(crate) async fn shared_circle_client(
    relay: &str,
    host_id: &str,
    certificate: &str,
    ticket: String,
) -> Result<(reqwest::Client, String, SharedRelayTask)> {
    let tls = tls::pinned_loopback_tls(certificate)?;
    let (address, forwarder) = transport::shared_client(relay, host_id, ticket).await?;
    let client = super::http_client_builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(25))
        .use_preconfigured_tls((*tls).clone())
        .build()?;
    Ok((client, format!("https://{address}"), forwarder))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_credentials_are_only_for_the_official_service_root() -> Result<()> {
        let settings = RelaySettings::official()?;
        assert!(settings.uses_vanora_account());
        let payload = serde_json::to_value(settings)?;
        assert_eq!(
            payload,
            serde_json::json!({"url": "wss://relay.vanora.dev/"})
        );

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
