//! Discover the encrypted invitation associated with a human-entered LAN code.

use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use crate::protocol::lan::{
    MAX_SEALED_INVITATION_LEN, PAIRING_SERVICE, PairingAdvertisement, PairingRegistration,
    is_direct_ip,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use data_encoding::BASE32_NOPAD;
use mdns_sd::{ServiceDaemon, ServiceEvent};
use ring::{
    aead, digest,
    rand::{SecureRandom, SystemRandom},
};

use crate::remote::{LanInvitation, http_client_builder, lan::endpoint_address};

const INVITATION_CONTEXT: &[u8] = b"vanora encrypted LAN invitation v1";
const LINK_PREFIX: &str = "VANORA-LAN:";

/// A random 96-bit code can be transcribed in five groups of four characters.
/// The code decrypts the invitation. Discovery carries only the host address.
pub struct LanPairingCode([u8; 12]);

impl LanPairingCode {
    pub(crate) fn encode_link(&self, address: SocketAddr) -> String {
        // The QR alphanumeric alphabet keeps IPv4 and IPv6 links compact.
        format!(
            "{LINK_PREFIX}{}:{}:{}",
            address.ip().to_string().to_ascii_uppercase(),
            address.port(),
            BASE32_NOPAD.encode(&self.0)
        )
    }

    pub(crate) fn generate() -> Result<Self> {
        let mut code = [0; 12];
        fill_random(&mut code)?;
        Ok(Self(code))
    }

    pub fn parse(input: &str) -> Result<Self> {
        let normalized = input
            .bytes()
            .filter(|byte| *byte != b'-' && !byte.is_ascii_whitespace())
            .map(|byte| byte.to_ascii_uppercase())
            .collect::<Vec<_>>();
        ensure!(
            normalized.len() == 20,
            "enter the 20-character pairing code shown by the host"
        );
        let mut code = [0; 12];
        BASE32_NOPAD
            .decode_mut(&normalized, &mut code)
            .map_err(|_| anyhow::anyhow!("invalid LAN pairing code"))?;
        Ok(Self(code))
    }

    pub(crate) fn locator(&self) -> String {
        BASE32_NOPAD
            .encode(&self.digest(b"vanora LAN pairing discovery v1").as_ref()[..10])
            .to_ascii_lowercase()
    }

    pub(crate) fn digest(&self, domain: &[u8]) -> digest::Digest {
        let mut digest = digest::Context::new(&digest::SHA256);
        digest.update(domain);
        digest.update(&self.0);
        digest.finish()
    }

    fn key(&self, context: &[u8]) -> Result<aead::LessSafeKey> {
        let hash = self.digest(context);
        aead::UnboundKey::new(&aead::AES_128_GCM, &hash.as_ref()[..16])
            .map(aead::LessSafeKey::new)
            .map_err(|_| anyhow::anyhow!("initialize pairing key"))
    }

    pub(crate) fn seal(&self, invitation: &LanInvitation) -> Result<String> {
        self.seal_payload(invitation, INVITATION_CONTEXT, MAX_SEALED_INVITATION_LEN)
    }

    pub(crate) fn registration(
        &self,
        invitation: &LanInvitation,
        additional_addresses: impl IntoIterator<Item = SocketAddr>,
    ) -> Result<PairingRegistration> {
        let mut registration = PairingRegistration {
            advertisement: PairingAdvertisement {
                code: invitation.code.clone(),
                locator: self.locator(),
                sealed_invitation: self.seal(invitation)?,
            },
            additional_invitations: Default::default(),
        };
        for address in additional_addresses {
            let alternate = LanInvitation {
                url: format!("https://{address}"),
                ..invitation.clone()
            };
            alternate.validate()?;
            registration
                .additional_invitations
                .insert(address, self.seal(&alternate)?);
        }
        Ok(registration)
    }

    pub(crate) fn seal_payload(
        &self,
        invitation: &impl serde::Serialize,
        context: &[u8],
        limit: usize,
    ) -> Result<String> {
        let mut nonce = [0; aead::NONCE_LEN];
        fill_random(&mut nonce)?;
        let mut payload = serde_json::to_vec(invitation)?;
        self.key(context)?
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(context),
                &mut payload,
            )
            .map_err(|_| anyhow::anyhow!("encrypt pairing invitation"))?;
        let encoded = URL_SAFE_NO_PAD.encode([nonce.as_slice(), &payload].concat());
        ensure!(encoded.len() <= limit, "pairing invitation is too large");
        Ok(encoded)
    }

    fn open(&self, encoded: &str) -> Result<LanInvitation> {
        let invite: LanInvitation =
            self.open_payload(encoded, INVITATION_CONTEXT, MAX_SEALED_INVITATION_LEN)?;
        invite.validate()?;
        Ok(invite)
    }

    pub(crate) fn open_payload<T: serde::de::DeserializeOwned>(
        &self,
        encoded: &str,
        context: &[u8],
        limit: usize,
    ) -> Result<T> {
        ensure!(encoded.len() <= limit, "pairing invitation is too large");
        let mut payload = URL_SAFE_NO_PAD.decode(encoded)?;
        let (nonce, ciphertext) = payload
            .split_first_chunk_mut::<{ aead::NONCE_LEN }>()
            .context("missing pairing invitation nonce")?;
        let plaintext = self
            .key(context)?
            .open_in_place(
                aead::Nonce::assume_unique_for_key(*nonce),
                aead::Aad::from(context),
                ciphertext,
            )
            .map_err(|_| anyhow::anyhow!("authenticate pairing invitation"))?;
        Ok(serde_json::from_slice(plaintext)?)
    }

    pub async fn discover_invitation(&self) -> Result<LanInvitation> {
        let mdns = Discovery(ServiceDaemon::new().context("start LAN host discovery")?);
        let events = mdns
            .0
            .browse(PAIRING_SERVICE)
            .context("look for LAN pairing invitations")?;
        let fullname = format!("{}.{}", self.locator(), PAIRING_SERVICE);
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(event) = events.recv_async().await {
                let ServiceEvent::ServiceResolved(service) = event else { continue };
                if !service.get_fullname().eq_ignore_ascii_case(&fullname) {
                    continue;
                }
                for ip in service.get_addresses().iter().map(|address| address.to_ip_addr()).filter(|ip| is_direct_ip(*ip)) {
                    let address = SocketAddr::new(ip, service.get_port());
                    if address.port() != 0 && let Ok(invite) = fetch_invitation(address, self).await {
                        return Ok(invite);
                    }
                }
            }
            anyhow::bail!("LAN host discovery ended before finding an invitation")
        }).await.context("No matching LAN invitation found. Check the code and the local network, or scan the host QR code.")?
    }
}

