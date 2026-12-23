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
    extract::{ConnectInfo, DefaultBodyLimit, Request, State, rejection::JsonRejection},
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
        RemoteProfile, RemoteSwitches, identity_at,
        proof::{Authentication, Challenge, ChallengeRequest, DeviceInfo, Session, nonce},
        resolve,
    },
    relay::{RelayAccountToken, RelayHost, RelayHostIdentity, RelayRemoteDisabled, RelaySettings},
    validate_pairing_name,
};
use crate::protocol::remote::{
    ConnectionStatus, CoreDefaultsStatus, DEFAULT_STUN_SERVER, FallbackStatus, P2pStatus,
    REDACTED_TOKEN, RelayStatus, RemoteSettingsStatus, RemoteSettingsUpdate, StunStatus,
};
use crate::remote::{
    p2p,
    relay::{Tunnel, TunnelKind, relay_carries_client},
    stun,
};
use crate::server::access::authenticate_host;

#[cfg(test)]
mod tests;

const MAX_CHALLENGES: usize = 256;
const MAX_SESSIONS: usize = 1024;
/// Direct paths one Core negotiates or serves at once.
const MAX_PEERS: usize = 8;
const CHALLENGE_TTL: Duration = Duration::from_secs(60);
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

pub(super) struct Remote {
    directory: PathBuf,
    identity: RelayHostIdentity,
    current: Mutex<Current>,
    admitted: Arc<Admitted>,
    peer_activity: Arc<p2p::Activity>,
    /// Only limits direct paths; [`Self::peer_activity`] says what they do.
    peer_slots: Arc<Semaphore>,
    wake: Notify,
}

struct Current {
    enabled: bool,
    /// The Relay switch. Relay can be on without a usable `relay`: a custom
    /// Relay's token is not saved, so a restarted Core waits to get it again.
    relay_on: bool,
    p2p: bool,
    restoring: bool,
    revision: u64,
    info: DeviceInfo,
    relay: Option<RelaySettings>,
    /// The Relay used last, which switching Relay on again returns to.
    last_relay: Option<RelaySettings>,
    /// The user's STUN servers; `None` for the Core default.
    stun: Option<Vec<String>>,
    account: Account,
    connections: watch::Sender<()>,
    peers: watch::Sender<()>,
}

/// A complete Remote configuration, checked and ready to apply.
struct Configuration {
    switches: RemoteSwitches,
    name: String,
    relay: Option<RelaySettings>,
    stun: Option<Vec<String>>,
}

/// An update that asks for something Remote cannot be set to.
#[derive(Debug, thiserror::Error)]
#[error("invalid Remote settings: {0:#}")]
struct InvalidSettings(anyhow::Error);

impl Current {
    fn stun_servers(&self) -> Vec<String> {
        self.stun
            .clone()
            .unwrap_or_else(|| vec![DEFAULT_STUN_SERVER.to_owned()])
    }

    /// The configuration `update` leads to. What it leaves out keeps its
    /// value, except that turning Remote off turns Relay off, and turning
    /// Relay off turns P2P off.
    fn merge(&self, directory: &Path, update: RemoteSettingsUpdate) -> Result<Configuration> {
        let RemoteSettingsUpdate {
            switches,
            name,
            settings,
            stun,
        } = update;
        let name = name.unwrap_or_else(|| self.info.name.clone());
        validate_pairing_name(&name)?;
        let enabled = switches.enabled.unwrap_or(self.enabled);
        let relay_on = switches
            .relay
            .unwrap_or(enabled && self.relay_on && settings != Some(None));
        ensure!(enabled || !relay_on, "Relay needs Remote");
        let p2p = switches.p2p.unwrap_or(relay_on && self.p2p);
        ensure!(relay_on || !p2p, "P2P needs Relay");
        let relay = match settings {
            Some(Some(relay)) => {
                ensure!(relay_on, "Relay settings were sent with Relay off");
                Some(RelaySettings::from_update(relay, self.last_relay.as_ref())?)
            }
            Some(None) => {
                ensure!(!relay_on, "Relay needs its settings");
                None
            }
            None if !relay_on => None,
            // Changing something else must not depend on the Relay.
            None if self.relay_on => self.relay.clone(),
            None => Some(match &self.last_relay {
                Some(relay) => relay.clone(),
                None => RemoteProfile::saved(directory).last_relay()?,
            }),
        };
        let stun = match stun {
            None => self.stun.clone(),
            Some(update) => Some(stun::parse_servers(&update.unwrap_or_default().servers)?)
                .filter(|servers| !servers.is_empty()),
        };
        Ok(Configuration {
            switches: RemoteSwitches {
                enabled,
                relay: relay_on,
                p2p,
            },
            name,
            relay,
            stun,
        })
    }

