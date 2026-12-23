//! Core device pairing over direct TLS and Relay tunnels.

use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    path::Path as FsPath,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::protocol::lan::{
    INVITE_TTL_SECONDS, MAX_SEALED_INVITATION_LEN, PAIRING_SERVICE, PairedDevice, PairingChallenge,
    PairingRegistration, PairingResponse, is_direct_ip,
};
use crate::remote::{LanInvitation, LanPairingCode, LanPairingInvitation, RemoteOptions};
use anyhow::{Result, anyhow};
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::server::{
    ServerState,
    access::{authorize, bearer},
    grants::{SessionGrantStore, now_ms, token_digest},
    session_http_error_response,
    sync::mutex_lock,
};

pub(crate) mod listeners;
mod relay;
pub(crate) mod remote;

pub(crate) const DEVICE_TOKEN_PREFIX: &str = "vlan_";
/// Minimum interval between expired pairing invitation DELETE writes triggered
/// by unauthenticated `/v2/lan/pair` requests.
const EXPIRED_INVITATION_CLEANUP_DEBOUNCE_MS: i64 = 5_000;
pub(crate) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    relay::routes(
        router
            .route("/v2/lan/invitations", post(invite))
            .route("/v2/lan/advertised-invitations", post(advertise_invite))
            .route(
                "/v2/lan/advertised-invitations/{locator}",
                get(sealed_invitation).delete(revoke_invitation),
            )
            .route("/v2/lan/pair", post(pair))
            .route("/v2/lan/listeners", get(lan_listeners))
            .route("/v2/lan/devices", get(list))
            .route("/v2/lan/devices/{id}", delete(revoke)),
    )
}