pub(crate) struct LanPairingLink {
    address: SocketAddr,
    code: LanPairingCode,
}

impl LanPairingLink {
    pub(crate) fn parse(input: &str) -> Option<Result<Self>> {
        let payload = input.strip_prefix(LINK_PREFIX)?;
        Some((|| {
            let (address, code) = payload
                .rsplit_once(':')
                .context("invalid LAN pairing link")?;
            let (ip, port) = address
                .rsplit_once(':')
                .context("missing LAN pairing address")?;
            let ip: IpAddr = ip.parse().context("invalid LAN pairing address")?;
            let port = port.parse().context("invalid LAN pairing port")?;
            ensure!(
                is_direct_ip(ip) && port != 0,
                "LAN pairing requires a private address"
            );
            let code = LanPairingCode::parse(code)?;
            Ok(Self {
                address: SocketAddr::new(ip, port),
                code,
            })
        })())
    }

    pub(crate) async fn fetch_invitation(self) -> Result<LanInvitation> {
        fetch_invitation(self.address, &self.code).await
    }
}

async fn fetch_invitation(address: SocketAddr, code: &LanPairingCode) -> Result<LanInvitation> {
    // Only this anonymous, bounded fetch can use an uncertified connection.
    // The QR code authenticates the ciphertext, which supplies the trusted
    // certificate for all subsequent requests, including token redemption.
    let client = http_client_builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(5))
        .build()?;
    let mut response = client
        .get(format!(
            "https://{address}/v2/lan/advertised-invitations/{}",
            code.locator()
        ))
        .send()
        .await
        .context("reach LAN pairing host")?;
    ensure!(
        response.status().is_success(),
        "Pairing invitation is unavailable. Ask the host for a fresh invitation."
    );
    let mut sealed = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= MAX_SEALED_INVITATION_LEN - sealed.len(),
            "LAN invitation is too large"
        );
        sealed.extend_from_slice(&chunk);
    }
    let invite = code.open(std::str::from_utf8(&sealed)?)?;
    ensure!(
        endpoint_address(&invite.url)? == address,
        "LAN invitation address does not match the pairing address"
    );
    Ok(invite)
}

