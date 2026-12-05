//! Core invitations and authenticated connections carried through a remote Relay.

mod tls;
mod transport;

use std::{env, sync::Arc};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::{RemoteServerClient, lan::validate_pairing_name};
use transport::{Route, Task, client_listener, random_bytes};

pub use transport::{RelayHost, RelayHostIdentity};

const PREFIX: &str = "VANORA-RELAY:";
const MAX_LINK_BYTES: usize = 8192;

/// Relay access is provisioned on each machine. The token is excluded from invitations.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct RelaySettings {
    url: String,
    token: String,
}

impl RelaySettings {
    pub fn from_env() -> Result<Self> {
        Self::new(
            &env::var("VANORA_RELAY_URL")
                .context("set VANORA_RELAY_URL to the Relay service root")?,
            env::var("VANORA_RELAY_ACCESS_TOKEN").context("set VANORA_RELAY_ACCESS_TOKEN")?,
        )
    }

    pub fn new(url: &str, token: String) -> Result<Self> {
        ensure!(
            (32..=512).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "Relay access token must contain 32 to 512 visible ASCII characters"
        );
        Ok(Self {
            url: service_url(url)?.to_string(),
            token,
        })
    }

    /// Recheck values from the owner API before using their credentials.
    pub fn validate(self) -> Result<Self> {
        Self::new(&self.url, self.token)
    }
}

fn service_url(raw: &str) -> Result<Url> {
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

/// The routing information and Core's one-time code returned by the owner API.
#[derive(Deserialize, Serialize)]
pub struct RelayChallenge {
    route: Route,
    code: String,
}

impl RelayHost {
    pub fn challenge(&self, code: String) -> RelayChallenge {
        RelayChallenge {
            route: self.route.clone(),
            code,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub struct RelayInvitation {
    name: String,
    challenge: RelayChallenge,
    certificate: String,
}

impl RelayInvitation {
    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        let link = format!(
            "{PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?)
        );
        ensure!(
            link.len() <= MAX_LINK_BYTES,
            "Relay invitation is too large"
        );
        Ok(link)
    }

    pub fn decode(link: &str) -> Result<Self> {
        let link = link.trim();
        ensure!(
            link.len() <= MAX_LINK_BYTES,
            "Relay invitation is too large"
        );
        let encoded = link
            .strip_prefix(PREFIX)
            .context("paste a Vanora Relay invitation")?;
        let invite: Self = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?;
        invite.validate()?;
        Ok(invite)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn validate(&self) -> Result<()> {
        validate_pairing_name(&self.name)?;
        ensure!(
            self.challenge.code.len() == 64
                && self
                    .challenge
                    .code
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit()),
            "invalid Relay invitation code"
        );
        Ok(())
    }

    pub async fn pair(
        self,
        settings: &RelaySettings,
        device_name: String,
    ) -> Result<(String, RelayHostCredentials)> {
        self.validate()?;
        let device_seed = random_bytes()?;
        let route = self.challenge.route;
        let client = relay_client(
            &route,
            settings,
            &device_seed,
            &self.certificate,
            &self.challenge.code,
        )?;
        let response = client.redeem_pairing(device_name).await?;
        Ok((
            self.name,
            RelayHostCredentials {
                route,
                device_seed,
                certificate: self.certificate,
                bearer_token: response.bearer_token,
            },
        ))
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RelayHostCredentials {
    route: Route,
    device_seed: [u8; 32],
    certificate: String,
    bearer_token: String,
}

impl RelayHostCredentials {
    pub fn client(&self, settings: &RelaySettings) -> Result<RemoteServerClient> {
        relay_client(
            &self.route,
            settings,
            &self.device_seed,
            &self.certificate,
            &self.bearer_token,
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
) -> Result<RemoteServerClient> {
    let tls = tls::pinned_loopback_tls(certificate)?;
    let (address, task) = client_listener(route, settings, device_seed)?;
    let mut client =
        RemoteServerClient::with_pairing_tls(&format!("https://{address}"), token, tls)?;
    client.relay = Some(Arc::new(Forwarder {
        _task: task,
        authority: service_url(&route.relay)?.authority().to_owned(),
        binding: format!("{}/{}", route.relay, route.host_id),
    }));
    Ok(client)
}

impl RemoteServerClient {
    pub async fn create_relay_invitation(
        &self,
        settings: &RelaySettings,
        name: String,
        certificate: String,
    ) -> Result<RelayInvitation> {
        validate_pairing_name(&name)?;
        let endpoint = self.endpoint(&["v2", "lan", "relay-invitations"])?;
        let challenge = self
            .get_json(self.http.post(endpoint).json(settings))
            .await?;
        Ok(RelayInvitation {
            name,
            certificate,
            challenge,
        })
    }
}
