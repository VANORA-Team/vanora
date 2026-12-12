//! Resolve a Relay pairing code and obtain a device grant through pinned TLS.

use std::{fmt, time::Duration};

use crate::protocol::lan::{INVITE_TTL_SECONDS, PairingResponse};
use anyhow::{Context, Result, bail, ensure};
use data_encoding::HEXLOWER;
use ring::{
    digest::{SHA256, digest},
    signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey},
};
use serde::{Deserialize, Serialize};

use crate::client::{
    LanPairingCode, RemoteServerClient, RemoteServerHttpError, http_client_builder,
    lan::validate_pairing_name, read_json_with_limit,
};

use super::{
    RelayAccountToken, RelayHost, RelayHostCredentials, RelaySettings, service_url, tls,
    transport::{Route, fingerprint, pairing_listener, random_bytes, signing_key},
};

const SEALED_CONTEXT: &[u8] = b"vanora sealed Relay invitation v1";
const INVITE_KEY_CONTEXT: &[u8] = b"vanora Relay invitation signing key v1";
const MAX_SEALED_INVITATION: usize = 8192;
const PAIRING_ROUTE: &[&str] = &["v2", "relay", "pairing"];

#[derive(Serialize, Deserialize)]
pub struct RelayInviteOptions {
    pub settings: RelaySettings,
    pub name: String,
    pub certificate: String,
    pub auto_approve_same_account: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RelayInvitation {
    pub id: String,
    pub name: String,
    pub code: String,
}

#[derive(Deserialize, Serialize)]
struct InvitationPayload {
    host_id: String,
    name: String,
    certificate: String,
    challenge: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LookupResponse {
    host_id: String,
    sealed_invitation: String,
}

pub struct RelayPairingCode(LanPairingCode);

impl RelayPairingCode {
    pub fn parse(input: &str) -> Result<Self> {
        Ok(Self(LanPairingCode::parse(input).context(
            "Enter the 20-character Relay pairing code shown by the host",
        )?))
    }

    fn invite_key(&self) -> Result<Ed25519KeyPair> {
        let hash = self.0.digest(INVITE_KEY_CONTEXT);
        signing_key(hash.as_ref().try_into().expect("SHA-256 output length"))
    }

    pub async fn pair(
        self,
        settings: &RelaySettings,
        device_name: String,
        resolve_account_token: RelayAccountToken,
    ) -> Result<(String, RelayHostCredentials)> {
        self.pair_with_seed(
            settings,
            device_name,
            resolve_account_token,
            random_bytes()?,
        )
        .await
    }

    pub(crate) async fn pair_with_seed(
        self,
        settings: &RelaySettings,
        device_name: String,
        resolve_account_token: RelayAccountToken,
        device_seed: [u8; 32],
    ) -> Result<(String, RelayHostCredentials)> {
        let settings = settings.clone().validate()?;
        let invite_key = self.invite_key()?;
        let address = service_url(&settings.url)?;
        let mut lookup = address.clone();
        let http_scheme = if lookup.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        lookup
            .set_scheme(http_scheme)
            .map_err(|()| anyhow::anyhow!("invalid Relay service URL"))?;
        lookup
            .path_segments_mut()
            .expect("a Relay URL has a host")
            .pop_if_empty()
            .extend(["pairing", "lookup"]);
        let token = match &settings.token {
            Some(token) => token.clone(),
            None => resolve_account_token().await?,
        };
        let http = http_client_builder().no_proxy().build()?;
        let response = http
            .post(lookup)
            .bearer_auth(token)
            .json(&serde_json::json!({"inviteId": fingerprint(&invite_key)}))
            .send()
            .await
            .context("look up the pairing code on the configured Relay")?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => bail!("Relay credentials could not be used for pairing"),
            404 => bail!(
                "Pairing code is unavailable on this Relay. Check the node and ask the host for a fresh code."
            ),
            429 => bail!("Too many pairing attempts. Wait a moment and try again."),
            status => bail!("Relay pairing lookup failed (HTTP {status})"),
        }
        let response: LookupResponse =
            read_json_with_limit(response, MAX_SEALED_INVITATION + 512).await?;
        let invitation: InvitationPayload = self.0.open_payload(
            &response.sealed_invitation,
            SEALED_CONTEXT,
            MAX_SEALED_INVITATION,
        )?;
        ensure!(
            invitation.host_id == response.host_id,
            "Relay returned the wrong host for this pairing code"
        );
        validate_pairing_name(&invitation.name)?;
        let tls = tls::pinned_loopback_tls(&invitation.certificate)?;
        let device_key = signing_key(&device_seed)?;
        let request = RelayPairingRequest::new(device_name, &invitation.challenge, &device_key);
        let http = http_client_builder()
            .no_proxy()
            .use_preconfigured_tls((*tls).clone())
            .read_timeout(Duration::from_secs(INVITE_TTL_SECONDS + 5))
            .build()?;
        let (local, _tunnel) = pairing_listener(
            &settings,
            &device_seed,
            &invite_key,
            &invitation.host_id,
            resolve_account_token,
        )
        .await?;
        let response = http
            .post(format!("https://{local}/{}", PAIRING_ROUTE.join("/")))
            .bearer_auth(&invitation.challenge)
            .json(&request)
            .send()
            .await
            .context("wait for the host to approve this device")?;
        match response.status().as_u16() {
            200 => {}
            401 | 410 => bail!("Pairing code is no longer valid. Ask the host for a fresh code."),
            403 => bail!("The host declined the pairing request"),
            status => bail!("Host pairing failed (HTTP {status})"),
        }
        let grant: RelayPairingGrant = read_json_with_limit(response, 8192).await?;
        ensure!(
            grant.route.host_id == invitation.host_id && grant.route.relay == address.as_str(),
            "host returned an unexpected Relay route"
        );
        Ok((
            invitation.name,
            RelayHostCredentials {
                route: grant.route,
                device_seed,
                certificate: invitation.certificate,
                bearer_token: grant.device.bearer_token,
            },
        ))
    }
}

impl fmt::Display for RelayPairingCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayPairingRequest {
    pub device_name: String,
    public_key: [u8; 32],
    signature: Vec<u8>,
}

impl RelayPairingRequest {
    pub(crate) fn signed(device_name: String, challenge: &str, seed: &[u8; 32]) -> Result<Self> {
        Ok(Self::new(device_name, challenge, &signing_key(seed)?))
    }

