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
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};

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
        let challenge = account.issue(request, &info).unwrap();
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
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("grants.sqlite");
        let sessions = SessionManager::new(
            SessionStore::project(dir.path()),
            test_config(dir.path(), "gpt-4o-mini", ThinkingSelection::Unspecified),
        );
        let mut state = lan_state_for_test(sessions, &database)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let keys = rcgen::generate_simple_self_signed(vec!["192.168.1.25".into()])?;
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
        )?);
        discovery.refresh_account(Some("alice".into()), Some(KEY));
        state.lan_pairing = Some(discovery);
        let app = routes(Router::new().route("/v2/access", get(access_info)), &state)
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
        self.discovery().configure(
            &self.state.grants,
            Some(RemoteUpdate {
                switches: RemoteSwitches {
                    enabled: true,
                    relay: settings.is_some(),
                },
                name: "office".into(),
                settings,
            }),
        )?;
        self.discovery()
            .refresh_account(Some("alice".into()), Some(KEY));
        Ok(())
    }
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
            .set_remote_switches(RemoteSwitches::default(), "office".into(), None)
            .await
            .is_err()
    );
    let access = SocketAccess(
        mutex_lock(&core.discovery().remote.current)
            .account
            .connections
            .subscribe(),
    );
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
    )?;
    assert!(!restored.enabled());
    assert_eq!(restored.identity.host_id()?, info.host_id);
    core.enable(None)?;
    assert!(paired.access().await.is_ok());
    assert!(account.access().await.is_err());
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
