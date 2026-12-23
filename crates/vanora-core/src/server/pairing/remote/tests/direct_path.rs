//! Direct P2P paths and the Relay tunnel a session falls back to or a device
//! pairs through, over real loopback UDP, WebRTC, TLS and WebSocket
//! connections.

use axum::{
    extract::{
        Query,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::IntoResponse,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use data_encoding::HEXLOWER;
use pretty_assertions::assert_eq;
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    task::JoinSet,
};

use super::*;
use crate::{
    client::{LanPairingCode, RemoteSessionReader},
    protocol::{
        InteractionKind, InteractionRequestMessage, InteractionResponse, PermissionDecision,
        RpcCommand, RpcInputRecord, RpcOutputRecord,
    },
    remote::p2p::controller::{Offered, forward},
    runtime::{PermissionMode, ProviderApi},
};

const WAIT: Duration = Duration::from_secs(10);

/// A STUN server that tells each sender its own loopback address (RFC 8489
/// sections 6 and 14.2).
async fn stun_server(tasks: &mut JoinSet<()>) -> Result<Vec<String>> {
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let address = socket.local_addr()?.to_string();
    tasks.spawn(async move {
        let mut request = [0; 64];
        loop {
            // Windows reports a closed peer port as a receive error.
            let Ok((_, SocketAddr::V4(from))) = socket.recv_from(&mut request).await else {
                continue;
            };
            let mut reply = vec![1, 1, 0, 12];
            reply.extend(&request[4..20]);
            reply.extend([0, 0x20, 0, 8, 0, 1]);
            reply.extend((from.port() ^ 0x2112).to_be_bytes());
            reply.extend((u32::from(*from.ip()) ^ 0x2112_a442).to_be_bytes());
            let _ = socket.send_to(&reply, from).await;
        }
    });
    Ok(vec![address])
}

fn update(value: Value) -> Result<RemoteSettingsUpdate> {
    Ok(serde_json::from_value(value)?)
}

impl Core {
    /// Turn P2P on with `relay` as the account's Relay and `stun` as the STUN
    /// servers, past the state that waits for the Relay.
    async fn enable_direct_paths(&self, relay: RelaySettings, stun: &[String]) -> Result<()> {
        self.enable_p2p(relay)?;
        self.local()?
            .update_remote_settings(&update(json!({"stun": {"servers": stun}}))?)
            .await?;
        let discovery = self.discovery();
        let revision = mutex_lock(&discovery.remote.current).revision;
        discovery.finish_restore(revision);
        Ok(())
    }

    /// Sign the account's other device in over `route`.
    async fn sign_in(&self, route: &RemoteServerClient) -> Result<RemoteServerClient> {
        let info = devices::device_info(route).await?;
        devices::authenticate(route, &info.host_id, &info.certificate, &KEY, &CLIENT).await
    }

    /// Wait until the settings API reports the state `reached` describes.
    async fn status(
        &self,
        what: &str,
        reached: impl Fn(&RemoteSettingsStatus) -> bool,
    ) -> Result<RemoteSettingsStatus> {
        let local = self.local()?;
        let mut last = None;
        timeout(WAIT, async {
            loop {
                let status = local.remote_settings().await?;
                if reached(&status) {
                    return Ok(status);
                }
                last = Some(status);
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .with_context(|| format!("{what}: {last:?}"))?
    }
}

/// `(negotiating, active, connections)` of the P2P transport.
fn peers(status: &RemoteSettingsStatus) -> (usize, bool, usize) {
    let p2p = status.p2p.as_ref().expect("a current Core reports P2P");
    (p2p.negotiating, p2p.active, p2p.connections)
}

fn connections(status: &RemoteSettingsStatus) -> usize {
    status.connections.as_ref().expect("connections").current
}

fn fallback(status: &RemoteSettingsStatus) -> (bool, Option<&str>) {
    let fallback = status.fallback.as_ref().expect("fallback");
    (fallback.active, fallback.reason.as_deref())
}

/// A direct path a controller negotiated, and the loopback listener that
/// carries its connections.
struct DirectPath {
    peer: RemoteServerClient,
    closed: tokio::task::JoinHandle<Result<()>>,
}

async fn direct_path(
    core: &Core,
    signaling: &RemoteServerClient,
    stun: &[String],
) -> Result<DirectPath> {
    let phone = Offered::new(Some(&stun[0])).await?;
    let answer = signaling.offer_direct_path(phone.description()).await?;
    // Core waits for the phone now, so this cannot be missed.
    assert_eq!(
        peers(&core.local()?.remote_settings().await?),
        (1, false, 0)
    );
    let connection = phone.connect(&answer).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let route = RemoteServerClient::with_core_pairing_certificate(
        &format!("https://{}", listener.local_addr()?),
        "probe",
        &mutex_lock(&core.discovery().remote.current)
            .info
            .certificate
            .clone(),
    )?;
    let closed = tokio::spawn(forward(connection, listener));
    Ok(DirectPath {
        peer: core.sign_in(&route).await?,
        closed,
    })
}

async fn closed(reader: &mut RemoteSessionReader) -> Result<()> {
    timeout(WAIT, async {
        while let Ok(Some(_)) = reader.receive_record().await {}
    })
    .await
    .context("the session stream stayed open")
}

#[tokio::test]
async fn a_session_continues_on_a_direct_path_until_p2p_or_the_account_goes() -> Result<()> {
    let mut fixtures = JoinSet::new();
    let stun = stun_server(&mut fixtures).await?;
    let core = Core::start().await?;
    core.enable_direct_paths(RelaySettings::official()?, &stun)
        .await?;
    let account = core.sign_in(&core.direct("probe")?).await?;
    let id = account.create_session().await?;
    let (_writer, mut original) = account.connect_session(&id).await?.into_parts();
    let cursor = ready_cursor(&mut original).await?;
    let status = core
        .status("one connection", |s| connections(s) == 1)
        .await?;
    assert_eq!(peers(&status), (0, false, 0));
    assert!(status.p2p.is_some_and(|p2p| p2p.available));
    assert_eq!(
        status.stun.map(|s| (s.configured, s.servers)),
        Some((true, stun.clone()))
    );

    // A controller that never connects is a negotiation, not a connection,
    // and switching P2P off ends it. Its offer is as long as the contract
    // allows.
    let absent = Offered::new(Some(&stun[0])).await?;
    account
        .offer_direct_path(&absent.description().padded())
        .await?;
    let local = core.local()?;
    assert_eq!(peers(&local.remote_settings().await?), (1, false, 0));
    local
        .update_remote_settings(&update(json!({"switches": {"p2p": false}}))?)
        .await?;
    core.status("no negotiation", |s| peers(s) == (0, false, 0))
        .await?;
    drop(absent);
    local
        .update_remote_settings(&update(json!({"switches": {"p2p": true}}))?)
        .await?;

    let path = direct_path(&core, &account, &stun).await?;
    let (_writer, mut migrated) = path
        .peer
        .connect_session_after(&id, Some(cursor))
        .await?
        .into_parts();
    assert!(ready_cursor(&mut migrated).await? >= cursor);
    let status = core
        .status("a direct path", |s| peers(s) == (0, true, 1))
        .await?;
    assert_eq!(fallback(&status), (false, None));
    core.status("both routes", |s| connections(s) == 2).await?;

    // Other STUN servers matter to the next negotiation only.
    local
        .update_remote_settings(&update(json!({"stun": null}))?)
        .await?;
    assert!(path.peer.access().await?.is_owner());
    let status = local.remote_settings().await?;
    assert_eq!(peers(&status), (0, true, 1));
    assert_eq!(
        status.stun.map(|stun| stun.source),
        Some("core-default".into())
    );
    local
        .update_remote_settings(&update(json!({"stun": {"servers": stun}}))?)
        .await?;

    // P2P off closes the direct path and nothing else.
    local
        .update_remote_settings(&update(json!({"switches": {"p2p": false}}))?)
        .await?;
    timeout(WAIT, path.closed).await???;
    closed(&mut migrated).await?;
    let status = core
        .status("only the first route", |s| connections(s) == 1)
        .await?;
    assert_eq!(peers(&status), (0, false, 0));
    assert!(status.switches.relay);
    assert!(account.access().await?.is_owner());

    // Signing out closes a direct path too.
    local
        .update_remote_settings(&update(json!({"switches": {"p2p": true}}))?)
        .await?;
    let path = direct_path(&core, &account, &stun).await?;
    core.discovery().refresh_account(None, None);
    timeout(WAIT, path.closed).await???;
    closed(&mut original).await?;
    let status = core.status("signed out", |s| connections(s) == 0).await?;
    assert_eq!(peers(&status), (0, false, 0));
    assert!(
        status.p2p.is_some_and(
            |p2p| !p2p.available && p2p.reason.as_deref() == Some("account-signed-out")
        )
    );
    assert!(account.access().await.is_err());

    // Turning Remote off through a direct path closes it only after the reply.
    core.discovery()
        .refresh_account(Some("alice".into()), Some(KEY));
    let account = core.sign_in(&core.direct("probe")?).await?;
    let path = direct_path(&core, &account, &stun).await?;
    path.peer.disable_remote().await?;
    timeout(WAIT, path.closed).await???;
    assert!(!local.remote_settings().await?.switches.enabled);
    Ok(())
}

/// The routing half of a Relay: it announces each client on the host's
/// Control socket and joins it to the Host Data socket Core opens for it.
#[derive(Default)]
struct Relay {
    control: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    clients: Mutex<HashMap<String, oneshot::Sender<WebSocket>>>,
    /// What a device that looks a pairing code up gets, by the code's ID.
    invitations: Mutex<HashMap<String, Value>>,
}

impl Relay {
    async fn start(tasks: &mut JoinSet<()>) -> Result<SocketAddr> {
        let app = Router::new()
            .route("/ws", get(relay_socket))
            .route("/pairing/lookup", post(relay_lookup))
            .with_state(Arc::new(Self::default()));
        serve(tasks, app).await
    }

    /// Take the pairing code that `host` registers on its Control socket.
    fn register(&self, host: &str, command: &Value) {
        if command["type"] != "register_pair_invite" {
            return;
        }
        let key = command["invitePublicKey"].as_str().expect("invite key");
        let key = STANDARD.decode(key).expect("invite key");
        let id = HEXLOWER.encode(digest(&SHA256, &key).as_ref());
        let invitation = json!({"hostId": host, "sealedInvitation": command["sealedInvitation"]});
        mutex_lock(&self.invitations).insert(id.clone(), invitation);
        let control = mutex_lock(&self.control);
        let _ = control.as_ref().expect("control socket").send(json!({
            "type": "pair_invite_registered",
            "inviteId": id,
            "lookupAvailable": true,
        }));
    }
}

async fn relay_lookup(
    State(relay): State<Arc<Relay>>,
    Json(request): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let id = request["inviteId"].as_str().expect("invite ID");
    mutex_lock(&relay.invitations)
        .get(id)
        .cloned()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn relay_socket(
    State(relay): State<Arc<Relay>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    // Like a Relay from before standby sockets.
    if query.get("mode").is_some_and(|mode| mode == "standby") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    upgrade
        .protocols([crate::protocol::remote::RELAY_WEBSOCKET_SUBPROTOCOL])
        .on_upgrade(move |mut socket| async move {
            let connection = query.get("connectionId");
            if query["role"] == "client" {
                let key = STANDARD
                    .decode(headers["x-vanora-client-key"].as_bytes())
                    .expect("client key");
                let id = uuid::Uuid::new_v4().to_string();
                let (host, joined) = oneshot::channel();
                mutex_lock(&relay.clients).insert(id.clone(), host);
                let announced = mutex_lock(&relay.control).as_ref().is_some_and(|control| {
                    control
                        .send(json!({
                            "type": "connected",
                            "connectionId": id,
                            "mode": query.get("mode"),
                            "peerHostId": HEXLOWER.encode(digest(&SHA256, &key).as_ref()),
                        }))
                        .is_ok()
                });
                if announced && let Ok(host) = joined.await {
                    join(socket, host).await;
                }
            } else if let Some(client) =
                connection.and_then(|id| mutex_lock(&relay.clients).remove(id))
            {
                let _ = client.send(socket);
            } else {
                let (control, mut frames) = mpsc::unbounded_channel();
                let _ = control.send(json!({"type": "sync", "connectionIds": []}));
                *mutex_lock(&relay.control) = Some(control);
                loop {
                    tokio::select! {
                        frame = frames.recv() => {
                            let Some(frame) = frame else { return };
                            let frame = Message::Text(frame.to_string().into());
                            if socket.send(frame).await.is_err() { return }
                        }
                        message = socket.recv() => match message {
                            Some(Ok(Message::Text(text))) => relay.register(
                                &query["hostId"],
                                &serde_json::from_str(text.as_str()).expect("a command"),
                            ),
                            Some(Ok(_)) => {}
                            _ => return,
                        }
                    }
                }
            }
        })
}

async fn join(mut client: WebSocket, mut host: WebSocket) {
    loop {
        let (message, to) = tokio::select! {
            message = client.recv() => (message, &mut host),
            message = host.recv() => (message, &mut client),
        };
        match message {
            Some(Ok(message @ Message::Binary(_))) => {
                if to.send(message).await.is_err() {
                    return;
                }
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            _ => return,
        }
    }
}

/// A model that writes a file, which needs approval, and then finishes.
async fn model_reply(Json(request): Json<Value>) -> impl IntoResponse {
    let written = request["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"));
    let (delta, reason) = if written {
        (json!({"role": "assistant", "content": "Done."}), "stop")
    } else {
        let arguments = json!({"path": "approved.txt", "content": "yes"}).to_string();
        let call = json!({
            "index": 0,
            "id": "write-1",
            "type": "function",
            "function": {"name": "write", "arguments": arguments},
        });
        (
            json!({"role": "assistant", "tool_calls": [call]}),
            "tool_calls",
        )
    };
    let chunk = |delta: Value, reason: Option<&str>| {
        let chunk = json!({
            "id": "reply",
            "object": "chat.completion.chunk",
            "model": "deepseek-chat",
            "choices": [{"index": 0, "delta": delta, "finish_reason": reason}],
        });
        format!("data: {chunk}\n\n")
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!(
            "{}{}data: [DONE]\n\n",
            chunk(delta, None),
            chunk(json!({}), Some(reason))
        ),
    )
}

async fn serve(tasks: &mut JoinSet<()>, app: Router) -> Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    tasks.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(address)
}

async fn approval(reader: &mut RemoteSessionReader) -> Result<InteractionRequestMessage> {
    timeout(WAIT, async {
        loop {
            match reader.receive_record().await?.context("session closed")? {
                RpcOutputRecord::InteractionRequest(request) => return Ok(request),
                RpcOutputRecord::Response(response) => {
                    ensure!(response.success, "{response:?}");
                }
                RpcOutputRecord::SessionEvent(event)
                    if event.event["type"] == "session_settled" =>
                {
                    anyhow::bail!("settled without asking: {:?}", event.event);
                }
                _ => {}
            }
        }
    })
    .await
    .context("no approval request")?
}

#[tokio::test]
async fn a_failed_negotiation_leaves_the_session_and_its_approval_on_the_relay_tunnel() -> Result<()>
{
    let mut fixtures = JoinSet::new();
    let model = serve(
        &mut fixtures,
        Router::new().route("/v1/chat/completions", post(model_reply)),
    )
    .await?;
    let relay = Relay::start(&mut fixtures).await?;
    // It receives requests and never answers, as when UDP is blocked.
    let silent = UdpSocket::bind("127.0.0.1:0").await?;
    let blocked = vec![silent.local_addr()?.to_string()];

    let core = Core::start_with(|config| {
        let settings = config.tool_dir.join(".vanora");
        std::fs::create_dir_all(&settings).unwrap();
        for (file, contents) in [
            ("settings.json", r#"{"toolExposure":"full"}"#),
            ("permissions.json", r#"{"ask":["Write(approved.txt)"]}"#),
        ] {
            std::fs::write(settings.join(file), contents).unwrap();
        }
        config.provider = "deepseek".parse().unwrap();
        config.model = "deepseek-chat".into();
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.base_url = Some(format!("http://{model}/v1"));
        config.base_url_override = config.base_url.clone();
        config.permission_mode = PermissionMode::Ask;
    })
    .await?;
    let settings = RelaySettings::test_account(relay);
    core.enable_direct_paths(settings.clone(), &blocked).await?;
    core.discovery()
        .connect_host(&core.state.grants, LOGIN)
        .await?;

    // The controller reaches Core through Relay alone.
    let info = devices::device_info(&core.direct("probe")?).await?;
    let tunnel = relay::device_client(
        &settings,
        &info.host_id,
        &CLIENT,
        &info.certificate,
        "probe",
        LOGIN,
    )?;
    let account = core.sign_in(&tunnel).await?;
    let id = account.create_session().await?;
    let (mut writer, mut reader) = account.connect_session(&id).await?.into_parts();
    ready_cursor(&mut reader).await?;
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some("prompt".into()),
            message: "Write the file.".into(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await?;
    let pending = approval(&mut reader).await?;
    assert!(matches!(
        &pending.kind,
        InteractionKind::Permission { tool_name, .. } if tool_name == "write"
    ));
    let cursor = reader.last_event_cursor().context("cursor")?;
    let status = core.status("the tunnel", |s| fallback(s).0).await?;
    assert_eq!(status.relay.state.as_deref(), Some("connected"));

    // Core answers with its local addresses, but the path never comes up.
    let phone = Offered::new(None).await?;
    let answer = account
        .offer_direct_path(&phone.description().with_another_certificate())
        .await?;
    assert!(phone.connect(&answer).await.is_err());
    let status = core
        .status("the failed negotiation", |s| fallback(s).1.is_some())
        .await?;
    assert_eq!(peers(&status), (0, false, 0));
    assert_eq!(fallback(&status), (true, Some("stun-unavailable")));

    // The same stream still answers, and so does a new one from its cursor,
    // which offers the same approval again.
    let (mut resumed_writer, mut resumed) = account
        .connect_session_after(&id, Some(cursor))
        .await?
        .into_parts();
    assert_eq!(approval(&mut resumed).await?.id, pending.id);
    drop((writer, reader));
    resumed_writer
        .send_record(RpcInputRecord::Command(RpcCommand::ReplyInteraction {
            id: Some("approve".into()),
            interaction_id: pending.id,
            response: InteractionResponse::Permission(PermissionDecision::AllowOnce),
        }))
        .await?;
    timeout(WAIT, async {
        loop {
            if let RpcOutputRecord::SessionEvent(event) =
                resumed.receive_record().await?.context("session closed")?
                && event.event["type"] == "session_settled"
            {
                assert_eq!(event.event["success"], true, "{:?}", event.event);
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await
    .context("the approved run did not settle")??;
    assert_eq!(
        std::fs::read_to_string(core.dir.path().join("approved.txt"))?,
        "yes"
    );

    // Switching P2P leaves the tunnel alone; switching Relay off closes it.
    let local = core.local()?;
    local
        .update_remote_settings(&update(json!({"switches": {"p2p": false}}))?)
        .await?;
    assert!(account.access().await?.is_owner());
    assert!(fallback(&local.remote_settings().await?).0);
    local
        .update_remote_settings(&update(json!({"switches": {"relay": false}}))?)
        .await?;
    closed(&mut resumed).await?;
    let status = core.status("no tunnel", |s| !fallback(s).0).await?;
    assert_eq!(status.relay.state.as_deref(), Some("off"));
    assert!(status.switches.enabled);
    core.state.sessions.shutdown_workers().await?;
    Ok(())
}

/// Desktop asks the Core for a code and only shows it, where the terminal
/// makes the invitation itself.
#[tokio::test]
async fn a_code_for_another_frontend_pairs_one_device_through_relay() -> Result<()> {
    let mut fixtures = JoinSet::new();
    let relay = RelaySettings::test_account(Relay::start(&mut fixtures).await?);
    let core = Core::start().await?;
    core.enable(Some(relay.clone()))?;
    core.discovery()
        .connect_host(&core.state.grants, LOGIN)
        .await?;
    let config = core.state.sessions.user_config_dir();
    std::fs::create_dir_all(config)?;
    std::fs::write(
        config.join("settings.json"),
        r#"{"remote":{"relay_auto_approve_same_account":true}}"#,
    )?;

    let owner = core.local()?;
    let invitation = owner.create_lan_invitation().await?;
    assert_eq!(invitation.qr_text.as_deref(), Some(&*invitation.code));
    let code = LanPairingCode::parse(&invitation.code)?;
    assert!(owner.pairing_code_active(&code).await?);

    let (name, phone) = relay::RelayPairingCode::parse(&invitation.code)?
        .pair(&relay, "phone".into(), LOGIN)
        .await?;
    assert_eq!(name, "office");
    assert!(matches!(
        phone.peer(&relay, LOGIN)?.access().await?,
        RemoteAccess::Paired { .. }
    ));
    assert!(!owner.pairing_code_active(&code).await?);
    Ok(())
}
