use super::*;
use crate::{
    client::{RemoteAccess, RemoteServerClient, devices, relay},
    runtime::{SessionStore, ThinkingSelection},
    server::{
        SessionManager, access::access_info, http::lan_state_for_test,
        sessions::test_config::test_config,
    },
};
use axum_server::tls_rustls::RustlsConfig;
use std::process::Stdio;
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};

mod direct_path;
mod settings;

const KEY: [u8; 32] = [9; 32];
const CLIENT: [u8; 32] = [7; 32];
const LOGIN: RelayAccountToken = || Box::pin(async { Ok("fixture-alice".to_owned()) });

fn certificate() -> Result<String> {
    Ok(
        rcgen::generate_simple_self_signed(vec!["localhost".into()])?
            .cert
            .pem(),
    )
}

#[test]
fn proof_binds_account_both_devices_and_certificate_and_is_single_use() -> Result<()> {
    let info = DeviceInfo::signed(&[1; 32], "office".into(), certificate()?, None)?;
    let mut changed = info.clone();
    changed.name = "another".into();
    assert!(changed.verify().is_err());
    changed = info.clone();
    changed.relay_url = Some("wss://relay.vanora.dev/".into());
    assert!(changed.verify().is_err());
    changed = info.clone();
    changed.certificate = certificate()?;
    assert!(changed.verify().is_err());
    let request = ChallengeRequest::new(&CLIENT)?;
    for (host, cert, key) in [
        (&info.host_id, &info.certificate, [0; 32]),
        (&info.host_id, &changed.certificate, KEY),
        (&"a".repeat(64), &info.certificate, KEY),
    ] {
        assert!(
            Authentication::answer(
                &request,
                request.issue(&info, &KEY)?,
                host,
                cert,
                &key,
                &CLIENT
            )
            .is_err()
        );
    }
    let mut account = Account {
        key: Some(KEY),
        ..Default::default()
    };
    for seed in [[0; 32], CLIENT] {
        let request = ChallengeRequest::new(&CLIENT)?;
        let duplicate = serde_json::from_value(serde_json::to_value(&request)?)?;
        let challenge = account.issue(request, &info, None).unwrap();
        let answer = Authentication::answer(
            &duplicate,
            challenge,
            &info.host_id,
            &info.certificate,
            &KEY,
            &seed,
        )?;
        let replay = serde_json::from_value(serde_json::to_value(&answer)?)?;
        let result = account.authenticate(answer, &info);
        assert_eq!(result.is_ok(), seed == CLIENT);
        assert!(matches!(
            account.authenticate(replay, &info),
            Err(StatusCode::UNAUTHORIZED)
        ));
    }
    Ok(())
}

#[test]
fn a_flood_of_challenges_leaves_the_sign_ins_of_other_addresses_alone() -> Result<()> {
    let info = DeviceInfo::signed(&[1; 32], "office".into(), certificate()?, None)?;
    let mut account = Account {
        key: Some(KEY),
        ..Default::default()
    };
    let issue = |account: &mut Account, peer: [u8; 4]| -> Result<(ChallengeRequest, Challenge)> {
        let request = ChallengeRequest::new(&CLIENT)?;
        let duplicate = serde_json::from_value(serde_json::to_value(&request)?)?;
        let challenge = account
            .issue(request, &info, Some(peer.into()))
            .map_err(|status| anyhow::anyhow!("no challenge: {status}"))?;
        Ok((duplicate, challenge))
    };
    let flood = |account: &mut Account| -> Result<()> {
        for _ in 0..MAX_CHALLENGES {
            issue(account, [192, 168, 1, 66])?;
        }
        Ok(())
    };
    flood(&mut account)?;
    let nearby = issue(&mut account, [192, 168, 1, 20])?;
    let through_relay = issue(&mut account, [127, 0, 0, 1])?;
    flood(&mut account)?;
    for (request, challenge) in [nearby, through_relay] {
        let answer = Authentication::answer(
            &request,
            challenge,
            &info.host_id,
            &info.certificate,
            &KEY,
            &CLIENT,
        )?;
        assert!(account.authenticate(answer, &info).is_ok());
    }
    Ok(())
}

struct Core {
    state: ServerState,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    dir: tempfile::TempDir,
}

impl Drop for Core {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Core {
    async fn start() -> Result<Self> {
        Self::start_with(|_| {}).await
    }

    async fn start_with(configure: impl FnOnce(&mut crate::runtime::RunConfig)) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("grants.sqlite");
        let mut config = test_config(dir.path(), "gpt-4o-mini", ThinkingSelection::Unspecified);
        configure(&mut config);
        let sessions = SessionManager::new(SessionStore::project(dir.path()), config);
        let mut state = lan_state_for_test(sessions, &database)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let keys =
            rcgen::generate_simple_self_signed(vec!["192.168.1.25".into(), "127.0.0.1".into()])?;
        let certificate = keys.cert.pem();
        let tls = RustlsConfig::from_pem(
            certificate.clone().into_bytes(),
            keys.signing_key.serialize_pem().into_bytes(),
        )
        .await?;
        let discovery = Arc::new(PairingDiscovery::new(
            listener.local_addr()?,
            [],
            &database,
            certificate,
            Arc::new(relay::TaskReports::default()),
        )?);
        // Loopback stands in for the private address of a Core with Remote on.
        mutex_lock(&discovery.remote.current).enabled = true;
        discovery.refresh_account(Some("alice".into()), Some(KEY));
        state.lan_pairing = Some(discovery);
        let app = routes(
            super::super::routes(Router::new())
                .route(
                    "/v2/health",
                    get(async || {
                        Json(serde_json::json!({
                            "status": "ok",
                            "protocolVersion": crate::protocol::PROTOCOL_VERSION,
                        }))
                    }),
                )
                .route("/v2/access", get(access_info))
                .route("/v2/sessions", post(crate::server::http::create_session))
                .route(
                    "/v2/sessions/{session_id}/ws",
                    get(crate::server::remote::session_websocket),
                ),
            &state,
        )
        .with_state(state.clone());
        let server = axum_server::from_tcp_rustls(listener.into_std()?, tls)?
            .serve(app.into_make_service_with_connect_info::<SocketAddr>());
        Ok(Self {
            state,
            server: tokio::spawn(server),
            dir,
        })
    }

