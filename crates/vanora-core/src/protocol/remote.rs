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
/// The first WebRTC data channel of the optional P2P data path. It stays open
/// as long as the path does.
pub const P2P_CONTROL_CHANNEL: &str = "vanora-control";
/// What Core sends on [`P2P_CONTROL_CHANNEL`] when the path is ready.
pub const P2P_READY: &[u8] = &[1];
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

/// What a Relay token reads as in a status response. Sent back in an update it
/// means the stored token, never a token of this value.
pub const REDACTED_TOKEN: &str = "<redacted>";

/// A change to the Remote settings, sent to [`REMOTE_SETTINGS_PATH`].
///
/// Core merges it into the current settings: an absent field keeps its value.
/// `settings` and `stun` also accept `null`, which the outer `Option` tells
/// apart from an absent field. Clients that always send every field they know
/// need no change.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RemoteSettingsUpdate {
    pub switches: RemoteSwitchesUpdate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The Relay to use; `null` for none.
    #[serde(
        deserialize_with = "null_or_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub settings: Option<Option<RelayUpdate>>,
    /// The STUN servers to use; `null` or an empty list for the Core default.
    #[serde(
        deserialize_with = "null_or_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub stun: Option<Option<StunUpdate>>,
}

fn null_or_value<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer).map(Some)
}

/// The switches an update changes.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RemoteSwitchesUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p2p: Option<bool>,
}

/// A Relay in a settings update.
///
/// Without a token, or with [`REDACTED_TOKEN`], a custom Relay at its current
/// URL keeps the stored token. The official Relay without a token uses the
/// Vanora account.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct RelayUpdate {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl std::fmt::Debug for RelayUpdate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RelayUpdate")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| REDACTED_TOKEN))
            .finish()
    }
}

/// The STUN servers in a settings update, as `host:port`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct StunUpdate {
    pub servers: Vec<String>,
}

/// The STUN servers the next P2P negotiation uses and where they come from.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StunStatus {
    /// Whether the user set the servers.
    pub configured: bool,
    pub servers: Vec<String>,
    /// `core-default` or `user`.
    pub source: String,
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
    /// `off`, `connecting`, `connected` or `restoring`. An older Core does not
    /// report it.
    pub state: Option<String>,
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
            state: None,
        }
    }
}

/// Current P2P capability and activity state.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct P2pStatus {
    /// The P2P switch.
    pub enabled: bool,
    /// Whether a controller of the same account could negotiate now.
    pub available: bool,
    /// Negotiations in progress.
    pub negotiating: usize,
    /// Whether at least one direct connection is established.
    pub active: bool,
    /// Established direct connections.
    pub connections: usize,
    /// Why P2P is not available.
    pub reason: Option<String>,
}

/// Relay tunnel state used when a direct P2P path is unavailable.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FallbackStatus {
    pub available: bool,
    /// Whether a Relay tunnel carries a client while no direct path exists.
    pub active: bool,
    pub transport: Option<String>,
    /// Why the last negotiation failed, until one succeeds or the P2P, STUN
    /// or Relay settings change.
    pub reason: Option<String>,
}

/// Remote connections that are carrying an admitted request or stream now,
/// whichever path they took.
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
/// a newer Core without rejecting the complete response. A state an older Core
/// does not report stays `None`: it is unknown, not off.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RemoteSettingsStatus {
    /// What the user asked for, whether or not it works now.
    pub switches: RemoteSwitches,
    pub name: String,
    pub relay_url: Option<String>,
    pub relay_configured: bool,
    pub relay: RelayStatus,
    pub revision: u64,
    pub restoring: bool,
    pub state: String,
    pub stun: Option<StunStatus>,
    pub p2p: Option<P2pStatus>,
    pub fallback: Option<FallbackStatus>,
    pub connections: Option<ConnectionStatus>,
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
            stun: None,
            p2p: None,
            fallback: None,
            connections: None,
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
        // Nothing a Core left out may read as a known state.
        assert_eq!(status.stun, None);
        assert_eq!(status.p2p, None);
        assert_eq!(status.fallback, None);
        assert_eq!(status.connections, None);
        assert_eq!(status.relay.state, None);
        assert_eq!(status.core_defaults.stun, [DEFAULT_STUN_SERVER]);
    }

    #[test]
    fn an_update_tells_an_absent_field_from_null() {
        let decode = |value| serde_json::from_value::<RemoteSettingsUpdate>(value).unwrap();
        assert_eq!(decode(json!({})), RemoteSettingsUpdate::default());
        let cleared = decode(json!({"settings": null, "stun": null, "later": 1}));
        assert_eq!(cleared.settings, Some(None));
        assert_eq!(cleared.stun, Some(None));

        // An absent field must stay absent on the wire, where `null` would
        // clear it.
        let p2p_only = RemoteSettingsUpdate {
            switches: RemoteSwitchesUpdate {
                p2p: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&p2p_only).unwrap(),
            json!({"switches": {"p2p": true}})
        );
        assert_eq!(
            serde_json::to_value(&cleared).unwrap(),
            json!({"switches": {}, "settings": null, "stun": null})
        );
    }
}
