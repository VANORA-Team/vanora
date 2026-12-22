//! Remote admission, account-bound sessions, discovery and host lifecycle.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use tokio::sync::{Notify, Semaphore, watch};

use super::{
    PairingDiscovery, PrivateJson, ServerState, SessionGrantStore, authorize, bearer, mutex_lock,
    token_digest,
};
use crate::client::{
    devices::{
        RemoteProfile, RemoteSwitches, RemoteUpdate, identity_at,
        proof::{Authentication, Challenge, ChallengeRequest, DeviceInfo, Session, nonce},
        resolve,
    },
    relay::{RelayAccountToken, RelayHost, RelayHostIdentity, RelayRemoteDisabled, RelaySettings},
    validate_pairing_name,
};
use crate::protocol::remote::{
    ConnectionStatus, CoreDefaultsStatus, FallbackStatus, P2pStatus, RelayStatus,
    RemoteSettingsStatus, StunStatus,
};
use crate::server::access::authenticate_host;

#[cfg(test)]
mod tests;

const MAX_CHALLENGES: usize = 256;
const MAX_SESSIONS: usize = 1024;
const CHALLENGE_TTL: Duration = Duration::from_secs(60);
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

pub(super) struct Remote {
    directory: PathBuf,
    identity: RelayHostIdentity,
    current: Mutex<Current>,
    peer_slots: Arc<Semaphore>,
    wake: Notify,
}

struct Current {
    enabled: bool,
    p2p: bool,
    restoring: bool,
    revision: u64,
    info: DeviceInfo,
    relay: Option<RelaySettings>,
    account: Account,
    connections: watch::Sender<()>,
    peers: watch::Sender<()>,
}

#[derive(Default)]
struct Account {
    subject: Option<String>,
    key: Option<[u8; 32]>,
    challenges: HashMap<String, (Instant, ChallengeRequest)>,
    sessions: HashMap<[u8; 32], Instant>,
    connections: watch::Sender<()>,
}

impl Account {
    fn issue(
        &mut self,
        request: ChallengeRequest,
        info: &DeviceInfo,
    ) -> Result<Challenge, StatusCode> {
        let key = self.key.as_ref().ok_or(StatusCode::UNAUTHORIZED)?;
        let now = Instant::now();
        self.challenges.retain(|_, (expires, _)| *expires > now);
        if self.challenges.len() >= MAX_CHALLENGES {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let challenge = request
            .issue(info, key)
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        self.challenges
            .insert(challenge.challenge.clone(), (now + CHALLENGE_TTL, request));
        Ok(challenge)
    }

    fn authenticate(
        &mut self,
        answer: Authentication,
        info: &DeviceInfo,
    ) -> Result<Session, StatusCode> {
        let key = self.key.as_ref().ok_or(StatusCode::UNAUTHORIZED)?;
        let now = Instant::now();
        let (_, request) = self
            .challenges
            .remove(&answer.challenge)
            .filter(|(expires, _)| *expires > now)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        answer
            .verify(&request, info, key)
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        self.sessions.retain(|_, expires| *expires > now);
        if self.sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, expires)| *expires)
                .map(|(digest, _)| *digest)
        {
            self.sessions.remove(&oldest);
        }
        let bearer_token = format!(
            "vacc_{}",
            nonce().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        );
        self.sessions
            .insert(token_digest(&bearer_token), now + SESSION_TTL);
        Ok(Session { bearer_token })
    }

    fn permits(&self, token: &str) -> bool {
        self.sessions
            .get(&token_digest(token))
            .is_some_and(|expires| *expires > Instant::now())
    }
}