    fn discovery(&self) -> &Arc<PairingDiscovery> {
        self.state.lan_pairing.as_ref().unwrap()
    }

    fn direct(&self, token: &str) -> Result<RemoteServerClient> {
        let discovery = self.discovery();
        RemoteServerClient::with_core_pairing_certificate(
            &format!("https://{}", discovery.address),
            token,
            &mutex_lock(&discovery.remote.current).info.certificate,
        )
    }

    fn enable(&self, settings: Option<RelaySettings>) -> Result<()> {
        self.configure(settings, false)
    }

    fn enable_p2p(&self, settings: RelaySettings) -> Result<()> {
        self.configure(Some(settings), true)
    }

    /// Apply a configuration directly, since the settings API accepts an
    /// account Relay only at the official address.
    fn configure(&self, relay: Option<RelaySettings>, p2p: bool) -> Result<()> {
        let configure = |current: &Current| {
            Ok(Some(Configuration {
                switches: RemoteSwitches {
                    enabled: true,
                    relay: relay.is_some(),
                    p2p,
                },
                name: "office".into(),
                relay,
                stun: current.stun.clone(),
            }))
        };
        self.discovery()
            .apply(&self.state.grants, configure, None)?;
        self.discovery()
            .refresh_account(Some("alice".into()), Some(KEY));
        Ok(())
    }

    /// The client a local frontend manages this Core with.
    fn local(&self) -> Result<RemoteServerClient> {
        self.direct(&self.state.owner_token)
    }
}

async fn start_gated_remote_server(
    state: &ServerState,
    peer: Option<SocketAddr>,
    trusted_local: bool,
) -> Result<(String, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let mut app = routes(Router::new(), state).with_state(state.clone());
    if let Some(peer) = peer {
        app = app.layer(Extension(ConnectInfo(peer)));
    }
    if trusted_local {
        app = app.layer(Extension(crate::server::ipc::LocalChannel::TrustedUnix));
    }
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://{address}"), server))
}

fn account_session(core: &Core) -> Result<Session> {
    let info = {
        let current = mutex_lock(&core.discovery().remote.current);
        current.info.clone()
    };
    let request = ChallengeRequest::new(&CLIENT)?;
    let duplicate = serde_json::from_value(serde_json::to_value(&request)?)?;
    let challenge = {
        let mut current = mutex_lock(&core.discovery().remote.current);
        let Current {
            info: current_info,
            account,
            ..
        } = &mut *current;
        account
            .issue(request, current_info, None)
            .map_err(|status| anyhow::anyhow!("issue account challenge failed: {status}"))?
    };
    let answer = Authentication::answer(
        &duplicate,
        challenge,
        &info.host_id,
        &info.certificate,
        &KEY,
        &CLIENT,
    )?;
    let mut current = mutex_lock(&core.discovery().remote.current);
    let Current {
        info: current_info,
        account,
        ..
    } = &mut *current;
    account
        .authenticate(answer, current_info)
        .map_err(|status| anyhow::anyhow!("authenticate account session failed: {status}"))
}

#[tokio::test]
async fn offline_account_tls_owner_logout_and_remote_disable_keep_manual_access_independent()
-> Result<()> {
    let core = Core::start().await?;
    let direct = core.direct("probe")?;
    let info = devices::device_info(&direct).await?;
    let grant = super::super::pair_device_for_test(&core.state.grants)?;
    let paired = core.direct(&grant.bearer_token)?;
    assert!(
        devices::authenticate(&direct, &info.host_id, &info.certificate, &[0; 32], &CLIENT)
            .await
            .is_err()
    );
    let account =
        devices::authenticate(&direct, &info.host_id, &info.certificate, &KEY, &CLIENT).await?;
    assert!(matches!(account.access().await?, RemoteAccess::Owner));
    assert!(
        account
            .update_remote_settings(&RemoteSettingsUpdate::default())
            .await
            .is_err()
    );
    let access = SocketAccess {
        revoked: mutex_lock(&core.discovery().remote.current)
            .account
            .connections
            .subscribe(),
        _admitted: None,
    };
    core.discovery().refresh_account(None, None);
    timeout(Duration::from_secs(1), revoked(Some(Extension(access)))).await?;
    assert!(account.access().await.is_err());
    assert!(matches!(
        paired.access().await?,
        RemoteAccess::Paired { .. }
    ));
    paired.disable_remote().await?;
    assert!(devices::device_info(&direct).await.is_err());
    assert!(paired.access().await.is_err());
    assert!(
        core.direct(&core.state.owner_token)?
            .access()
            .await?
            .is_owner()
    );
    let restored = Remote::new(
        &core.dir.path().join("grants.sqlite"),
        info.certificate.clone(),
        true,
    )?;
    assert!(!restored.enabled());
    assert_eq!(restored.identity.host_id()?, info.host_id);
    core.enable(None)?;
    assert!(paired.access().await.is_ok());
    assert!(account.access().await.is_err());
    Ok(())
}

#[tokio::test]
async fn ordinary_session_creation_does_not_enable_or_trigger_pairing() -> Result<()> {
    let core = Core::start().await?;
    let (before_enabled, before_relay) = {
        let current = mutex_lock(&core.discovery().remote.current);
        (current.enabled, current.relay.is_some())
    };
    let session = core
        .state
        .sessions
        .create_workspace_session(crate::runtime::SessionId::new(), core.dir.path())
        .await?;
    let _ = session;
    {
        let current = mutex_lock(&core.discovery().remote.current);
        assert_eq!(
            current.enabled, before_enabled,
            "ordinary session activity must not change Remote enablement"
        );
        assert_eq!(
            current.relay.is_some(),
            before_relay,
            "ordinary session activity must not configure Relay pairing"
        );
    }
    core.state.sessions.shutdown_workers().await?;
    Ok(())
}

