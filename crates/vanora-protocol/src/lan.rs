//! Challenge and device records for pairing with a Vanora host on a LAN.

use std::net::IpAddr;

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

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingChallenge {
    pub code: String,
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
pub struct PairingRequest {
    pub device_name: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingResponse {
    pub device: PairedDevice,
    pub bearer_token: String,
}
