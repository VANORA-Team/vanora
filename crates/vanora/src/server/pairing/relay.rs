//! Relay pairing rendezvous and host-local approval.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::client::relay::{
    RelayHost, RelayHostIdentity, RelayInvitation, RelayInviteOptions, RelayPairingDecision,
    RelayPairingGrant, RelayPairingRequest, RelayPendingDevice,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, StatusCode, header},
    routing::{get, post},
};
use serde::Deserialize;
use tokio::{sync::oneshot, time::Instant};
use uuid::Uuid;

use super::{
    INVITE_TTL_SECONDS, PrivateJson, ServerState, authorize, bearer, blocking, fixed_digest_equal,
    insert_device, mutex_lock, secret, token_digest,
};

pub(super) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    router.merge(
        Router::new()
            .route("/v2/relay/pairing", post(pair))
            .route("/v2/relay/pairing/invitations", post(invite))
            .route("/v2/relay/pairing/request", get(pending).post(decide))
            .layer(DefaultBodyLimit::max(16 * 1024)),
    )
}

pub(super) struct RelayPairing {
    host: tokio::sync::Mutex<Option<Arc<RelayHost>>>,
    identity: PathBuf,
    active: Mutex<Option<ActiveInvitation>>,
}

impl RelayPairing {
    pub(super) fn new(grants_database: &Path) -> Self {
        Self {
            host: tokio::sync::Mutex::default(),
            identity: grants_database.with_extension("relay-identity.json"),
            active: Mutex::default(),
        }
    }
}

struct ActiveInvitation {
    id: String,
    challenge: [u8; 32],
    deadline: Instant,
    host: Arc<RelayHost>,
    auto_approve: bool,
    started: bool,
    pending: Option<PendingApproval>,
}

