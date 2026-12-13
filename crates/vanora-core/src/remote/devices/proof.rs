//! Wire messages and signed transcripts shared by the Remote client and host.

use anyhow::{Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use data_encoding::HEXLOWER;
use ring::{
    digest::{SHA256, digest},
    hmac,
    signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey},
};
use serde::{Deserialize, Serialize};

use crate::remote::{lan_discovery::fill_random, parse_ca_certificates, validate_pairing_name};

fn key_pair(seed: &[u8; 32]) -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| anyhow!("invalid device seed"))
}

fn hash(bytes: &[u8]) -> String {
    HEXLOWER.encode(digest(&SHA256, bytes).as_ref())
}

fn cert_hash(pem: &str) -> Result<String> {
    let certificates = parse_ca_certificates(pem.as_bytes())?;
    ensure!(certificates.len() == 1, "expected one device certificate");
    Ok(hash(&certificates[0]))
}

fn public_key(input: &str) -> Result<[u8; 32]> {
    STANDARD
        .decode(input)?
        .try_into()
        .map_err(|_| anyhow!("invalid device public key"))
}

fn verify_signature(public: &[u8; 32], message: &str, signature: &str) -> Result<()> {
    UnparsedPublicKey::new(&ED25519, public)
        .verify(message.as_bytes(), &STANDARD.decode(signature)?)
        .map_err(|_| anyhow!("invalid device signature"))
}

pub(crate) fn nonce() -> Result<String> {
    let mut bytes = [0; 32];
    fill_random(&mut bytes)?;
    Ok(HEXLOWER.encode(&bytes))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeviceInfo {
    pub host_id: String,
    pub host_public_key: String,
    pub name: String,
    pub certificate: String,
    pub relay_url: Option<String>,
    signature: String,
}

impl DeviceInfo {
    pub(crate) fn signed(
        seed: &[u8; 32],
        name: String,
        certificate: String,
        relay_url: Option<String>,
    ) -> Result<Self> {
        let key = key_pair(seed)?;
        let public = key.public_key().as_ref();
        let mut info = Self {
            host_id: hash(public),
            host_public_key: STANDARD.encode(public),
            name,
            certificate,
            relay_url,
            signature: String::new(),
        };
        info.signature = STANDARD.encode(key.sign(info.transcript()?.as_bytes()));
        Ok(info)
    }

    fn transcript(&self) -> Result<String> {
        validate_pairing_name(&self.name)?;
        if let Some(url) = self.relay_url.as_deref() {
            crate::remote::relay::service_url(url)?;
        }
        Ok(format!(
            "vanora-device-v1\n{}\n{}\n{}\n{}",
            self.host_id,
            self.name,
            cert_hash(&self.certificate)?,
            self.relay_url.as_deref().unwrap_or_default()
        ))
    }

    pub(crate) fn verify(&self) -> Result<()> {
        let public = public_key(&self.host_public_key)?;
        ensure!(self.host_id == hash(&public), "invalid host ID");
        verify_signature(&public, &self.transcript()?, &self.signature)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChallengeRequest {
    client_public_key: String,
    client_nonce: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Challenge {
    pub challenge: String,
    proof: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Authentication {
    pub challenge: String,
    proof: String,
    signature: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Session {
    pub bearer_token: String,
}

fn mac(key: &[u8; 32], message: &str) -> String {
    STANDARD.encode(hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, key),
        message.as_bytes(),
    ))
}

fn verify_mac(key: &[u8; 32], message: &str, proof: &str) -> Result<()> {
    hmac::verify(
        &hmac::Key::new(hmac::HMAC_SHA256, key),
        message.as_bytes(),
        &STANDARD.decode(proof)?,
    )
    .map_err(|_| anyhow!("account authentication failed"))
}

impl ChallengeRequest {
    pub(crate) fn new(seed: &[u8; 32]) -> Result<Self> {
        Ok(Self {
            client_public_key: STANDARD.encode(key_pair(seed)?.public_key()),
            client_nonce: nonce()?,
        })
    }

    fn transcript(&self, host_id: &str, certificate: &str, challenge: &str) -> Result<String> {
        for value in [self.client_nonce.as_str(), challenge, host_id] {
            ensure!(
                value.len() == 64 && HEXLOWER.decode(value.as_bytes()).is_ok(),
                "invalid account challenge"
            );
        }
        let client_id = hash(&public_key(&self.client_public_key)?);
        let cert = cert_hash(certificate)?;
        Ok(format!(
            "vanora-account-v1\n{host_id}\n{client_id}\n{cert}\n{}\n{challenge}",
            self.client_nonce
        ))
    }

    pub(crate) fn issue(&self, info: &DeviceInfo, key: &[u8; 32]) -> Result<Challenge> {
        let challenge = nonce()?;
        let transcript = self.transcript(&info.host_id, &info.certificate, &challenge)?;
        Ok(Challenge {
            challenge,
            proof: mac(key, &format!("host\n{transcript}")),
        })
    }
}

impl Authentication {
    pub(crate) fn answer(
        request: &ChallengeRequest,
        challenge: Challenge,
        host_id: &str,
        certificate: &str,
        key: &[u8; 32],
        seed: &[u8; 32],
    ) -> Result<Self> {
        let transcript = request.transcript(host_id, certificate, &challenge.challenge)?;
        verify_mac(key, &format!("host\n{transcript}"), &challenge.proof)?;
        let message = format!("client\n{transcript}");
        Ok(Self {
            challenge: challenge.challenge,
            proof: mac(key, &message),
            signature: STANDARD.encode(key_pair(seed)?.sign(message.as_bytes())),
        })
    }

    pub(crate) fn verify(
        &self,
        request: &ChallengeRequest,
        info: &DeviceInfo,
        key: &[u8; 32],
    ) -> Result<()> {
        let transcript = request.transcript(&info.host_id, &info.certificate, &self.challenge)?;
        let message = format!("client\n{transcript}");
        verify_mac(key, &message, &self.proof)?;
        verify_signature(
            &public_key(&request.client_public_key)?,
            &message,
            &self.signature,
        )
    }
}
