//! LAN invitations and automatically trusted host certificates.

use std::net::IpAddr;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use rustls::RootCertStore;
use serde::{Deserialize, Serialize};
use vanora_protocol::lan::{
    PairedDevice, PairingChallenge, PairingRequest, PairingResponse, is_lan_ip,
};

use crate::{RemoteServerClient, build_tls_config, http_client_builder, parse_ca_certificates};

const INVITE_PREFIX: &str = "vanora-lan:";

#[derive(Deserialize, Serialize)]
pub struct LanInvitation {
    pub name: String,
    pub url: String,
    pub certificate: String,
    pub code: String,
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

    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=48).contains(&self.name.len())
                && self.name != "local"
                && self
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "LAN host name must use letters, numbers, hyphens or underscores"
        );
        ensure!(
            self.code.len() == 64 && self.code.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid LAN invitation code"
        );
        validate_endpoint(&self.url)
    }

    pub async fn pair(self, device_name: String) -> Result<LanHostCredentials> {
        self.validate()?;
        let client =
            RemoteServerClient::with_lan_certificate(&self.url, &self.code, &self.certificate)?;
        let url = client.endpoint(&["v2", "lan", "pair"])?;
        let response: PairingResponse = client
            .get_json(client.http.post(url).json(&PairingRequest { device_name }))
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
    pub fn client(&self) -> Result<RemoteServerClient> {
        RemoteServerClient::with_lan_certificate(&self.url, &self.bearer_token, &self.certificate)
    }

    pub fn same_host(&self, other: &Self) -> bool {
        self.url == other.url && self.certificate == other.certificate
    }
}

fn validate_endpoint(raw: &str) -> Result<()> {
    let url = Url::parse(raw).context("parse LAN host address")?;
    let ip = match url.host() {
        Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        _ => None,
    };
    ensure!(
        url.scheme() == "https" && ip.is_some_and(is_lan_ip),
        "LAN pairing requires a private HTTPS address"
    );
    Ok(())
}

impl RemoteServerClient {
    /// Connect to a LAN host using only the certificate delivered in its invitation.
    pub fn with_lan_certificate(
        server_url: &str,
        token: impl Into<String>,
        certificate: &str,
    ) -> Result<Self> {
        validate_endpoint(server_url)?;
        let mut anchors = parse_ca_certificates(certificate.as_bytes())?;
        ensure!(
            anchors.len() == 1,
            "LAN pairing requires exactly one host certificate"
        );
        let mut roots = RootCertStore::empty();
        roots.add(anchors.remove(0))?;
        let tls = build_tls_config(roots)?;
        let mut client = Self::new(server_url, token)?;
        client.http = http_client_builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .use_preconfigured_tls((*tls).clone())
            .build()?;
        client.websocket_tls = Some(tls);
        Ok(client)
    }

    pub async fn create_lan_invitation(&self) -> Result<PairingChallenge> {
        let url = self.endpoint(&["v2", "lan", "invitations"])?;
        self.get_json(self.http.post(url)).await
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
