//! Connect the scoped Core API to an account-backed Relay.

mod member;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path as FilePath, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Extension, Json, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::IntoResponse,
    routing::{get, post, put},
};
use axum_server::tls_rustls::RustlsConfig;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, watch},
    task::{AbortHandle, JoinSet},
};
use uuid::Uuid;

use crate::{
    client::relay::{
        CircleAuthority, RelayHostIdentity, SharedRelayTask, service_url, shared_host,
    },
    protocol::shared_circle::{SharedCirclePublication, SharedWorkspacePublication},
    server::access::{authorize, bearer},
};

use super::{ServerState, TaskError, apply_publication, scoped_routes};

#[derive(Default)]
pub(in crate::server::host_tasks) struct CircleHosts {
    entries: Mutex<HashMap<Uuid, Arc<Host>>>,
    managed: Mutex<BTreeMap<Uuid, CircleAuthority>>,
}

pub(crate) struct HeadlessCircles {
    pub(crate) ids: BTreeSet<Uuid>,
    pub(crate) authority: CircleAuthority,
}

impl HeadlessCircles {
    pub(crate) fn start(config: Option<Self>, state: &ServerState) -> JoinSet<()> {
        let mut tasks = JoinSet::new();
        let state = state.clone();
        tasks.spawn(async move {
            let configured = config.map_or_else(BTreeMap::new, |config| {
                config
                    .ids
                    .into_iter()
                    .map(|id| (id, config.authority.clone()))
                    .collect()
            });
            match saved_sync_settings(&state).await {
                Ok(saved) => {
                    let mut managed = state.host_tasks.circle_hosts.managed.lock().await;
                    for (circle, authority) in saved {
                        managed.entry(circle).or_insert(authority);
                    }
                }
                Err(error) => eprintln!("vanora: could not restore shared-circle sync: {error:#}"),
            }
            let mut last_errors = BTreeMap::new();
            loop {
                let mut circles = state.host_tasks.circle_hosts.managed.lock().await.clone();
                circles.extend(configured.clone());
                let results = futures_util::future::join_all(circles.into_iter().map(
                    |(circle, authority)| {
                        let state = &state;
                        async move { (circle, refresh_headless(state, &authority, circle).await) }
                    },
                ))
                .await;
                for (circle, result) in results {
                    if let Err(error) = result {
                        let error = format!("{error:#}");
                        if last_errors.insert(circle, error.clone()).as_ref() != Some(&error) {
                            eprintln!("vanora: could not refresh shared circle {circle}: {error}");
                        }
                    } else {
                        last_errors.remove(&circle);
                    }
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        tasks
    }
}

async fn saved_sync_settings(state: &ServerState) -> Result<BTreeMap<Uuid, CircleAuthority>> {
    let mut result = BTreeMap::new();
    let mut files = tokio::fs::read_dir(&state.host_tasks.control_dir).await?;
    while let Some(file) = files.next_entry().await? {
        let file_name = file.file_name();
        let Some(circle) = file_name.to_str().and_then(|name| {
            let id = name.strip_prefix("shared-circle-")?.strip_suffix(".json")?;
            id.parse().ok()
        }) else {
            continue;
        };
        let value = async {
            let bytes = tokio::fs::read(file.path()).await?;
            let saved: SavedPublication = serde_json::from_slice(&bytes)?;
            saved
                .automatic_sync
                .map(|sync| CircleAuthority::new(Some(&saved.relay_url), sync.token_file))
                .transpose()
        }
        .await;
        match value {
            Ok(Some(authority)) => {
                result.insert(circle, authority);
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("vanora: could not restore shared-circle sync for {circle}: {error:#}")
            }
        }
    }
    Ok(result)
}

async fn refresh_headless(
    state: &ServerState,
    authority: &CircleAuthority,
    circle: Uuid,
) -> Result<()> {
    // A watcher can start before the first publish. Only the owner explicitly
    // publishes a workspace, so restarting Core cannot undo a withdrawal.
    if !tokio::fs::try_exists(settings_file(state, circle)).await? {
        return Ok(());
    }
    let token = authority.access_token().await?;
    refresh_publication(state, circle, authority.relay().clone(), token)
        .await
        .map_err(|error| {
            anyhow::anyhow!("host refresh returned {}", error.into_response().status())
        })
}

struct Host {
    identity: Arc<Identity>,
    relay_url: url::Url,
    http: reqwest::Client,
    inner: Mutex<HostState>,
    _gateway: Gateway,
}

struct HostState {
    settings: SavedPublication,
    access_token: String,
    publish_ticket: watch::Sender<Option<String>>,
    publication: Option<Uuid>,
    _tunnel: SharedRelayTask,
}

struct Gateway(AbortHandle);

impl Drop for Gateway {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Deserialize, Serialize)]
struct Identity {
    relay: RelayHostIdentity,
    certificate: String,
    private_key: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct SavedPublication {
    relay_url: String,
    workspaces: BTreeMap<Uuid, SharedWorkspacePublication>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    automatic_sync: Option<AutomaticSync>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AutomaticSync {
    token_file: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceSelection {
    id: Option<Uuid>,
    name: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Publish {
    relay_url: String,
    access_token: String,
    name: String,
    workspaces: Option<Vec<WorkspaceSelection>>,
    automatic_sync: Option<AutomaticSync>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Refresh {
    relay_url: String,
    access_token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Update {
    revision: u64,
    member_account_ids: BTreeSet<Uuid>,
    workspace_ids: Option<Vec<Uuid>>,
    withdrawn: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ticket {
    bearer_token: String,
    publication_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Publication {
    publication_id: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckedTicket {
    account_id: Uuid,
    circle_id: Uuid,
    host_id: String,
    publication_id: Uuid,
}

pub(super) fn owner_routes(router: Router<ServerState>) -> Router<ServerState> {
    router
        .route(
            "/v2/relay-workspaces",
            get(get_relay_workspaces).put(put_relay_workspaces),
        )
        .route("/v2/shared-circle-relay/{circle}", put(publish))
        .route("/v2/shared-circle-relay/{circle}/refresh", post(refresh))
        .route(
            "/v2/shared-circle-relay/{circle}/request",
            post(member::request),
        )
}

async fn get_relay_workspaces(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, TaskError> {
    authorize(&headers, &state.owner_token)?;
    let workspaces = state
        .host_tasks
        .db(|store| store.relay_workspaces())
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(workspaces)))
}

async fn put_relay_workspaces(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(workspaces): Json<Vec<WorkspaceSelection>>,
) -> Result<impl IntoResponse, TaskError> {
    authorize(&headers, &state.owner_token)?;
    if workspaces.len() > 64 {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let selections = workspaces
        .into_iter()
        .map(|workspace| (workspace.name, workspace.path))
        .collect();
    let workspaces = tokio::spawn(async move {
        let control_dir = state.host_tasks.control_dir.clone();
        let (workspaces, revoked) = state
            .host_tasks
            .db(move |store| store.set_relay_workspaces(selections, &control_dir))
            .await
            .map_err(|error| TaskError::Invalid(error.to_string()))?;
        for record in revoked {
            state.host_tasks.stop_circle_task(&state.sessions, &record);
        }
        Ok::<_, TaskError>(workspaces)
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(workspaces)))
}

async fn publish(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
    Json(request): Json<Publish>,
) -> Result<impl IntoResponse, TaskError> {
    authorize(&headers, &state.owner_token)?;
    if request
        .workspaces
        .as_ref()
        .is_some_and(|workspaces| !(1..=64).contains(&workspaces.len()))
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let target = service_url(&request.relay_url)?;
    let automatic_sync = request
        .automatic_sync
        .map(|sync| CircleAuthority::new(Some(target.as_str()), sync.token_file))
        .transpose()?;
    if request.workspaces.is_none()
        && state
            .host_tasks
            .db(|store| store.relay_workspaces())
            .await?
            .is_none()
    {
        return Err(TaskError::Invalid(
            "Configure this device's Relay workspaces before publishing with inherited access"
                .into(),
        ));
    }
    let selections = request.workspaces.as_deref().unwrap_or_default();
    let previous = saved(&state, circle, &target).await?;
    let mut workspaces = select_workspaces(&previous, selections)?;
    validate_workspaces(&state, circle, &workspaces).await?;
    let host = ensure_host(&state, circle, target, request.access_token).await?;
    let mut current = host.inner.lock().await;
    let mut stored = current.settings.clone();
    if stored.workspaces != previous.workspaces {
        // Another publication may have assigned IDs while this one was being validated.
        workspaces = select_workspaces(&stored, selections)?;
        validate_workspaces(&state, circle, &workspaces).await?;
    }
    stored.workspaces.extend(
        workspaces
            .iter()
            .map(|workspace| (workspace.id, workspace.clone())),
    );
    if let Some(authority) = &automatic_sync {
        stored.automatic_sync = Some(AutomaticSync {
            token_file: authority.token_file().map(FilePath::to_owned),
        });
    }
    // Persist the paths before the authority can reference their IDs, including after a lost response.
    let file = settings_file(&state, circle);
    tokio::task::spawn_blocking({
        let stored = stored.clone();
        move || save_file(&file, &stored)
    })
    .await
    .context("save shared-circle workspaces")??;
    current.settings = stored;
    if let Some(authority) = automatic_sync {
        state
            .host_tasks
            .circle_hosts
            .managed
            .lock()
            .await
            .insert(circle, authority);
    }
    let host_id = host.identity.relay.host_id()?;
    let payload = serde_json::to_vec(&serde_json::json!({
        "name": request.name,
        "certificate": host.identity.certificate,
        "workspaceIds": request.workspaces.as_ref().map(|_| workspaces.iter().map(|workspace| workspace.id).collect::<Vec<_>>()),
    }))
    .context("encode device publication")?;
    let mut proof = HeaderMap::new();
    host.identity.relay.sign_publication(
        &mut proof,
        &circle.to_string(),
        &current.access_token,
        &payload,
    )?;
    let device_url = device_url(&host.relay_url, circle, &host_id)?;
    let publication: Publication = read_json(
        host.http
            .put(device_url)
            .bearer_auth(&current.access_token)
            .headers(proof)
            .body(payload),
    )
    .await?;
    current.publication = Some(publication.publication_id);
    synchronize(&state, &host, &mut current, circle).await?;
    Ok(Json(
        serde_json::json!({"hostId":host_id,"publicationId":publication.publication_id}),
    ))
}

fn select_workspaces(
    saved: &SavedPublication,
    selections: &[WorkspaceSelection],
) -> Result<Vec<SharedWorkspacePublication>, TaskError> {
    selections
        .iter()
        .map(|selection| {
            let id = selection
                .id
                .or_else(|| {
                    saved
                        .workspaces
                        .values()
                        .find(|workspace| {
                            workspace.name == selection.name && workspace.path == selection.path
                        })
                        .map(|workspace| workspace.id)
                })
                .unwrap_or_else(Uuid::new_v4);
            let workspace = SharedWorkspacePublication {
                id,
                name: selection.name.clone(),
                path: selection.path.clone(),
            };
            // Historical revisions refer to these IDs. Keep a path immutable for an ID.
            if saved
                .workspaces
                .get(&id)
                .is_some_and(|old| old != &workspace)
            {
                return Err(StatusCode::CONFLICT.into());
            }
            Ok(workspace)
        })
        .collect()
}

async fn validate_workspaces(
    state: &ServerState,
    circle: Uuid,
    workspaces: &[SharedWorkspacePublication],
) -> Result<(), TaskError> {
    let workspaces = workspaces.to_vec();
    let control_dir = state.host_tasks.control_dir.clone();
    state
        .host_tasks
        .db(move |store| store.validate_circle_workspaces(circle, workspaces, &control_dir))
        .await
        .map_err(|error| TaskError::Invalid(error.to_string()))
}

async fn refresh(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
    Json(request): Json<Refresh>,
) -> Result<StatusCode, TaskError> {
    authorize(&headers, &state.owner_token)?;
    let url = service_url(&request.relay_url)?;
    refresh_publication(&state, circle, url, request.access_token).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn refresh_publication(
    state: &ServerState,
    circle: Uuid,
    url: url::Url,
    access_token: String,
) -> Result<(), TaskError> {
    if !tokio::fs::try_exists(settings_file(state, circle))
        .await
        .context("check shared-circle workspaces")?
    {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let host = ensure_host(state, circle, url, access_token).await?;
    let mut current = host.inner.lock().await;
    synchronize(state, &host, &mut current, circle).await
}

async fn member_credential(
    State(state): State<ServerState>,
    Extension(host): Extension<Weak<Host>>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
) -> Result<impl IntoResponse, TaskError> {
    let token = bearer(&headers)?;
    let host = host.upgrade().ok_or(StatusCode::NOT_FOUND)?;
    let verified: CheckedTicket = read_json(
        host.http
            .post(endpoint(&host.relay_url, &["circles", "tickets", "check"])?)
            .bearer_auth(token),
    )
    .await?;
    let mut current = host.inner.lock().await;
    if verified.circle_id != circle || verified.host_id != host.identity.relay.host_id()? {
        return Err(StatusCode::FORBIDDEN.into());
    }
    synchronize(&state, &host, &mut current, circle).await?;
    if current.publication != Some(verified.publication_id) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let credential = state
        .host_tasks
        .db(move |store| store.circle_credential(circle, verified.account_id))
        .await?
        .ok_or(StatusCode::FORBIDDEN)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(credential)))
}

async fn ensure_host(
    state: &ServerState,
    circle: Uuid,
    relay_url: url::Url,
    access_token: String,
) -> Result<Arc<Host>, TaskError> {
    if access_token.is_empty() || access_token.len() > 16 * 1024 {
        return Err(StatusCode::UNAUTHORIZED.into());
    }
    let mut entries = state.host_tasks.circle_hosts.entries.lock().await;
    if let Some(host) = entries.get(&circle).cloned() {
        drop(entries);
        if relay_url != host.relay_url {
            return Err(StatusCode::CONFLICT.into());
        }
        host.inner.lock().await.access_token = access_token;
        return Ok(host);
    }
    let settings = saved(state, circle, &relay_url).await?;
    let file = state
        .host_tasks
        .control_dir
        .join("shared-circle-relay-identity.json");
    let identity = Arc::new(
        tokio::task::spawn_blocking(move || load_identity(&file))
            .await
            .context("load shared-circle identity")??,
    );
    let tls = RustlsConfig::from_pem(
        identity.certificate.as_bytes().to_vec(),
        identity.private_key.as_bytes().to_vec(),
    )
    .await
    .context("initialize shared-circle TLS")?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .and_then(tokio::net::TcpListener::into_std)
        .context("bind shared-circle gateway")?;
    let local = listener
        .local_addr()
        .context("read shared-circle gateway address")?;
    let (publish_ticket, receiver) = watch::channel(None);
    let relay = shared_host(relay_url.as_str(), &identity.relay, receiver, local)?;
    let circle_prefix = format!("/v2/shared-circles/{circle}/");
    let router = scoped_routes(Router::new())
        .route(
            "/v2/shared-circles/{circle}/relay-credential",
            post(member_credential),
        )
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let allowed = request.uri().path().starts_with(&circle_prefix);
            async move {
                if allowed {
                    next.run(request).await
                } else {
                    StatusCode::FORBIDDEN.into_response()
                }
            }
        }));
    let server =
        axum_server::from_tcp_rustls(listener, tls).context("configure shared-circle gateway")?;
    let http = authority_client()?;
    let mut gateway_state = state.clone();
    gateway_state.host_tasks.circle_hosts = Arc::default();
    let host = Arc::new_cyclic(move |weak| {
        let router = router
            .layer(Extension(weak.clone()))
            .with_state(gateway_state);
        let gateway = tokio::spawn(server.serve(router.into_make_service()));
        Host {
            http,
            identity,
            relay_url,
            inner: Mutex::new(HostState {
                settings,
                access_token,
                publish_ticket,
                publication: None,
                _tunnel: relay,
            }),
            _gateway: Gateway(gateway.abort_handle()),
        }
    });
    entries.insert(circle, Arc::clone(&host));
    Ok(host)
}

async fn synchronize(
    state: &ServerState,
    host: &Host,
    current: &mut HostState,
    circle: Uuid,
) -> Result<(), TaskError> {
    let host_id = host.identity.relay.host_id()?;
    let mut url = device_url(&host.relay_url, circle, &host_id)?;
    url.path_segments_mut()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .push("updates");
    let mut revision = state
        .host_tasks
        .db(move |store| store.circle_revision(circle))
        .await?;
    loop {
        let mut next = url.clone();
        next.query_pairs_mut()
            .append_pair("after", &revision.to_string());
        let updates: Vec<Update> =
            read_json(host.http.get(next).bearer_auth(&current.access_token)).await?;
        if updates.is_empty() {
            break;
        }
        for update in updates {
            let follow_relay_workspaces = !update.withdrawn && update.workspace_ids.is_none();
            let workspaces = update
                .workspace_ids
                .filter(|_| !update.withdrawn)
                .unwrap_or_default()
                .iter()
                .map(|id| {
                    current.settings.workspaces.get(id).cloned().ok_or_else(|| {
                        TaskError::Invalid(
                            "A shared workspace is missing from this device's settings".to_owned(),
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            apply_publication(
                state.clone(),
                circle,
                SharedCirclePublication {
                    revision: update.revision,
                    member_account_ids: if update.withdrawn {
                        BTreeSet::new()
                    } else {
                        update.member_account_ids
                    },
                    workspaces,
                },
                follow_relay_workspaces,
            )
            .await?;
            revision = update.revision;
        }
    }
    let circle_text = circle.to_string();
    let issue_url = endpoint(&host.relay_url, &["circles", &circle_text, "tickets"])?;
    let response = host
        .http
        .post(issue_url)
        .bearer_auth(&current.access_token)
        .json(&serde_json::json!({"kind":"publish","hostId":host_id}))
        .send()
        .await
        .map_err(|error| anyhow::Error::from(error.without_url()))?;
    match response.status().as_u16() {
        404 | 403 => {
            current.publication = None;
            current.publish_ticket.send_replace(None);
        }
        _ => {
            let ticket: Ticket = decode_response(response).await?;
            current.publication = ticket.publication_id;
            current
                .publish_ticket
                .send_replace(Some(ticket.bearer_token));
        }
    }
    Ok(())
}

fn settings_file(state: &ServerState, circle: Uuid) -> PathBuf {
    state
        .host_tasks
        .control_dir
        .join(format!("shared-circle-{circle}.json"))
}

async fn saved(
    state: &ServerState,
    circle: Uuid,
    relay_url: &url::Url,
) -> Result<SavedPublication, TaskError> {
    match tokio::fs::read(settings_file(state, circle)).await {
        Ok(bytes) => {
            let saved: SavedPublication =
                serde_json::from_slice(&bytes).context("read shared-circle settings")?;
            if saved.relay_url != relay_url.as_str() {
                return Err(StatusCode::CONFLICT.into());
            }
            Ok(saved)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SavedPublication {
            relay_url: relay_url.to_string(),
            workspaces: BTreeMap::new(),
            automatic_sync: None,
        }),
        Err(error) => Err(anyhow::Error::from(error).into()),
    }
}

fn save_file(path: &FilePath, value: &impl Serialize) -> Result<()> {
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().context("shared-circle storage directory")?)?;
    serde_json::to_writer(temp.as_file_mut(), value)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

fn load_identity(path: &FilePath) -> Result<Identity> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let key = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()])?;
            let identity = Identity {
                relay: RelayHostIdentity::generate()?,
                certificate: key.cert.pem(),
                private_key: key.signing_key.serialize_pem(),
            };
            save_file(path, &identity)?;
            Ok(identity)
        }
        Err(error) => Err(error.into()),
    }
}

fn authority_client() -> Result<reqwest::Client> {
    Ok(crate::client::http_client_builder()
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

fn endpoint(base: &url::Url, path: &[&str]) -> Result<url::Url, TaskError> {
    let mut url = base.clone();
    let scheme = if url.scheme() == "wss" {
        "https"
    } else {
        "http"
    };
    url.set_scheme(scheme)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    url.path_segments_mut()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .pop_if_empty()
        .extend(path.iter().copied());
    Ok(url)
}

fn device_url(relay_url: &url::Url, circle: Uuid, host: &str) -> Result<url::Url, TaskError> {
    endpoint(
        relay_url,
        &["circles", &circle.to_string(), "devices", host],
    )
}

async fn read_json<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, TaskError> {
    let response = request
        .send()
        .await
        .map_err(|error| anyhow::Error::from(error.without_url()))?;
    decode_response(response).await
}

async fn decode_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, TaskError> {
    if !response.status().is_success() {
        return Err(response.status().into());
    }
    response
        .json()
        .await
        .map_err(|error| anyhow::Error::from(error.without_url()).into())
}