    fn new(device_name: String, challenge: &str, device: &Ed25519KeyPair) -> Self {
        let signature = device.sign(&Self::transcript(challenge, &device_name));
        Self {
            device_name,
            public_key: device
                .public_key()
                .as_ref()
                .try_into()
                .expect("Ed25519 public key length"),
            signature: signature.as_ref().to_vec(),
        }
    }

    pub fn verify(&self, challenge: &str) -> Result<String> {
        UnparsedPublicKey::new(&ED25519, self.public_key)
            .verify(
                &Self::transcript(challenge, &self.device_name),
                &self.signature,
            )
            .map_err(|_| anyhow::anyhow!("invalid device pairing proof"))?;
        Ok(HEXLOWER.encode(digest(&SHA256, &self.public_key).as_ref()))
    }

    fn transcript(challenge: &str, device_name: &str) -> Vec<u8> {
        format!("vanora Core Relay device pairing v1\n{challenge}\n{device_name}").into_bytes()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RelayPendingDevice {
    pub id: String,
    pub name: String,
    pub fingerprint: String,
}

#[derive(Serialize, Deserialize)]
pub struct RelayPairingDecision {
    pub id: String,
    pub approve: bool,
}

#[derive(Serialize, Deserialize)]
pub struct RelayPairingGrant {
    route: Route,
    device: PairingResponse,
}

impl RelayHost {
    pub async fn publish_pairing_code(
        &self,
        name: String,
        certificate: String,
        challenge: String,
    ) -> Result<RelayInvitation> {
        validate_pairing_name(&name)?;
        tls::pinned_loopback_tls(&certificate)?;
        let code = RelayPairingCode(LanPairingCode::generate()?);
        let invitation = InvitationPayload {
            host_id: self.route.host_id.clone(),
            name: name.clone(),
            certificate,
            challenge,
        };
        let sealed = code
            .0
            .seal_payload(&invitation, SEALED_CONTEXT, MAX_SEALED_INVITATION)?;
        let id = self
            .register_short_invite(&code.invite_key()?, sealed)
            .await?;
        Ok(RelayInvitation {
            id,
            name,
            code: code.to_string(),
        })
    }

    pub fn pairing_grant(&self, device: PairingResponse) -> RelayPairingGrant {
        RelayPairingGrant {
            route: self.route.clone(),
            device,
        }
    }
}

impl RemoteServerClient {
    pub async fn create_relay_invitation(
        &self,
        options: &RelayInviteOptions,
    ) -> Result<RelayInvitation> {
        validate_pairing_name(&options.name)?;
        let endpoint = self.endpoint(&["v2", "relay", "pairing", "invitations"])?;
        self.get_json(self.http.post(endpoint).json(options))
            .await
            .map_err(|error| match error.downcast_ref::<RemoteServerHttpError>().map(|error| error.status()) {
                Some(404) => error.context("Restart the background Core with this Vanora version to create Relay pairing codes"),
                Some(502) => error.context("Core could not register the code. Check the Relay credentials and that the node supports pairing codes"),
                _ => error,
            })
    }

    pub async fn pending_relay_pairing(
        &self,
        invite_id: Option<&str>,
    ) -> Result<Option<RelayPendingDevice>> {
        let mut endpoint = self.endpoint(&["v2", "relay", "pairing", "request"])?;
        if let Some(id) = invite_id {
            endpoint.query_pairs_mut().append_pair("inviteId", id);
        }
        self.get_json(self.http.get(endpoint)).await
    }

    pub async fn decide_relay_pairing(&self, decision: &RelayPairingDecision) -> Result<()> {
        let endpoint = self.endpoint(&["v2", "relay", "pairing", "request"])?;
        self.send_request(self.http.post(endpoint).json(decision))
            .await?;
        Ok(())
    }
}
