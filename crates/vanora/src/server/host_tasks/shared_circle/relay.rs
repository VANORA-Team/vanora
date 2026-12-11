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
    routing::{post, put},
};
use axum_server::tls_rustls::RustlsConfig;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, watch},
    task::AbortHandle,
};
use uuid::Uuid;

use crate::{
    client::relay::{RelayHostIdentity, SharedRelayTask, service_url, shared_host},
    protocol::shared_circle::{SharedCirclePublication, SharedWorkspacePublication},
    server::access::{authorize, bearer},
};

use super::{ServerState, TaskError, apply_publication, scoped_routes};

#[derive(Default)]
pub(in crate::server::host_tasks) struct CircleHosts {
    entries: Mutex<HashMap<Uuid, Arc<Host>>>,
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
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Publish {
    relay_url: String,
    access_token: String,
    name: String,
    workspaces: Vec<SharedWorkspacePublication>,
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
    workspace_ids: Vec<Uuid>,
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
        .route("/v2/shared-circle-relay/{circle}", put(publish))
        .route("/v2/shared-circle-relay/{circle}/refresh", post(refresh))
        .route(
            "/v2/shared-circle-relay/{circle}/request",
            post(member::request),
        )
}

async fn publish(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
    Json(request): Json<Publish>,
) -> Result<impl IntoResponse, TaskError> {
    authorize(&headers, &state.owner_token)?;
    if !(1..=64).contains(&request.workspaces.len()) {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let target = service_url(&request.relay_url)?;
    let workspaces = request.workspaces.clone();
    let control_dir = state.host_tasks.control_dir.clone();
    state
        .host_tasks
        .db(move |store| store.validate_circle_workspaces(circle, workspaces, &control_dir))
        .await
        .map_err(|error| TaskError::Invalid(error.to_string()))?;
    let host = ensure_host(&state, circle, target, request.access_token).await?;
    let mut current = host.inner.lock().await;
    let mut stored = current.settings.clone();
    for workspace in &request.workspaces {
        // Historical revisions refer to these IDs. Keep a path immutable for an ID.
        if stored
            .workspaces
            .get(&workspace.id)
            .is_some_and(|old| old != workspace)
        {
            return Err(StatusCode::CONFLICT.into());
        }
        stored.workspaces.insert(workspace.id, workspace.clone());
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
    let host_id = host.identity.relay.host_id()?;
    let payload = serde_json::to_vec(&serde_json::json!({
        "name": request.name,
        "certificate": host.identity.certificate,
        "workspaceIds": request.workspaces.iter().map(|workspace| workspace.id).collect::<Vec<_>>(),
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

async fn refresh(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
    Json(request): Json<Refresh>,
) -> Result<StatusCode, TaskError> {
    authorize(&headers, &state.owner_token)?;
    let url = service_url(&request.relay_url)?;
    if !tokio::fs::try_exists(settings_file(&state, circle))
        .await
        .context("check shared-circle workspaces")?
    {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let host = ensure_host(&state, circle, url, request.access_token).await?;
    let mut current = host.inner.lock().await;
    synchronize(&state, &host, &mut current, circle).await?;
    Ok(StatusCode::NO_CONTENT)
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
            .post(endpoint(
                &host.relay_url,
                &["shared-circles", "tickets", "check"],
            )?)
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
            let workspaces = update
                .workspace_ids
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
                    member_account_ids: update.member_account_ids,
                    workspaces,
                },
            )
            .await?;
            revision = update.revision;
        }
    }
    let circle_text = circle.to_string();
    let issue_url = endpoint(
        &host.relay_url,
        &["shared-circles", &circle_text, "tickets"],
    )?;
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
        &["shared-circles", &circle.to_string(), "devices", host],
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