fn secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn fixed_digest_equal(stored: &[u8], expected: &[u8; 32]) -> bool {
    let mut diff = stored.len() ^ expected.len();
    for (index, expected_byte) in expected.iter().enumerate() {
        let stored_byte = stored.get(index).copied().unwrap_or(0);
        diff |= usize::from(stored_byte ^ *expected_byte);
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
pub(crate) fn pair_device_for_test(store: &SessionGrantStore) -> Result<PairingResponse> {
    let challenge = secret();
    store.issue_invitation(&challenge)?;
    store
        .redeem_invitation(&challenge, "Test desktop".to_owned())?
        .ok_or_else(|| anyhow!("LAN test invitation could not be redeemed"))
}

impl SessionGrantStore {
    fn issue_invitation(&self, code: &str) -> Result<()> {
        let expires_ms = now_ms()?
            .checked_add(INVITE_TTL_SECONDS as i64 * 1000)
            .ok_or_else(|| anyhow!("LAN invitation expiration overflow"))?;
        self.connection()?.execute(
            "INSERT OR REPLACE INTO lan_invitation (slot, code_hash, expires_ms) VALUES (1, ?1, ?2)",
            params![token_digest(code), expires_ms],
        )?;
        Ok(())
    }

    #[cfg(test)]
    fn redeem_invitation(
        &self,
        code: &str,
        device_name: String,
    ) -> Result<Option<PairingResponse>> {
        self.redeem_device(code, device_name, None)
    }

    fn redeem_device(
        &self,
        code: &str,
        device_name: String,
        fingerprint: Option<String>,
    ) -> Result<Option<PairingResponse>> {
        let provided_digest = token_digest(code);
        let now = now_ms()?;
        let mut connection = self.connection()?;
        // Inspect the single invitation slot with a read-only query before
        // starting a SQLite write transaction, so unauthenticated `/v2/lan/pair`
        // requests with missing, invalid, or expired codes cannot force write
        // locks on every probe.
        let stored = connection
            .prepare_cached("SELECT code_hash, expires_ms FROM lan_invitation WHERE slot = 1")?
            .query_row([], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
            })
            .optional()?;
        let Some((stored_hash, expires_ms)) = stored else {
            return Ok(None);
        };
        if expires_ms <= now {
            self.maybe_cleanup_expired_invitation(&connection, now)?;
            return Ok(None);
        }
        if !fixed_digest_equal(&stored_hash, &provided_digest) {
            return Ok(None);
        }
        let transaction = connection.transaction()?;
        let deleted = transaction.execute(
            "DELETE FROM lan_invitation WHERE slot = 1 AND code_hash = ?1 AND expires_ms > ?2",
            params![provided_digest.as_slice(), now],
        )?;
        if deleted == 0 {
            return Ok(None);
        }
        let response = insert_device(&transaction, device_name)?;
        if let Some(fingerprint) = fingerprint {
            transaction.execute(
                "INSERT INTO relay_paired_devices VALUES (?1, ?2)",
                params![response.device.id, fingerprint],
            )?;
        }
        transaction.commit()?;
        Ok(Some(response))
    }

    fn maybe_cleanup_expired_invitation(
        &self,
        connection: &rusqlite::Connection,
        now: i64,
    ) -> Result<()> {
        use std::sync::atomic::Ordering;
        let last = self.last_pairing_cleanup_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < EXPIRED_INVITATION_CLEANUP_DEBOUNCE_MS {
            return Ok(());
        }
        self.last_pairing_cleanup_ms.store(now, Ordering::Relaxed);
        connection.execute(
            "DELETE FROM lan_invitation WHERE slot = 1 AND expires_ms <= ?1",
            params![now],
        )?;
        Ok(())
    }

    pub(crate) fn lookup_lan_device(&self, token: &str) -> Result<Option<String>> {
        Ok(self
            .connection()?
            .query_row(
                "SELECT id FROM lan_devices WHERE token_hash = ?1",
                [token_digest(token)],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn lan_device_active(&self, id: &str) -> Result<bool> {
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM lan_devices WHERE id = ?1)",
            [id],
            |row| row.get(0),
        )?)
    }
}

fn insert_device(
    connection: &rusqlite::Connection,
    device_name: String,
) -> Result<PairingResponse> {
    let device = PairedDevice {
        id: Uuid::new_v4().to_string(),
        name: device_name,
    };
    let bearer_token = format!("{DEVICE_TOKEN_PREFIX}{}", secret());
    connection.execute(
        "INSERT INTO lan_devices (id, name, token_hash) VALUES (?1, ?2, ?3)",
        params![device.id, device.name, token_digest(&bearer_token)],
    )?;
    Ok(PairingResponse {
        device,
        bearer_token,
    })
}

pub(crate) struct PairingDiscovery {
    /// The listener the Core started with. Relay tunnels and peer
    /// connections reach the Core through it.
    address: SocketAddr,
    /// The private addresses a Core started on one of them listens on for its
    /// lifetime, primary first.
    lan: Vec<SocketAddr>,
    /// The LAN listeners of a Core started on loopback, open while Remote is
    /// on.
    listeners: std::sync::OnceLock<listeners::LanListeners>,
    state: Mutex<DiscoveryState>,
    relay: relay::RelayPairing,
    remote: remote::Remote,
}

#[derive(Default)]
struct DiscoveryState {
    daemon: Option<ServiceDaemon>,
    device: Option<DeviceRecord>,
    active: Option<Advertisement>,
}

/// How this computer is announced to its owner's other devices.
struct DeviceRecord {
    fullname: String,
    addresses: Vec<SocketAddr>,
}

struct Advertisement {
    locator: String,
    invitations: BTreeMap<SocketAddr, String>,
    fullname: Option<String>,
    expires: tokio::task::AbortHandle,
}

impl DiscoveryState {
    // Keep the locator during Relay approval so the owner can still revoke the request.
    fn withdraw(&mut self) {
        if let Some(active) = &mut self.active {
            active.invitations.clear();
            if let (Some(daemon), Some(fullname)) = (&self.daemon, active.fullname.take()) {
                let _ = daemon.unregister(&fullname);
            }
        }
    }

    fn clear(&mut self) {
        self.withdraw();
        if let Some(active) = self.active.take() {
            active.expires.abort();
        }
    }

    fn withdraw_device(&mut self) {
        if let Some(device) = self.device.take()
            && let Some(daemon) = &self.daemon
        {
            let _ = daemon.unregister(&device.fullname);
        }
    }

    /// Announces `service` at its addresses, in place of an earlier record of
    /// the same name, and returns its full name.
    fn announce(&mut self, mut service: ServiceInfo) -> Option<String> {
        // The daemon notices a new interface later than the Core does, and
        // then announces only the services that follow the interfaces there.
        service.set_interfaces(
            service
                .get_addresses()
                .iter()
                .copied()
                .map(IfKind::Addr)
                .collect(),
        );
        let service = service.enable_addr_auto();
        let fullname = service.get_fullname().to_owned();
        if self.daemon.is_none() {
            self.daemon = ServiceDaemon::new().ok();
        }
        self.daemon.as_ref()?.register(service).ok()?;
        Some(fullname)
    }
}

impl Drop for DiscoveryState {
    fn drop(&mut self) {
        self.clear();
        if let Some(daemon) = &self.daemon {
            let _ = daemon.shutdown();
        }
    }
}

impl PairingDiscovery {
    pub(crate) fn new(
        address: SocketAddr,
        additional_ips: impl IntoIterator<Item = IpAddr>,
        grants_database: &FsPath,
        certificate: String,
        reports: Arc<crate::remote::relay::TaskReports>,
    ) -> Result<Self> {
        let lan = if is_direct_ip(address.ip()) {
            std::iter::once(address.ip())
                .chain(additional_ips)
                .map(|ip| SocketAddr::new(ip, address.port()))
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            address,
            lan,
            listeners: std::sync::OnceLock::new(),
            state: Mutex::default(),
            relay: relay::RelayPairing {
                reports,
                ..relay::RelayPairing::default()
            },
            remote: remote::Remote::new(grants_database, certificate, is_direct_ip(address.ip()))?,
        })
    }

    /// The private addresses paired devices can reach now, primary first. A
    /// Core started on loopback has none while Remote is off.
    pub(crate) fn lan_addresses(&self) -> Vec<SocketAddr> {
        match self.listeners.get() {
            Some(listeners) => listeners.addresses(),
            None => self.lan.clone(),
        }
    }

    /// Whether `ip` is one of this Core's own listening addresses, so a
    /// connection from it comes from this computer.
    fn is_own_ip(&self, ip: IpAddr) -> bool {
        ip == self.address.ip() || self.lan_addresses().iter().any(|lan| lan.ip() == ip)
    }

    /// Installs the LAN listeners of a Core started on loopback and opens
    /// them when Remote is already on.
    pub(crate) fn install_listeners(&self, listeners: listeners::LanListeners) {
        if is_direct_ip(self.address.ip()) || self.listeners.set(listeners).is_err() {
            return;
        }
        if self.remote.enabled()
            && let Err(error) = self.open_lan()
        {
            eprintln!("vanora: Remote is on, but the Core cannot listen on the LAN yet: {error:#}");
        }
    }

    /// Listens on the LAN for a Core started on loopback. A Core started on
    /// a private address already does.
    fn open_lan(&self) -> Result<()> {
        self.listeners
            .get()
            .map_or(Ok(()), listeners::LanListeners::open)
    }

    /// Stops listening on the LAN, for a Core started on loopback.
    pub(crate) fn close_lan(&self) {
        if let Some(listeners) = self.listeners.get() {
            listeners.close();
        }
    }

    /// Makes the invitation in `registration` available to nearby devices.
    /// Each fetches the one that names the listener it reached, which is
    /// `primary` for the registration's own.
    fn advertise(
        self: &Arc<Self>,
        grants: &SessionGrantStore,
        primary: SocketAddr,
        registration: PairingRegistration,
        relay: Option<relay::ActiveInvitation>,
    ) -> Result<()> {
        let request = registration.advertisement;
        let mut invitations = registration.additional_invitations;
        invitations.insert(primary, request.sealed_invitation);
        let mut state = mutex_lock(&self.state);
        anyhow::ensure!(self.remote.enabled(), "Remote is off");
        if let Some(invite) = &relay {
            anyhow::ensure!(
                mutex_lock(&self.relay.host)
                    .as_ref()
                    .is_some_and(|host| Arc::ptr_eq(host, &invite.host)),
                "Relay changed while issuing the invitation"
            );
        }
        grants.issue_invitation(&request.code)?;
        *mutex_lock(&self.relay.active) = relay;
        state.clear();

        // If multicast is unavailable, the same invitation still works
        // through a QR link that carries the address.
        let addresses = invitations.keys().copied().collect::<Vec<_>>();
        let fullname = self.publish_address(&mut state, &request.locator, &addresses);
        let discovery = Arc::downgrade(self);
        let expired_locator = request.locator.clone();
        let expires = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(INVITE_TTL_SECONDS)).await;
            if let Some(discovery) = discovery.upgrade() {
                let mut state = mutex_lock(&discovery.state);
                if state
                    .active
                    .as_ref()
                    .is_some_and(|active| active.locator == expired_locator)
                {
                    state.clear();
                }
            }
        })
        .abort_handle();
        state.active = Some(Advertisement {
            locator: request.locator,
            invitations,
            fullname,
            expires,
        });
        Ok(())
    }

    fn publish_address(
        &self,
        state: &mut DiscoveryState,
        locator: &str,
        addresses: &[SocketAddr],
    ) -> Option<String> {
        // Only private addresses are announced; a Relay-only Core has none.
        let direct = addresses
            .iter()
            .filter(|address| is_direct_ip(address.ip()))
            .collect::<Vec<_>>();
        let port = direct.first()?.port();
        let ips = direct
            .iter()
            .map(|address| address.ip())
            .collect::<Vec<_>>();
        let host = format!("vanora-{locator}.local.");
        let mut service =
            ServiceInfo::new(PAIRING_SERVICE, locator, &host, ips.as_slice(), port, None).ok()?;
        // Each DNS instance uses a fresh random locator.
        service.set_requires_probe(false);
        state.announce(service)
    }
}