impl fmt::Display for LanPairingCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let encoded = BASE32_NOPAD.encode(&self.0);
        write!(
            formatter,
            "{}-{}-{}-{}-{}",
            &encoded[..4],
            &encoded[4..8],
            &encoded[8..12],
            &encoded[12..16],
            &encoded[16..]
        )
    }
}

struct Discovery(ServiceDaemon);

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

pub(crate) fn fill_random(out: &mut [u8]) -> Result<()> {
    SystemRandom::new()
        .fill(out)
        .map_err(|_| anyhow::anyhow!("generate LAN pairing randomness"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_and_scanned_codes_authenticate_the_same_invitation() -> Result<()> {
        let code = LanPairingCode([42; 12]);
        let manual = LanPairingCode::parse(&code.to_string().to_lowercase().replace('-', " "))?;
        let invite = LanInvitation {
            name: "test-host".into(),
            url: "https://192.168.0.10:7717".into(),
            certificate: "fixture".into(),
            code: "0".repeat(64),
        };
        let address = endpoint_address(&invite.url)?;
        let scanned = LanPairingLink::parse(&code.encode_link(address)).unwrap()?;
        let sealed = code.seal(&invite)?;
        assert_eq!(scanned.address, address);
        let manual_invite = manual.open(&sealed)?;
        let scanned_invite = scanned.code.open(&sealed)?;
        for decoded in [&manual_invite, &scanned_invite] {
            assert_eq!(decoded.name, invite.name);
            assert_eq!(decoded.url, invite.url);
            assert_eq!(decoded.certificate, invite.certificate);
            assert_eq!(decoded.code, invite.code);
        }
        assert!(LanPairingCode([43; 12]).open(&sealed).is_err());
        let mut corrupt = URL_SAFE_NO_PAD.decode(&sealed)?;
        corrupt[aead::NONCE_LEN] ^= 1;
        assert!(code.open(&URL_SAFE_NO_PAD.encode(corrupt)).is_err());
        Ok(())
    }

    #[test]
    fn one_pairing_code_authenticates_each_listener_at_its_own_address() -> Result<()> {
        let code = LanPairingCode::generate()?;
        let invite = LanInvitation {
            name: "office".into(),
            url: "https://192.168.1.42:7717".into(),
            certificate: "fixture".into(),
            code: "a".repeat(64),
        };
        let secondary = "[fd00::42]:7717".parse()?;
        let registration = code.registration(&invite, [secondary])?;
        let wire = serde_json::to_string(&registration)?;
        assert!(!wire.contains(&code.to_string()));
        let decoded: PairingRegistration = serde_json::from_str(&wire)?;
        let primary = code.open(&decoded.advertisement.sealed_invitation)?;
        let other = code.open(&decoded.additional_invitations[&secondary])?;
        assert_eq!(primary.url, invite.url);
        assert_eq!(other.url, format!("https://{secondary}"));
        assert_eq!(other.code, primary.code);
        assert_eq!(other.certificate, primary.certificate);
        let legacy: PairingRegistration =
            serde_json::from_value(serde_json::to_value(&decoded.advertisement)?)?;
        assert!(legacy.additional_invitations.is_empty());
        Ok(())
    }

    #[test]
    fn scanned_link_keeps_the_private_ipv6_endpoint() -> Result<()> {
        let code = LanPairingCode([42; 12]);
        let address = "[fd00::42]:7717".parse()?;
        let link = LanPairingLink::parse(&code.encode_link(address)).unwrap()?;
        assert_eq!(link.address, address);
        assert!(
            LanPairingLink::parse(&code.encode_link("127.0.0.1:7717".parse()?))
                .unwrap()
                .is_err()
        );
        Ok(())
    }
}