impl Remote {
    pub(super) fn new(database: &Path, certificate: String) -> Result<Self> {
        let directory = database
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_owned();
        let identity = identity_at(database)?;
        let profile = RemoteProfile::at(&directory)?;
        let enabled = profile.as_ref().is_none_or(|saved| saved.switches.enabled);
        let profile = profile.unwrap_or_default();
        let relay = profile.relay_settings().ok();
        let name = profile
            .name
            .filter(|name| validate_pairing_name(name).is_ok())
            .or_else(|| {
                gethostname::gethostname()
                    .into_string()
                    .ok()
                    .filter(|name| validate_pairing_name(name).is_ok())
            })
            .unwrap_or_else(|| "vanora-host".into());
        let info = DeviceInfo::signed(
            &identity.seed(),
            name,
            certificate,
            relay.as_ref().map(|settings| settings.url().to_owned()),
        )?;
        Ok(Self {
            directory,
            identity,
            peer_slots: Arc::new(Semaphore::new(8)),
            current: Mutex::new(Current {
                enabled,
                p2p: profile.switches.p2p,
                restoring: relay
                    .as_ref()
                    .is_some_and(RelaySettings::uses_vanora_account),
                revision: 0,
                info,
                relay,
                account: Account::default(),
                connections: watch::channel(()).0,
                peers: watch::channel(()).0,
            }),
            wake: Notify::new(),
        })
    }

    pub(super) fn enabled(&self) -> bool {
        mutex_lock(&self.current).enabled
    }

    pub(super) fn matches(&self, settings: &RelaySettings, certificate: &str) -> bool {
        let current = mutex_lock(&self.current);
        current.enabled
            && current.relay.as_ref() == Some(settings)
            && current.info.certificate == certificate
    }
}

pub(crate) struct Supervisor(tokio::task::JoinSet<()>);

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.0.abort_all();
    }
}