type PrivateJson<T> = ([(header::HeaderName, &'static str); 1], Json<T>);

/// Creates the pairing code a frontend shows its user, the same one the
/// terminal would: with Relay on, the code works through Relay and on the LAN,
/// and on the LAN alone if Relay cannot take it.
#[allow(clippy::result_large_err)]
async fn invite(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<PrivateJson<PairingChallenge>, Response> {
    let refuse = |code, message| {
        Err(session_http_error_response(
            StatusCode::CONFLICT,
            code,
            message,
            false,
        ))
    };
    authorize(&headers, &state.owner_token).map_err(IntoResponse::into_response)?;
    let Some(discovery) = state.lan_pairing.clone() else {
        return Err(StatusCode::NOT_FOUND.into_response());
    };
    let Some((name, certificate, relay_settings)) = discovery.remote.inviting() else {
        return refuse("remote_disabled", "Turn on Remote before pairing a device.");
    };
    if let Some(relay_settings) = relay_settings {
        let settings = state.sessions.user_config_dir().join("settings.json");
        let auto_approve = relay_settings.uses_vanora_account()
            && blocking(move || {
                Ok(RemoteOptions::load_from(&settings)?.relay_auto_approve_same_account)
            })
            .await
            .unwrap_or(false);
        let issued = relay::issue(
            &state,
            &discovery,
            name.clone(),
            certificate.clone(),
            auto_approve,
        )
        .await;
        match issued {
            // Relay finds this computer by the code, so a link has nothing to
            // add to it.
            Ok(invitation) => return Ok(challenge(invitation.code.clone(), invitation.code)),
            Err(_) => eprintln!("vanora: Relay is unavailable, creating a LAN pairing code"),
        }
    }
    let lan = discovery.lan_addresses();
    let Some(&primary) = lan.first() else {
        return refuse(
            "lan_unavailable",
            "The Core is not listening on a local network. Connect this computer to one, check the listen address in the Remote settings, or turn on Relay.",
        );
    };
    blocking(move || {
        let pairing = LanPairingInvitation {
            invitation: LanInvitation {
                name,
                url: format!("https://{primary}"),
                certificate,
                code: secret(),
            },
            pairing_code: LanPairingCode::generate()?,
        };
        let registration = pairing
            .pairing_code
            .registration(&pairing.invitation, lan.into_iter().skip(1))?;
        let qr_text = pairing.qr_text()?;
        discovery.advertise(&state.grants, primary, registration, None)?;
        Ok(challenge(pairing.pairing_code.to_string(), qr_text))
    })
    .await
    .map_err(IntoResponse::into_response)
}

fn challenge(code: String, qr_text: String) -> PrivateJson<PairingChallenge> {
    let expires_in_ms = INVITE_TTL_SECONDS.saturating_mul(1000);
    let expires_at_ms = now_ms()
        .ok()
        .and_then(|now| u64::try_from(now).ok())
        .map(|now| now.saturating_add(expires_in_ms));
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(PairingChallenge {
            code,
            qr_text: Some(qr_text),
            expires_in_ms: Some(expires_in_ms),
            expires_at_ms,
        }),
    )
}

async fn advertise_invite(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(registration): Json<PairingRegistration>,
) -> Result<StatusCode, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let lan = discovery.lan_addresses();
    let request = &registration.advertisement;
    let valid_sealed = |sealed: &str| {
        !sealed.is_empty()
            && sealed.len() <= MAX_SEALED_INVITATION_LEN
            && sealed
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    if request.code.len() != 64
        || !request.code.bytes().all(|byte| byte.is_ascii_hexdigit())
        || request.locator.len() != 16
        || !request
            .locator
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'2'..=b'7'))
        || !valid_sealed(&request.sealed_invitation)
        || registration
            .additional_invitations
            .iter()
            .any(|(address, sealed)| {
                !lan.iter().skip(1).any(|lan| lan == address) || !valid_sealed(sealed)
            })
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let primary = lan.first().copied().unwrap_or(discovery.address);
    blocking(move || discovery.advertise(&state.grants, primary, registration, None)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A device reads the invitation for the listener it reached. The owner asks
/// whether a code still works, on a listener or local socket that no device
/// uses and no invitation names, so for the owner the locator is enough.
async fn sealed_invitation(
    State(state): State<ServerState>,
    local: Option<Extension<SocketAddr>>,
    Path(locator): Path<String>,
    headers: HeaderMap,
) -> Result<([(header::HeaderName, &'static str); 1], String), StatusCode> {
    let owner = authorize(&headers, &state.owner_token).is_ok();
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let state = mutex_lock(&discovery.state);
    let invitations = state
        .active
        .as_ref()
        .filter(|active| active.locator == locator)
        .map(|active| &active.invitations)
        .ok_or(StatusCode::NOT_FOUND)?;
    let sealed = local
        .and_then(|Extension(local)| invitations.get(&local))
        .or_else(|| invitations.values().next().filter(|_| owner))
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], sealed.clone()))
}

async fn revoke_invitation(
    State(state): State<ServerState>,
    Path(locator): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    blocking(move || {
        // A delayed revoke from another tab must leave a replacement invitation intact.
        let mut advertised = mutex_lock(&discovery.state);
        if advertised
            .active
            .as_ref()
            .is_some_and(|active| active.locator == locator)
        {
            state
                .grants
                .connection()?
                .execute("DELETE FROM lan_invitation", [])?;
            discovery.relay.clear_invite();
            advertised.clear();
        }
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum DeviceRequest {
    Signed(crate::client::relay::RelayPairingRequest),
    Direct(DirectRequest),
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DirectRequest {
    device_name: String,
}

async fn pair(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<DeviceRequest>,
) -> Result<PrivateJson<PairingResponse>, StatusCode> {
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    let code = bearer(&headers)?.to_owned();
    let (device_name, fingerprint) = match request {
        DeviceRequest::Signed(request) => {
            let fingerprint = request
                .verify(&code)
                .map_err(|_| StatusCode::UNAUTHORIZED)?;
            (request.device_name, Some(fingerprint))
        }
        DeviceRequest::Direct(request) => (request.device_name, None),
    };
    let name = device_name.trim().to_owned();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let response = blocking(move || {
        let mut advertised = mutex_lock(&discovery.state);
        let result = state.grants.redeem_device(&code, name, fingerprint)?;
        if result.is_some() {
            advertised.clear();
            discovery.relay.clear_invite();
        }
        Ok(result)
    })
    .await?
    .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)))
}

/// The private addresses paired devices can reach this Core on now, primary
/// first, for the owner's LAN invitations. Empty while a Core started on
/// loopback has Remote off.
async fn lan_listeners(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<crate::protocol::lan::LanListeners>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(crate::protocol::lan::LanListeners {
        addresses: discovery.lan_addresses(),
    }))
}

async fn list(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PairedDevice>>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    blocking(move || {
        let conn = state.grants.connection()?;
        let mut query = conn.prepare("SELECT id, name FROM lan_devices ORDER BY name, id")?;
        Ok(query
            .query_map([], |row| {
                Ok(PairedDevice {
                    id: row.get(0)?,
                    name: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    })
    .await
    .map(Json)
}

async fn revoke(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    if blocking(move || {
        Ok(state
            .grants
            .connection()?
            .execute("DELETE FROM lan_devices WHERE id = ?1", [id])?)
    })
    .await?
        == 0
    {
        Err(StatusCode::NOT_FOUND)
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, StatusCode> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn signed_pairing_preserves_devices_from_before_relay_support() -> Result<()> {
        use crate::client::{RemotePeer, relay::RelayPairingRequest};
        use crate::runtime::{SessionStore, ThinkingSelection};
        use crate::server::{
            SessionManager, http::lan_state_for_test, sessions::test_config::test_config,
        };

        let root = tempfile::tempdir()?;
        let path = root.path().join("state.sqlite");
        let existing = {
            let store = SessionGrantStore::open(&path)?;
            let existing = pair_device_for_test(&store)?;
            // Earlier v1 databases only stored direct devices and invitations.
            store.connection()?.execute_batch(
                "DROP TRIGGER relay_paired_devices_on_revoke;
                 DROP TABLE relay_paired_devices;
                 PRAGMA user_version = 1;",
            )?;
            existing
        };
        let sessions = SessionManager::new(
            SessionStore::project(root.path()),
            test_config(root.path(), "gpt-4o-mini", ThinkingSelection::Unspecified),
        );
        let state = lan_state_for_test(sessions, &path)?;
        let challenge = secret();
        state.grants.issue_invitation(&challenge)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let app =
            routes(Router::new().route("/v2/access", get(crate::server::access::access_info)))
                .with_state(state);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let request = RelayPairingRequest::signed("phone".into(), &challenge, &[7; 32])?;
        let paired: PairingResponse = reqwest::Client::builder()
            .no_proxy()
            .build()?
            .post(format!("{url}/v2/lan/pair"))
            .bearer_auth(challenge)
            .json(&request)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        for device in [existing, paired] {
            RemotePeer::new(&url, device.bearer_token)?.access().await?;
        }
        server.abort();
        let _ = server.await;
        Ok(())
    }

    #[test]
    fn invitation_is_single_use_and_device_is_revocable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SessionGrantStore::open(root.path().join("grants.sqlite"))?;
        let challenge = secret();
        store.issue_invitation(&challenge)?;
        assert!(
            store
                .redeem_invitation("wrong", "Test device".into())?
                .is_none()
        );
        let paired = store
            .redeem_invitation(&challenge, "Test device".into())?
            .unwrap();
        assert!(
            store
                .redeem_invitation(&challenge, "Other device".into())?
                .is_none()
        );
        assert_eq!(
            store.lookup_lan_device(&paired.bearer_token)?.as_deref(),
            Some(paired.device.id.as_str())
        );
        store
            .connection()?
            .execute("DELETE FROM lan_devices WHERE id = ?1", [&paired.device.id])?;
        assert!(!store.lan_device_active(&paired.device.id)?);
        assert!(store.lookup_lan_device(&paired.bearer_token)?.is_none());
        let expired = secret();
        store.issue_invitation(&expired)?;
        store
            .connection()?
            .execute("UPDATE lan_invitation SET expires_ms = 0", [])?;
        assert!(
            store
                .redeem_invitation(&expired, "Late device".into())?
                .is_none()
        );
        Ok(())
    }
}
