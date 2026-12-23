//! Administer provider credentials on the connected Core.

use crate::protocol::provider_auth::{
    LoginAuthType, LoginProviderInfo, MAX_PROVIDER_AUTH_MESSAGE_BYTES, PROVIDER_AUTH_SUBPROTOCOL,
    ProviderAuthEvent, ProviderAuthRequest,
};
use anyhow::{Context, Result, bail};

use super::{
    Message, RemotePeer, SessionSocket, SinkExt, StreamExt, WEBSOCKET_WRITE_TIMEOUT, timeout,
};

/// An interactive provider sign-in tied to one authenticated connection.
/// Dropping it cancels the interaction on the Core.
pub struct RemoteProviderAuthLogin {
    socket: SessionSocket,
}

impl RemotePeer {
    /// List the host's supported login providers and their credential metadata.
    pub async fn provider_login_catalog(&self) -> Result<Vec<LoginProviderInfo>> {
        let mut connection = self.provider_auth(ProviderAuthRequest::List).await?;
        match timeout(WEBSOCKET_WRITE_TIMEOUT, connection.receive_event())
            .await
            .context("timed out waiting for the Core's provider catalog")??
        {
            ProviderAuthEvent::Providers { providers } => Ok(providers),
            ProviderAuthEvent::Failed { error } => bail!("{error}"),
            _ => bail!("The Core returned an unexpected provider catalog response."),
        }
    }

    /// Remove the host's stored credential for one provider.
    pub async fn logout_provider(&self, provider: &str) -> Result<bool> {
        let mut connection = self
            .provider_auth(ProviderAuthRequest::Logout {
                provider: provider.to_owned(),
            })
            .await?;
        match timeout(WEBSOCKET_WRITE_TIMEOUT, connection.receive_event())
            .await
            .context("timed out waiting for the Core to remove the credential")??
        {
            ProviderAuthEvent::LoggedOut { removed } => Ok(removed),
            ProviderAuthEvent::Failed { error } => bail!("{error}"),
            _ => bail!("The Core returned an unexpected logout response."),
        }
    }

    /// Open an interactive login on the host. Only the answers travel to it.
    pub async fn login_provider(
        &self,
        provider: &str,
        auth_type: LoginAuthType,
    ) -> Result<RemoteProviderAuthLogin> {
        self.provider_auth(ProviderAuthRequest::Login {
            provider: provider.to_owned(),
            auth_type,
        })
        .await
    }

    async fn provider_auth(&self, request: ProviderAuthRequest) -> Result<RemoteProviderAuthLogin> {
        let url = self.endpoint(&["v2", "provider-auth", "ws"])?;
        // What a local socket carries stays on this computer, although its URL
        // names a host.
        let secure = self.unix_socket.is_some()
            || url.scheme() == "https"
            || match url.host() {
                Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
                Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
                _ => false,
            };
        if !secure {
            bail!("Provider authentication requires HTTPS or an IP loopback server address.");
        }
        let socket = self
            .connect_websocket(
                url,
                PROVIDER_AUTH_SUBPROTOCOL,
                MAX_PROVIDER_AUTH_MESSAGE_BYTES,
            )
            .await?;
        let mut connection = RemoteProviderAuthLogin { socket };
        connection.send(request).await?;
        Ok(connection)
    }
}

impl RemoteProviderAuthLogin {
    /// Receive the next prompt, notice, or terminal result.
    pub async fn receive_event(&mut self) -> Result<ProviderAuthEvent> {
        loop {
            match self.socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    return serde_json::from_str(text.as_str()).map_err(|_| {
                        anyhow::anyhow!("The Core returned an invalid authentication event.")
                    });
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => bail!("The Core's provider authentication connection closed."),
            }
        }
    }

    /// Send a transient answer to the currently active host prompt.
    pub async fn answer(&mut self, id: u64, value: String) -> Result<()> {
        self.send(ProviderAuthRequest::Answer { id, value }).await
    }

    async fn send(&mut self, request: ProviderAuthRequest) -> Result<()> {
        let text = serde_json::to_string(&request).map_err(|_| {
            anyhow::anyhow!("Could not encode the provider authentication request.")
        })?;
        if text.len() > MAX_PROVIDER_AUTH_MESSAGE_BYTES {
            bail!("The provider authentication response is too long.");
        }
        if !matches!(
            timeout(
                WEBSOCKET_WRITE_TIMEOUT,
                self.socket.send(Message::Text(text.into()))
            )
            .await,
            Ok(Ok(()))
        ) {
            bail!("The Core's provider authentication connection closed.");
        }
        Ok(())
    }
}
