//! Core device pairing over direct TLS and Relay tunnels.

use std::{
    fs,
    net::SocketAddr,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Result, anyhow};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    routing::{delete, get, post},
};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;
use vanora_client::relay::{RelayChallenge, RelayHost, RelayHostIdentity, RelaySettings};
use vanora_protocol::lan::{
    INVITE_TTL_SECONDS, MAX_SEALED_INVITATION_LEN, PAIRING_SERVICE, PairedDevice,
    PairingAdvertisement, PairingChallenge, PairingRequest, PairingResponse,
};

use crate::{
    ServerState,
    access::{authorize, bearer},
    grants::{SessionGrantStore, now_ms, token_digest},
    sync::mutex_lock,
};

pub(crate) const DEVICE_TOKEN_PREFIX: &str = "vlan_";
/// Minimum interval between expired pairing invitation DELETE writes triggered
/// by unauthenticated `/v2/lan/pair` requests.
const EXPIRED_INVITATION_CLEANUP_DEBOUNCE_MS: i64 = 5_000;
pub(crate) const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS lan_invitation (
    slot INTEGER PRIMARY KEY CHECK (slot = 1),
    code_hash BLOB NOT NULL,
    expires_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS lan_devices (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    token_hash BLOB NOT NULL UNIQUE
);";

pub(crate) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    router
        .route("/v2/lan/invitations", post(invite))
        .route("/v2/lan/relay-invitations", post(relay_invite))
        .route("/v2/lan/advertised-invitations", post(advertise_invite))
        .route(
            "/v2/lan/advertised-invitations/{locator}",
            get(sealed_invitation),
        )
        .route("/v2/lan/pair", post(pair))
        .route("/v2/lan/devices", get(list))
        .route("/v2/lan/devices/{id}", delete(revoke))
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

    fn redeem_invitation(
        &self,
        code: &str,
        device_name: String,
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
        let device = PairedDevice {
            id: Uuid::new_v4().to_string(),
            name: device_name,
        };
        let bearer_token = format!("{DEVICE_TOKEN_PREFIX}{}", secret());
        transaction.execute(
            "INSERT INTO lan_devices (id, name, token_hash) VALUES (?1, ?2, ?3)",
            params![device.id, device.name, token_digest(&bearer_token)],
        )?;
        transaction.commit()?;
        Ok(Some(PairingResponse {
            device,
            bearer_token,
        }))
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

pub(crate) struct PairingDiscovery {
    address: SocketAddr,
    state: Mutex<DiscoveryState>,
    relay: tokio::sync::Mutex<Option<RelayHost>>,
    relay_identity: PathBuf,
}

#[derive(Default)]
struct DiscoveryState {
    daemon: Option<ServiceDaemon>,
    active: Option<Advertisement>,
}

struct Advertisement {
    locator: String,
    sealed_invitation: String,
    fullname: Option<String>,
    expires: tokio::task::AbortHandle,
}

impl DiscoveryState {
    fn clear(&mut self) {
        if let Some(active) = self.active.take() {
            active.expires.abort();
            if let (Some(daemon), Some(fullname)) = (&self.daemon, active.fullname) {
                let _ = daemon.unregister(&fullname);
            }
        }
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
    pub(crate) fn new(address: SocketAddr, grants_database: &FsPath) -> Self {
        Self {
            address,
            state: Mutex::default(),
            relay: tokio::sync::Mutex::default(),
            relay_identity: grants_database.with_extension("relay-identity.json"),
        }
    }

    fn advertise(
        self: &Arc<Self>,
        grants: &SessionGrantStore,
        request: PairingAdvertisement,
    ) -> Result<()> {
        let mut state = mutex_lock(&self.state);
        grants.issue_invitation(&request.code)?;
        state.clear();

        // If multicast is unavailable, the same invitation still works
        // through a QR link that carries the address.
        let fullname = self.publish_address(&mut state, &request.locator);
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
            sealed_invitation: request.sealed_invitation,
            fullname,
            expires,
        });
        Ok(())
    }

    fn publish_address(&self, state: &mut DiscoveryState, locator: &str) -> Option<String> {
        let host = format!("vanora-{locator}.local.");
        let mut service = ServiceInfo::new(
            PAIRING_SERVICE,
            locator,
            &host,
            self.address.ip(),
            self.address.port(),
            None,
        )
        .ok()?;
        // Each DNS instance uses a fresh random locator.
        service.set_requires_probe(false);
        let fullname = service.get_fullname().to_owned();
        if state.daemon.is_none() {
            state.daemon = ServiceDaemon::new().ok();
        }
        state.daemon.as_ref()?.register(service).ok()?;
        Some(fullname)
    }
}

type PrivateJson<T> = ([(header::HeaderName, &'static str); 1], Json<T>);

async fn invite(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<PrivateJson<PairingChallenge>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let code = issue_invite(&state).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(PairingChallenge { code }),
    ))
}

async fn relay_invite(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(settings): Json<RelaySettings>,
) -> Result<PrivateJson<RelayChallenge>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    let settings = settings.validate().map_err(|_| StatusCode::BAD_REQUEST)?;
    let pairing = state.lan_pairing.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let mut hosting = pairing.relay.lock().await;
    if hosting
        .as_ref()
        .is_none_or(|host| !host.uses_settings(&settings))
    {
        let path = pairing.relay_identity.clone();
        let identity = blocking(move || relay_host_identity(&path)).await?;
        let host = RelayHost::start(settings, identity, pairing.address, || {
            Box::pin(vanora_core::resolve_vanora_relay_token())
        })
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
        *hosting = Some(host);
    }
    let host = hosting.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    host.wait_ready()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let challenge = host.challenge(issue_invite(&state).await?);
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(challenge)))
}

