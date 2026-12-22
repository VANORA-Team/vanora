//! Stable identifiers and wire types for Remote transports.
//!
//! HTTP, WebSocket, Relay, and P2P adapters use these values so connection
//! identifiers do not leak into runtime or UI code. The response types use
//! defaults and accept unknown fields because a Core and its clients may be
//! upgraded independently.

use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// Preferences shared by the remote menu and the Core launcher.
#[derive(Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RemoteOptions {
    pub relay_url: Option<String>,
    pub hostname: Option<String>,
    #[serde(default)]
    pub relay_auto_approve_same_account: bool,
    pub listen: Option<Listen>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Listen {
    Interface {
        interface: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        port: u16,
    },
    Address(SocketAddr),
}

/// The WebSocket subprotocol used by Core session streams.
pub const CORE_WEBSOCKET_SUBPROTOCOL: &str = "vanora.v4";
/// The WebSocket subprotocol used by the Relay control and tunnel stream.
pub const RELAY_WEBSOCKET_SUBPROTOCOL: &str = "vanora.relay.v1";
/// The QUIC application protocol used by the optional P2P data path.
pub const P2P_ALPN: &[u8] = b"vanora.peer.v1";
/// The stable prefix for Remote control and pairing endpoints.
pub const REMOTE_API_PREFIX: &str = "/v2/remote";
pub const REMOTE_DEVICE_PATH: &str = "/v2/remote/device";
pub const REMOTE_CHALLENGE_PATH: &str = "/v2/remote/challenge";
pub const REMOTE_AUTHENTICATE_PATH: &str = "/v2/remote/authenticate";
pub const REMOTE_PEER_PATH: &str = "/v2/remote/peer";
pub const REMOTE_SETTINGS_PATH: &str = "/v2/remote/settings";
pub const REMOTE_DISABLE_PATH: &str = "/v2/remote/disable";
pub const REMOTE_PAIRED_HOSTS_PATH: &str = "/v2/remote/paired-hosts";
pub const REMOTE_PAIRED_HOST_BY_ID_PATH: &str = "/v2/remote/paired-hosts/{id}";
/// The Core default STUN endpoint used by P2P discovery.
pub const DEFAULT_STUN_SERVER: &str = "stun.cloudflare.com:3478";

/// Remote transport switches persisted by Core and exchanged by the settings API.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RemoteSwitches {
    pub enabled: bool,
    pub relay: bool,
    /// Allow Relay-account P2P negotiation when Relay is enabled.
    pub p2p: bool,
}

/// STUN configuration and the source of the effective value.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StunStatus {
    pub configured: bool,
    pub servers: Vec<String>,
    pub source: String,
}

impl Default for StunStatus {
    fn default() -> Self {
        Self {
            configured: true,
            servers: vec![DEFAULT_STUN_SERVER.to_owned()],
            source: "core-default".to_owned(),
        }
    }
}

/// Relay control state returned by the Remote settings endpoint.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RelayStatus {
    pub configured: bool,
    pub url: Option<String>,
    pub uses_vanora_account: bool,
    pub token_configured: bool,
    pub token: Option<String>,
    pub redacted: bool,
}

impl Default for RelayStatus {
    fn default() -> Self {
        Self {
            configured: false,
            url: None,
            uses_vanora_account: false,
            token_configured: false,
            token: None,
            redacted: true,
        }
    }
}

/// Current P2P capability and activity state.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct P2pStatus {
    pub enabled: bool,
    pub active: bool,
    pub available: bool,
    pub connections: usize,
    pub reason: Option<String>,
}

/// Relay tunnel state used when a direct P2P path is unavailable.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FallbackStatus {
    pub available: bool,
    pub active: bool,
    pub transport: Option<String>,
}

/// Number of currently admitted Remote connections.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ConnectionStatus {
    pub current: usize,
}

/// Effective Core defaults that older clients can ignore safely.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CoreDefaultsStatus {
    pub p2p: bool,
    pub stun: Vec<String>,
    pub source: String,
}

impl Default for CoreDefaultsStatus {
    fn default() -> Self {
        Self {
            p2p: false,
            stun: vec![DEFAULT_STUN_SERVER.to_owned()],
            source: "core".to_owned(),
        }
    }
}

/// Remote settings and live connection status returned by Core.
///
/// Every newly added field has a default. A client can therefore decode a
/// response from an older Core, and an older client can ignore fields added by
/// a newer Core without rejecting the complete response.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RemoteSettingsStatus {
    pub switches: RemoteSwitches,
    pub name: String,
    pub relay_url: Option<String>,
    pub relay_configured: bool,
    pub relay: RelayStatus,
    pub revision: u64,
    pub restoring: bool,
    pub state: String,
    pub stun: StunStatus,
    pub p2p: P2pStatus,
    pub fallback: FallbackStatus,
    pub connections: ConnectionStatus,
    pub core_defaults: CoreDefaultsStatus,
}

impl Default for RemoteSettingsStatus {
    fn default() -> Self {
        Self {
            switches: RemoteSwitches::default(),
            name: String::new(),
            relay_url: None,
            relay_configured: false,
            relay: RelayStatus::default(),
            revision: 0,
            restoring: false,
            state: "disabled".to_owned(),
            stun: StunStatus::default(),
            p2p: P2pStatus::default(),
            fallback: FallbackStatus::default(),
            connections: ConnectionStatus::default(),
            core_defaults: CoreDefaultsStatus::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn old_remote_settings_get_safe_defaults_and_ignore_new_fields() {
        let old = json!({
            "protocolVersion": 4,
            "switches": {"enabled": true, "relay": true},
            "relayConfigured": true,
            "revision": 7,
            "unknownLegacyField": {"keptByTheServer": true}
        });
        let status: RemoteSettingsStatus = serde_json::from_value(old).expect("old settings");
        assert!(status.switches.enabled);
        assert!(status.switches.relay);
        assert!(!status.switches.p2p);
        assert_eq!(status.stun.servers, [DEFAULT_STUN_SERVER]);
        assert_eq!(status.p2p.connections, 0);
        assert_eq!(status.core_defaults.source, "core");
    }
}
