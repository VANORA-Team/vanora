//! LAN invitations and automatically trusted host certificates.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use crate::protocol::lan::{
    PairedDevice, PairingChallenge, PairingRequest, PairingResponse, is_direct_ip,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use data_encoding::HEXLOWER;
use reqwest::Url;
use rustls::ClientConfig;
use serde::{Deserialize, Serialize};

use crate::remote::{
    LanPairingCode, RemotePeer, RemoteServerHttpError, http_client_builder,
    lan_discovery::{LanPairingLink, fill_random},
    relay::{RelayPairingRequest, tls::pinned_ip_tls},
};

const INVITE_PREFIX: &str = "vanora-lan:";

#[derive(Clone, Deserialize, Serialize)]
pub struct LanInvitation {
    pub name: String,
    pub url: String,
    pub certificate: String,
    pub code: String,
}

pub struct LanPairingInvitation {
    pub invitation: LanInvitation,
    pub pairing_code: LanPairingCode,
}

impl LanPairingInvitation {
    pub fn qr_text(&self) -> Result<String> {
        Ok(self
            .pairing_code
            .encode_link(endpoint_address(&self.invitation.url)?))
    }
}

impl LanInvitation {
    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        Ok(format!(
            "{INVITE_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?)
        ))
    }

    pub fn decode(link: &str) -> Result<Self> {
        let encoded = link
            .trim()
            .strip_prefix(INVITE_PREFIX)
            .context("paste a Vanora LAN invitation")?;
        ensure!(encoded.len() <= 8192, "LAN invitation is too large");
        let invite: Self = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?;
        invite.validate()?;
        Ok(invite)
    }

    pub async fn from_pairing_input(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.starts_with(INVITE_PREFIX) {
            Self::decode(input)
        } else if let Some(link) = LanPairingLink::parse(input) {
            link?.fetch_invitation().await
        } else {
            LanPairingCode::parse(input)?.discover_invitation().await
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        validate_pairing_name(&self.name)?;
        ensure!(
            self.code.len() == 64 && self.code.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid LAN invitation code"
        );
        endpoint_address(&self.url).map(|_| ())
    }

    pub async fn pair(self, device_name: String) -> Result<LanHostCredentials> {
        self.validate()?;
        let peer = RemotePeer::with_lan_certificate(&self.url, &self.code, &self.certificate)?;
        let response = peer.redeem_pairing(device_name).await?;
        Ok(LanHostCredentials {
            url: self.url,
            certificate: self.certificate,
            bearer_token: response.bearer_token,
        })
    }

    pub(crate) async fn pair_with_seed(
        self,
        device_name: String,
        seed: &[u8; 32],
    ) -> Result<LanHostCredentials> {
        self.validate()?;
        let client = RemotePeer::with_lan_certificate(&self.url, &self.code, &self.certificate)?;
        let request = RelayPairingRequest::signed(device_name, &self.code, seed)?;
        let endpoint = client.endpoint(&["v2", "lan", "pair"])?;
        let response: PairingResponse = client
            .get_json(client.http.post(endpoint).json(&request))
            .await?;
        Ok(LanHostCredentials {
            url: self.url,
            certificate: self.certificate,
            bearer_token: response.bearer_token,
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct LanHostCredentials {
    url: String,
    certificate: String,
    bearer_token: String,
}

impl LanHostCredentials {
    pub(crate) fn certificate(&self) -> &str {
        &self.certificate
    }

    pub(crate) fn parts(&self) -> (&str, &str, &str) {
        (&self.url, &self.certificate, &self.bearer_token)
    }

    /// Use the paired host certificate and device token to configure a remote peer.
    pub fn peer(&self) -> Result<RemotePeer> {
        RemotePeer::with_lan_certificate(&self.url, &self.bearer_token, &self.certificate)
    }

    #[doc(hidden)]
    pub fn client(&self) -> Result<RemotePeer> {
        self.peer()
    }

    pub fn same_host(&self, other: &Self) -> bool {
        self.url == other.url && self.certificate == other.certificate
    }
}

/// Validate the name displayed and saved by a paired device.
pub fn validate_pairing_name(name: &str) -> Result<()> {
    ensure!(
        (1..=48).contains(&name.len())
            && name != "local"
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "paired host name must use letters, numbers, hyphens or underscores"
    );
    Ok(())
}

pub(crate) fn endpoint_address(raw: &str) -> Result<SocketAddr> {
    let url = Url::parse(raw).context("parse LAN host address")?;
    let ip = match url.host() {
        Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        _ => None,
    };
    let ip = ip
        .filter(|ip| is_direct_ip(*ip) && url.scheme() == "https")
        .context("LAN pairing requires a private HTTPS address")?;
    let port = url
        .port_or_known_default()
        .context("missing LAN host port")?;
    Ok(SocketAddr::new(ip, port))
}

impl RemotePeer {
    /// Connect to a LAN host using only the certificate delivered in its invitation.
    pub fn with_lan_certificate(
        server_url: &str,
        token: impl Into<String>,
        certificate: &str,
    ) -> Result<Self> {
        endpoint_address(server_url)?;
        Self::with_core_pairing_certificate(server_url, token, certificate)
    }

    /// Connect locally to a managed Core using the certificate from its private state.
    pub fn with_core_pairing_certificate(
        server_url: &str,
        token: impl Into<String>,
        certificate: &str,
    ) -> Result<Self> {
        let url = Url::parse(server_url)?;
        if !(url.scheme() == "https" && url.host_str() == Some("127.0.0.1")) {
            endpoint_address(server_url)?;
        }
        let ip = url
            .host_str()
            .context("missing Core IP address")?
            .trim_matches(['[', ']'])
            .parse()?;
        Self::with_pairing_tls(server_url, token, pinned_ip_tls(certificate, ip)?)
    }

    pub(crate) fn with_pairing_tls(
        server_url: &str,
        token: impl Into<String>,
        tls: Arc<ClientConfig>,
    ) -> Result<Self> {
        let mut peer = Self::new(server_url, token)?;
        peer.http = http_client_builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            // The other Core serves a limited number of connections and Relay
            // tunnels, and an idle one takes a place too.
            .pool_max_idle_per_host(1)
            .use_preconfigured_tls((*tls).clone())
            .build()?;
        peer.websocket_tls = Some(tls);
        Ok(peer)
    }

    pub(crate) async fn redeem_pairing(&self, device_name: String) -> Result<PairingResponse> {
        let url = self.endpoint(&["v2", "lan", "pair"])?;
        self.get_json(self.http.post(url).json(&PairingRequest { device_name }))
            .await
    }

    pub async fn create_lan_invitation(&self) -> Result<PairingChallenge> {
        let url = self.endpoint(&["v2", "lan", "invitations"])?;
        self.get_json(self.http.post(url)).await
    }

    pub async fn create_lan_pairing_invitation(
        &self,
        name: String,
        url: String,
        certificate: String,
    ) -> Result<LanPairingInvitation> {
        self.create_lan_pairing_invitation_on(name, url, certificate, &[])
            .await
    }

    pub async fn create_lan_pairing_invitation_on(
        &self,
        name: String,
        url: String,
        certificate: String,
        additional_addresses: &[SocketAddr],
    ) -> Result<LanPairingInvitation> {
        let mut secret = [0; 32];
        fill_random(&mut secret)?;
        let invitation = LanInvitation {
            name,
            url,
            certificate,
            code: HEXLOWER.encode(&secret),
        };
        invitation.validate()?;
        let pairing_code = LanPairingCode::generate()?;
        let registration =
            pairing_code.registration(&invitation, additional_addresses.iter().copied())?;
        let path = self.endpoint(&["v2", "lan", "advertised-invitations"])?;
        self.send_request(self.http.post(path).json(&registration))
            .await
            .map_err(|error| {
                if error.downcast_ref::<RemoteServerHttpError>().is_some_and(|error| error.status() == 404) {
                    error.context("Pairing codes require an updated background Core. Restart the host with this Vanora version and retry.")
                } else {
                    error
                }
            })?;
        Ok(LanPairingInvitation {
            invitation,
            pairing_code,
        })
    }

    /// Both routes advertise the same single-use code until it is consumed or withdrawn.
    pub async fn pairing_code_active(&self, code: &LanPairingCode) -> Result<bool> {
        let url = self.endpoint(&["v2", "lan", "advertised-invitations", &code.locator()])?;
        self.request_with(self.http.head(url), async |response| {
            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(false);
            }
            Self::check_response(response).map(|_| true)
        })
        .await
    }

    pub async fn revoke_pairing_code(&self, code: &LanPairingCode) -> Result<()> {
        let url = self.endpoint(&["v2", "lan", "advertised-invitations", &code.locator()])?;
        self.send_request(self.http.delete(url)).await?;
        Ok(())
    }

    /// The private addresses paired devices can reach the Core on now,
    /// primary first; empty while its Remote is off.
    pub async fn lan_listeners(&self) -> Result<Vec<std::net::SocketAddr>> {
        let url = self.endpoint(&["v2", "lan", "listeners"])?;
        let listeners: crate::protocol::lan::LanListeners =
            self.get_json(self.http.get(url)).await?;
        Ok(listeners.addresses)
    }

    pub async fn list_lan_devices(&self) -> Result<Vec<PairedDevice>> {
        let url = self.endpoint(&["v2", "lan", "devices"])?;
        self.get_json(self.http.get(url)).await
    }

    pub async fn revoke_lan_device(&self, id: &str) -> Result<()> {
        let url = self.endpoint(&["v2", "lan", "devices", id])?;
        self.send_request(self.http.delete(url)).await?;
        Ok(())
    }
}