#[tokio::test]
async fn peer_signaling_requires_current_account_and_a_data_channel_offer() -> Result<()> {
    let core = Core::start().await?;
    let discovery = core.discovery();
    core.enable_p2p(RelaySettings::official()?)?;
    let revision = mutex_lock(&discovery.remote.current).revision;
    discovery.finish_restore(revision);
    let info = devices::device_info(&core.direct("probe")?).await?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_pem(info.certificate.as_bytes())?)
        .build()?;
    let url = format!("https://{}/v2/remote/peer", discovery.address);
    let section = "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n";
    let fingerprint = format!("a=fingerprint:sha-256 {}\r\n", ["00"; 32].join(":"));
    let offer = |kind: &str, sdp: String| serde_json::json!({"type": kind, "sdp": sdp});
    // Complete as far as Core checks it, but without ICE credentials.
    let incomplete = offer("offer", format!("v=0\r\n{section}{fingerprint}"));
    let post = || http.post(&url).json(&incomplete);
    let grant = super::super::pair_device_for_test(&core.state.grants)?;
    assert_eq!(post().send().await?.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        post()
            .bearer_auth(grant.bearer_token)
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let request = ChallengeRequest::new(&CLIENT)?;
    let challenge: Challenge = http
        .post(format!("https://{}/v2/remote/challenge", discovery.address))
        .json(&request)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let answer = Authentication::answer(
        &request,
        challenge,
        &info.host_id,
        &info.certificate,
        &KEY,
        &CLIENT,
    )?;
    let session: Session = http
        .post(format!(
            "https://{}/v2/remote/authenticate",
            discovery.address
        ))
        .json(&answer)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let signed = || post().bearer_auth(&session.bearer_token);
    for refused in [
        incomplete.clone(),
        offer("answer", format!("v=0\r\n{section}{fingerprint}")),
        offer("offer", format!("v=0\r\n{section}")),
        offer(
            "offer",
            format!("v=0\r\n{section}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n{fingerprint}"),
        ),
        // What controllers sent before WebRTC.
        serde_json::json!({"version": 1, "candidates": [], "certificate": ""}),
    ] {
        let response = signed().json(&refused).send().await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{refused}");
    }
    core.enable(None)?;
    assert_eq!(signed().send().await?.status(), StatusCode::FORBIDDEN);
    discovery.refresh_account(None, None);
    assert_eq!(signed().send().await?.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

async fn ready_cursor(reader: &mut crate::client::RemoteSessionReader) -> Result<u64> {
    timeout(Duration::from_secs(5), async {
        while let Some(record) = reader.receive_record().await? {
            if let crate::protocol::RpcOutputRecord::SessionEvent(event) = record {
                ensure!(event.event["type"] != "server_resync_required");
                if event.event["type"] == "server_event_stream_ready" {
                    return Ok(event.cursor);
                }
            }
        }
        anyhow::bail!("session closed before replay completed")
    })
    .await?
}

#[tokio::test]
async fn remote_settings_status_is_owner_only_and_local_only() -> Result<()> {
    let core = Core::start().await?;
    core.enable(None)?;
    let owner = core.state.owner_token.to_string();
    let loopback = Some(SocketAddr::from(([127, 0, 0, 1], 41000)));
    let http = reqwest::Client::builder().no_proxy().build()?;

    let (url, server) = start_gated_remote_server(&core.state, loopback, false).await?;
    let response = http
        .get(format!("{url}/v2/remote/settings"))
        .bearer_auth(&owner)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );

    // Local requests without the owner credential are hidden by admission.
    for token in [None, Some("wrong-owner-token")] {
        let mut request = http.get(format!("{url}/v2/remote/settings"));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        assert_eq!(request.send().await?.status(), StatusCode::NOT_FOUND);
    }

    // Browser-origin requests are rejected even with the owner token.
    let response = http
        .get(format!("{url}/v2/remote/settings"))
        .bearer_auth(&owner)
        .header(header::ORIGIN, "https://browser.example")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // The trusted local channel bypasses admission's local-owner check, so the
    // handler itself must still enforce owner authentication.
    let (trusted_url, trusted_server) =
        start_gated_remote_server(&core.state, loopback, true).await?;
    assert_eq!(
        http.get(format!("{trusted_url}/v2/remote/settings"))
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http.get(format!("{trusted_url}/v2/remote/settings"))
            .bearer_auth("wrong-owner-token")
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http.get(format!("{trusted_url}/v2/remote/settings"))
            .bearer_auth(&owner)
            .send()
            .await?
            .status(),
        StatusCode::OK
    );

    // A non-local peer cannot read local settings even with the owner token.
    let (non_local_url, non_local_server) = start_gated_remote_server(
        &core.state,
        Some(SocketAddr::from(([203, 0, 113, 25], 41000))),
        false,
    )
    .await?;
    assert_eq!(
        http.get(format!("{non_local_url}/v2/remote/settings"))
            .bearer_auth(&owner)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    // Remote credentials stay denied while Remote is on, including the
    // same-account session that otherwise has owner permissions.
    let session = account_session(&core)?;
    let grant = super::super::pair_device_for_test(&core.state.grants)?;
    for token in [session.bearer_token.as_str(), grant.bearer_token.as_str()] {
        let response = http
            .get(format!("{url}/v2/remote/settings"))
            .bearer_auth(token)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    server.abort();
    trusted_server.abort();
    non_local_server.abort();
    let _ = server.await;
    let _ = trusted_server.await;
    let _ = non_local_server.await;
    Ok(())
}

#[tokio::test]
async fn remote_settings_status_reports_switches_relay_redaction_and_revision() -> Result<()> {
    let core = Core::start().await?;
    let owner = core.state.owner_token.to_string();
    let (url, server) = start_gated_remote_server(
        &core.state,
        Some(SocketAddr::from(([127, 0, 0, 1], 41001))),
        false,
    )
    .await?;
    let http = reqwest::Client::builder().no_proxy().build()?;
    let get = || {
        http.get(format!("{url}/v2/remote/settings"))
            .bearer_auth(&owner)
    };
    let put = |body: serde_json::Value| {
        http.put(format!("{url}/v2/remote/settings"))
            .bearer_auth(&owner)
            .json(&body)
    };

    // Disabling through the existing PUT route keeps working and reports the
    // off state without Relay configuration.
    let response = put(serde_json::json!({
        "switches": {"enabled": false, "relay": false},
        "name": "office",
        "settings": null,
    }))
    .send()
    .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let body: serde_json::Value = get().send().await?.error_for_status()?.json().await?;
    assert_eq!(
        body["switches"],
        serde_json::json!({"enabled": false, "relay": false, "p2p": false})
    );
    assert_eq!(body["name"], "office");
    assert_eq!(body["relayUrl"], serde_json::Value::Null);
    assert_eq!(body["relayConfigured"], false);
    assert_eq!(body["relay"]["configured"], false);
    assert_eq!(body["relay"]["url"], serde_json::Value::Null);
    assert_eq!(body["relay"]["usesVanoraAccount"], false);
    assert_eq!(body["relay"]["tokenConfigured"], false);
    assert_eq!(body["relay"]["token"], serde_json::Value::Null);
    assert_eq!(body["relay"]["redacted"], true);
    assert_eq!(body["revision"], 1);
    assert_eq!(body["restoring"], false);
    assert_eq!(body["state"], "disabled");
    assert_eq!(body["p2p"]["enabled"], false);
    assert_eq!(body["p2p"]["active"], false);
    assert_eq!(body["p2p"]["available"], false);
    assert_eq!(body["p2p"]["reason"], "disabled");
    assert_eq!(body["fallback"]["available"], false);
    assert_eq!(
        body["stun"]["servers"][0],
        crate::protocol::remote::DEFAULT_STUN_SERVER
    );
    assert_eq!(body["stun"]["configured"], false);
    assert_eq!(body["stun"]["source"], "core-default");
    assert_eq!(body["relay"]["state"], "off");
    assert_eq!(body.get("protocolVersion"), None);

    // Enabling LAN-only Remote updates the revision and host name.
    let response = put(serde_json::json!({
        "switches": {"enabled": true, "relay": false},
        "name": "office-lan",
        "settings": null,
    }))
    .send()
    .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let body: serde_json::Value = get().send().await?.error_for_status()?.json().await?;
    assert_eq!(
        body["switches"],
        serde_json::json!({"enabled": true, "relay": false, "p2p": false})
    );
    assert_eq!(body["name"], "office-lan");
    assert_eq!(body["relayUrl"], serde_json::Value::Null);
    assert_eq!(body["relayConfigured"], false);
    assert_eq!(body["revision"], 2);
    assert_eq!(body["restoring"], false);
    assert_eq!(body["state"], "enabled");

    // A static Relay token is marked as configured but never returned.
    let token = "secret-static-relay-token-0123456789abcdef";
    let response = put(serde_json::json!({
        "switches": {"enabled": true, "relay": true, "p2p": true},
        "name": "office",
        "settings": {"url": "ws://127.0.0.1:41234", "token": token},
    }))
    .send()
    .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let body: serde_json::Value = get().send().await?.error_for_status()?.json().await?;
    assert_eq!(
        body["switches"],
        serde_json::json!({"enabled": true, "relay": true, "p2p": true})
    );
    assert_eq!(body["name"], "office");
    assert_eq!(body["relayUrl"], "ws://127.0.0.1:41234/");
    assert_eq!(body["relayConfigured"], true);
    assert_eq!(body["relay"]["configured"], true);
    assert_eq!(body["relay"]["url"], "ws://127.0.0.1:41234/");
    assert_eq!(body["relay"]["usesVanoraAccount"], false);
    assert_eq!(body["relay"]["tokenConfigured"], true);
    assert_eq!(body["relay"]["token"], "<redacted>");
    assert_eq!(body["relay"]["redacted"], true);
    assert_eq!(body["relay"]["state"], "connecting");
    assert!(!body.to_string().contains(token));
    assert_eq!(body["p2p"]["reason"], "relay-account-required");
    assert_eq!(body["revision"], 3);
    assert_eq!(body["restoring"], false);
    assert_eq!(body["state"], "enabled");
    assert_eq!(body["switches"]["p2p"], true);
    assert_eq!(body["p2p"]["enabled"], true);

    // The official account Relay reports the restoring state until its host
    // finishes reconnecting.
    let official = RelaySettings::official()?;
    let response = put(serde_json::json!({
        "switches": {"enabled": true, "relay": true},
        "name": "office",
        "settings": {"url": official.url()},
    }))
    .send()
    .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let body: serde_json::Value = get().send().await?.error_for_status()?.json().await?;
    assert_eq!(body["relayUrl"], official.url());
    assert_eq!(body["relay"]["usesVanoraAccount"], true);
    assert_eq!(body["relay"]["tokenConfigured"], false);
    assert_eq!(body["relay"]["token"], serde_json::Value::Null);
    assert_eq!(body["revision"], 4);
    assert_eq!(body["restoring"], true);
    assert_eq!(body["state"], "restoring");
    assert_eq!(body["relay"]["state"], "restoring");
    // The update did not mention P2P, so it stays on, but no controller can
    // negotiate before the Relay is back.
    assert_eq!(body["switches"]["p2p"], true);
    assert_eq!(body["p2p"]["available"], false);
    assert_eq!(body["p2p"]["reason"], "relay-restoring");
    core.discovery().finish_restore(4);
    let body: serde_json::Value = get().send().await?.error_for_status()?.json().await?;
    assert_eq!(body["restoring"], false);
    assert_eq!(body["state"], "enabled");
    assert_eq!(body["relay"]["state"], "connecting");
    // Turning Remote off above forgot the account until it is read again.
    assert_eq!(body["p2p"]["reason"], "account-signed-out");
    core.discovery()
        .refresh_account(Some("alice".into()), Some(KEY));
    let body: serde_json::Value = get().send().await?.error_for_status()?.json().await?;
    assert_eq!(body["p2p"]["available"], true);

    // Existing disable behavior is preserved.
    let response = http
        .post(format!("{url}/v2/remote/disable"))
        .bearer_auth(&owner)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let body: serde_json::Value = get().send().await?.error_for_status()?.json().await?;
    assert_eq!(
        body["switches"],
        serde_json::json!({"enabled": false, "relay": false, "p2p": false})
    );
    assert_eq!(body["name"], "office");
    assert_eq!(body["relayUrl"], serde_json::Value::Null);
    assert_eq!(body["relay"]["configured"], false);
    assert_eq!(body["revision"], 5);
    assert_eq!(body["state"], "disabled");

    server.abort();
    let _ = server.await;
    Ok(())
}

#[tokio::test]
async fn logout_with_no_cached_key_still_withdraws_the_previous_account() -> Result<()> {
    let core = Core::start().await?;
    core.enable(Some(RelaySettings::official()?))?;
    let discovery = core.discovery();
    let revision = || mutex_lock(&discovery.remote.current).revision;
    let initial = revision();
    discovery.refresh_account(Some("alice".into()), None);
    assert_eq!(revision(), initial);
    discovery.refresh_account(Some("bob".into()), None);
    assert_eq!(revision(), initial + 1);
    discovery.refresh_account(None, None);
    assert_eq!(revision(), initial + 2);
    assert!(RemoteSwitches::at(core.dir.path())?.relay);
    Ok(())
}

#[tokio::test]
#[ignore = "requires VANORA_TEST_RELAY_BIN"]
async fn oauth_relay_first_contact_live_shutdown_pending_shutdown_and_resume() -> Result<()> {
    let core = Core::start().await?;
    let discovery = core.discovery();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let issuer = listener.local_addr()?;
    let app = Router::new().route("/introspect", post(|form: axum::Form<HashMap<String, String>>| async move {
        Json(serde_json::json!({"active":form.get("token").is_some_and(|token| token=="fixture-alice"),"sub":"alice"}))
    }));
    let introspection = tokio::spawn(async move { axum::serve(listener, app).await });
    let bind = TcpListener::bind("127.0.0.1:0").await?;
    let address = bind.local_addr()?;
    drop(bind);
    let settings = RelaySettings::test_account(address);
    let executable = core
        .dir
        .path()
        .join(format!("vanora-relay{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(
        std::env::var_os("VANORA_TEST_RELAY_BIN").context("set VANORA_TEST_RELAY_BIN")?,
        &executable,
    )?;
    let mut child = tokio::process::Command::new(executable)
        .current_dir(core.dir.path())
        .env_remove("VANORA_RELAY_ACCESS_TOKEN")
        .env("VANORA_RELAY_LISTEN", address.to_string())
        .env(
            "VANORA_RELAY_DEVICE_DATABASE",
            core.dir.path().join("relay.sqlite"),
        )
        .env(
            "VANORA_RELAY_OAUTH_INTROSPECTION_URL",
            format!("http://{issuer}/introspect"),
        )
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    timeout(Duration::from_secs(8), async {
        while settings.peers(LOGIN).await.is_err() {
            sleep(Duration::from_millis(80)).await;
        }
    })
    .await
    .context("Relay did not start")?;
    core.enable(Some(settings.clone()))?;
    let supervisor = discovery.supervise_relay(&core.state.grants, LOGIN);
    let peer = timeout(Duration::from_secs(8), async {
        loop {
            if let Some(peer) = settings.peers(LOGIN).await?.peers.pop() {
                return Ok::<_, anyhow::Error>(peer);
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("discover online Core")??;
    assert_eq!(peer.host_id, discovery.remote.identity.host_id()?);
    let tunnel = relay::device_client(
        &settings,
        &peer.host_id,
        &CLIENT,
        &peer.certificate,
        "probe",
        LOGIN,
    )?;
    let info = devices::device_info(&tunnel)
        .await
        .context("first unpaired TLS tunnel")?;
    let owner =
        devices::authenticate(&tunnel, &info.host_id, &info.certificate, &KEY, &CLIENT).await?;
    assert!(owner.access().await?.is_owner());
    settings.disable_peer(&info.host_id, LOGIN).await?;
    timeout(Duration::from_secs(5), async {
        while discovery.remote.enabled() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("online shutdown")?;
    drop(supervisor);
    assert!(!RemoteSwitches::at(core.dir.path())?.enabled);
    assert!(owner.access().await.is_err());
    sleep(Duration::from_millis(250)).await;
    core.enable(Some(settings.clone()))?;
    let host = discovery
        .connect_host(&core.state.grants, LOGIN)
        .await
        .context("resume after shutdown acknowledgement")?;
    assert_eq!(settings.peers(LOGIN).await?.peers.len(), 1);
    host.stop();
    mutex_lock(&discovery.relay.host).take();
    timeout(Duration::from_secs(5), async {
        while !settings.peers(LOGIN).await?.peers.is_empty() {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    settings.disable_peer(&info.host_id, LOGIN).await?;
    mutex_lock(&discovery.remote.current).restoring = true;
    assert!(devices::device_info(&core.direct("probe")?).await.is_err());
    let error = discovery
        .connect_host(&core.state.grants, LOGIN)
        .await
        .err()
        .context("pending shutdown accepted a connection")?;
    assert!(error.is::<RelayRemoteDisabled>(), "{error:#}");
    assert!(!discovery.remote.enabled());
    assert!(!RemoteSwitches::at(core.dir.path())?.enabled);
    sleep(Duration::from_millis(250)).await;
    core.enable(Some(settings.clone()))?;
    discovery
        .connect_host(&core.state.grants, LOGIN)
        .await
        .context("resume after pending shutdown")?;
    assert_eq!(settings.peers(LOGIN).await?.peers.len(), 1);
    let tunnel = relay::device_client(
        &settings,
        &peer.host_id,
        &CLIENT,
        &peer.certificate,
        "probe",
        LOGIN,
    )?;
    let owner =
        devices::authenticate(&tunnel, &info.host_id, &info.certificate, &KEY, &CLIENT).await?;
    owner
        .disable_remote()
        .await
        .context("deliver shutdown response through the closing tunnel")?;
    assert!(!RemoteSwitches::at(core.dir.path())?.enabled);
    assert!(owner.access().await.is_err());
    child.kill().await?;
    introspection.abort();
    Ok(())
}

fn write_im_config(state: &ServerState) -> Result<()> {
    let path = state.sessions.user_config_dir().join("im.json");
    std::fs::create_dir_all(path.parent().context("IM config directory")?)?;
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "server": {
                "url": "https://vanora.example:7717",
                "token": "remote-gate-server-secret"
            },
            "owners": ["telegram:42"],
            "channels": [{
                "name": "telegram",
                "adapter": "telegram",
                "managed": true,
                "env": {
                    "TELEGRAM_BOT_TOKEN": "123456789:remote-gate-telegram-secret"
                }
            }]
        }))?,
    )?;
    Ok(())
}

async fn start_gated_im_config_server(
    state: &ServerState,
    trusted_local: bool,
) -> Result<(String, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let mut app = crate::server::im_config::routes(Router::new())
        .route(
            "/v2/health",
            get(|| async { Json(serde_json::json!({"status": "ok"})) }),
        )
        .route(
            "/v2/local/identity",
            get(crate::server::capabilities::local_identity),
        )
        .layer(middleware::from_fn_with_state(state.clone(), admission))
        .with_state(state.clone());
    if trusted_local {
        app = app.layer(Extension(crate::server::ipc::LocalChannel::TrustedUnix));
    }
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    Ok((format!("http://{address}"), server))
}

#[tokio::test]
async fn im_config_routes_are_remote_gated_and_trusted_local_channel_reaches_owner_auth()
-> Result<()> {
    let core = Core::start().await?;
    write_im_config(&core.state)?;
    core.enable(None)?;
    let (url, server) = start_gated_im_config_server(&core.state, false).await?;
    let http = reqwest::Client::builder().no_proxy().build()?;

    // Remote admission is active and lets ordinary requests through while Remote is on.
    let health = http.get(format!("{url}/v2/health")).send().await?;
    assert_eq!(health.status(), StatusCode::OK);

    // A valid remote account token is accepted by admission generally, but the
    // IM routes stay local-only regardless of the Remote switch.
    let info = devices::device_info(&core.direct("probe")?).await?;
    let request = ChallengeRequest::new(&CLIENT)?;
    let duplicate = serde_json::from_value(serde_json::to_value(&request)?)?;
    let challenge = {
        let mut current = mutex_lock(&core.discovery().remote.current);
        let Current {
            info: current_info,
            account,
            ..
        } = &mut *current;
        account
            .issue(request, current_info, None)
            .map_err(|status| anyhow::anyhow!("issue account challenge failed: {status}"))?
    };
    let answer = Authentication::answer(
        &duplicate,
        challenge,
        &info.host_id,
        &info.certificate,
        &KEY,
        &CLIENT,
    )?;
    let session = {
        let mut current = mutex_lock(&core.discovery().remote.current);
        let Current {
            info: current_info,
            account,
            ..
        } = &mut *current;
        account
            .authenticate(answer, current_info)
            .map_err(|status| anyhow::anyhow!("authenticate account session failed: {status}"))?
    };
    let grant = super::super::pair_device_for_test(&core.state.grants)?;

    for (method, path) in [
        (reqwest::Method::GET, "/v2/im/config"),
        (reqwest::Method::PUT, "/v2/im/config"),
        (reqwest::Method::POST, "/v2/im/config/verify"),
    ] {
        for token in [
            None,
            Some(session.bearer_token.as_str()),
            Some(grant.bearer_token.as_str()),
        ] {
            let mut request = http.request(method.clone(), format!("{url}{path}"));
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let response = request
                .json(&serde_json::json!({"platform": "telegram"}))
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{method} {path} must be remote-gated for token {token:?}"
            );
        }
    }

    let owner = core.state.owner_token.to_string();
    let response = http
        .get(format!("{url}/v2/local/identity"))
        .bearer_auth(&owner)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = http
        .get(format!("{url}/v2/im/config"))
        .bearer_auth(&owner)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["exists"], true);
    assert_eq!(body["redacted"], true);
    assert_eq!(body["config"]["server"]["token"], "<redacted>");
    let encoded = body.to_string();
    assert!(!encoded.contains("remote-gate-server-secret"));
    assert!(!encoded.contains("remote-gate-telegram-secret"));

    let response = http
        .post(format!("{url}/v2/im/config/verify"))
        .bearer_auth(&owner)
        .json(&serde_json::json!({
            "platform": "telegram",
            "values": {"TELEGRAM_BOT_TOKEN": "short-secret-value"}
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "im_credentials_invalid");
    assert!(!body.to_string().contains("short-secret-value"));

    // The trusted local channel bypasses remote admission but not owner auth.
    let (trusted_url, trusted_server) = start_gated_im_config_server(&core.state, true).await?;
    let response = http
        .get(format!("{trusted_url}/v2/im/config"))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "unauthorized");

    let response = http
        .post(format!("{trusted_url}/v2/im/config/verify"))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = http
        .get(format!("{trusted_url}/v2/im/config"))
        .bearer_auth(&owner)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["config"]["server"]["token"], "<redacted>");

    let response = http
        .get(format!("{trusted_url}/v2/local/identity"))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let identity: serde_json::Value = response.json().await?;
    assert_eq!(
        identity["coreIdentity"],
        crate::runtime::daemon::core_identity()
    );

    server.abort();
    trusted_server.abort();
    let _ = server.await;
    let _ = trusted_server.await;
    Ok(())
}

#[tokio::test]
async fn session_control_routes_are_local_owner_only_under_remote_admission() -> Result<()> {
    let core = Core::start().await?;
    core.enable(None)?;
    let (url, server) = start_gated_session_control_server(&core.state, false).await?;
    let http = reqwest::Client::builder().no_proxy().build()?;

    let info = devices::device_info(&core.direct("probe")?).await?;
    let request = ChallengeRequest::new(&CLIENT)?;
    let duplicate = serde_json::from_value(serde_json::to_value(&request)?)?;
    let challenge = {
        let mut current = mutex_lock(&core.discovery().remote.current);
        let Current {
            info: current_info,
            account,
            ..
        } = &mut *current;
        account
            .issue(request, current_info, None)
            .map_err(|status| anyhow::anyhow!("issue account challenge failed: {status}"))?
    };
    let answer = Authentication::answer(
        &duplicate,
        challenge,
        &info.host_id,
        &info.certificate,
        &KEY,
        &CLIENT,
    )?;
    let session = {
        let mut current = mutex_lock(&core.discovery().remote.current);
        let Current {
            info: current_info,
            account,
            ..
        } = &mut *current;
        account
            .authenticate(answer, current_info)
            .map_err(|status| anyhow::anyhow!("authenticate account session failed: {status}"))?
    };
    let grant = super::super::pair_device_for_test(&core.state.grants)?;

    for (method, path) in [
        (reqwest::Method::PUT, "/v2/sessions/s1/local-plugin"),
        (reqwest::Method::DELETE, "/v2/sessions/s1/local-plugin"),
        (reqwest::Method::POST, "/v2/sessions/s1/browser"),
        (reqwest::Method::POST, "/v2/sessions/s1/commands/execute"),
        (reqwest::Method::POST, "/v2/mcp/test"),
        (reqwest::Method::PATCH, "/v2/settings"),
        (reqwest::Method::POST, "/v2/mcp"),
        (reqwest::Method::POST, "/v2/plugins/install"),
        (reqwest::Method::POST, "/v2/plugins/add"),
        (reqwest::Method::POST, "/v2/plugins/trust"),
        (reqwest::Method::POST, "/v2/plugins/x/remove"),
        (reqwest::Method::POST, "/v2/models/custom"),
        (reqwest::Method::POST, "/v2/permissions"),
        (reqwest::Method::PUT, "/v2/workspaces/trust"),
        (reqwest::Method::GET, "/v2/settings"),
        (reqwest::Method::GET, "/v2/mcp"),
        (reqwest::Method::GET, "/v2/models/custom"),
        (reqwest::Method::GET, "/v2/permissions"),
        (reqwest::Method::GET, "/v2/diagnostics/queues"),
    ] {
        for token in [
            None,
            Some(session.bearer_token.as_str()),
            Some(grant.bearer_token.as_str()),
        ] {
            let mut request = http.request(method.clone(), format!("{url}{path}"));
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let response = request.json(&serde_json::json!({})).send().await?;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{method} {path} must be local-only for token {token:?}"
            );
        }
    }
    for (method, path) in [
        (reqwest::Method::GET, "/v2/workspaces/trust"),
        (reqwest::Method::POST, "/v2/plugins/x/webhook"),
    ] {
        for token in [&session.bearer_token, &grant.bearer_token] {
            let response = http
                .request(method.clone(), format!("{url}{path}"))
                .bearer_auth(token)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::OK, "{method} {path}");
        }
    }

    let owner = core.state.owner_token.to_string();
    for (method, path) in [
        (reqwest::Method::PUT, "/v2/sessions/s1/local-plugin"),
        (reqwest::Method::DELETE, "/v2/sessions/s1/local-plugin"),
        (reqwest::Method::POST, "/v2/sessions/s1/browser"),
        (reqwest::Method::POST, "/v2/sessions/s1/commands/execute"),
        (reqwest::Method::POST, "/v2/mcp/test"),
        (reqwest::Method::PATCH, "/v2/settings"),
        (reqwest::Method::POST, "/v2/mcp"),
        (reqwest::Method::POST, "/v2/plugins/install"),
        (reqwest::Method::POST, "/v2/plugins/add"),
        (reqwest::Method::POST, "/v2/plugins/trust"),
        (reqwest::Method::POST, "/v2/plugins/x/remove"),
        (reqwest::Method::POST, "/v2/models/custom"),
        (reqwest::Method::POST, "/v2/permissions"),
        (reqwest::Method::PUT, "/v2/workspaces/trust"),
        (reqwest::Method::GET, "/v2/settings"),
        (reqwest::Method::GET, "/v2/mcp"),
        (reqwest::Method::GET, "/v2/models/custom"),
        (reqwest::Method::GET, "/v2/permissions"),
        (reqwest::Method::GET, "/v2/diagnostics/queues"),
    ] {
        let response = http
            .request(method, format!("{url}{path}"))
            .bearer_auth(&owner)
            .json(&serde_json::json!({}))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }

    let (trusted_url, trusted_server) =
        start_gated_session_control_server(&core.state, true).await?;
    let response = http
        .post(format!("{trusted_url}/v2/sessions/s1/browser"))
        .json(&serde_json::json!({}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    server.abort();
    trusted_server.abort();
    let _ = server.await;
    let _ = trusted_server.await;
    Ok(())
}

#[tokio::test]
async fn actual_local_plugin_route_denies_remote_account_and_grant() -> Result<()> {
    let core = Core::start().await?;
    core.enable(None)?;
    let state = core.state.clone();
    let app = routes(
        Router::new().route(
            "/v2/sessions/{session_id}/local-plugin",
            axum::routing::put(crate::server::local_plugin::register)
                .delete(crate::server::local_plugin::unregister),
        ),
        &state,
    )
    .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    let url = format!("http://{address}");

    let info = devices::device_info(&core.direct("probe")?).await?;
    let request = ChallengeRequest::new(&CLIENT)?;
    let duplicate = serde_json::from_value(serde_json::to_value(&request)?)?;
    let challenge = {
        let mut current = mutex_lock(&core.discovery().remote.current);
        let Current {
            info: current_info,
            account,
            ..
        } = &mut *current;
        account
            .issue(request, current_info, None)
            .map_err(|status| anyhow::anyhow!("issue account challenge failed: {status}"))?
    };
    let answer = Authentication::answer(
        &duplicate,
        challenge,
        &info.host_id,
        &info.certificate,
        &KEY,
        &CLIENT,
    )?;
    let session = {
        let mut current = mutex_lock(&core.discovery().remote.current);
        let Current {
            info: current_info,
            account,
            ..
        } = &mut *current;
        account
            .authenticate(answer, current_info)
            .map_err(|status| anyhow::anyhow!("authenticate account session failed: {status}"))?
    };
    let grant = super::super::pair_device_for_test(&core.state.grants)?;
    let http = reqwest::Client::builder().no_proxy().build()?;
    let body = serde_json::json!({"pluginPath": "/tmp/not-local-plugin"});
    for token in [session.bearer_token.as_str(), grant.bearer_token.as_str()] {
        for method in [reqwest::Method::PUT, reqwest::Method::DELETE] {
            let response = http
                .request(method.clone(), format!("{url}/v2/sessions/s1/local-plugin"))
                .bearer_auth(token)
                .json(&body)
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{method} local-plugin must be rejected before the owner-only handler for remote token"
            );
        }
    }
    server.abort();
    let _ = server.await;
    Ok(())
}

async fn start_gated_session_control_server(
    state: &ServerState,
    trusted_local: bool,
) -> Result<(String, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let mut app = routes(
        Router::new()
            .route(
                "/v2/sessions/{session_id}/local-plugin",
                axum::routing::put(|| async { StatusCode::OK }).delete(|| async { StatusCode::OK }),
            )
            .route(
                "/v2/sessions/{session_id}/browser",
                post(|| async { StatusCode::OK }),
            )
            .route(
                "/v2/sessions/{session_id}/commands/execute",
                post(|| async { StatusCode::OK }),
            )
            .route("/v2/mcp/test", post(|| async { StatusCode::OK }))
            .route(
                "/v2/settings",
                axum::routing::get(|| async { StatusCode::OK }).patch(|| async { StatusCode::OK }),
            )
            .route(
                "/v2/mcp",
                axum::routing::get(|| async { StatusCode::OK }).post(|| async { StatusCode::OK }),
            )
            .route("/v2/plugins/install", post(|| async { StatusCode::OK }))
            .route("/v2/plugins/add", post(|| async { StatusCode::OK }))
            .route("/v2/plugins/trust", post(|| async { StatusCode::OK }))
            .route(
                "/v2/plugins/{plugin_id}/remove",
                post(|| async { StatusCode::OK }),
            )
            .route(
                "/v2/plugins/{plugin_id}/webhook",
                post(|| async { StatusCode::OK }),
            )
            .route(
                "/v2/models/custom",
                axum::routing::get(|| async { StatusCode::OK }).post(|| async { StatusCode::OK }),
            )
            .route(
                "/v2/permissions",
                axum::routing::get(|| async { StatusCode::OK }).post(|| async { StatusCode::OK }),
            )
            .route(
                "/v2/workspaces/trust",
                axum::routing::get(|| async { StatusCode::OK }).put(|| async { StatusCode::OK }),
            )
            .route(
                "/v2/diagnostics/queues",
                get(crate::server::diagnostics::queue_diagnostics),
            ),
        state,
    )
    .with_state(state.clone());
    if trusted_local {
        app = app.layer(Extension(crate::server::ipc::LocalChannel::TrustedUnix));
    }
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    Ok((format!("http://{address}"), server))
}

#[cfg(unix)]
#[tokio::test]
async fn trusted_local_ipc_channel_bypasses_remote_only_route_gate() -> Result<()> {
    let core = Core::start().await?;
    let daemon_file = core.dir.path().join("run").join("daemon.json");
    std::fs::create_dir_all(daemon_file.parent().unwrap())?;
    let endpoints = crate::server::ipc::PreparedEndpoints::prepare(&daemon_file);
    let endpoint_path = crate::server::ipc::local_endpoint_path_for_daemon_file(&daemon_file)?;
    let state = core.state.clone();
    let app = Router::new()
        .route(
            "/v2/im",
            get(|| async { Json(serde_json::json!({"ok": true})) }),
        )
        .route(
            "/v2/local/identity",
            get(crate::server::capabilities::local_identity),
        )
        .route(
            "/v2/capabilities",
            get(crate::server::capabilities::capabilities),
        )
        .layer(middleware::from_fn_with_state(state.clone(), admission))
        .with_state(state);
    let local = crate::server::ipc::local_server_for_serve(
        Some(endpoints),
        &core.dir.path().join("grants.sqlite"),
        true,
        app,
    )
    .expect("local IPC server");
    let mut stream = tokio::net::UnixStream::connect(&endpoint_path).await?;
    stream
        .write_all(b"GET /v2/im HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.contains("200 OK"),
        "trusted local IPC request was rejected by remote admission: {response}"
    );
    assert!(response.contains("\"ok\":true"), "{response}");

    let mut stream = tokio::net::UnixStream::connect(&endpoint_path).await?;
    stream
        .write_all(
            b"GET /v2/local/identity HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.contains("200 OK"),
        "local identity probe was rejected over trusted local IPC: {response}"
    );
    let (_, body) = response.split_once("\r\n\r\n").expect("HTTP body");
    let identity: serde_json::Value = serde_json::from_str(body)?;
    assert_eq!(
        identity["protocolVersion"],
        crate::protocol::PROTOCOL_VERSION
    );
    assert_eq!(identity["coreVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        identity["coreIdentity"],
        crate::runtime::daemon::core_identity()
    );

    let mut stream = tokio::net::UnixStream::connect(&endpoint_path).await?;
    stream
        .write_all(b"GET /v2/capabilities HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 401"),
        "trusted local IPC bypassed owner auth for capabilities: {response}"
    );

    local.shutdown().await;
    let _ = std::fs::remove_file(&daemon_file);
    Ok(())
}