    /// Remote off, with everything that can be switched on again kept.
    fn off(&self) -> Configuration {
        Configuration {
            switches: RemoteSwitches::default(),
            name: self.info.name.clone(),
            relay: None,
            stun: self.stun.clone(),
        }
    }
}

/// The remote connections that carry an admitted request or stream now.
#[derive(Default)]
struct Admitted(Mutex<HashMap<SocketAddr, usize>>);

/// One admitted request or stream. A connection counts once however many it
/// carries, and until the last of them ends.
struct AdmittedUse {
    admitted: Arc<Admitted>,
    peer: SocketAddr,
}

impl Admitted {
    fn enter(self: &Arc<Self>, peer: SocketAddr) -> Arc<AdmittedUse> {
        *mutex_lock(&self.0).entry(peer).or_default() += 1;
        Arc::new(AdmittedUse {
            admitted: Arc::clone(self),
            peer,
        })
    }

    fn connections(&self) -> usize {
        mutex_lock(&self.0).len()
    }
}

impl Drop for AdmittedUse {
    fn drop(&mut self) {
        let mut connections = mutex_lock(&self.admitted.0);
        if let Some(uses) = connections.get_mut(&self.peer) {
            *uses -= 1;
            if *uses == 0 {
                connections.remove(&self.peer);
            }
        }
    }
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
    /// `on_lan` says that this Core was started on a private address, which
    /// asks for Remote. Any other Core has it off until somebody turns it on.
    pub(super) fn new(database: &Path, certificate: String, on_lan: bool) -> Result<Self> {
        let directory = database
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_owned();
        let identity = identity_at(database)?;
        let profile = RemoteProfile::at(&directory)?;
        let enabled = profile
            .as_ref()
            .map_or(on_lan, |saved| saved.switches.enabled);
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
            admitted: Arc::default(),
            peer_activity: Arc::default(),
            peer_slots: Arc::new(Semaphore::new(MAX_PEERS)),
            current: Mutex::new(Current {
                enabled,
                relay_on: enabled && profile.switches.relay,
                p2p: enabled && profile.switches.relay && profile.switches.p2p,
                restoring: relay
                    .as_ref()
                    .is_some_and(RelaySettings::uses_vanora_account),
                revision: 0,
                info,
                last_relay: relay.clone(),
                // Servers another version saved that this one rejects are as
                // good as none.
                stun: profile
                    .stun_servers
                    .and_then(|servers| stun::parse_servers(&servers).ok())
                    .filter(|servers| !servers.is_empty()),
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
        // Newer settings are not the ones Relay asked to turn off.
        let off = |current: &Current| Ok((current.revision == revision).then(|| current.off()));
        match self.apply(grants, off, None) {
            Ok(applied) => applied,
            Err(error) => {
                eprintln!("Failed to persist Remote shutdown: {error:#}");
                false
            }
        }
    }

    fn update(&self, grants: &SessionGrantStore, update: RemoteSettingsUpdate) -> Result<()> {
        let merge = |current: &Current| {
            current
                .merge(&self.remote.directory, update)
                .map(Some)
                .map_err(|error| InvalidSettings(error).into())
        };
        self.apply(grants, merge, None).map(drop)
    }

    /// Switch to the configuration `next` derives from the current one, if
    /// any. Both happen under one lock, so concurrent updates cannot undo each
    /// other. Only the connections that depend on what changed are closed.
    fn apply(
        &self,
        grants: &SessionGrantStore,
        next: impl FnOnce(&Current) -> Result<Option<Configuration>>,
        drain: Option<Arc<Notify>>,
    ) -> Result<bool> {
        let mut state = mutex_lock(&self.state);
        let mut current = mutex_lock(&self.remote.current);
        let Some(Configuration {
            switches,
            name,
            relay: settings,
            stun,
        }) = next(&current)?
        else {
            return Ok(false);
        };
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
        let info = DeviceInfo::signed(
            &self.remote.identity.seed(),
            name,
            current.info.certificate.clone(),
            settings.as_ref().map(|settings| settings.url().to_owned()),
        )?;
        // Start from the saved profile: it holds the Relay to return to and
        // fields this version does not know.
        let mut profile = RemoteProfile {
            switches,
            name: Some(info.name.clone()),
            stun_servers: stun.clone(),
            ..RemoteProfile::saved(&self.remote.directory)
        };
        if let Some(relay) = &settings {
            profile.relay_url = Some(relay.url().to_owned());
            profile.static_token = !relay.uses_vanora_account();
        }
        let persisted = profile.save_at(&self.remote.directory);
        if switches.enabled
            && let Err(error) = persisted
        {
            return Err(error);
        }
        let off = !switches.enabled;
        let relay_changed = off || switches.relay != current.relay_on || settings != current.relay;
        let p2p_changed = switches.p2p != current.p2p;
        let renamed = info.name != current.info.name;
        let stun_changed = stun != current.stun;
        if relay_changed
            || p2p_changed
            || renamed
            || stun_changed
            || switches.enabled != current.enabled
        {
            current.revision += 1;
        }
        // Relay signals for a direct path and the P2P switch permits it, so
        // both have to stay for the path to stay. New STUN servers only matter
        // to the next negotiation.
        if relay_changed || !switches.p2p {
            current.peers.send_replace(());
        }
        if relay_changed || p2p_changed || stun_changed {
            self.remote.peer_activity.forget_failure();
        }
        // The Relay host announces this computer by name, so a new name
        // reconnects it. A P2P change leaves its tunnels alone: sessions that
        // lose their direct path continue there.
        if relay_changed || renamed {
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
        current.relay_on = switches.relay;
        current.p2p = switches.p2p;
        current.info = info;
        if settings.is_some() {
            current.last_relay.clone_from(&settings);
        }
        current.relay = settings;
        current.stun = stun;
        if off {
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

/// The access of one remote request, which a stream keeps until it closes.
#[derive(Clone)]
pub(crate) struct SocketAccess {
    revoked: watch::Receiver<()>,
    /// Counts the connection for as long as the request or stream lasts.
    _admitted: Option<Arc<AdmittedUse>>,
}

pub(crate) async fn revoked(access: Option<Extension<SocketAccess>>) {
    if let Some(Extension(mut access)) = access {
        let _ = access.revoked.changed().await;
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
        // Discovery probes carry no credential and are not a connection yet.
        let admitted = peer
            .filter(|_| bearer(request.headers()).is_ok())
            .map(|peer| discovery.remote.admitted.enter(peer));
        let revoked = if let Ok(token) = bearer(request.headers())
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
        request.extensions_mut().insert(SocketAccess {
            revoked,
            _admitted: admitted,
        });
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
    offer: Result<Json<p2p::Description>, JsonRejection>,
) -> Result<PrivateJson<p2p::Description>, StatusCode> {
    let Extension(AccountPeer(mut account)) = account.ok_or(StatusCode::FORBIDDEN)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let (mut peers, stun_servers) = {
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
        (current.peers.subscribe(), current.stun_servers())
    };
    let Json(offer) = offer.map_err(|_| StatusCode::BAD_REQUEST)?;
    offer
        .validate_offer()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let slot = discovery
        .remote
        .peer_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let mut route = discovery.remote.peer_activity.negotiate();
    let negotiation = async {
        let stun = stun::first_available(&stun_servers).await;
        let mut prepared =
            p2p::Prepared::answer(&offer, stun).map_err(|_| StatusCode::BAD_REQUEST)?;
        // The local addresses may still connect without STUN. If they do
        // not, the missing public address is the likely reason.
        let unreachable = if stun.is_some() {
            "peer-unreachable"
        } else {
            "stun-unavailable"
        };
        Ok::<_, StatusCode>((prepared.description().await, prepared, unreachable))
    };
    let (answer, prepared, unreachable) = tokio::select! {
        biased;
        _ = account.changed() => return Err(StatusCode::UNAUTHORIZED),
        _ = peers.changed() => return Err(StatusCode::FORBIDDEN),
        result = negotiation => result?,
    };
    let Ok(answer) = answer else {
        route.failed(unreachable);
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let target = discovery.address;
    tokio::spawn(async move {
        let _slot = slot;
        // Dropping the forwarding future also aborts its per-stream tasks and
        // ends the route's place in the activity counts.
        tokio::select! {
            biased;
            _ = account.changed() => {}
            _ = peers.changed() => {}
            _ = tokio::time::sleep(SESSION_TTL) => {}
            _ = async {
                match prepared.accept().await {
                    Ok(connection) => {
                        route.established();
                        p2p::serve(connection, target, |stream| {
                            Tunnel::register(stream, TunnelKind::Peer)
                        })
                        .await;
                    }
                    Err(_) => route.failed(unreachable),
                }
            } => {}
        }
    });
    Ok(private(answer))
}

impl PairingDiscovery {
    /// The settings the user asked for next to what the transports do now.
    fn settings_status(&self) -> RemoteSettingsStatus {
        let current = mutex_lock(&self.remote.current);
        let peers = self.remote.peer_activity.counts();
        let account_relay = current
            .relay
            .as_ref()
            .is_some_and(RelaySettings::uses_vanora_account);
        let relay_state = if current.relay.is_none() {
            "off"
        } else if current.restoring {
            "restoring"
        } else if mutex_lock(&self.relay.host)
            .as_ref()
            .is_some_and(|host| host.connected())
        {
            "connected"
        } else {
            "connecting"
        };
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
                    token: static_token.then(|| REDACTED_TOKEN.to_owned()),
                    ..RelayStatus::default()
                }
            })
            .unwrap_or_default();
        let unavailable = if !current.p2p {
            Some("disabled")
        } else if current.relay.is_none() {
            // Relay is on, since P2P needs it, but waits for its token.
            Some("relay-unavailable")
        } else if current.restoring {
            Some("relay-restoring")
        } else if !account_relay {
            Some("relay-account-required")
        } else if current.account.key.is_none() {
            Some("account-signed-out")
        } else {
            None
        };
        let direct = peers.connections > 0;
        RemoteSettingsStatus {
            switches: RemoteSwitches {
                enabled: current.enabled,
                relay: current.relay_on,
                p2p: current.p2p,
            },
            name: current.info.name.clone(),
            relay_url: current.info.relay_url.clone(),
            relay_configured: current.relay.is_some(),
            relay: RelayStatus {
                state: Some(relay_state.to_owned()),
                ..relay
            },
            revision: current.revision,
            restoring: current.restoring,
            state: if !current.enabled {
                "disabled"
            } else if current.restoring {
                "restoring"
            } else {
                "enabled"
            }
            .to_owned(),
            stun: Some(StunStatus {
                configured: current.stun.is_some(),
                servers: current.stun_servers(),
                source: if current.stun.is_some() {
                    "user"
                } else {
                    "core-default"
                }
                .to_owned(),
            }),
            p2p: Some(P2pStatus {
                enabled: current.p2p,
                available: unavailable.is_none(),
                negotiating: peers.negotiating,
                active: direct,
                connections: peers.connections,
                reason: unavailable.map(str::to_owned),
            }),
            fallback: Some(FallbackStatus {
                available: current.relay.is_some(),
                active: !direct && relay_carries_client(self.address),
                transport: current.relay.is_some().then(|| "relay-tunnel".to_owned()),
                reason: peers.failure.map(str::to_owned),
            }),
            connections: Some(ConnectionStatus {
                current: self.remote.admitted.connections(),
            }),
            core_defaults: CoreDefaultsStatus::default(),
        }
    }
}

async fn get_settings(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<PrivateJson<RemoteSettingsStatus>, StatusCode> {
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    authorize(&headers, &state.owner_token)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    Ok(private(discovery.settings_status()))
}

async fn settings(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(value): Json<serde_json::Value>,
) -> Result<StatusCode, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let discovery = state.lan_pairing.ok_or(StatusCode::NOT_FOUND)?;
    let update = serde_json::from_value(value).map_err(|_| StatusCode::BAD_REQUEST)?;
    super::blocking(move || match discovery.update(&state.grants, update) {
        Ok(()) => Ok(Ok(StatusCode::NO_CONTENT)),
        Err(error) if error.is::<InvalidSettings>() => Ok(Err(StatusCode::BAD_REQUEST)),
        Err(error) => Err(error),
    })
    .await?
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
    super::blocking(move || {
        discovery.apply(&state.grants, |current| Ok(Some(current.off())), drain)
    })
    .await?;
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