struct PendingApproval {
    device: RelayPendingDevice,
    reply: oneshot::Sender<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingQuery {
    invite_id: Option<String>,
}

async fn invite(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(options): Json<RelayInviteOptions>,
) -> Result<PrivateJson<RelayInvitation>, StatusCode> {
    reject_browser(&headers)?;
    authorize(&headers, &state.owner_token)?;
    let settings = options
        .settings
        .validate()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    // The official Relay scopes both lookups and pair upgrades to the account
    // that registered the code. An operator's static token is not an account.
    let auto_approve = options.auto_approve_same_account && settings.uses_vanora_account();
    let discovery = state.lan_pairing.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let relay = &discovery.relay;
    let mut hosting = relay.host.lock().await;
    *mutex_lock(&relay.active) = None;
    if hosting
        .as_ref()
        .is_none_or(|host| !host.uses_settings(&settings))
    {
        let path = relay.identity.clone();
        let identity = blocking(move || relay_host_identity(&path)).await?;
        let grants = Arc::clone(&state.grants);
        let host = RelayHost::start(settings, identity, discovery.address, || {
            Box::pin(crate::runtime::resolve_vanora_relay_token())
        }, Arc::new(move |fingerprint| {
            grants.connection().and_then(|connection| {
                Ok(connection.query_row(
                    "SELECT EXISTS (SELECT 1 FROM relay_paired_devices r JOIN lan_devices d ON d.id=r.device_id WHERE r.fingerprint=?1)",
                    [fingerprint], |row| row.get::<_, bool>(0),
                )?)
            }).unwrap_or(false)
        }))
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
        *hosting = Some(Arc::new(host));
    }
    let host = hosting.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let challenge = secret();
    let invitation = host
        .publish_pairing_code(options.name, options.certificate, challenge.clone())
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    *mutex_lock(&relay.active) = Some(ActiveInvitation {
        id: invitation.id.clone(),
        challenge: token_digest(&challenge),
        deadline: Instant::now() + Duration::from_secs(INVITE_TTL_SECONDS),
        host: Arc::clone(host),
        auto_approve,
        started: false,
        pending: None,
    });
    Ok(private_json(invitation))
}

async fn pending(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Query(query): Query<PendingQuery>,
) -> Result<PrivateJson<Option<RelayPendingDevice>>, StatusCode> {
    reject_browser(&headers)?;
    authorize(&headers, &state.owner_token)?;
    let discovery = state.lan_pairing.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let active = mutex_lock(&discovery.relay.active);
    let device = active
        .as_ref()
        .filter(|invite| {
            invite.deadline > Instant::now()
                && query.invite_id.as_ref().is_none_or(|id| id == &invite.id)
        })
        .and_then(|invite| invite.pending.as_ref())
        .filter(|pending| !pending.reply.is_closed())
        .map(|pending| pending.device.clone());
    Ok(private_json(device))
}

async fn decide(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(decision): Json<RelayPairingDecision>,
) -> Result<StatusCode, StatusCode> {
    reject_browser(&headers)?;
    authorize(&headers, &state.owner_token)?;
    let discovery = state.lan_pairing.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let mut active = mutex_lock(&discovery.relay.active);
    let invite = active
        .as_mut()
        .filter(|invite| {
            invite.deadline > Instant::now()
                && invite
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.device.id == decision.id)
        })
        .ok_or(StatusCode::NOT_FOUND)?;
    invite
        .pending
        .take()
        .expect("matching pending device")
        .reply
        .send(decision.approve)
        .map_err(|_| StatusCode::GONE)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn pair(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<RelayPairingRequest>,
) -> Result<PrivateJson<RelayPairingGrant>, StatusCode> {
    reject_browser(&headers)?;
    let challenge = bearer(&headers)?;
    if challenge.len() != 64 || !challenge.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let name = request.device_name.trim().to_owned();
    if name.is_empty()
        || request.device_name.len() > 128
        || request.device_name.chars().any(char::is_control)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let digest = token_digest(challenge);
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let (deadline, approval, fingerprint) = {
        let mut active = mutex_lock(&discovery.relay.active);
        let invite = active
            .as_mut()
            .filter(|invite| {
                !invite.started
                    && invite.deadline > Instant::now()
                    && fixed_digest_equal(&invite.challenge, &digest)
            })
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let fingerprint = request
            .verify(challenge)
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        invite.started = true;
        let mut approval = None;
        if !invite.auto_approve {
            let (reply, receiver) = oneshot::channel();
            invite.pending = Some(PendingApproval {
                device: RelayPendingDevice {
                    id: Uuid::new_v4().to_string(),
                    name: name.clone(),
                    fingerprint: fingerprint.clone(),
                },
                reply,
            });
            approval = Some(receiver);
        }
        (invite.deadline, approval, fingerprint)
    };
    if let Some(approval) = approval {
        let allowed = tokio::time::timeout_at(deadline, approval)
            .await
            .map_err(|_| StatusCode::GONE)?
            .map_err(|_| StatusCode::GONE)?;
        if !allowed {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    let grant = blocking(move || {
        // Validate again under the same lock used to rotate a code so approval
        // for a replaced invitation cannot create a grant.
        let mut active = mutex_lock(&discovery.relay.active);
        let Some(invite) = active.as_ref().filter(|invite| {
            invite.deadline > Instant::now() && fixed_digest_equal(&invite.challenge, &digest)
        }) else {
            return Ok(None);
        };
        let mut connection = state.grants.connection()?;
        let transaction = connection.transaction()?;
        let device = insert_device(&transaction, name)?;
        transaction.execute(
            "INSERT INTO relay_paired_devices VALUES (?1, ?2)",
            rusqlite::params![device.device.id, fingerprint],
        )?;
        transaction.commit()?;
        let grant = invite.host.pairing_grant(device);
        *active = None;
        Ok(Some(grant))
    })
    .await?
    .ok_or(StatusCode::GONE)?;
    Ok(private_json(grant))
}

fn reject_browser(headers: &HeaderMap) -> Result<(), StatusCode> {
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

fn private_json<T>(value: T) -> PrivateJson<T> {
    ([(header::CACHE_CONTROL, "no-store")], Json(value))
}

fn relay_host_identity(path: &Path) -> anyhow::Result<RelayHostIdentity> {
    match fs::read(path) {
        Ok(saved) => return Ok(serde_json::from_slice(&saved)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Keep routing keys in a private file independently of the grant database.
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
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
