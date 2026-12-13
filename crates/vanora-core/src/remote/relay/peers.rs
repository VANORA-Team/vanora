//! Device discovery and remote shutdown for the authenticated Relay account.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use data_encoding::HEXLOWER;
use reqwest::{
    Method, RequestBuilder, StatusCode,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

use super::{
    RelayAccountToken, RelayHost, RelayHostIdentity, RelaySettings,
    transport::{bearer_header, validate_host_id},
};
use crate::remote::{http_client_builder, parse_ca_certificates, read_json_with_limit};

const MAX_DEVICE_HEADER: usize = 8192;
const MAX_PEERS_RESPONSE: usize = 2 * 1024 * 1024;

#[derive(Serialize)]
pub(super) struct DeviceMetadata {
    pub(super) name: String,
    pub(super) certificate: String,
}

impl DeviceMetadata {
    pub(super) fn header(&self) -> Result<HeaderValue> {
        validate_metadata(&self.name, &self.certificate)?;
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?);
        ensure!(
            encoded.len() <= MAX_DEVICE_HEADER,
            "Relay device metadata is too large"
        );
        Ok(HeaderValue::from_str(&encoded)?)
    }
}

fn validate_metadata(name: &str, certificate: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control),
        "invalid Relay device name"
    );
    let certificates = parse_ca_certificates(certificate.as_bytes())?;
    ensure!(
        certificates.len() == 1,
        "expected one Relay device certificate"
    );
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayPeer {
    pub host_id: String,
    pub host_public_key: String,
    pub connected_at: u64,
    pub name: String,
    pub certificate: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayPeers {
    pub peers: Vec<RelayPeer>,
    #[serde(default)]
    pub disabled_host_ids: Vec<String>,
}

impl RelayPeers {
    fn validate(&self) -> Result<()> {
        for peer in &self.peers {
            let key = STANDARD
                .decode(&peer.host_public_key)
                .context("invalid Relay host public key")?;
            ensure!(
                key.len() == 32 && peer.host_id == HEXLOWER.encode(digest(&SHA256, &key).as_ref()),
                "Relay host identifier does not match its public key"
            );
            validate_metadata(&peer.name, &peer.certificate)?;
        }
        for id in &self.disabled_host_ids {
            validate_host_id(id)?;
        }
        Ok(())
    }
}

async fn account_login(resolve: RelayAccountToken) -> Result<HeaderValue> {
    bearer_header(&resolve().await?)
}

impl RelaySettings {
    async fn peer_request(
        &self,
        method: Method,
        path: &[&str],
        login: impl Future<Output = Result<HeaderValue>>,
    ) -> Result<RequestBuilder> {
        ensure!(
            self.uses_vanora_account(),
            "Relay device management requires an account"
        );
        let mut url = self.checked_url()?;
        let scheme = if url.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        url.set_scheme(scheme).expect("Relay URL permits HTTP");
        url.path_segments_mut()
            .expect("a Relay URL has a host")
            .pop_if_empty()
            .push("peers")
            .extend(path.iter().copied());
        let http = http_client_builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(http
            .request(method, url)
            .header(AUTHORIZATION, login.await?))
    }

    pub async fn peers(&self, resolve: RelayAccountToken) -> Result<RelayPeers> {
        let response = self
            .peer_request(Method::GET, &[], account_login(resolve))
            .await?
            .send()
            .await?;
        ensure!(
            response.status() == StatusCode::OK,
            "Relay peer lookup failed (HTTP {})",
            response.status()
        );
        let list: RelayPeers = read_json_with_limit(response, MAX_PEERS_RESPONSE).await?;
        list.validate()?;
        Ok(list)
    }

    pub async fn disable_peer(&self, host_id: &str, resolve: RelayAccountToken) -> Result<()> {
        validate_host_id(host_id)?;
        let request = self
            .peer_request(Method::POST, &[host_id, "disable"], account_login(resolve))
            .await?;
        send_command(request).await
    }

    pub async fn acknowledge_disabled(
        &self,
        identity: &RelayHostIdentity,
        resolve: RelayAccountToken,
    ) -> Result<()> {
        let request = self
            .disabled_request(identity, account_login(resolve))
            .await?;
        send_command(request).await
    }

    async fn disabled_request(
        &self,
        identity: &RelayHostIdentity,
        login: impl Future<Output = Result<HeaderValue>>,
    ) -> Result<RequestBuilder> {
        let host_id = identity.host_id()?;
        let request = self
            .peer_request(Method::POST, &[&host_id, "disabled"], login)
            .await?;
        let mut headers = HeaderMap::new();
        identity.sign_disabled(&mut headers)?;
        Ok(request.headers(headers))
    }
}

impl RelayHost {
    pub fn acknowledge_disabled(
        &self,
        identity: &RelayHostIdentity,
    ) -> impl Future<Output = Result<()>> + Send + use<> {
        let request = self.disabled_request(identity);
        async move { send_command(request.await?).await }
    }

    pub(super) fn disabled_request(
        &self,
        identity: &RelayHostIdentity,
    ) -> impl Future<Output = Result<RequestBuilder>> + Send + use<> {
        let login = self.control_login();
        let identity = identity.clone();
        let host_id = self.route.host_id.clone();
        async move {
            let (settings, bearer) = login?;
            ensure!(
                identity.host_id()? == host_id,
                "Relay host identity changed"
            );
            settings
                .disabled_request(&identity, std::future::ready(Ok(bearer)))
                .await
        }
    }
}

async fn send_command(request: RequestBuilder) -> Result<()> {
    let response = request.send().await?;
    ensure!(
        response.status() == StatusCode::NO_CONTENT,
        "Relay device command failed (HTTP {})",
        response.status()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::relay::transport::{fingerprint, signing_key};
    use ring::signature::KeyPair as _;
    use serde_json::json;

    #[test]
    fn peer_list_checks_device_fingerprints_and_retains_disabled_ids() -> Result<()> {
        let key = signing_key(&[8; 32])?;
        let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
        let disabled = "0b".repeat(32);
        let mut list: RelayPeers = serde_json::from_value(json!({
            "peers": [{
                "hostId": fingerprint(&key),
                "hostPublicKey": STANDARD.encode(key.public_key().as_ref()),
                "connectedAt": 1780000000000_u64,
                "name": "工作站",
                "certificate": certificate.cert.pem(),
            }],
            "disabledHostIds": [disabled]
        }))?;
        list.validate()?;
        assert_eq!(list.disabled_host_ids, [disabled]);
        list.disabled_host_ids[0] = "not-a-host".into();
        assert!(list.validate().is_err());
        list.disabled_host_ids.clear();
        list.peers[0].host_id = "ab".repeat(32);
        assert!(list.validate().is_err());
        list.peers[0].host_id = fingerprint(&key);
        list.peers[0].certificate = "invalid".into();
        assert!(list.validate().is_err());
        let empty: RelayPeers = serde_json::from_value(json!({"peers": []}))?;
        assert!(empty.disabled_host_ids.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn only_official_account_requests_can_resolve_oauth_tokens() -> Result<()> {
        let identity = RelayHostIdentity::from_seed([1; 32]);
        let host_id = identity.host_id()?;
        let resolve: RelayAccountToken = || panic!("unexpected OAuth lookup");
        for settings in [
            RelaySettings::new("wss://example.test", "s".repeat(32))?,
            serde_json::from_value(json!({"url":"wss://relay.vanora.dev.example.test"}))?,
        ] {
            assert!(settings.peers(resolve).await.is_err());
            assert!(settings.disable_peer(&host_id, resolve).await.is_err());
            assert!(
                settings
                    .acknowledge_disabled(&identity, resolve)
                    .await
                    .is_err()
            );
        }
        let settings = RelaySettings::official()?;
        assert!(settings.disable_peer("../wrong", resolve).await.is_err());
        let login = account_login(|| Box::pin(async { Ok("account".into()) }));
        let request = settings
            .peer_request(Method::GET, &[], login)
            .await?
            .build()?;
        assert_eq!(request.url().as_str(), "https://relay.vanora.dev/peers");
        assert_eq!(request.headers()[AUTHORIZATION], "Bearer account");
        assert!(request.headers()[AUTHORIZATION].is_sensitive());
        Ok(())
    }
}