impl PairingDiscovery {
    pub(crate) fn start(self: &Arc<Self>, grants: &Arc<SessionGrantStore>) -> Supervisor {
        let mut supervisor = self.supervise_relay(grants, resolve);
        let discovery = Arc::clone(self);
        supervisor.0.spawn(async move {
            let mut next_login = Instant::now();
            loop {
                if discovery.remote.enabled() {
                    if Instant::now() >= next_login {
                        next_login = Instant::now() + Duration::from_secs(300);
                        tokio::spawn(async {
                            let _ = crate::runtime::ensure_account_device_key().await;
                        });
                    }
                    let (subject, key) = tokio::task::spawn_blocking(crate::runtime::device_login)
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or_default();
                    discovery.refresh_account(subject, key);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        supervisor
    }

    fn supervise_relay(
        self: &Arc<Self>,
        grants: &Arc<SessionGrantStore>,
        login: RelayAccountToken,
    ) -> Supervisor {
        self.advertise_device();
        let discovery = Arc::clone(self);
        let grants = Arc::clone(grants);
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let mut next_retry = Instant::now();
            loop {
                let remote = &discovery.remote;
                let (relay, revision) = {
                    let current = mutex_lock(&remote.current);
                    (current.relay.is_some(), current.revision)
                };
                let host = mutex_lock(&discovery.relay.host).clone();
                if let Some(host) = host {
                    tokio::select! {
                        result = host.disabled_signal() => {
                            if result.is_ok() {
                                discovery.disable_from_relay(&grants, revision);
                            }
                        }
                        _ = remote.wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                    continue;
                }
                if relay && Instant::now() >= next_retry {
                    let result = tokio::select! {
                        result = tokio::time::timeout(Duration::from_secs(6), discovery.connect_host(&grants, login)) => result,
                        _ = remote.wake.notified() => {
                            next_retry = Instant::now();
                            continue;
                        }
                    };
                    discovery.finish_restore(revision);
                    if matches!(result, Ok(Ok(_))) {
                        continue;
                    }
                    next_retry = Instant::now() + Duration::from_secs(10);
                }
                tokio::select! {
                    _ = remote.wake.notified() => { next_retry = Instant::now(); }
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
        Supervisor(tasks)
    }

    fn finish_restore(&self, revision: u64) {
        let mut current = mutex_lock(&self.remote.current);
        if current.revision == revision && current.restoring {
            current.restoring = false;
            drop(current);
            self.advertise_device();
        }
    }

    fn advertise_device(&self) {
        // Only a Core listening on the LAN is announced there.
        let lan = self.lan_addresses();
        let Some(port) = lan.first().map(std::net::SocketAddr::port) else {
            return;
        };
        let ips = lan.iter().map(std::net::SocketAddr::ip).collect::<Vec<_>>();
        let mut state = mutex_lock(&self.state);
        let current = mutex_lock(&self.remote.current);
        if !current.enabled || current.restoring || state.device.is_some() {
            return;
        }
        let id = current.info.host_id.as_str();
        let instance = format!("vanora-{}", &id[..32]);
        let Ok(service) = ServiceInfo::new(
            "_vanora._tcp.local.",
            &instance,
            &format!("{instance}.local."),
            ips.as_slice(),
            port,
            &[("v", "1"), ("id", id)][..],
        ) else {
            return;
        };
        if state.daemon.is_none() {
            state.daemon = ServiceDaemon::new().ok();
        }
        let fullname = service.get_fullname().to_owned();
        if state
            .daemon
            .as_ref()
            .is_some_and(|daemon| daemon.register(service).is_ok())
        {
            state.device = Some(fullname);
        }
    }

    fn refresh_account(&self, subject: Option<String>, key: Option<[u8; 32]>) {
        let mut current = mutex_lock(&self.remote.current);
        if !current.enabled || (current.account.subject == subject && current.account.key == key) {
            return;
        }
        let leaving = current.account.subject.is_some() && current.account.subject != subject;
        current.account = Account {
            subject,
            key,
            ..Account::default()
        };
        if current
            .relay
            .as_ref()
            .is_some_and(RelaySettings::uses_vanora_account)
        {
            if leaving {
                current.revision += 1;
                self.stop_relay(true, None);
            }
            self.remote.wake.notify_one();
        }
    }

    fn stop_relay(&self, notify_account: bool, drain: Option<Arc<Notify>>) {
        self.relay.clear_invite();
        if let Some(host) = mutex_lock(&self.relay.host).take() {
            if drain.is_none() {
                host.stop();
            }
            let acknowledge =
                notify_account.then(|| host.acknowledge_disabled(&self.remote.identity));
            let (retiring, retired) = watch::channel(());
            *mutex_lock(&self.relay.retiring) = Some(retired);
            tokio::spawn(async move {
                if let Some(finished) = drain {
                    let _ = tokio::time::timeout(Duration::from_secs(3), finished.notified()).await;
                    host.stop();
                }
                if let Some(acknowledge) = acknowledge {
                    let _ = tokio::time::timeout(Duration::from_secs(3), acknowledge).await;
                }
                drop(retiring);
            });
        }
    }

    pub(super) async fn ensure_host(
        &self,
        grants: &Arc<SessionGrantStore>,
    ) -> Result<Arc<RelayHost>> {
        self.connect_host(grants, resolve).await
    }

    async fn connect_host(
        &self,
        grants: &Arc<SessionGrantStore>,
        login: RelayAccountToken,
    ) -> Result<Arc<RelayHost>> {
        let _connecting = self.relay.connecting.lock().await;
        let retiring = mutex_lock(&self.relay.retiring).clone();
        if let Some(mut retired) = retiring {
            let _ = retired.changed().await;
        }
        let (settings, info, revision) = {
            let current = mutex_lock(&self.remote.current);
            let settings = current.relay.clone().context("Relay is off")?;
            if let Some(host) = mutex_lock(&self.relay.host).as_ref() {
                return Ok(Arc::clone(host));
            }
            (settings, current.info.clone(), current.revision)
        };
        let account_route = settings.uses_vanora_account();
        let store = Arc::clone(grants);
        let result = RelayHost::start(settings.clone(), self.remote.identity.clone(), self.address, login,
            Arc::new(move |fingerprint| {
                account_route || store.connection().and_then(|connection| {
                    Ok(connection.query_row(
                        "SELECT EXISTS (SELECT 1 FROM relay_paired_devices r JOIN lan_devices d ON d.id=r.device_id WHERE r.fingerprint=?1)",
                        [fingerprint], |row| row.get::<_, bool>(0),
                    )?)
                }).unwrap_or(false)
            }), info.name.clone(), info.certificate, Arc::clone(&self.relay.reports)).await;
        let current = mutex_lock(&self.remote.current);
        ensure!(
            current.enabled && current.revision == revision,
            "Relay settings changed while connecting"
        );
        match result {
            Err(error) if error.is::<RelayRemoteDisabled>() => {
                drop(current);
                if self.disable_from_relay(grants, revision) {
                    let identity = self.remote.identity.clone();
                    let (retiring, retired) = watch::channel(());
                    *mutex_lock(&self.relay.retiring) = Some(retired);
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(3),
                            settings.acknowledge_disabled(&identity, login),
                        )
                        .await;
                        drop(retiring);
                    });
                }
                Err(error)
            }
            Err(error) => Err(error),
            Ok(host) => {
                let host = Arc::new(host);
                *mutex_lock(&self.relay.host) = Some(Arc::clone(&host));
                drop(current);
                self.finish_restore(revision);
                Ok(host)
            }
        }
    }

    fn disable_from_relay(&self, grants: &SessionGrantStore, revision: u64) -> bool {
        match self.apply(grants, None, Some(revision), None) {
            Ok(applied) => applied,
            Err(error) => {
                eprintln!("Failed to persist Remote shutdown: {error:#}");
                false
            }
        }
    }

    fn configure(&self, grants: &SessionGrantStore, update: Option<RemoteUpdate>) -> Result<()> {
        self.apply(grants, update, None, None).map(|_| ())
    }

    fn apply(
        &self,
        grants: &SessionGrantStore,
        update: Option<RemoteUpdate>,
        revision: Option<u64>,
        drain: Option<Arc<Notify>>,
    ) -> Result<bool> {
        let mut state = mutex_lock(&self.state);
        let mut current = mutex_lock(&self.remote.current);
        if revision.is_some_and(|expected| current.revision != expected) {
            return Ok(false);
        }
        let switches = update
            .as_ref()
            .map_or_else(RemoteSwitches::default, |update| update.switches);
        // A Core started on loopback listens on the LAN only while Remote is
        // on. Relay needs no LAN listener, so it still works when the Core
        // cannot listen; without Relay, Remote cannot work and nothing changes.
        if switches.enabled
            && let Err(error) = self.open_lan()
        {
            if !switches.relay {
                return Err(error.context("listen on the LAN for paired devices"));
            }
            eprintln!(
                "vanora: Remote is on through Relay; the Core cannot listen on the LAN: {error:#}"
            );
        }
        let name = update
            .as_ref()
            .map_or_else(|| current.info.name.clone(), |update| update.name.clone());
        let settings = update.and_then(|update| update.settings);
        let info = DeviceInfo::signed(
            &self.remote.identity.seed(),
            name,
            current.info.certificate.clone(),
            settings.as_ref().map(|settings| settings.url().to_owned()),
        )?;
        let persisted = RemoteProfile {
            switches,
            name: Some(info.name.clone()),
            relay_url: info.relay_url.clone(),
            static_token: settings
                .as_ref()
                .is_some_and(|relay| !relay.uses_vanora_account()),
        }
        .save_at(&self.remote.directory);
        if switches.enabled
            && let Err(error) = persisted
        {
            return Err(error);
        }
        if settings != current.relay
            || info.name != current.info.name
            || switches.p2p != current.p2p
            || !switches.enabled
        {
            current.revision += 1;
            current.peers.send_replace(());
            current.restoring = settings
                .as_ref()
                .is_some_and(RelaySettings::uses_vanora_account);
            self.stop_relay(
                persisted.is_ok()
                    && current
                        .relay
                        .as_ref()
                        .is_some_and(RelaySettings::uses_vanora_account),
                drain,
            );
        }
        current.enabled = switches.enabled;
        current.p2p = switches.p2p;
        current.info = info;
        current.relay = settings;
        if !switches.enabled {
            current.connections.send_replace(());
            current.account = Account::default();
            state.clear();
            self.close_lan();
            if let Some(fullname) = state.device.take()
                && let Some(daemon) = state.daemon.as_ref()
            {
                let _ = daemon.unregister(&fullname);
            }
            grants
                .connection()?
                .execute("DELETE FROM lan_invitation", [])?;
        }
        drop(current);
        drop(state);
        self.advertise_device();
        self.remote.wake.notify_one();
        persisted.map(|_| true)
    }
}

#[derive(Clone)]
pub(crate) struct SocketAccess(watch::Receiver<()>);

pub(crate) async fn revoked(access: Option<Extension<SocketAccess>>) {
    if let Some(Extension(SocketAccess(mut receiver))) = access {
        let _ = receiver.changed().await;
    } else {
        std::future::pending::<()>().await;
    }
}

pub(crate) fn routes(router: Router<ServerState>, state: &ServerState) -> Router<ServerState> {
    router
        .merge(
            Router::new()
                .route(crate::protocol::remote::REMOTE_DEVICE_PATH, get(device))
                .route(
                    crate::protocol::remote::REMOTE_CHALLENGE_PATH,
                    post(challenge),
                )
                .route(
                    crate::protocol::remote::REMOTE_AUTHENTICATE_PATH,
                    post(authenticate),
                )
                .route(crate::protocol::remote::REMOTE_PEER_PATH, post(peer_offer))
                .route(
                    crate::protocol::remote::REMOTE_SETTINGS_PATH,
                    get(get_settings).put(settings),
                )
                .route(crate::protocol::remote::REMOTE_DISABLE_PATH, post(disable))
                .route(
                    crate::protocol::remote::REMOTE_PAIRED_HOSTS_PATH,
                    get(paired_hosts),
                )
                .route(
                    crate::protocol::remote::REMOTE_PAIRED_HOST_BY_ID_PATH,
                    axum::routing::delete(forget_paired_host),
                )
                .layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .layer(middleware::from_fn_with_state(state.clone(), admission))
}

/// Session-scoped control routes that only a verified local owner may call.
fn local_only_session_route(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/v2/sessions/") else {
        return false;
    };
    let Some((session_id, action)) = rest.split_once('/') else {
        return false;
    };
    !session_id.is_empty() && matches!(action, "local-plugin" | "browser" | "commands/execute")
}

/// Local host-management routes that remote/account clients must not reach.
fn local_only_management_route(method: &axum::http::Method, path: &str) -> bool {
    if path == "/v2/mcp/test" {
        return true;
    }
    let mut segments = path.trim_matches('/').split('/');
    let first = segments.next().unwrap_or_default();
    let second = segments.next().unwrap_or_default();
    let third = segments.next().unwrap_or_default();
    let fourth = segments.next().unwrap_or_default();
    let mutation = !matches!(method, &axum::http::Method::GET | &axum::http::Method::HEAD);
    match (first, second) {
        ("v2", "settings") => true,
        ("v2", "mcp") => true,
        ("v2", "models") if third == "custom" => true,
        ("v2", "permissions") => true,
        ("v2", "workspaces") if third == "trust" => true,
        ("v2", "diagnostics") => true,
        ("v2", "plugins") => {
            third == "install"
                || third == "update"
                || (mutation && matches!(fourth, "remove" | "trust" | "enable" | "disable"))
        }
        _ => false,
    }
}

async fn admission(
    State(state): State<ServerState>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let discovery = state.lan_pairing.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    let tunnel =
        peer.and_then(|peer| crate::client::relay::tunnel_finished(discovery.address, peer));
    if tunnel.is_some()
        && (request.uri().path() == "/v2/lan/pair"
            || request
                .uri()
                .path()
                .starts_with("/v2/lan/advertised-invitations"))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let trusted_local_channel =
        crate::server::ipc::trusted_local_channel(request.extensions()).is_some();
    let local_owner = trusted_local_channel
        || (tunnel.is_none()
            && peer.is_some_and(|peer| peer.ip().is_loopback() || discovery.is_own_ip(peer.ip()))
            && authorize(request.headers(), &state.owner_token).is_ok());
    if let Some(tunnel) = tunnel {
        request.extensions_mut().insert(ReplyTunnel(tunnel));
    }
    if request.uri().path().starts_with("/v2/remote/")
        && request.headers().contains_key(header::ORIGIN)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if !local_owner {
        let path = request.uri().path();
        if local_only_session_route(path) || local_only_management_route(request.method(), path) {
            return Err(StatusCode::NOT_FOUND);
        }
        let current = mutex_lock(&discovery.remote.current);
        if !current.enabled
            || current.restoring
            || matches!(path, "/v2/remote/settings")
            || path == "/v2/im"
            || path.starts_with("/v2/im/")
        {
            return Err(StatusCode::NOT_FOUND);
        }
        let access = if let Ok(token) = bearer(request.headers())
            && token.starts_with("vacc_")
        {
            if !current.account.permits(token) {
                return Err(StatusCode::UNAUTHORIZED);
            }
            if request.uri().path() == "/v2/remote/peer" {
                request
                    .extensions_mut()
                    .insert(AccountPeer(current.account.connections.subscribe()));
            }
            let mut value = HeaderValue::from_str(&format!("Bearer {}", state.owner_token))
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            value.set_sensitive(true);
            request.headers_mut().insert(header::AUTHORIZATION, value);
            current.account.connections.subscribe()
        } else {
            current.connections.subscribe()
        };
        request.extensions_mut().insert(SocketAccess(access));
    }
    Ok(next.run(request).await)
}

fn private<T>(data: T) -> PrivateJson<T> {
    ([(header::CACHE_CONTROL, "no-store")], Json(data))
}

async fn device(State(state): State<ServerState>) -> Result<PrivateJson<DeviceInfo>, StatusCode> {
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    Ok(private(mutex_lock(&discovery.remote.current).info.clone()))
}

async fn challenge(
    State(state): State<ServerState>,
    Json(request): Json<ChallengeRequest>,
) -> Result<PrivateJson<Challenge>, StatusCode> {
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let mut current = mutex_lock(&discovery.remote.current);
    let Current { info, account, .. } = &mut *current;
    account.issue(request, info).map(private)
}

async fn authenticate(
    State(state): State<ServerState>,
    Json(answer): Json<Authentication>,
) -> Result<PrivateJson<Session>, StatusCode> {
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let mut current = mutex_lock(&discovery.remote.current);
    let Current { info, account, .. } = &mut *current;
    account.authenticate(answer, info).map(private)
}

// Only an authenticated same-account controller gets this extension. The
// ordinary owner and paired grants are intentionally insufficient for P2P.
#[derive(Clone)]
struct AccountPeer(watch::Receiver<()>);

async fn peer_offer(
    State(state): State<ServerState>,
    account: Option<Extension<AccountPeer>>,
    Json(offer): Json<crate::remote::p2p::Description>,
) -> Result<PrivateJson<crate::remote::p2p::Description>, StatusCode> {
    let Extension(AccountPeer(mut account)) = account.ok_or(StatusCode::FORBIDDEN)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let mut peers = {
        let current = mutex_lock(&discovery.remote.current);
        if !current.enabled
            || !current.p2p
            || current.restoring
            || !current
                .relay
                .as_ref()
                .is_some_and(RelaySettings::uses_vanora_account)
        {
            return Err(StatusCode::FORBIDDEN);
        }
        current.peers.subscribe()
    };
    offer.validate().map_err(|_| StatusCode::BAD_REQUEST)?;
    let slot = discovery
        .remote
        .peer_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let prepared = tokio::select! {
        biased;
        _ = account.changed() => return Err(StatusCode::UNAUTHORIZED),
        _ = peers.changed() => return Err(StatusCode::FORBIDDEN),
        result = crate::remote::p2p::Prepared::discover() => result.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    };
    let answer = prepared.description();
    let target = discovery.address;
    tokio::spawn(async move {
        let _slot = slot;
        // Dropping the forwarding future also aborts its per-stream tasks.
        tokio::select! {
            biased;
            _ = account.changed() => {}
            _ = peers.changed() => {}
            _ = tokio::time::sleep(SESSION_TTL) => {}
            _ = async {
                if let Ok(connection) = prepared.accept(offer).await {
                    let _ = crate::remote::p2p::serve(
                        connection,
                        target,
                        crate::remote::relay::Tunnel::register,
                    )
                    .await;
                }
            } => {}
        }
    });
    Ok(private(answer))
}

async fn get_settings(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<PrivateJson<serde_json::Value>, StatusCode> {
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    authorize(&headers, &state.owner_token)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let current = mutex_lock(&discovery.remote.current);
    let relay_enabled = current.relay.is_some();
    let relay = current
        .relay
        .as_ref()
        .map(|settings| {
            let static_token = !settings.uses_vanora_account();
            RelayStatus {
                configured: true,
                url: Some(settings.url().to_owned()),
                uses_vanora_account: !static_token,
                token_configured: static_token,
                token: static_token.then_some("<redacted>".to_owned()),
                redacted: true,
            }
        })
        .unwrap_or_default();
    let state_label = if !current.enabled {
        "disabled"
    } else if current.restoring {
        "restoring"
    } else {
        "enabled"
    };
    let p2p_connections = discovery.remote.peer_slots.available_permits();
    let p2p_connections = 8usize.saturating_sub(p2p_connections);
    let p2p_reason = if !current.p2p {
        Some("disabled".to_owned())
    } else if !relay_enabled {
        Some("relay-disabled".to_owned())
    } else if current.restoring {
        Some("relay-restoring".to_owned())
    } else {
        None
    };
    let status = RemoteSettingsStatus {
        switches: crate::protocol::remote::RemoteSwitches {
            enabled: current.enabled,
            relay: relay_enabled,
            p2p: current.p2p,
        },
        name: current.info.name.clone(),
        relay_url: current.info.relay_url.clone(),
        relay_configured: relay_enabled,
        relay,
        revision: current.revision,
        restoring: current.restoring,
        state: state_label.to_owned(),
        stun: StunStatus::default(),
        p2p: P2pStatus {
            enabled: current.p2p,
            active: p2p_connections > 0,
            available: current.p2p
                && relay_enabled
                && !current.restoring
                && current
                    .relay
                    .as_ref()
                    .is_some_and(RelaySettings::uses_vanora_account)
                && current.account.key.is_some(),
            connections: p2p_connections,
            reason: p2p_reason,
        },
        fallback: FallbackStatus {
            available: relay_enabled,
            active: relay_enabled && current.p2p && p2p_connections == 0,
            transport: relay_enabled.then(|| "relay-tunnel".to_owned()),
        },
        connections: ConnectionStatus {
            current: current.connections.receiver_count()
                + current.account.connections.receiver_count(),
        },
        core_defaults: CoreDefaultsStatus::default(),
    };
    let mut value = serde_json::to_value(status).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "protocolVersion".to_owned(),
            serde_json::json!(crate::protocol::PROTOCOL_VERSION),
        );
    }
    Ok(private(value))
}

async fn settings(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(value): Json<serde_json::Value>,
) -> Result<StatusCode, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let p2p_provided = value.pointer("/switches/p2p").is_some();
    let mut update: RemoteUpdate =
        serde_json::from_value(value).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !p2p_provided {
        let current_p2p = mutex_lock(&discovery.remote.current).p2p;
        update.switches.p2p = current_p2p && update.switches.enabled && update.switches.relay;
    }
    validate_pairing_name(&update.name).map_err(|_| StatusCode::BAD_REQUEST)?;
    if (!update.switches.enabled && update.switches.relay)
        || update.switches.relay != update.settings.is_some()
        || (update.switches.p2p && (!update.switches.enabled || !update.switches.relay))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    update.settings = update
        .settings
        .map(RelaySettings::validate)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    super::blocking(move || discovery.configure(&state.grants, Some(update))).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Clone)]
struct ReplyTunnel(Arc<Notify>);

async fn disable(
    State(state): State<ServerState>,
    tunnel: Option<Extension<ReplyTunnel>>,
    headers: HeaderMap,
) -> Result<(StatusCode, [(header::HeaderName, &'static str); 1]), StatusCode> {
    authenticate_host(&headers, &state)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let drain = tunnel.map(|Extension(ReplyTunnel(finished))| finished);
    super::blocking(move || discovery.apply(&state.grants, None, None, drain)).await?;
    Ok((StatusCode::NO_CONTENT, [(header::CONNECTION, "close")]))
}

async fn paired_hosts(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let hosts = tokio::task::spawn_blocking(|| {
        crate::remote::devices::saved_devices().map(|devices| {
            devices
                .into_iter()
                .map(|device| {
                    serde_json::json!({
                        "hostId": device.host_id,
                        "name": device.name,
                        "hasRelay": device.relay_url.is_some(),
                        "addressHint": device.address_hint(),
                    })
                })
                .collect::<Vec<_>>()
        })
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({
        "protocolVersion": crate::protocol::PROTOCOL_VERSION,
        "hosts": hosts,
    })))
}

async fn forget_paired_host(
    State(state): State<ServerState>,
    axum::extract::Path(host_id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    if host_id.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    tokio::task::spawn_blocking(move || {
        let devices = crate::remote::devices::saved_devices()?;
        let device = devices
            .into_iter()
            .find(|device| device.host_id == host_id)
            .ok_or_else(|| anyhow::anyhow!("paired host not found"))?;
        device.forget()
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::NOT_FOUND)?;
    Ok(StatusCode::NO_CONTENT)
}