fn relay_host_identity(path: &FsPath) -> Result<RelayHostIdentity> {
    match fs::read(path) {
        Ok(saved) => return Ok(serde_json::from_slice(&saved)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // The private routing keys should have the same restrictive file mode as
    // the managed Core's TLS key. The grant database may use a broader mode.
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| FsPath::new("."));
    let identity = RelayHostIdentity::generate()?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(file.as_file_mut(), &identity)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(identity),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(serde_json::from_slice(&fs::read(path)?)?)
        }
        Err(error) => Err(error.into()),
    }
}

async fn issue_invite(state: &ServerState) -> Result<String, StatusCode> {
    let discovery = state.lan_pairing.clone().ok_or(StatusCode::NOT_FOUND)?;
    let grants = Arc::clone(&state.grants);
    blocking(move || {
        let mut discovery = mutex_lock(&discovery.state);
        let code = secret();
        grants.issue_invitation(&code)?;
        discovery.clear();
        Ok(code)
    })
    .await
}

async fn advertise_invite(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<PairingAdvertisement>,
) -> Result<StatusCode, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    if request.code.len() != 64
        || !request.code.bytes().all(|byte| byte.is_ascii_hexdigit())
        || request.locator.len() != 16
        || !request
            .locator
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'2'..=b'7'))
        || request.sealed_invitation.is_empty()
        || request.sealed_invitation.len() > MAX_SEALED_INVITATION_LEN
        || !request
            .sealed_invitation
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    blocking(move || discovery.advertise(&state.grants, request)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn sealed_invitation(
    State(state): State<ServerState>,
    Path(locator): Path<String>,
) -> Result<([(header::HeaderName, &'static str); 1], String), StatusCode> {
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let state = mutex_lock(&discovery.state);
    let active = state
        .active
        .as_ref()
        .filter(|active| active.locator == locator)
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        active.sealed_invitation.clone(),
    ))
}

async fn pair(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<PairingRequest>,
) -> Result<PrivateJson<PairingResponse>, StatusCode> {
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    let code = bearer(&headers)?.to_owned();
    let name = request.device_name.trim().to_owned();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let response = blocking(move || {
        let mut discovery = mutex_lock(&discovery.state);
        let result = state.grants.redeem_invitation(&code, name)?;
        if result.is_some() {
            discovery.clear();
        }
        Ok(result)
    })
    .await?
    .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)))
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

    #[test]
    fn expired_invitation_cleanup_is_debounced_on_unauthenticated_probes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SessionGrantStore::open(root.path().join("grants.sqlite"))?;
        let count_invitations = || -> Result<i64> {
            Ok(store
                .connection()?
                .query_row("SELECT COUNT(*) FROM lan_invitation", [], |row| row.get(0))?)
        };

        // First expired attempt triggers cleanup and deletes the expired row.
        let expired_one = secret();
        store.issue_invitation(&expired_one)?;
        store
            .connection()?
            .execute("UPDATE lan_invitation SET expires_ms = 0", [])?;
        assert!(
            store
                .redeem_invitation(&expired_one, "Probe 1".into())?
                .is_none()
        );
        assert_eq!(count_invitations()?, 0);

        // Within the debounce window, another expired row is NOT deleted on
        // unauthenticated probes, avoiding repeated SQLite write transactions.
        let expired_two = secret();
        store.issue_invitation(&expired_two)?;
        store
            .connection()?
            .execute("UPDATE lan_invitation SET expires_ms = 0", [])?;
        assert!(
            store
                .redeem_invitation(&expired_two, "Probe 2".into())?
                .is_none()
        );
        assert_eq!(count_invitations()?, 1);

        // Once the debounce interval elapses, cleanup runs again.
        store
            .last_pairing_cleanup_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
        assert!(
            store
                .redeem_invitation(&expired_two, "Probe 3".into())?
                .is_none()
        );
        assert_eq!(count_invitations()?, 0);
        Ok(())
    }
}
