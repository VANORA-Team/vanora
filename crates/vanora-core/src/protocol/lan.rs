//! Challenge and device records for pairing with a Vanora host on a LAN.

use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
};

use serde::{Deserialize, Serialize};

pub const INVITE_TTL_SECONDS: u64 = 300;
pub const PAIRING_SERVICE: &str = "_vanora-pair._tcp.local.";
pub const MAX_SEALED_INVITATION_LEN: usize = 8192;

pub fn is_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unique_local(),
    }
}

/// A direct connection can also use the shared address space of a mesh VPN.
pub fn is_direct_ip(ip: IpAddr) -> bool {
    is_lan_ip(ip)
        || matches!(ip, IpAddr::V4(ip) if ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingChallenge {
    pub code: String,
    /// QR payload the local Desktop/TUI can draw without reconstructing the
    /// LAN address or code format itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
}

/// The owner registers a one-time credential and its encrypted invitation.
#[derive(Deserialize, Serialize)]
pub struct PairingAdvertisement {
    pub code: String,
    pub locator: String,
    pub sealed_invitation: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairingRegistration {
    #[serde(flatten)]
    pub advertisement: PairingAdvertisement,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub additional_invitations: BTreeMap<SocketAddr, String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingRequest {
    pub device_name: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
}

/// The private addresses paired devices can reach a Core on now, primary
/// first (`GET /v2/lan/listeners`).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanListeners {
    pub addresses: Vec<std::net::SocketAddr>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingResponse {
    pub device: PairedDevice,
    pub bearer_token: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_vpn_range_is_valid_for_direct_pairing() {
        assert!(!is_direct_ip(IpAddr::from([100, 63, 255, 255])));
        assert!(is_direct_ip(IpAddr::from([100, 64, 0, 1])));
        assert!(is_direct_ip(IpAddr::from([100, 127, 255, 254])));
        assert!(!is_direct_ip(IpAddr::from([100, 128, 0, 0])));
    }
}
