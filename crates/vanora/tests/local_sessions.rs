mod common;

use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(unix)]
use std::time::Instant;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use vanora_core::runtime::{EntryId, SessionId, SessionMetadata, SessionSnapshot, SessionStore};

const PROVIDER: &str = "headless-session-fixture";
const MODEL: &str = "fixture-model";

#[tokio::test]
async fn remote_control_starts_signed_out_and_new_sessions_use_current_host_credentials() {
    use vanora_core::protocol::provider_auth::{LoginAuthType, LoginPrompt, ProviderAuthEvent};
    use vanora_core::remote::RemotePeer;

    struct Daemon<'a>(&'a TestProject);
    impl Daemon<'_> {
        fn command(&self) -> Command {
            let mut command = self.0.binary_command();
            command
                .env("VANORA_DAEMON_FILE", self.0.0.join("daemon.json"))
                .env("AWS_EC2_METADATA_DISABLED", "true");
            command
        }
    }
    impl Drop for Daemon<'_> {
        fn drop(&mut self) {
            let _ = self.command().args(["daemon", "stop"]).output();
        }
    }

    let project = TestProject::new();
    let daemon = Daemon(&project);
    let log_path = project.0.join("daemon.log");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(&log_path, "Existing daemon log\n").expect("write daemon log");
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644))
            .expect("set the old daemon log permissions");
    }
    let rejected = daemon
        .command()
        .args([
            "remote-control",
            "start",
            "--listen",
            "127.0.0.1:0",
            "--provider",
            "anthropic",
            "--tool-dir",
        ])
        .arg(&project.0)
        .output()
        .expect("run explicit provider startup");
    assert!(
        !rejected.status.success(),
        "an explicitly selected provider must have a model"
    );
    let startup_log = project.0.join("core-start.log");
    let status = daemon
        .command()
        .args([
            "remote-control",
            "start",
            "--listen",
            "127.0.0.1:0",
            "--tool-dir",
        ])
        .arg(&project.0)
        .stdout(Stdio::null())
        .stderr(File::create(&startup_log).unwrap())
        .status()
        .expect("start remote control");
    assert!(
        status.success(),
        "daemon failed to start: {}",
        fs::read_to_string(startup_log).unwrap()
    );
    let endpoint =
        vanora_core::runtime::daemon::read_daemon_endpoint(&project.0.join("daemon.json"))
            .expect("read endpoint")
            .expect("published endpoint");
    let log = fs::read_to_string(&log_path).expect("read daemon log");
    assert!(
        !log.contains(&endpoint.token),
        "the daemon log must not contain its owner token"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&log_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // The terminal reaches its Core over the local socket.
    let socket = vanora_core::server::ipc::local_endpoint_path_for_daemon_file(
        &project.0.join("daemon.json"),
    )
    .expect("local socket path");
    let terminal = RemotePeer::local_unix(socket, &endpoint.token).expect("configure terminal");
    let owner = RemotePeer::new(&endpoint.url, endpoint.token).expect("configure Core peer");

    let model = newly_created_remote_model(&owner).await;
    assert_eq!(model["provider"], "anthropic");
    assert_eq!(model["id"], vanora_core::runtime::SIGNED_OUT_MODEL_ID);
    assert!(
        owner
            .list_sessions()
            .await
            .expect("list saved sessions")
            .is_empty()
    );

    let mut login = terminal
        .login_provider("openai", LoginAuthType::ApiKey)
        .await
        .expect("start login");
    let prompt = login.receive_event().await.expect("receive login prompt");
    let ProviderAuthEvent::Prompt {
        id,
        prompt: LoginPrompt::Secret { .. },
    } = prompt
    else {
        panic!("API key login must prompt for a masked answer");
    };
    login
        .answer(id, "host-login-test-key".to_owned())
        .await
        .expect("submit fixture key");
    let event = login.receive_event().await.expect("read login result");
    assert!(
        matches!(event, ProviderAuthEvent::LoggedIn { outcome } if outcome.provider_id == "openai")
    );

    let model = newly_created_remote_model(&owner).await;
    assert_eq!(model["provider"], "openai");
    assert_ne!(model["id"], vanora_core::runtime::SIGNED_OUT_MODEL_ID);
    assert!(
        owner
            .logout_provider("openai")
            .await
            .expect("remove fixture key")
    );

    let model = newly_created_remote_model(&owner).await;
    assert_eq!(model["id"], vanora_core::runtime::SIGNED_OUT_MODEL_ID);
}

#[test]
fn official_relay_requests_vanora_login_without_relay_environment() -> anyhow::Result<()> {
    let project = TestProject::new();
    let output = project
        .binary_command()
        .args(["remote-control", "pair", "--relay"])
        .env_remove("VANORA_RELAY_URL")
        .env_remove("VANORA_RELAY_ACCESS_TOKEN")
        .output()?;

    assert!(!output.status.success());
    let diagnostic = String::from_utf8(output.stderr)?;
    assert!(
        diagnostic.contains("sign in to your Vanora account with /login"),
        "{diagnostic}"
    );
    Ok(())
}

struct Core<'a>(&'a TestProject);

impl Core<'_> {
    fn command(&self) -> Command {
        let mut command = self.0.binary_command();
        command
            .env("VANORA_DAEMON_FILE", self.0.0.join("daemon.json"))
            .env("AWS_EC2_METADATA_DISABLED", "true");
        command
    }

    fn start_lan(
        &self,
        listen: Option<std::net::SocketAddr>,
    ) -> anyhow::Result<vanora_core::runtime::daemon::DaemonEndpoint> {
        use anyhow::{Context, ensure};

        let mut command = self.command();
        command.args(["remote-control", "start", "--lan"]);
        if let Some(address) = listen {
            command.arg("--listen").arg(address.to_string());
        }
        // The detached Core can inherit the launcher's output handles on Windows.
        // A file lets the test read the launcher's diagnostic without waiting for Core to exit.
        let startup_log = self.0.0.join("core-start.log");
        let status = command
            .arg("--tool-dir")
            .arg(&self.0.0)
            .stdout(Stdio::null())
            .stderr(fs::File::create(&startup_log)?)
            .status()?;
        ensure!(
            status.success(),
            "start Core: {}",
            fs::read_to_string(startup_log)?
        );
        vanora_core::runtime::daemon::read_daemon_endpoint(&self.0.0.join("daemon.json"))?
            .context("Core did not publish an endpoint")
    }
}

impl Drop for Core<'_> {
    fn drop(&mut self) {
        let _ = self.command().args(["daemon", "stop"]).output();
    }
}

/// `daemon start` returns once the Core has published itself, which is before it has finished
/// starting. A stop that follows at once must reach it: a Core that misses the request keeps
/// running, and with its discovery file gone nothing finds it again.
#[test]
fn a_core_can_be_stopped_as_soon_as_it_is_published() {
    let project = TestProject::new();
    let core = Core(&project);
    let discovery = project.0.join("daemon.json");
    for _ in 0..3 {
        for command in ["start", "stop"] {
            let output = core.command().args(["daemon", command]).output().unwrap();
            assert!(
                output.status.success(),
                "daemon {command}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(discovery.exists(), command == "start");
        }
    }
}

/// `daemon run` exposes the same shared Core in the foreground for OS service managers,
/// `daemon status --json` reports service state without leaking credentials, and
/// `daemon restart` replaces the foreground Core cleanly before `daemon stop` shuts it down.
#[test]
fn daemon_run_foreground_and_restart_publish_and_clean_up_discovery() {
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    let project = TestProject::new();
    let core = Core(&project);
    let discovery = project.0.join("daemon.json");
    let log_path = project.0.join("daemon.log");

    let mut foreground = ChildGuard(
        core.command()
            .args(["daemon", "run", "--log-file"])
            .arg(&log_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn foreground daemon"),
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let first_status: Value = loop {
        if let Some(exit) = foreground.0.try_wait().expect("poll foreground daemon") {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            panic!("foreground daemon exited early with {exit}: {log}");
        }
        let output = core
            .command()
            .args(["daemon", "status", "--json"])
            .output()
            .expect("run daemon status --json");
        assert!(output.status.success());
        let parsed: Value = serde_json::from_slice(&output.stdout).expect("parse status JSON");
        if parsed["running"] == json!(true) {
            break parsed;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "foreground daemon did not publish discovery file in time; log: {}",
            fs::read_to_string(&log_path).unwrap_or_default()
        );
        std::thread::yield_now();
    };

    let first_pid = first_status["pid"].as_u64().expect("foreground PID") as u32;
    assert_eq!(first_pid, foreground.0.id());
    assert_eq!(first_status["service"]["enabled"], json!(false));
    let first_endpoint = vanora_core::runtime::daemon::read_daemon_endpoint(&discovery)
        .expect("read foreground endpoint")
        .expect("published foreground endpoint");
    let log = fs::read_to_string(&log_path).expect("read daemon log");
    assert!(
        !log.contains(&first_endpoint.token),
        "the foreground daemon log must not contain its owner token"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&log_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let restart = core
        .command()
        .args(["daemon", "restart"])
        .output()
        .expect("run daemon restart");
    assert!(
        restart.status.success(),
        "daemon restart failed: {}",
        String::from_utf8_lossy(&restart.stderr)
    );
    let foreground_exit = foreground
        .0
        .wait()
        .expect("wait for replaced foreground daemon");
    assert!(
        foreground_exit.success(),
        "replaced foreground daemon should exit cleanly with 0, got {foreground_exit}"
    );

    let restarted = vanora_core::runtime::daemon::read_daemon_endpoint(&discovery)
        .expect("read restarted endpoint")
        .expect("published restarted endpoint");
    assert_ne!(restarted.pid, first_pid);

    let stop = core
        .command()
        .args(["daemon", "stop"])
        .output()
        .expect("run daemon stop");
    assert!(
        stop.status.success(),
        "daemon stop failed: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(!discovery.exists());
}

// Unlike the foreground bridge tests this drives the detached Core across process restarts.
#[tokio::test]
async fn daemon_restores_only_enabled_managed_accounts_and_reloads_one_at_a_time()
-> anyhow::Result<()> {
    use anyhow::Context;
    use std::net::TcpListener;
    use vanora_core::im::setup::{self, SecretStorage, SetupPlan};
    use vanora_core::remote::RemotePeer;

    let project = TestProject::new();
    let core = Core(&project);
    let config = project.1.join(".vanora/im.json");
    let start = || -> anyhow::Result<RemotePeer> {
        let output = core.command().args(["daemon", "start"]).output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let endpoint =
            vanora_core::runtime::daemon::read_daemon_endpoint(&project.0.join("daemon.json"))?
                .context("no daemon endpoint")?;
        RemotePeer::with_core_pairing_certificate(
            &endpoint.url,
            endpoint.token,
            &common::core_certificate(&project.0.join("daemon.json.lan.pem"))?,
        )
    };
    let peer = start()?;
    assert!(peer.im_accounts(false).await?.is_empty());
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let mut plan = SetupPlan {
        platform: setup::platform("feishu").unwrap(),
        values: [
            ("FEISHU_APP_ID", "cli_local".to_owned()),
            ("FEISHU_APP_SECRET", "test-secret".to_owned()),
            ("FEISHU_VERIFICATION_TOKEN", "verify".to_owned()),
            ("FEISHU_LISTEN", address.to_string()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect(),
        learned: Default::default(),
        owners: vec!["feishu:local".into()],
        storage: SecretStorage::ConfigFile,
    };
    setup::save_managed(&config, &plan)?;
    // A busy callback port is an account error. It must not kill the Core.
    assert!(peer.im_accounts(true).await?["feishu"].starts_with("Error"));
    drop(listener);
    assert_eq!(peer.im_accounts(true).await?["feishu"], "Connected");
    let url = format!("http://{address}/feishu/event");
    let client = reqwest::Client::new();
    let verify = |token: &str| {
        client
            .post(&url)
            .json(&json!({"type":"url_verification", "challenge":"abc", "token":token}))
            .send()
    };
    assert!(verify("verify").await?.status().is_success());
    plan.values
        .insert("FEISHU_VERIFICATION_TOKEN".into(), "updated".into());
    setup::save_managed(&config, &plan)?;
    peer.im_accounts(true).await?;
    assert_eq!(verify("verify").await?.status(), 401);
    assert!(verify("updated").await?.status().is_success());
    // An ordinary manually configured account is left alone until explicitly enabled.
    let mut file: Value = serde_json::from_slice(&fs::read(&config)?)?;
    file["channels"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"telegram", "adapter":"telegram", "inheritEnv":false}));
    file["owners"]
        .as_array_mut()
        .unwrap()
        .push(json!("telegram:42"));
    fs::write(&config, serde_json::to_vec(&file)?)?;
    assert_eq!(peer.im_accounts(true).await?.len(), 1);
    setup::set_managed_enabled(&config, "telegram", true)?;
    let accounts = peer.im_accounts(true).await?;
    assert!(accounts["telegram"].starts_with("Error"));
    assert_eq!(accounts["feishu"], "Connected");
    setup::set_managed_enabled(&config, "telegram", false)?;
    assert!(core.command().args(["daemon", "stop"]).status()?.success());
    let restarted = start()?;
    let accounts = restarted.im_accounts(false).await?;
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts["feishu"], "Connected");
    setup::set_managed_enabled(&config, "feishu", false)?;
    assert!(restarted.im_accounts(true).await?.is_empty());
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
    restarted.list_sessions().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires local multicast and two active private addresses with port 7717 available"]
async fn lan_remote_default_pairs_once_across_multiple_interfaces() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use std::net::SocketAddr;
    use vanora_core::client::{LanInvitation, RemoteServerClient};

    let project = TestProject::new();
    let core = Core(&project);
    // The shared Core stays on loopback and opens its LAN listeners for Remote.
    let endpoint = core.start_lan(None)?;
    let invitation = LanInvitation::decode(&successful_stdout(
        core.command().args(["remote-control", "pair"]).output()?,
    ))?;
    let admin = RemoteServerClient::with_lan_certificate(
        &endpoint.url,
        &endpoint.token,
        &invitation.certificate,
    )?;
    let lan = admin.lan_listeners().await?;
    let (primary, additional) = lan.split_first().context("Remote opened no LAN listener")?;
    let primary = *primary;
    let status = successful_stdout(core.command().args(["remote-control", "status"]).output()?);
    assert!(status.contains(&endpoint.url));
    for address in &lan {
        assert!(status.contains(&format!("lan: https://{address}")));
    }
    assert_eq!(invitation.url, format!("https://{primary}"));
    let pairing = admin
        .create_lan_pairing_invitation_on(
            invitation.name,
            format!("https://{primary}"),
            invitation.certificate,
            additional,
        )
        .await?;
    let link = |address: SocketAddr| {
        format!(
            "VANORA-LAN:{}:{}:{}",
            address.ip(),
            address.port(),
            pairing.pairing_code
        )
    };
    let first = LanInvitation::from_pairing_input(&link(primary)).await?;
    let discovered = pairing.pairing_code.discover_invitation().await?;
    ensure!(discovered.code == first.code && discovered.certificate == first.certificate);
    let mut other = None;
    for interface in if_addrs::get_if_addrs()? {
        let ip = interface.ip();
        if !interface.is_oper_up()
            || !vanora_core::protocol::lan::is_lan_ip(ip)
            || ip == primary.ip()
        {
            continue;
        }
        let address = SocketAddr::new(ip, primary.port());
        assert!(additional.contains(&address));
        let invite = LanInvitation::from_pairing_input(&link(address))
            .await
            .with_context(|| format!("fetch invitation from {address}"))?;
        ensure!(invite.url == format!("https://{address}"));
        ensure!(invite.code == first.code && invite.certificate == first.certificate);
        other = Some(invite);
    }
    let credentials = other
        .context("test needs a second LAN address")?
        .pair("phone".into())
        .await?;
    credentials.client()?.access().await?;
    assert!(first.pair("second phone".into()).await.is_err());
    assert!(
        LanInvitation::from_pairing_input(&link(primary))
            .await
            .is_err()
    );
    assert_eq!(admin.list_lan_devices().await?.len(), 1);
    let narrowed = core
        .command()
        .args(["remote-control", "start", "--listen", &primary.to_string()])
        .output()?;
    assert!(!narrowed.status.success());
    assert!(String::from_utf8(narrowed.stderr)?.contains("vanora daemon stop"));
    Ok(())
}

/// Turning Remote on and off changes only the running shared Core's
/// listeners, so the terminals and runs using it carry on. Binding a private
/// address asks a Windows or macOS user for firewall permission, so this runs
/// on Linux, where CI runs the integration tests.
#[cfg(target_os = "linux")]
#[test]
fn remote_turns_on_and_off_in_the_running_shared_core() -> anyhow::Result<()> {
    use anyhow::Context;

    let ip = vanora_core::remote::options::default_lan_addresses()
        .context("test needs an active private address")?[0]
        .ip();
    let project = TestProject::new();
    let core = Core(&project);
    // Port 0 keeps the test off the default LAN port.
    let settings = project.1.join(".vanora");
    fs::create_dir_all(&settings)?;
    fs::write(
        settings.join("settings.json"),
        json!({"remote": {"listen": format!("{ip}:0")}}).to_string(),
    )?;
    let endpoint = || {
        vanora_core::runtime::daemon::read_daemon_endpoint(&project.0.join("daemon.json"))?
            .context("the shared Core published no endpoint")
    };
    let status = || -> anyhow::Result<Vec<String>> {
        let output = core.command().args(["remote-control", "status"]).output()?;
        Ok(successful_stdout(output)
            .lines()
            .map(str::to_owned)
            .collect())
    };

    successful_stdout(core.command().args(["daemon", "start"]).output()?);
    let started = endpoint()?;
    let url = reqwest::Url::parse(&started.url)?;
    assert_eq!((url.scheme(), url.host_str()), ("https", Some("127.0.0.1")));
    // Nobody turned Remote on yet, so nothing is open to the network.
    let fresh = status()?;
    assert!(
        !fresh.iter().any(|line| line.starts_with("lan:")),
        "{fresh:?}"
    );

    successful_stdout(core.command().args(["remote-control", "start"]).output()?);
    let on = status()?;
    assert!(on.iter().any(|line| line == "remote: true"), "{on:?}");
    let lan = format!("lan: https://{ip}:");
    assert!(on.iter().any(|line| line.starts_with(&lan)), "{on:?}");
    assert_eq!(endpoint()?.pid, started.pid);

    // Desktop asks the Core for a code over the local socket and only shows
    // it. A device that scans the link pairs with it, and then it is used up.
    tokio::runtime::Runtime::new()?.block_on(async {
        use vanora_core::remote::{LanInvitation, LanPairingCode, RemotePeer};

        let socket = vanora_core::server::ipc::local_endpoint_path_for_daemon_file(
            &project.0.join("daemon.json"),
        )?;
        let owner = RemotePeer::local_unix(socket, endpoint()?.token)?;
        let invitation = owner.create_lan_invitation().await?;
        let code = LanPairingCode::parse(&invitation.code)?;
        assert!(owner.pairing_code_active(&code).await?);
        let link = invitation.qr_text.context("no link to scan")?;
        let phone = LanInvitation::from_pairing_input(&link)
            .await?
            .pair("phone".into())
            .await?;
        phone.client()?.access().await?;
        assert!(!owner.pairing_code_active(&code).await?);
        anyhow::Ok(())
    })?;

    successful_stdout(core.command().args(["remote-control", "stop"]).output()?);
    let off = status()?;
    assert!(off.iter().any(|line| line == "remote: false"), "{off:?}");
    assert!(!off.iter().any(|line| line.starts_with("lan:")), "{off:?}");
    assert_eq!(endpoint()?.pid, started.pid);
    Ok(())
}

/// A terminal launched with options that configure a whole Core, such as
/// `--base-url` and `--api-key`, still uses the running shared Core: the Core
/// configures each conversation the terminal opens from them.
#[tokio::test]
async fn whole_core_options_configure_a_conversation_in_the_running_core() -> anyhow::Result<()> {
    use anyhow::Context;
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use vanora_core::protocol::{RpcCommand, RpcInputRecord};

    let project = TestProject::new();
    let core = Core(&project);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let base = format!("http://{}/v1", listener.local_addr()?);
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, Json(request): Json<Value>| async move {
            let authorization = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let _ = requests.send((authorization, request));
            (
                [("content-type", "text/event-stream")],
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    // The Core's own configuration of this provider has another key and an
    // unreachable address, so only the launch options reach the fixture.
    let models = project.write_model_config_at("http://127.0.0.1:9/v1");
    let status = core
        .command()
        .env("VANORA_MODELS_PATH", &models)
        .args([
            "remote-control",
            "start",
            "--listen",
            "127.0.0.1:0",
            "--tool-dir",
        ])
        .arg(&project.0)
        .stdout(Stdio::null())
        .status()?;
    assert!(status.success(), "the Core did not start");
    let endpoint =
        vanora_core::runtime::daemon::read_daemon_endpoint(&project.0.join("daemon.json"))?
            .context("the Core published no endpoint")?;
    let owner = vanora_core::remote::RemotePeer::new(&endpoint.url, endpoint.token)?;

    let launch = [
        "--provider",
        PROVIDER,
        "--model",
        MODEL,
        "--base-url",
        &base,
        "--api-key",
        "launch-key",
    ]
    .map(str::to_owned);
    let session = owner
        .create_workspace_session_with_launch(&project.0.to_string_lossy(), &launch)
        .await?;
    let (mut writer, _reader) = owner.connect_session(&session).await?.into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some("prompt".to_owned()),
            message: "hello".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await?;
    let (authorization, request) = tokio::time::timeout(Duration::from_secs(30), received.recv())
        .await
        .context("the conversation never reached the launch options' address")?
        .context("the model fixture stopped")?;
    assert_eq!(authorization.as_deref(), Some("Bearer launch-key"));
    assert_eq!(request["model"], MODEL);
    server.abort();
    Ok(())
}

// A Core renews the sign-in of a conversation that it opens. The terminal needs a conversation to
// offer `/login`, so a sign-in that has ended must not keep it from opening one.
#[tokio::test]
async fn a_conversation_opens_although_its_sign_in_has_ended() -> anyhow::Result<()> {
    use anyhow::Context;
    use axum::{Router, http::StatusCode, routing::post};
    use vanora_core::protocol::{RpcCommand, RpcInputRecord};

    let project = TestProject::new();
    let core = Core(&project);
    let user = project.1.join(".vanora");
    fs::create_dir_all(&user)?;
    fs::write(
        user.join("auth.json"),
        json!({"anthropic": {
            "type": "oauth", "access": "ended-access", "refresh": "ended-refresh", "expires": 1
        }})
        .to_string(),
    )?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let token_url = format!("http://{}/token", listener.local_addr()?);
    let refusal = || async { (StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant"}"#) };
    let app = Router::new().route("/token", post(refusal));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let status = core
        .command()
        .env("ANTHROPIC_OAUTH_TOKEN_URL", &token_url)
        .args([
            "remote-control",
            "start",
            "--listen",
            "127.0.0.1:0",
            "--tool-dir",
        ])
        .arg(&project.0)
        .stdout(Stdio::null())
        .status()?;
    assert!(status.success(), "the Core did not start");
    let endpoint =
        vanora_core::runtime::daemon::read_daemon_endpoint(&project.0.join("daemon.json"))?
            .context("the Core published no endpoint")?;
    let owner = vanora_core::remote::RemotePeer::new(&endpoint.url, endpoint.token)?;
    let folder = project.0.to_string_lossy();

    let session = owner.create_workspace_session(&folder).await?;
    let (mut writer, mut reader) = owner.connect_session(&session).await?.into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some("prompt".to_owned()),
            message: "hello".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await?;
    // The request that needs the sign-in says what is wrong with it.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let record = reader
                .receive_record()
                .await?
                .context("the session ended")?;
            if serde_json::to_string(&record)?.contains("invalid_grant") {
                return anyhow::Ok(());
            }
        }
    })
    .await
    .context("the prompt did not fail with the reason")??;

    // What really keeps a conversation from opening is named as well.
    let launch = ["--provider", "nobody"].map(str::to_owned);
    let error = owner
        .create_workspace_session_with_launch(&folder, &launch)
        .await
        .expect_err("there is no such provider");
    assert!(format!("{error:#}").contains("nobody"), "{error:#}");
    server.abort();
    Ok(())
}

#[tokio::test]
#[ignore = "requires a private network interface"]
async fn lan_remote_disable_keeps_core_and_pairings_for_reenable() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use data_encoding::HEXLOWER;
    use ring::signature::{ED25519, UnparsedPublicKey};
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    use sha2::{Digest, Sha256};
    use vanora_core::client::{
        LanInvitation, RemoteGrantPermission, RemoteServerClient, RemoteServerHttpError,
    };
    use vanora_core::protocol::lan::{PairingRequest, PairingResponse};

    #[track_caller]
    fn assert_disabled<T>(result: anyhow::Result<T>) {
        let Err(error) = result else {
            panic!("remote request succeeded after disabling Remote");
        };
        assert!(
            matches!(
                error
                    .downcast_ref::<RemoteServerHttpError>()
                    .map(RemoteServerHttpError::status),
                Some(403 | 404)
            ),
            "unexpected response while Remote was off: {error:#}"
        );
    }

    let ip = if_addrs::get_if_addrs()?
        .into_iter()
        .find(|item| item.is_oper_up() && vanora_core::protocol::lan::is_direct_ip(item.ip()))
        .context("test needs an active interface with a private IP")?
        .ip();
    let project = TestProject::new();
    let core = Core(&project);
    let endpoint = core.start_lan(Some(std::net::SocketAddr::new(ip, 0)))?;
    assert!(endpoint.additional_lan_addresses.is_empty());
    let url = reqwest::Url::parse(&endpoint.url)?;
    assert_eq!(url.scheme(), "https");
    let port = url.port_or_known_default().context("missing LAN port")?;
    assert_ne!(port, 0);
    assert_eq!(
        url.socket_addrs(|| None)?,
        [std::net::SocketAddr::new(ip, port)]
    );
    let invite = || {
        LanInvitation::decode(&successful_stdout(
            core.command().args(["remote-control", "pair"]).output()?,
        ))
    };
    let first = invite()?;
    assert_eq!(reqwest::Url::parse(&first.url)?, url);
    let certificate = CertificateDer::from_pem_slice(first.certificate.as_bytes())?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .tls_built_in_root_certs(false)
        .add_root_certificate(reqwest::Certificate::from_der(&certificate)?)
        .timeout(Duration::from_secs(5))
        .build()?;
    let device_url = url.join("/v2/remote/device")?;
    let response = http.get(device_url.clone()).send().await?;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let info: Value = response.json().await?;
    assert_eq!(info["name"], first.name);
    assert_eq!(info["certificate"], first.certificate);
    assert!(info.get("relayUrl").is_some_and(Value::is_null));
    let public_key = STANDARD.decode(info["hostPublicKey"].as_str().context("hostPublicKey")?)?;
    let host_id = HEXLOWER.encode(&Sha256::digest(&public_key));
    assert_eq!(info["hostId"], host_id);
    let cert_hash = HEXLOWER.encode(&Sha256::digest(&certificate));
    let transcript = format!("vanora-device-v1\n{host_id}\n{}\n{cert_hash}\n", first.name);
    let signature = STANDARD.decode(info["signature"].as_str().context("signature")?)?;
    ensure!(
        UnparsedPublicKey::new(&ED25519, public_key)
            .verify(transcript.as_bytes(), &signature)
            .is_ok(),
        "invalid LAN device signature"
    );

    let owner = RemoteServerClient::with_lan_certificate(
        &endpoint.url,
        endpoint.token.as_str(),
        &first.certificate,
    )?;
    let controller: PairingResponse = http
        .post(url.join("/v2/lan/pair")?)
        .bearer_auth(&first.code)
        .json(&PairingRequest {
            device_name: "controller".into(),
        })
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let credentials = invite()?.pair("second device".into()).await?;
    let paired = credentials.client()?;
    let paired_identity = paired.access().await?.participant_id();
    assert!(paired_identity.starts_with("paired:"));
    let session = paired.create_session().await?;
    let (_writer, mut reader) = paired.connect_session(&session).await?.into_parts();
    let grant = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await?;
    let viewer = RemoteServerClient::with_lan_certificate(
        &endpoint.url,
        grant.bearer_token,
        &first.certificate,
    )?;
    assert!(viewer.access().await?.is_view_only());
    let pending = invite()?;

    let response = http
        .post(url.join("/v2/remote/disable")?)
        .bearer_auth(&controller.bearer_token)
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    tokio::time::timeout(Duration::from_secs(5), async {
        while reader.receive_record().await?.is_some() {}
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Remote left an attached LAN session connected")??;
    for request in [
        http.get(device_url.clone()),
        http.get(url.join("/v2/access")?)
            .bearer_auth(&controller.bearer_token),
    ] {
        let status = request.send().await?.status();
        assert!(matches!(status.as_u16(), 403 | 404), "{status}");
    }
    assert_disabled(paired.list_sessions().await);
    assert_disabled(paired.connect_session(&session).await);
    assert_disabled(viewer.access().await);
    assert_disabled(pending.pair("late device".into()).await);
    assert!(owner.access().await?.is_owner());
    assert_eq!(owner.list_lan_devices().await?.len(), 2);
    let status = successful_stdout(core.command().args(["remote-control", "status"]).output()?);
    assert!(status.lines().any(|line| line == "remote: false"));

    let reopened = core.start_lan(None)?;
    assert_eq!(reopened.pid, endpoint.pid);
    let restored: Value = http
        .get(device_url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(restored["hostId"], host_id);
    let controller = RemoteServerClient::with_lan_certificate(
        &endpoint.url,
        controller.bearer_token,
        &first.certificate,
    )?;
    controller.list_sessions().await?;
    let reconnected = credentials.client()?;
    assert_eq!(
        reconnected.access().await?.participant_id(),
        paired_identity
    );
    reconnected.connect_session(&session).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires VANORA_TEST_RELAY_BIN and a private network interface"]
async fn direct_and_relay_pairing_share_core_behavior() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use vanora_core::client::{
        LanHostCredentials, LanInvitation, RemoteServerClient, RemoteServerHttpError,
        relay::{RelayHostCredentials, RelayPairingCode, RelaySettings},
    };

    const RELAY_TOKEN: &str = "relay-fixture-only-0123456789abcdef0123456789abcdef";
    const CORE_HOSTNAME: &str = "fixture-core";
    #[derive(Clone, Copy)]
    enum Route {
        Direct,
        Relay,
    }
    enum Paired {
        Direct(LanHostCredentials),
        Relay(RelayHostCredentials),
    }
    impl Route {
        async fn pair(
            self,
            link: &str,
            settings: &RelaySettings,
            device: &str,
            core: &Core<'_>,
            approve: bool,
        ) -> anyhow::Result<Paired> {
            match self {
                Self::Direct => {
                    let invite = LanInvitation::decode(link)?;
                    assert_eq!(invite.name, CORE_HOSTNAME);
                    Ok(Paired::Direct(invite.pair(device.into()).await?))
                }
                Self::Relay => {
                    let endpoint = vanora_core::runtime::daemon::read_daemon_endpoint(
                        &core.0.0.join("daemon.json"),
                    )?
                    .context("missing Core endpoint")?;
                    let address = reqwest::Url::parse(&endpoint.url)?.socket_addrs(|| None)?[0];
                    let qr = format!("VANORA-LAN:{}:{}:{link}", address.ip(), address.port());
                    let cached = LanInvitation::from_pairing_input(&qr).await;
                    let pairing =
                        RelayPairingCode::parse(link)?.pair(settings, device.into(), || {
                            Box::pin(async {
                                anyhow::bail!("static Relay must not resolve an account token")
                            })
                        });
                    tokio::pin!(pairing);
                    let (name, paired) = tokio::select! {
                        result = &mut pairing => result?,
                        decision = Self::answer_request(core, device, approve, &qr, cached) => {
                            decision?;
                            pairing.await?
                        }
                    };
                    assert_eq!(name, CORE_HOSTNAME);
                    Ok(Paired::Relay(paired))
                }
            }
        }

        async fn answer_request(
            core: &Core<'_>,
            device: &str,
            approve: bool,
            qr: &str,
            cached: anyhow::Result<LanInvitation>,
        ) -> anyhow::Result<()> {
            let id = tokio::time::timeout(Duration::from_secs(12), async {
                loop {
                    let mut command = core.command();
                    command.args(["remote-control", "pending"]);
                    let output = tokio::process::Command::from(command)
                        .kill_on_drop(true)
                        .output()
                        .await?;
                    ensure!(
                        output.status.success(),
                        "list pending Relay request: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    if let Some(line) = String::from_utf8(output.stdout)?.lines().next() {
                        let (id, remainder) =
                            line.split_once("  ").context("missing request id")?;
                        let (name, fingerprint) = remainder
                            .rsplit_once("  ")
                            .context("missing device fingerprint")?;
                        assert_eq!(name, device);
                        assert_eq!(fingerprint.len(), 64);
                        let devices = core
                            .command()
                            .args(["remote-control", "devices"])
                            .output()?;
                        ensure!(devices.status.success(), "list paired devices");
                        assert!(!String::from_utf8(devices.stdout)?.contains(device));
                        return Ok::<_, anyhow::Error>(id.to_owned());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .context("wait for host-local approval request")??;
            // A second phone may already have downloaded the LAN invitation when
            // the first phone reaches the approval prompt through Relay.
            assert!(LanInvitation::from_pairing_input(qr).await.is_err());
            let error = cached?
                .pair("second phone".into())
                .await
                .err()
                .context("LAN paired a second phone while Relay approval was pending")?;
            assert_eq!(
                error
                    .downcast_ref::<RemoteServerHttpError>()
                    .map(RemoteServerHttpError::status),
                Some(401)
            );
            let command = if approve { "approve" } else { "decline" };
            let output = core
                .command()
                .args(["remote-control", command, &id])
                .output()?;
            ensure!(
                output.status.success(),
                "respond to Relay request: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        }
    }
    impl Paired {
        fn client(&self, settings: &RelaySettings) -> anyhow::Result<RemoteServerClient> {
            match self {
                Self::Direct(credentials) => credentials.client(),
                Self::Relay(credentials) => credentials.client(settings, || {
                    Box::pin(async {
                        anyhow::bail!("static Relay must not resolve an account token")
                    })
                }),
            }
        }
    }

    let relay_bin = std::env::var_os("VANORA_TEST_RELAY_BIN")
        .context("set VANORA_TEST_RELAY_BIN to the vanora-relay executable")?;
    let bind = std::net::TcpListener::bind("127.0.0.1:0")?;
    let relay_address = bind.local_addr()?;
    drop(bind);
    let project = TestProject::new();
    let executable = project
        .0
        .join(format!("vanora-relay{}", std::env::consts::EXE_SUFFIX));
    fs::copy(relay_bin, &executable)?;
    let mut relay = tokio::process::Command::new(executable)
        .current_dir(&project.0)
        .arg("--listen")
        .arg(relay_address.to_string())
        .env("VANORA_RELAY_ACCESS_TOKEN", RELAY_TOKEN)
        .env(
            "VANORA_RELAY_DEVICE_DATABASE",
            project.0.join("relay.sqlite"),
        )
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let probe = reqwest::Client::builder().no_proxy().build()?;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !probe
            .get(format!("http://{relay_address}/ready"))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("wait for Relay readiness")?;

    let core = Core(&project);
    let interfaces = if_addrs::get_if_addrs()?;
    let interface = interfaces
        .iter()
        .find(|item| item.is_oper_up() && vanora_core::protocol::lan::is_direct_ip(item.ip()))
        .context("test needs an active interface with a private IP")?;
    #[cfg(windows)]
    let interface_id = &interface.adapter_name;
    #[cfg(not(windows))]
    let interface_id = &interface.name;
    let relay_url = format!("ws://{relay_address}");
    let config = project.1.join(".vanora");
    fs::create_dir_all(&config)?;
    fs::write(
        config.join("remote.json"),
        serde_json::to_vec(
            &json!({"relay_url": relay_url, "hostname": CORE_HOSTNAME, "listen": {"interface": interface_id, "port": 0}}),
        )?,
    )?;
    let endpoint = core.start_lan(None)?;
    let url = reqwest::Url::parse(&endpoint.url)?;
    let actual = match url.host() {
        Some(url::Host::Ipv4(ip)) => std::net::IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => std::net::IpAddr::V6(ip),
        _ => anyhow::bail!("Core did not publish a listen IP address"),
    };
    assert!(
        interfaces
            .iter()
            .any(|item| item.name == interface.name && item.ip() == actual)
    );
    let settings = RelaySettings::new(&relay_url, RELAY_TOKEN.into())?;
    let enable_relay = || -> anyhow::Result<()> {
        let output = core
            .command()
            .args(["remote-control", "start", "--relay"])
            .env("VANORA_RELAY_ACCESS_TOKEN", RELAY_TOKEN)
            .output()?;
        successful_stdout(output);
        Ok(())
    };
    let issue = || -> anyhow::Result<String> {
        let output = core
            .command()
            .args(["remote-control", "pair"])
            .env("VANORA_RELAY_ACCESS_TOKEN", RELAY_TOKEN)
            .output()?;
        ensure!(
            output.status.success(),
            "create invitation: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    };
    let revoke = |name: &str| -> anyhow::Result<()> {
        let inventory = core
            .command()
            .args(["remote-control", "devices"])
            .output()?;
        ensure!(inventory.status.success(), "list Core devices");
        let inventory = String::from_utf8(inventory.stdout)?;
        let (id, _) = inventory
            .lines()
            .filter_map(|line| line.split_once("  "))
            .find(|(_, device)| *device == name)
            .context("device missing from Core")?;
        let output = core
            .command()
            .args(["remote-control", "revoke", id])
            .output()?;
        ensure!(output.status.success(), "revoke Core device");
        Ok(())
    };
    let expired = |error: anyhow::Error| {
        assert_eq!(
            error
                .downcast_ref::<RemoteServerHttpError>()
                .map(RemoteServerHttpError::status),
            Some(401)
        );
    };

    let mut clients = Vec::new();
    enable_relay()?;
    let old_code = issue()?;
    let denied_code = issue()?;
    assert_ne!(old_code, denied_code);
    assert!(RelayPairingCode::parse("VANORA-RELAY:old-invitation").is_err());
    for (code, expected, approve) in [
        (&old_code, "Pairing code is unavailable", true),
        (&denied_code, "host declined", false),
        (&denied_code, "Pairing code is unavailable", true),
    ] {
        let error = Route::Relay
            .pair(code, &settings, "declined fixture", &core, approve)
            .await
            .err()
            .context("replaced or denied code paired a device")?;
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    }
    let qr_payload = |code: &str| {
        format!(
            "VANORA-LAN:{actual}:{}:{}",
            url.port_or_known_default().unwrap(),
            code.replace('-', "")
        )
    };
    assert!(
        LanInvitation::from_pairing_input(&qr_payload(&denied_code))
            .await
            .is_err()
    );
    let shared_code = issue()?;
    let controller = TestProject::new();
    let mut pair_with = controller
        .binary_command()
        .args(["remote-control", "pair-with", "--name", "lan-controller"])
        .env_remove("VANORA_RELAY_URL")
        .env_remove("VANORA_RELAY_ACCESS_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    std::io::Write::write_all(
        &mut pair_with.stdin.take().unwrap(),
        qr_payload(&shared_code).as_bytes(),
    )?;
    let output = pair_with.wait_with_output()?;
    ensure!(
        output.status.success(),
        "pair-with QR: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let devices: Value =
        serde_json::from_slice(&fs::read(controller.1.join(".vanora/devices.json"))?)?;
    let manual = devices["manual"]
        .as_object()
        .context("no local pairing was saved")?;
    assert_eq!(manual.len(), 1);
    let (host_id, record) = manual.iter().next().unwrap();
    assert_eq!(record["device"]["host_id"], *host_id);
    assert_eq!(record["device"]["relay_url"], settings.url());
    assert_eq!(String::from_utf8(output.stdout)?.trim(), CORE_HOSTNAME);
    assert!(
        record["bearer_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
    );
    let reused = Route::Relay
        .pair(&shared_code, &settings, "duplicate", &core, true)
        .await;
    assert!(
        reused.is_err(),
        "LAN redemption did not consume the Relay code"
    );
    revoke("lan-controller")?;
    for (route, device) in [
        (Route::Direct, "direct fixture"),
        (Route::Relay, "relay fixture"),
    ] {
        match route {
            Route::Direct => {
                core.start_lan(None)?;
            }
            Route::Relay => enable_relay()?,
        }
        let link = issue()?;
        assert!(!link.contains(RELAY_TOKEN));
        let paired = route.pair(&link, &settings, device, &core, true).await?;
        let reuse = route
            .pair(&link, &settings, device, &core, true)
            .await
            .err()
            .context("invitation was reusable")?;
        match route {
            Route::Direct => {
                expired(reuse);
                let expired_link = issue()?;
                rusqlite::Connection::open(vanora_core::runtime::storage::state_path(&config))?
                    .execute("UPDATE lan_invitation SET expires_ms = 0", [])?;
                expired(
                    route
                        .pair(&expired_link, &settings, device, &core, true)
                        .await
                        .err()
                        .context("expired invitation worked")?,
                );
            }
            Route::Relay => {
                assert_eq!(link.len(), 24);
                assert_eq!(link.split('-').count(), 5);
                assert!(
                    format!("{reuse:#}").contains("Pairing code is unavailable"),
                    "{reuse:#}"
                );
            }
        }

        let client = paired.client(&settings)?;
        assert_eq!(
            Path::new(&client.host_workspace(None).await?.path).canonicalize()?,
            project.0.canonicalize()?
        );
        assert_eq!(
            newly_created_remote_model(&client).await["id"],
            vanora_core::runtime::SIGNED_OUT_MODEL_ID
        );
        clients.push((paired, device));
    }

    let (wan, wan_name) = clients.pop().context("missing Relay credentials")?;
    wan.client(&settings)?
        .disable_remote()
        .await
        .context("receive the 204 response over static Relay")?;
    assert!(wan.client(&settings)?.access().await.is_err());
    enable_relay()?;
    wan.client(&settings)?
        .access()
        .await
        .context("restore the same manual pairing after remote shutdown")?;
    revoke(wan_name)?;
    let rejected = wan
        .client(&settings)?
        .list_sessions()
        .await
        .err()
        .context("revoked Relay credentials worked")?;
    assert!(
        rejected.downcast_ref::<RemoteServerHttpError>().is_none(),
        "Relay should close a revoked device's tunnel before forwarding HTTP: {rejected:#}"
    );

    relay.kill().await?;
    let (lan, lan_name) = clients.pop().context("missing direct credentials")?;
    let direct = lan.client(&settings)?;
    assert_eq!(
        newly_created_remote_model(&direct).await["id"],
        vanora_core::runtime::SIGNED_OUT_MODEL_ID
    );
    revoke(lan_name)?;
    expired(
        direct
            .list_sessions()
            .await
            .err()
            .context("revoked direct credentials worked")?,
    );
    assert_eq!(
        vanora_core::runtime::daemon::read_daemon_endpoint(&project.0.join("daemon.json"))?
            .context("Core disappeared")?
            .pid,
        endpoint.pid,
        "both paths use one Core"
    );
    Ok(())
}

async fn newly_created_remote_model(owner: &vanora_core::remote::RemotePeer) -> Value {
    use vanora_core::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord};

    let id = owner
        .create_session()
        .await
        .expect("create a remote session");
    let (mut writer, mut reader) = owner
        .connect_session(&id)
        .await
        .expect("connect to the session")
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some("model-state".to_owned()),
        }))
        .await
        .expect("request model state");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let record = reader
                .receive_record()
                .await
                .expect("read model state")
                .expect("session still connected");
            if let RpcOutputRecord::Response(response) = record
                && response.id.as_deref() == Some("model-state")
            {
                assert!(response.success, "state request failed");
                return response.data.expect("state result")["model"].clone();
            }
        }
    })
    .await
    .expect("wait for model state")
}

#[test]
fn lists_saved_sessions_without_provider_configuration() {
    let project = TestProject::new();
    let store = project.store();

    assert!(successful_stdout(project.offline_output(&["--list-sessions"])).is_empty());
    assert!(!store.sessions_dir().exists());

    let named = create_session(&store, Some("Review <draft>"));
    let leaf = append_message(&store, named.id, "saved message");
    let unnamed = create_session(&store, None);
    let output = successful_stdout(project.offline_output(&["--list-sessions"]));
    let mut sessions: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON session summary per line"))
        .collect();
    sessions.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    let named_summary = sessions
        .iter()
        .find(|session| session["id"] == json!(named.id))
        .expect("named session summary");
    assert_eq!(named_summary["name"], "Review <draft>");
    assert_eq!(named_summary["createdAtMs"], named.created_at_ms);
    assert_eq!(named_summary["entryCount"], 1);
    assert_eq!(named_summary["activeLeaf"], json!(leaf));
    assert_eq!(named_summary["cwd"], Value::Null);
    assert_eq!(named_summary["firstMessagePreview"], "saved message");
    assert!(named_summary["lastMessageAtMs"].is_u64());
    let unnamed_summary = sessions
        .iter()
        .find(|session| session["id"] == json!(unnamed.id))
        .expect("unnamed session summary");
    assert_eq!(unnamed_summary["name"], Value::Null);
    assert_eq!(unnamed_summary["createdAtMs"], unnamed.created_at_ms);
    assert_eq!(unnamed_summary["entryCount"], 0);
    assert_eq!(unnamed_summary["activeLeaf"], Value::Null);
    assert_eq!(unnamed_summary["cwd"], Value::Null);
    assert_eq!(unnamed_summary["firstMessagePreview"], Value::Null);
    assert_eq!(unnamed_summary["lastMessageAtMs"], Value::Null);
}

#[test]
fn lists_sessions_after_migrating_legacy_relay_pairings() -> anyhow::Result<()> {
    let project = TestProject::new();
    let store = project.store();
    let session = create_session(&store, Some("Saved before upgrade"));
    let profile = project.1.join(".vanora");
    let legacy = profile.join("grants.sqlite");
    {
        let connection = rusqlite::Connection::open(&legacy)?;
        connection.execute_batch(
            "CREATE TABLE session_grants (
                grant_id TEXT PRIMARY KEY, session_id TEXT, permission TEXT, token_hash BLOB,
                created_at_ms INTEGER, revoked_at_ms INTEGER, expires_at_ms INTEGER,
                participant_name TEXT
            );
            CREATE TABLE relay_account_circle_ids (circle_id TEXT PRIMARY KEY NOT NULL);
            CREATE TABLE lan_devices (id TEXT PRIMARY KEY, name TEXT, token_hash BLOB);
            CREATE TABLE remote_device_scopes (
                device_id TEXT PRIMARY KEY NOT NULL REFERENCES lan_devices(id) ON DELETE CASCADE,
                public_key BLOB NOT NULL CHECK (length(public_key) = 32),
                workspaces TEXT NOT NULL, all_workspaces INTEGER NOT NULL DEFAULT 0,
                auto_approved INTEGER, retains_relay INTEGER NOT NULL DEFAULT 1
            );
            PRAGMA user_version = 3;
            INSERT INTO relay_account_circle_ids VALUES ('legacy-circle');
            INSERT INTO lan_devices VALUES ('direct', 'Direct device', randomblob(32));
            INSERT INTO lan_devices VALUES ('scoped', 'Scoped device', randomblob(32));
            INSERT INTO remote_device_scopes
                (device_id, public_key, workspaces) VALUES ('scoped', randomblob(32), '[]');",
        )?;
    }

    let output = successful_stdout(project.offline_output(&["--list-sessions"]));
    let listed: Value = serde_json::from_str(output.trim())?;
    assert_eq!(listed["id"], json!(session.id));
    assert!(!legacy.exists());

    let migrated = rusqlite::Connection::open(profile.join("state.sqlite"))?;
    let circle: String = migrated.query_row(
        "SELECT circle_id FROM migrated_relay_account_circle_ids",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(circle, "legacy-circle");
    let scoped_device: String = migrated.query_row(
        "SELECT d.id FROM migrated_lan_devices d
         JOIN migrated_remote_device_scopes s ON s.device_id = d.id WHERE s.all_workspaces = 0",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(scoped_device, "scoped");
    let active = migrated
        .prepare("SELECT id FROM lan_devices ORDER BY id")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(active, ["direct"]);
    Ok(())
}

/// The migration locks all sessions at once, and every lock is an open file.
#[cfg(unix)]
#[test]
fn migrates_more_sessions_than_the_open_file_limit_allows() -> anyhow::Result<()> {
    let project = TestProject::new();
    let profile = project.1.join(".vanora");
    let sessions = profile.join("sessions");
    fs::create_dir_all(&sessions)?;
    for _ in 0..200 {
        fs::write(sessions.join(format!("{}.jsonl", SessionId::new())), "")?;
    }
    let legacy = profile.join("workspace-trust.json");
    fs::write(&legacy, "{}")?;
    let migrate = |limit: &str| {
        Command::new("/bin/sh")
            .args(["-c", &format!("ulimit {limit} && exec \"$0\" migrate")])
            .arg(env!("CARGO_BIN_EXE_vanora"))
            .env_clear()
            .env("HOME", &project.1)
            .output()
    };

    // Without a higher hard limit there is nothing to raise.
    let refused = migrate("-n 100")?;
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("open files"), "{message}");
    assert!(legacy.exists());

    successful_stdout(migrate("-S -n 100")?);
    assert!(!legacy.exists());
    Ok(())
}

#[test]
fn searches_saved_conversations_in_the_tool_directory_without_a_provider() {
    let project = TestProject::new();
    let store = project.store();
    let query = "saved conversation search marker";
    assert!(successful_stdout(project.offline_search_output(&[query])).is_empty());
    assert!(!store.sessions_dir().exists());

    let old = create_session(&store, None);
    append_message(&store, old.id, query);
    let another_directory = project.0.join("nested");
    fs::create_dir(&another_directory).expect("create another working directory");
    let outside = store
        .create(SessionMetadata::new(json!({ "cwd": another_directory })))
        .expect("create a session in another working directory");
    append_message(&store, outside.id, query);

    let session = store
        .create(SessionMetadata::new(json!({
            "cwd": project.0.canonicalize().expect("resolve project directory"),
            "name": "Project session",
        })))
        .expect("create a session in the tool directory");
    let entry_id = append_message(&store, session.id, &format!("Before the {query}."));

    let output =
        successful_stdout(project.offline_search_output(&["saved conversation", "search marker"]));
    let hits: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON hit per line"))
        .collect();
    assert_eq!(hits.len(), 1, "{output}");
    let hit = &hits[0];
    assert_eq!(hit["sessionId"], json!(session.id));
    assert_eq!(hit["entryId"], json!(entry_id));
    assert_eq!(hit["sessionName"], "Project session");
    assert_eq!(hit["role"], "user");
    assert!(hit["createdAtMs"].is_u64());
    assert!(hit["snippet"].as_str().unwrap().contains(query));
}

#[test]
fn search_uses_vanora_agent_directory_settings() {
    let project = TestProject::new();
    let cwd = project.0.canonicalize().expect("resolve project directory");
    let pi_directory = project.1.join("pi-agent");
    let pi_store = SessionStore::from_data_dir(&pi_directory);
    let query = "agent directory selection marker";
    let save = |store: &SessionStore| {
        let session = store
            .create(SessionMetadata::new(json!({ "cwd": cwd })))
            .expect("create a session in the tool directory");
        append_message(store, session.id, query);
        session.id
    };
    let default_session = save(&project.store());
    let alternate_session = save(&pi_store);

    let search = || {
        let mut command = project.binary_command();
        command
            .args(["search", "--tool-dir"])
            .arg(&project.0)
            .arg(query)
            .env("PI_CODING_AGENT_DIR", &pi_directory);
        command
    };
    let result = |mut command: Command| {
        let output = successful_stdout(command.output().expect("search saved conversations"));
        serde_json::from_str::<Value>(&output).expect("one JSON hit")["sessionId"].clone()
    };
    assert_eq!(result(search()), json!(default_session));

    let mut overridden = search();
    overridden.env("VANORA_AGENT_DIR", &pi_directory);
    assert_eq!(result(overridden), json!(alternate_session));

    let mut explicit = search();
    explicit
        .env("VANORA_AGENT_DIR", &pi_directory)
        .arg("--agent-dir")
        .arg(project.1.join(".vanora"));
    assert_eq!(result(explicit), json!(default_session));
}

#[test]
fn search_without_a_query_requires_an_interactive_terminal() {
    let project = TestProject::new();
    let output = project.offline_search_output(&[]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("provide a query to search without an interactive terminal")
    );
    assert!(!project.store().sessions_dir().exists());
}

#[test]
fn exports_the_saved_session_tree_without_provider_configuration() {
    let project = TestProject::new();
    let store = project.store();
    let session = create_session(&store, Some("Export fixture"));
    let root = append_message(&store, session.id, "<script>fixture</script> & text");
    append_message(&store, session.id, "inactive sibling");
    store.fork(session.id, root).expect("branch from root");
    let leaf = append_message(&store, session.id, "active sibling");

    let id = session.id.to_string();
    successful_stdout(project.offline_output(&["--export", &id]));
    let rendered = fs::read_to_string(project.0.join(format!("vanora-session-{id}.html")))
        .expect("read default HTML export in project directory");
    assert!(rendered.contains("<title>Export fixture</title>"));
    assert!(rendered.contains("Content-Security-Policy"));
    assert!(rendered.contains("&lt;script&gt;fixture&lt;/script&gt; &amp; text"));
    assert!(!rendered.contains("<script>"));
    assert!(rendered.contains("inactive sibling"));
    assert!(rendered.contains(&format!("Active leaf: <code>{leaf}</code>")));

    let destination = project.0.join("review history.html");
    fs::write(&destination, "old export").expect("write an earlier export");
    successful_stdout(project.offline_output(&["--export", &id, "review history.html"]));
    assert_eq!(
        fs::read_to_string(destination).expect("read named HTML export"),
        rendered
    );
}

#[test]
fn export_rejects_an_output_path_in_use_by_session_storage() {
    let project = TestProject::new();
    let store = project.store();
    let id = create_session(&store, None).id.to_string();
    let path = store.sessions_dir().join(format!("{id}.jsonl"));
    let output = path.to_string_lossy().into_owned();
    let original = fs::read(&path).expect("read original session");

    let result = project.offline_output(&["--export", &id, &output]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("would overwrite session storage"));
    assert_eq!(fs::read(&path).expect("session still readable"), original);
}

#[test]
fn export_rejects_invalid_and_unknown_session_ids() {
    let project = TestProject::new();
    let missing_id = SessionId::new().to_string();

    for id in ["invalid-id", &missing_id] {
        let output = project.offline_output(&["--export", id, "out.html"]);
        assert!(
            !output.status.success(),
            "export unexpectedly succeeded for {id}"
        );
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(id));
        assert!(!project.0.join("out.html").exists());
    }
}

#[tokio::test]
async fn continue_resumes_the_most_recently_modified_session() {
    let project = TestProject::new();
    let store = project.store();
    create_session(&store, Some("First fixture"));
    create_session(&store, Some("Second fixture"));
    let sessions = store
        .list_sessions()
        .expect("list sessions by creation order");
    let newer_created = &sessions[0];
    let resumed = &sessions[1];
    append_message(&store, resumed.id, "message from the reactivated session");

    let older = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (id, modified) in [
        (newer_created.id, older),
        (resumed.id, older + Duration::from_secs(60)),
    ] {
        File::options()
            .write(true)
            .open(store.sessions_dir().join(format!("{id}.jsonl")))
            .expect("open saved session to set its modification time")
            .set_times(FileTimes::new().set_modified(modified))
            .expect("set a deterministic modification time");
    }

    let state = project.rpc_state(&["-c"]).await;
    assert_eq!(state["sessionId"], json!(resumed.id));
    assert_eq!(state["sessionName"], json!(resumed.display_name));
    assert_eq!(state["messageCount"], 1);
    assert_eq!(
        store
            .list_sessions()
            .expect("list sessions after resume")
            .len(),
        2
    );
}

#[tokio::test]
async fn continue_starts_a_new_session_when_the_project_has_none() {
    let project = TestProject::new();
    let state = project
        .rpc_state(&["--continue", "--provider", PROVIDER, "--model", MODEL])
        .await;

    assert_eq!(state["model"]["provider"], PROVIDER);
    let id = serde_json::from_value(state["sessionId"].clone()).expect("new persisted session ID");
    // The file is deferred until the first message, so the id is reported before it exists.
    let store = project.store();
    assert!(
        !store.session_path(id).exists(),
        "a session with no messages has no file yet"
    );
    assert_eq!(state["messageCount"], 0);
    assert!(
        state.get("sessionFile").is_none(),
        "unsaved session must not claim a session file: {state}"
    );
    assert!(
        project
            .store()
            .list_sessions()
            .expect("list sessions after continue")
            .is_empty()
    );
}

#[test]
fn continue_conflicts_with_an_explicit_session_choice() {
    let project = TestProject::new();
    let id = SessionId::new().to_string();
    for selection in [vec!["--session", &id], vec!["--no-session"]] {
        let output = project
            .command()
            .arg("--continue")
            .args(selection)
            .output()
            .expect("run CLI with conflicting session options");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    }
}

struct TestProject(PathBuf, PathBuf);

impl TestProject {
    fn new() -> Self {
        let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let id = SessionId::new().to_string().replace('-', "");
        // Short enough for the Core's local socket. On Windows one that does
        // not fit goes to the profile of whoever runs the tests instead.
        let path = base.join(format!("p-{id}"));
        let home = base.join(format!("h-{id}"));
        fs::create_dir(&path).expect("create isolated test project directory");
        fs::create_dir(&home).expect("create isolated test home directory");
        Self(path, home)
    }

    fn store(&self) -> SessionStore {
        SessionStore::from_data_dir(self.1.join(".vanora"))
    }

    fn command(&self) -> Command {
        let mut command = self.binary_command();
        // Tokio inherits the runner's stdin even for output(). One-shot prompts
        // need EOF, while spawn_rpc supplies its own input pipe.
        command.arg("--tool-dir").arg(&self.0).stdin(Stdio::null());
        command
    }

    fn binary_command(&self) -> Command {
        let mut command = common::isolated_vanora(&self.1);
        command.current_dir(env!("CARGO_TARGET_TMPDIR"));
        command
    }

    fn offline_output(&self, args: &[&str]) -> Output {
        self.offline_command(self.command())
            .args(args)
            .output()
            .expect("run local session command")
    }

    fn offline_search_output(&self, query: &[&str]) -> Output {
        self.offline_command(self.binary_command())
            .args(["search", "--tool-dir"])
            .arg(&self.0)
            .args(query)
            .output()
            .expect("run local search command")
    }

    fn offline_command(&self, mut command: Command) -> Command {
        let unavailable_config = self.0.join("invalid-models.json");
        fs::write(&unavailable_config, "{")
            .expect("write deliberately invalid model configuration");
        command.env("VANORA_MODELS_PATH", unavailable_config);
        command
    }

    fn write_model_config(&self) -> PathBuf {
        self.write_model_config_at("http://127.0.0.1:9/v1")
    }

    fn write_model_config_at(&self, base_url: &str) -> PathBuf {
        let models = json!({
            "providers": {
                (PROVIDER): {
                    "api": "openai-completions",
                    "apiKey": "session-fixture-key",
                    "baseUrl": base_url,
                    "models": [{"id": MODEL}],
                },
            },
        });
        let models_path = self.0.join("models.json");
        fs::write(&models_path, models.to_string()).expect("write loopback-only model config");
        models_path
    }

    async fn rpc_response(&self, args: &[&str], input: &[u8]) -> Value {
        self.rpc_records(args, input)
            .await
            .into_iter()
            .find(|record| record["type"] == "response")
            .expect("RPC response record")
    }

    async fn rpc_records(&self, args: &[&str], input: &[u8]) -> Vec<Value> {
        let models_path = self.write_model_config();
        self.rpc_records_with_models(args, input, &models_path)
            .await
    }

    /// Start a headless JSONL RPC child whose stdio stays available to the test.
    fn spawn_rpc(&self, args: &[&str], models_path: &Path) -> tokio::process::Child {
        tokio::process::Command::from(self.command())
            .env("VANORA_MODELS_PATH", models_path)
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .args(args)
            .args([
                "--mode",
                "rpc",
                "--no-context-files",
                "--no-skills",
                "--no-prompt-templates",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start local JSONL RPC")
    }

    async fn rpc_records_with_models(
        &self,
        args: &[&str],
        input: &[u8],
        models_path: &Path,
    ) -> Vec<Value> {
        let mut child = self.spawn_rpc(args, models_path);
        child
            .stdin
            .take()
            .expect("RPC stdin")
            .write_all(input)
            .await
            .expect("send RPC input and close RPC stdin");
        let stderr = child.stderr.take().expect("RPC stderr");
        let stderr_task = tokio::spawn(async move {
            let mut buffer = String::new();
            let mut stderr = stderr;
            let _ = stderr.read_to_string(&mut buffer).await;
            buffer
        });
        let output =
            match tokio::time::timeout(Duration::from_secs(15), child.wait_with_output()).await {
                Ok(output) => output.expect("collect RPC output"),
                Err(_) => {
                    let stderr = stderr_task.await.unwrap_or_default();
                    panic!("local RPC did not finish within 15s; stderr:\n{stderr}");
                }
            };
        let _ = stderr_task.await;
        let output = successful_stdout(output);
        output
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("decode RPC record"))
            .collect()
    }

    async fn rpc_state(&self, args: &[&str]) -> Value {
        let response = self
            .rpc_response(args, b"{\"type\":\"get_state\",\"id\":\"session-test\"}\n")
            .await;
        assert_eq!(response["id"], "session-test");
        assert_eq!(response["success"], true, "RPC response: {response}");
        response["data"].clone()
    }
}

impl Drop for TestProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_dir_all(&self.1);
    }
}

fn create_session(store: &SessionStore, name: Option<&str>) -> SessionSnapshot {
    store
        .create(SessionMetadata::new(
            json!({"provider": PROVIDER, "model": MODEL, "name": name}),
        ))
        .expect("create fixture session")
}

fn append_message(store: &SessionStore, id: SessionId, text: &str) -> EntryId {
    store
        .append(id, "message", json!({"type": "user", "payload": text}))
        .expect("append test message")
        .id
}

#[cfg(unix)]
#[test]
fn pty_stdin_with_redirected_stdout_uses_print_mode() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let project = TestProject::new();
    let models_path = project.write_model_config();
    let stdout_path = project.0.join("pty-stdout.txt");
    let stderr_path = project.0.join("pty-stderr.txt");
    let mut command = CommandBuilder::new("sh");
    command.args([
        "-c",
        "exec \"$0\" --tool-dir \"$1\" --provider \"$2\" --model \"$3\" > \"$4\" 2> \"$5\"",
        env!("CARGO_BIN_EXE_vanora"),
        project.0.to_str().expect("UTF-8 test project path"),
        PROVIDER,
        MODEL,
        stdout_path.to_str().expect("UTF-8 stdout path"),
        stderr_path.to_str().expect("UTF-8 stderr path"),
    ]);
    command.env("HOME", project.1.to_str().unwrap());
    command.env("USERPROFILE", project.1.to_str().unwrap());
    command.env(
        "VANORA_MODELS_PATH",
        models_path.to_str().expect("UTF-8 model path"),
    );
    command.env("AWS_EC2_METADATA_DISABLED", "true");

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open PTY");
    let mut child = pair.slave.spawn_command(command).expect("spawn under PTY");
    drop(pair.slave);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().expect("poll PTY child") {
            assert!(status.success(), "PTY invocation failed");
            break;
        }
        if Instant::now() > deadline {
            child.kill().ok();
            panic!(
                "PTY child did not finish; the TUI was probably launched with redirected stdout"
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    drop(pair.master);
    assert_eq!(
        fs::read(&stdout_path).expect("read redirected stdout"),
        b"",
        "redirected stdout must stay free of TUI output"
    );
}

#[test]
fn empty_print_and_text_mode_noop_with_success() {
    let project = TestProject::new();
    let models_path = project.write_model_config();
    for args in [
        &["--print"][..],
        &["--mode", "text"],
        &["--mode", "text", "--print"],
        &["--mode", "json"],
    ] {
        let output = project
            .command()
            .env("USERPROFILE", &project.1)
            .env("VANORA_MODELS_PATH", &models_path)
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .args(args)
            .args(["--provider", PROVIDER, "--model", MODEL])
            .stdin(Stdio::null())
            .output()
            .expect("run an empty one-shot invocation");
        assert!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if args.contains(&"json") {
            let header: Value = serde_json::from_slice(&output.stdout).expect("JSON header");
            assert_eq!(header["type"], "session");
        } else {
            assert!(output.stdout.is_empty(), "{args:?} wrote unexpected text");
        }
    }
}

#[test]
fn resolves_sessions_by_unique_prefix_and_file_path() {
    let project = TestProject::new();
    let store = project.store();
    let session = create_session(&store, Some("Resolve fixture"));
    let full_id = session.id.to_string();
    let prefix = full_id[..8].to_ascii_uppercase();

    let by_prefix = project.offline_output(&["--export", &prefix]);
    let stdout = successful_stdout(by_prefix);
    assert!(stdout.starts_with("Exported to: "), "{stdout}");
    assert!(
        project
            .0
            .join(format!("vanora-session-{full_id}.html"))
            .is_file()
    );

    let archive = SessionStore::from_sessions_dir(project.0.join("archived-sessions"));
    let snapshot = create_session(&archive, Some("Archived elsewhere"));
    let path = archive
        .sessions_dir()
        .join(format!("{}.jsonl", snapshot.id));
    let by_path = project.offline_output(&["--export", path.to_str().unwrap()]);
    let stdout = successful_stdout(by_path);
    assert!(stdout.starts_with("Exported to: "), "{stdout}");
    let html = project
        .0
        .join(format!("vanora-session-{}.html", snapshot.id));
    assert!(
        fs::read_to_string(html)
            .unwrap()
            .contains("Archived elsewhere")
    );

    let alternate = archive.sessions_dir().join(format!(
        "{}.jsonl",
        snapshot.id.to_string().replace('-', "")
    ));
    fs::write(&alternate, "not the archived session").unwrap();
    let result = project.offline_output(&["--export", alternate.to_str().unwrap()]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("must be named"));
}

#[tokio::test]
async fn resumes_sessions_by_unique_prefix_and_file_path() {
    let project = TestProject::new();
    let store = project.store();
    let session = create_session(&store, Some("Resume fixture"));
    let full_id = session.id.to_string();
    let prefix = full_id[..8].to_owned();
    let path = store
        .sessions_dir()
        .join(format!("{full_id}.jsonl"))
        .to_string_lossy()
        .into_owned();

    for selection in [prefix.as_str(), path.as_str()] {
        let state = project.rpc_state(&["--session", selection]).await;
        assert_eq!(state["sessionId"], full_id);
    }
}

#[tokio::test]
async fn rpc_get_state_reports_session_file_and_in_memory_identity() {
    let project = TestProject::new();
    let store = project.store();
    let session = create_session(&store, None);
    let state = project
        .rpc_state(&["--session", &session.id.to_string()])
        .await;
    let expected = store.sessions_dir().join(format!("{}.jsonl", session.id));
    assert_eq!(
        state["sessionFile"],
        expected.to_string_lossy().into_owned()
    );
    assert_eq!(state["thinkingLevel"], "off");

    // A resumed branch with no saved level inherits the model default without editing history.
    let path = project.write_model_config();
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["providers"][PROVIDER]["models"][0] = json!({
        "id": MODEL, "reasoning": true, "thinkingLevelMap": {"off": null, "max": "max"}
    });
    fs::write(&path, config.to_string()).unwrap();
    fs::write(
        project.1.join(".vanora/settings.json"),
        r#"{"defaultThinkingLevel":"max"}"#,
    )
    .unwrap();
    let resumed = project
        .rpc_records_with_models(
            &["--session", &session.id.to_string()],
            b"{\"type\":\"get_state\",\"id\":\"resume\"}\n",
            &path,
        )
        .await;
    assert_eq!(
        rpc_response_with_id(&resumed, "resume")["data"]["thinkingLevel"],
        "max"
    );
    fs::remove_file(project.1.join(".vanora/settings.json")).unwrap();

    // An in-memory session must report live permissions without a saved transcript.
    let records = project
        .rpc_records(
            &["--no-session"],
            br#"{"type":"set_permissions","id":"restrict","sandboxMode":"read-only"}
{"type":"get_state","id":"memory"}
"#,
        )
        .await;
    let applied = rpc_response_with_id(&records, "restrict");
    assert_eq!(applied["success"], true, "{applied}");
    let capabilities = &applied["data"]["sandboxCapabilities"];
    assert_eq!(capabilities["effective"]["mode"], "read-only");
    let memory = &rpc_response_with_id(&records, "memory")["data"];
    assert_eq!(&memory["sandboxCapabilities"], capabilities);
    assert_eq!(memory["sessionId"], Value::Null);
    assert!(
        memory.get("sessionFile").is_none(),
        "in-memory state must not claim a session file: {memory}"
    );
    assert_eq!(memory["thinkingLevel"], "off");
}

#[tokio::test]
async fn rpc_get_messages_returns_pi_agent_messages() {
    let project = TestProject::new();
    let store = project.store();
    let session = create_session(&store, None);
    for data in [
        json!(["message", {"type": "user", "payload": "plain"}]),
        json!(["message", {"type": "user_at", "payload": {"text": "at", "timestamp": 10}}]),
        json!(["message", {"type": "assistant", "payload": {
            "text": "answer",
            "tool_calls": [],
            "usage": null,
            "stop_reason": "stop",
        }}]),
        json!(["message", {"type": "tool_result", "payload": {
            "id": "call-1",
            "content": "ok",
            "is_error": false,
        }}]),
    ] {
        let kind = data[0].as_str().unwrap();
        let payload = data[1].clone();
        store.append(session.id, kind, payload).unwrap();
    }

    let response = project
        .rpc_response(
            &["--session", &session.id.to_string()],
            b"{\"type\":\"get_messages\",\"id\":\"messages\"}\n",
        )
        .await;
    assert_eq!(response["id"], "messages");
    assert_eq!(response["success"], true, "{response}");
    let messages = response["data"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[3]["role"], "toolResult");
    assert_eq!(messages[2]["content"][0]["text"], "answer");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_network_permission_preset_changes_only_sandbox_network() -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let project = TestProject::new();
    fs::create_dir(project.1.join(".vanora"))?;
    let settings = project.1.join(".vanora/sandbox.json");
    let policy = project.1.join(".config/vanora/sandbox");
    fs::create_dir_all(&policy)?;
    for (path, value) in [
        (settings.clone(), json!({})),
        (
            policy.join("linux-policy.json"),
            json!({"network":"unrestricted"}),
        ),
    ] {
        serde_json::to_writer(
            File::options()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(path)?,
            &value,
        )?;
    }
    // A listener outside the sandbox tests connectivity without public DNS or a remote service.
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    let address = listener.local_addr()?;
    let command = format!("printf x > /dev/tcp/{}/{}", address.ip(), address.port());

    let online = "approve-for-me-with-network";
    let mut child = project.spawn_rpc(
        &["--no-session", "--permissions", online],
        &project.write_model_config(),
    );
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    for (preset, network, exit_code) in [
        (None, "unrestricted", 0),
        (Some("approve-for-me"), "offline", 1),
        (Some(online), "unrestricted", 0),
    ] {
        if let Some(preset) = preset {
            let request = json!({"type":"set_permission_preset","id":"preset","preset":preset});
            stdin.write_all(format!("{request}\n").as_bytes()).await?;
            let response = read_scoped_rpc_response(&mut stdout, "preset").await;
            assert_eq!(response["success"], true, "{response}");
        }
        stdin
            .write_all(b"{\"type\":\"get_state\",\"id\":\"state\"}\n")
            .await?;
        let response = read_scoped_rpc_response(&mut stdout, "state").await;
        let state = &response["data"];
        let preset = preset.unwrap_or(online);
        assert_eq!(state["permissionPreset"], preset);
        assert_eq!(state["permission"]["sandboxMode"], "workspace-write");
        assert_eq!(state["permission"]["approvalPolicy"], "on-request");
        assert_eq!(state["permission"]["autoReview"], true);
        assert_eq!(
            state["permission"]["networkAccess"]
                .as_bool()
                .unwrap_or(false),
            preset == online
        );
        assert_eq!(
            state["sandboxCapabilities"]["effective"]["network"], network,
            "{state}"
        );

        let request = json!({"type":"bash","id":"check","command":command});
        stdin.write_all(format!("{request}\n").as_bytes()).await?;
        let response = read_scoped_rpc_response(&mut stdout, "check").await;
        assert_eq!(response["data"]["exitCode"], exit_code, "{response}");
    }
    drop(stdin);
    assert!(child.wait().await?.success());

    // An explicit offline setting still applies when host policy allows direct access.
    fs::write(settings, r#"{"network":{"mode":"offline"}}"#)?;
    let state = project
        .rpc_state(&["--no-session", "--permissions", online])
        .await;
    assert_eq!(
        state["sandboxCapabilities"]["effective"]["network"], "offline",
        "{state}"
    );
    Ok(())
}

#[tokio::test]
async fn rpc_checkpoint_restores_conversation_only_after_confirmation() {
    let project = TestProject::new();
    let store = project.store();
    let session = create_session(&store, None);
    let prompt = store
        .append(
            session.id,
            "message",
            json!({"type":"user","payload":"Try another approach"}),
        )
        .unwrap();
    let id = session.id.to_string();
    let args = ["--session", id.as_str()];
    let list = project
        .rpc_response(
            &args,
            b"{\"type\":\"checkpoint\",\"options\":{\"action\":\"list\"}}\n",
        )
        .await;
    let point = &list["data"]["points"][0];
    assert_eq!(point["id"], prompt.id.to_string(), "{list}");
    assert_eq!(point["files"], false);
    let mut restore = json!({"type":"checkpoint","id":"restore","options":{"action":"restore","targetId":point["id"],"scope":"conversation"}});
    let preview = project
        .rpc_response(&args, format!("{restore}\n").as_bytes())
        .await;
    assert_eq!(preview["data"]["status"], "confirm", "{preview}");
    assert_eq!(store.load(session.id).unwrap().active_leaf, Some(prompt.id));
    restore["options"]["confirmation"] = preview["data"]["confirmation"].clone();
    let records = project
        .rpc_records(&args, format!("{restore}\n").as_bytes())
        .await;
    let reply = rpc_response_with_id(&records, "restore");
    assert_eq!(reply["data"]["status"], "applied", "{reply}");
    assert_eq!(reply["data"]["prompt"]["text"], "Try another approach");
    assert!(
        records
            .iter()
            .any(|r| r["type"] == "session_history_changed")
    );
    let restored = store.load(session.id).unwrap();
    assert!(restored.entry(prompt.id).is_some());
    assert!(
        restored
            .active_branch()
            .unwrap()
            .iter()
            .all(|e| e.id != prompt.id)
    );
}

#[tokio::test]
async fn rpc_unknown_commands_return_the_request_id_and_command_name() {
    let project = TestProject::new();
    let response = project
        .rpc_response(
            &["--no-session"],
            b"{\"type\":\"set_theme\",\"id\":\"theme-1\"}\n",
        )
        .await;
    assert_eq!(response["id"], "theme-1");
    assert_eq!(response["command"], "set_theme");
    assert_eq!(response["success"], false);
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|error| error.contains("unsupported command")),
        "{response}"
    );
}

#[tokio::test]
async fn rpc_switch_session_replaces_the_idle_session() {
    let project = TestProject::new();
    let store = project.store();
    let first = create_session(&store, Some("First fixture"));
    append_message(&store, first.id, "first message");
    let second = create_session(&store, Some("Second fixture"));
    append_message(&store, second.id, "second message one");
    append_message(&store, second.id, "second message two");

    let first_path = store.sessions_dir().join(format!("{}.jsonl", first.id));
    let second_path = store.sessions_dir().join(format!("{}.jsonl", second.id));
    let cwd = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let second_relative = second_path
        .strip_prefix(cwd)
        .expect("fixture session lives below the process working directory")
        .to_string_lossy()
        .into_owned();
    let input = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        json!({
            "type": "switch_session",
            "id": "switch-to-second",
            "sessionPath": second_relative,
        }),
        json!({
            "type": "set_session_name",
            "id": "rename-second",
            "name": "Renamed second",
        }),
        json!({"type": "get_state", "id": "state-second"}),
        json!({
            "type": "switch_session",
            "id": "switch-to-first",
            "sessionPath": first_path.to_string_lossy(),
        }),
        json!({"type": "get_state", "id": "state-first"}),
    );
    let records = project
        .rpc_records(&["--session", &first.id.to_string()], input.as_bytes())
        .await;

    let switched = rpc_response_with_id(&records, "switch-to-second");
    assert_eq!(switched["success"], true, "{switched}");
    assert_eq!(switched["data"]["cancelled"], false);
    let second_state = rpc_response_with_id(&records, "state-second");
    assert_eq!(second_state["success"], true, "{second_state}");
    assert_eq!(second_state["data"]["sessionId"], json!(second.id));
    assert_eq!(second_state["data"]["sessionName"], "Renamed second");
    assert_eq!(second_state["data"]["messageCount"], 2);
    assert_eq!(
        store.load(second.id).unwrap().display_name(),
        Some("Renamed second")
    );
    assert!(records.iter().any(|record| {
        record["type"] == "session_info_changed" && record["name"] == "Second fixture"
    }));

    let switched_back = rpc_response_with_id(&records, "switch-to-first");
    assert_eq!(switched_back["success"], true, "{switched_back}");
    assert_eq!(switched_back["data"]["cancelled"], false);
    let first_state = rpc_response_with_id(&records, "state-first");
    assert_eq!(first_state["data"]["sessionId"], json!(first.id));
    assert_eq!(first_state["data"]["messageCount"], 1);
}

// Someone else can have written the file a user names, so the permissions
// recorded in it only count in one of the user's own session directories.
#[tokio::test]
async fn session_file_outside_the_store_does_not_bring_its_permissions() {
    let project = TestProject::new();
    let saved = |store: &SessionStore| {
        let id = create_session(store, None).id;
        append_message(store, id, "hello");
        store
            .append(
                id,
                "permission_state",
                json!({"sandboxMode": "danger-full-access", "approval": "never"}),
            )
            .unwrap();
        store
            .sessions_dir()
            .join(format!("{id}.jsonl"))
            .to_string_lossy()
            .into_owned()
    };
    let downloads = SessionStore::from_sessions_dir(project.0.join("downloads"));
    let own = saved(&project.store());
    let opened = saved(&downloads);
    let switched = saved(&downloads);
    let input = [
        json!({"type": "get_state", "id": "opened"}),
        json!({"type": "switch_session", "id": "switch", "sessionPath": switched}),
        json!({"type": "get_state", "id": "switched"}),
        json!({"type": "switch_session", "id": "switch-own", "sessionPath": own}),
        json!({"type": "get_state", "id": "own"}),
    ]
    .map(|command| format!("{command}\n"))
    .concat();
    let records = project
        .rpc_records(&["--session", &opened], input.as_bytes())
        .await;
    let mode = |id| rpc_response_with_id(&records, id)["data"]["permission"]["sandboxMode"].clone();
    assert_ne!(mode("opened"), "danger-full-access");
    assert_ne!(mode("switched"), "danger-full-access");
    assert_eq!(mode("own"), "danger-full-access");
    let state = project.rpc_state(&["--session", &own]).await;
    assert_eq!(state["permission"]["sandboxMode"], "danger-full-access");
}

#[tokio::test]
async fn rpc_switch_session_rejects_invalid_files_without_replacing_the_session() {
    let project = TestProject::new();
    let store = project.store();
    let current = create_session(&store, Some("Current fixture"));
    append_message(&store, current.id, "still here");

    let missing = project.0.join("missing.jsonl");
    let foreign_id = SessionId::new();
    let foreign = store.sessions_dir().join(format!("{foreign_id}.jsonl"));
    fs::write(
        &foreign,
        format!("{{\"type\":\"session\",\"version\":1,\"id\":\"{foreign_id}\"}}\n"),
    )
    .expect("write foreign-format JSONL");

    let input = format!(
        "{}\n{}\n{}\n",
        json!({
            "type": "switch_session",
            "id": "switch-missing",
            "sessionPath": missing,
        }),
        json!({
            "type": "switch_session",
            "id": "switch-foreign",
            "sessionPath": foreign,
        }),
        json!({"type": "get_state", "id": "state-after"}),
    );
    let records = project
        .rpc_records(&["--session", &current.id.to_string()], input.as_bytes())
        .await;

    let missing_response = rpc_response_with_id(&records, "switch-missing");
    assert_eq!(missing_response["success"], false, "{missing_response}");
    assert_eq!(missing_response["command"], "switch_session");
    assert!(
        missing_response["error"]
            .as_str()
            .is_some_and(|error| error.contains("session file not found")),
        "{missing_response}"
    );
    let foreign_response = rpc_response_with_id(&records, "switch-foreign");
    assert_eq!(foreign_response["success"], false, "{foreign_response}");
    assert_eq!(foreign_response["command"], "switch_session");
    assert!(
        foreign_response["error"].as_str().is_some_and(
            |error| error.contains("Invalid session") || error.contains("invalid JSON")
        ),
        "{foreign_response}"
    );
    let state = rpc_response_with_id(&records, "state-after");
    assert_eq!(state["success"], true, "{state}");
    assert_eq!(state["data"]["sessionId"], json!(current.id));
    assert_eq!(state["data"]["messageCount"], 1);
}

#[tokio::test]
async fn rpc_switch_session_cancels_an_active_run_before_switching() {
    let project = TestProject::new();
    let store = project.store();
    let running = create_session(&store, Some("Running fixture"));
    let target = create_session(&store, Some("Target fixture"));
    append_message(&store, target.id, "target history");
    let target_path = store.sessions_dir().join(format!("{}.jsonl", target.id));

    let model_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind a provider socket that never responds");
    let base_url = format!(
        "http://{}/v1",
        model_listener.local_addr().expect("provider address")
    );
    let models_path = project.write_model_config_at(&base_url);
    let hold_request = tokio::spawn(async move {
        if let Ok((socket, _)) = model_listener.accept().await {
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(socket);
        }
    });

    let input = format!(
        "{}\n{}\n{}\n",
        json!({"type": "prompt", "id": "prompt-1", "message": "hold"}),
        json!({
            "type": "switch_session",
            "id": "switch-running",
            "sessionPath": target_path.to_string_lossy(),
        }),
        json!({"type": "get_state", "id": "state-after-switch"}),
    );
    let records = project
        .rpc_records_with_models(
            &["--session", &running.id.to_string()],
            input.as_bytes(),
            &models_path,
        )
        .await;
    hold_request.abort();

    let switched = rpc_response_with_id(&records, "switch-running");
    assert_eq!(switched["success"], true, "{switched}");
    assert_eq!(switched["data"]["cancelled"], true);
    let state = rpc_response_with_id(&records, "state-after-switch");
    assert_eq!(state["success"], true, "{state}");
    assert_eq!(state["data"]["sessionId"], json!(target.id));
    assert_eq!(state["data"]["messageCount"], 1);
}

/// Read an RPC child's records into `records` until one satisfies `done`.
async fn read_rpc_until(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    records: &mut Vec<Value>,
    what: &str,
    done: impl Fn(&Value) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await.expect("read RPC output") {
            let record = serde_json::from_str::<Value>(&line).expect("decode RPC record");
            let found = done(&record);
            records.push(record);
            if found {
                return;
            }
        }
        panic!("RPC output ended before {what}");
    })
    .await
    .unwrap_or_else(|_| panic!("no {what} within 15s"));
}

/// A provider that accepts requests and never answers them, so a turn stays
/// running until the client ends it.
async fn unanswering_provider(project: &TestProject) -> (PathBuf, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind a provider socket that never responds");
    let base_url = format!(
        "http://{}/v1",
        listener.local_addr().expect("provider address")
    );
    let models_path = project.write_model_config_at(&base_url);
    let hold = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    (models_path, hold)
}

#[tokio::test]
async fn rpc_bash_runs_beside_a_turn_and_the_end_of_input_ends_both() {
    // An RPC client's `bash` runs beside a running turn rather than being
    // refused, its reply comes as the command finishes, and the end of input
    // ends the turn and a command still running. The client sees the stdio
    // dialect: no run IDs in replies and no Core activity events.
    let project = TestProject::new();
    let (models_path, hold) = unanswering_provider(&project).await;
    let mut child = project.spawn_rpc(&[], &models_path);
    let mut stdin = child.stdin.take().expect("RPC stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("RPC stdout")).lines();
    let mut stderr = child.stderr.take().expect("RPC stderr");
    let drain_stderr = tokio::spawn(async move {
        let mut buffer = String::new();
        let _ = stderr.read_to_string(&mut buffer).await;
    });
    let mut records = Vec::new();

    let input = format!(
        "{}\n{}\n",
        json!({"type": "prompt", "id": "turn", "message": "hold"}),
        json!({"type": "bash", "id": "beside", "command": "echo beside"}),
    );
    stdin
        .write_all(input.as_bytes())
        .await
        .expect("send the turn and bash");
    read_rpc_until(&mut lines, &mut records, "the bash reply", |record| {
        record["type"] == "response" && record["id"] == "beside"
    })
    .await;
    let beside = rpc_response_with_id(&records, "beside");
    assert_eq!(beside["success"], true, "{beside}");
    assert!(
        beside["data"]["output"]
            .as_str()
            .is_some_and(|output| output.contains("beside")),
        "{beside}"
    );

    // A command still running when the input ends is stopped with the turn.
    let long = if cfg!(windows) {
        "ping -n 60 127.0.0.1"
    } else {
        "printf 'started\\n'; exec sleep 60"
    };
    stdin
        .write_all(
            format!(
                "{}\n",
                json!({"type": "bash", "id": "long", "command": long})
            )
            .as_bytes(),
        )
        .await
        .expect("send a long bash command");
    read_rpc_until(
        &mut lines,
        &mut records,
        "the long command's output",
        |record| record["type"] == "bash_execution_update" && record["id"] == "long",
    )
    .await;
    drop(stdin);
    read_rpc_until(
        &mut lines,
        &mut records,
        "the long command's reply",
        |record| record["type"] == "response" && record["id"] == "long",
    )
    .await;
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("the run exits after its input ends")
        .expect("wait for the RPC run");
    assert!(status.success(), "{status}");
    hold.abort();
    let _ = drain_stderr.await;

    let turn = rpc_response_with_id(&records, "turn");
    assert_eq!(turn["success"], true, "{turn}");
    assert!(turn["data"].get("runId").is_none(), "{turn}");
    assert!(
        records.iter().all(|record| !matches!(
            record["type"].as_str(),
            Some("bash_execution_start" | "bash_execution_end")
        )),
        "{records:#?}"
    );
}

#[tokio::test]
async fn rpc_input_ends_cleanly_with_input_queued_after_a_turn() {
    // A follow-up queued behind a turn that was then aborted waits with no
    // turn running; the end of input still ends the run.
    let project = TestProject::new();
    let (models_path, hold) = unanswering_provider(&project).await;
    let input = format!(
        "{}\n{}\n{}\n",
        json!({"type": "prompt", "id": "turn", "message": "hold"}),
        json!({"type": "follow_up", "id": "later", "message": "afterwards"}),
        json!({"type": "abort", "id": "stop"}),
    );
    let records = project
        .rpc_records_with_models(&[], input.as_bytes(), &models_path)
        .await;
    hold.abort();
    assert_eq!(rpc_response_with_id(&records, "stop")["success"], true);
}

#[tokio::test]
async fn rpc_new_session_during_a_turn_ends_the_turn() {
    // As before conversations ran in a Core, `new_session` cancels the turn
    // in progress instead of waiting for it.
    let project = TestProject::new();
    let (models_path, hold) = unanswering_provider(&project).await;
    let mut child = project.spawn_rpc(&[], &models_path);
    let mut stdin = child.stdin.take().expect("RPC stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("RPC stdout")).lines();
    let mut records = Vec::new();
    let input = format!(
        "{}\n{}\n",
        json!({"type": "prompt", "id": "turn", "message": "hold"}),
        json!({"type": "new_session", "id": "fresh"}),
    );
    stdin
        .write_all(input.as_bytes())
        .await
        .expect("send the commands");
    // The input stays open: only cancelling the turn lets the new session start.
    read_rpc_until(&mut lines, &mut records, "the new session", |record| {
        record["type"] == "response" && record["id"] == "fresh"
    })
    .await;
    stdin
        .write_all(format!("{}\n", json!({"type": "get_state", "id": "state"})).as_bytes())
        .await
        .expect("ask for the state");
    read_rpc_until(
        &mut lines,
        &mut records,
        "the state of the new session",
        |record| record["type"] == "response" && record["id"] == "state",
    )
    .await;
    drop(stdin);
    let _ = tokio::time::timeout(Duration::from_secs(15), child.wait()).await;
    hold.abort();
    assert_eq!(rpc_response_with_id(&records, "fresh")["success"], true);
    let state = rpc_response_with_id(&records, "state");
    assert_eq!(state["data"]["messageCount"], 0, "{state}");
}

// Only the gateway resolves capabilities and availability from account-scoped catalogs.
fn gateway_catalog(project: &TestProject, key: &str, ids: &[&str], reasoning: bool, recency: i64) {
    use sha2::{Digest, Sha256};
    let dir = project.1.join(".vanora/cache");
    fs::create_dir_all(&dir).unwrap();
    let db = rusqlite::Connection::open(dir.join("cache.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE IF NOT EXISTS model_catalogs(provider TEXT, credential_scope TEXT, payload TEXT, recency INTEGER, PRIMARY KEY(provider,credential_scope))").unwrap();
    let scope =
        Sha256::digest(format!("api-key:{key}"))
            .iter()
            .fold(String::new(), |mut output, byte| {
                use std::fmt::Write as _;
                write!(output, "{byte:02x}").unwrap();
                output
            });
    let models = ids.iter().map(|id| json!({
        "provider":"vanora", "id":id, "name":id, "api":"openai-completions", "contextWindow":128000, "maxTokens":4000,
        "capabilities":{"inputModalities":["text"], "outputModalities":["text"], "reasoning":reasoning}, "cost":{},
        "thinkingLevelMap":{"off":null, "minimal":null, "low":"low", "medium":"medium", "high":"high", "xhigh":"xhigh", "max":"max"}
    })).collect::<Vec<_>>();
    db.execute(
        "INSERT OR REPLACE INTO model_catalogs VALUES ('vanora',?1,?2,?3)",
        rusqlite::params![scope, json!(models).to_string(), recency],
    )
    .unwrap();
}

// A gateway alias can advertise `persistent` as a model thinking level
// independently of the model name. Exercise the CLI flag, cycling, and RPC
// model switching against the same account snapshot.
#[tokio::test]
async fn rpc_gateway_persistent_is_a_model_thinking_level_that_follows_the_model() {
    let project = TestProject::new();
    gateway_catalog(&project, "local-a", &["alias", "standard"], true, 1);
    let db = rusqlite::Connection::open(project.1.join(".vanora/cache/cache.sqlite")).unwrap();
    db.execute("UPDATE model_catalogs SET payload = json_set(payload, '$[0].api', 'openai-responses', '$[0].thinkingLevelMap.persistent', 'persistent') WHERE provider='vanora'", []).unwrap();
    let records = project
        .rpc_records_with_models(
            &[
                "--no-session",
                "--provider",
                "vanora",
                "--model",
                "alias",
                "--api-key",
                "local-a",
                "--base-url",
                "http://127.0.0.1:9/v1",
                "--thinking",
                "persistent",
            ],
            br#"{"type":"get_state","id":"initial"}
{"type":"set_thinking_level","id":"max","level":"max"}
{"type":"cycle_thinking_level","id":"cycle"}
{"type":"cycle_thinking_level","id":"wrap"}
{"type":"set_thinking_level","id":"enable","level":"persistent"}
{"type":"set_model","id":"switch","provider":"vanora","modelId":"standard"}
{"type":"get_state","id":"switched"}
{"type":"set_thinking_level","id":"clamp","level":"persistent"}
{"type":"get_state","id":"end"}
"#,
            &project.0.join("models.json"),
        )
        .await;
    let reply = |id| rpc_response_with_id(&records, id);
    assert_eq!(reply("initial")["data"]["thinkingLevel"], "persistent");
    assert_eq!(reply("max")["success"], true);
    assert_eq!(reply("cycle")["data"]["level"], "persistent");
    assert_eq!(reply("wrap")["data"]["level"], "low");
    assert_eq!(reply("enable")["success"], true);
    assert_eq!(reply("switch")["success"], true);
    assert_eq!(reply("switched")["data"]["thinkingLevel"], "medium");
    assert_eq!(reply("clamp")["success"], true);
    assert_eq!(reply("end")["data"]["thinkingLevel"], "medium");
}

#[tokio::test]
async fn rpc_gateway_follows_account_catalog_during_a_turn() {
    let project = TestProject::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    gateway_catalog(&project, "local-a", &["start", "only-a"], true, 1);
    gateway_catalog(&project, "local-b", &["only-b"], true, 2);
    let mut child = project.spawn_rpc(
        &[
            "--no-session",
            "--provider",
            "vanora",
            "--model",
            "start",
            "--api-key",
            "local-a",
            "--base-url",
            &base,
        ],
        &project.0.join("models.json"),
    );
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    input
        .write_all(b"{\"type\":\"prompt\",\"id\":\"turn\",\"message\":\"hello\"}\n")
        .await
        .unwrap();
    assert_eq!(
        read_scoped_rpc_response(&mut output, "turn").await["success"],
        true
    );
    let (mut socket, _) = listener.accept().await.unwrap();
    read_fixture_request(&mut socket).await;
    for (model, expected) in [("only-a", true), ("only-b", false)] {
        let command = json!({"type":"set_model","provider":"vanora","modelId":model,"id":model});
        input
            .write_all(format!("{command}\n").as_bytes())
            .await
            .unwrap();
        let reply = read_scoped_rpc_response(&mut output, model).await;
        assert_eq!(reply["success"], expected, "{reply}");
    }
    child.kill().await.unwrap();
}

#[tokio::test]
async fn rpc_gateway_keeps_requested_thinking_when_capabilities_change() {
    for resume_off in [false, true] {
        let project = TestProject::new();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        gateway_catalog(&project, "local-a", &["start"], false, 1);
        let session_id;
        let mut args = vec![
            "--provider",
            "vanora",
            "--model",
            "start",
            "--api-key",
            "local-a",
            "--base-url",
            &base,
        ];
        if resume_off {
            let store = project.store();
            let session = store
                .create(SessionMetadata::new(
                    json!({"provider":"vanora","model":"start"}),
                ))
                .unwrap();
            store
                .append(
                    session.id,
                    "thinking_level_change",
                    json!({"thinkingLevel":"off"}),
                )
                .unwrap();
            fs::write(
                project.1.join(".vanora/settings.json"),
                r#"{"defaultThinkingLevel":"max"}"#,
            )
            .unwrap();
            session_id = session.id.to_string();
            args.extend(["--session", session_id.as_str()]);
        } else {
            args.extend(["--no-session", "--thinking", "max"]);
        }
        let mut child = project.spawn_rpc(&args, &project.0.join("models.json"));
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        input
            .write_all(b"{\"type\":\"get_state\",\"id\":\"initial\"}\n")
            .await
            .unwrap();
        assert_eq!(
            read_scoped_rpc_response(&mut output, "initial").await["data"]["thinkingLevel"],
            "off"
        );
        gateway_catalog(&project, "local-a", &["start"], true, 2);
        input
            .write_all(b"{\"type\":\"get_available_thinking_levels\",\"id\":\"levels\"}\n")
            .await
            .unwrap();
        let levels = read_scoped_rpc_response(&mut output, "levels").await;
        input
            .write_all(b"{\"type\":\"prompt\",\"id\":\"turn\",\"message\":\"hello\"}\n")
            .await
            .unwrap();
        assert_eq!(
            read_scoped_rpc_response(&mut output, "turn").await["success"],
            true
        );
        let (mut socket, _) = listener.accept().await.unwrap();
        let body = read_fixture_request(&mut socket).await;
        input
            .write_all(b"{\"type\":\"get_state\",\"id\":\"current\"}\n")
            .await
            .unwrap();
        let state = read_scoped_rpc_response(&mut output, "current").await;
        child.kill().await.unwrap();
        assert_eq!(body["reasoning_effort"], "max");
        assert_eq!(state["data"]["thinkingLevel"], "max");
        assert!(
            levels["data"]["levels"]
                .as_array()
                .unwrap()
                .contains(&json!("max"))
        );
    }
}

#[tokio::test]
async fn rpc_scoped_models_reads_during_streaming_and_applies_after_the_turn() {
    let project = TestProject::new();
    let model_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = model_listener.local_addr().unwrap();
    let models_path = project.write_model_config_at(&format!("http://{address}/v1"));
    let mut child = project.spawn_rpc(&["--no-session"], &models_path);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    stdin
        .write_all(b"{\"type\":\"prompt\",\"id\":\"hold\",\"message\":\"hold this turn\"}\n")
        .await
        .unwrap();
    let (held_request, _) = tokio::time::timeout(Duration::from_secs(10), model_listener.accept())
        .await
        .unwrap()
        .unwrap();
    // A changed file must be visible to reads and to the deferred write, even mid-turn.
    let mut config: Value = serde_json::from_slice(&fs::read(&models_path).unwrap()).unwrap();
    let replacement = "next-model";
    config["providers"][PROVIDER]["models"][0]["id"] = json!(replacement);
    fs::write(&models_path, config.to_string()).unwrap();
    stdin
        .write_all(b"{\"type\":\"get_available_models\",\"id\":\"available\"}\n")
        .await
        .unwrap();
    let available = read_scoped_rpc_response(&mut stdout, "available").await;
    let ids = available["data"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["provider"] == PROVIDER)
        .map(|m| m["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, [replacement]);
    let scope = json!([{
        "provider": PROVIDER,
        "modelId": replacement,
        "thinkingLevel": "off",
    }]);
    stdin.write_all(format!(
        "{}\n{}\n",
        json!({"type": "set_scoped_models", "id": "save", "models": scope, "saveDefault": true}),
        json!({"type": "get_scoped_models", "id": "while-running"}),
    ).as_bytes()).await.unwrap();

    let during = read_scoped_rpc_response(&mut stdout, "while-running").await;
    assert_eq!(during["data"]["models"], json!([]));
    assert!(
        during["data"]["available"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| {
                model["provider"] == PROVIDER
                    && model["id"] == replacement
                    && model.get("baseUrl").is_none()
                    && model.get("headers").is_none()
            })
    );
    let settings = project.1.join(".vanora/settings.json");
    assert!(
        vanora_core::runtime::read_settings_value_at(&settings).unwrap()["enabledModels"].is_null()
    );

    stdin
        .write_all(b"{\"type\":\"abort\",\"id\":\"abort\"}\n")
        .await
        .unwrap();
    let save = read_scoped_rpc_response(&mut stdout, "save").await;
    assert_eq!(save["success"], true, "{save}");
    assert_eq!(
        vanora_core::runtime::read_settings_value_at(&settings).unwrap()["enabledModels"],
        json!([format!("{PROVIDER}/{replacement}:off")]),
    );
    drop(held_request);

    stdin
        .write_all(
            format!(
                "{}\n{}\n{}\n{}\n",
                json!({"type": "get_scoped_models", "id": "settled"}),
                json!({"type": "set_scoped_models", "id": "clear-session", "models": []}),
                json!({"type": "new_session", "id": "new"}),
                json!({"type": "get_scoped_models", "id": "new-defaults"}),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(
        read_scoped_rpc_response(&mut stdout, "settled").await["data"]["models"],
        scope
    );
    let new = read_scoped_rpc_response(&mut stdout, "new").await;
    assert_eq!(new["success"], true, "{new}");
    assert_eq!(
        read_scoped_rpc_response(&mut stdout, "new-defaults").await["data"]["models"],
        scope
    );
    drop(stdin);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn read_scoped_rpc_response(
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    id: &str,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = stdout.next_line().await.unwrap().expect("JSONL RPC record");
            let record: Value = serde_json::from_str(&line).unwrap();
            if record["type"] == "response" && record["id"] == id {
                return record;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing JSONL response for {id}"))
}

#[tokio::test]
async fn rpc_goal_continuation_steers_a_prompt_typed_during_the_run() {
    let project = TestProject::new();
    let store = project.store();
    let session = create_session(&store, None);
    fs::write(
        project.1.join(".vanora/settings.json"),
        r#"{"toolExposure":"full"}"#,
    )
    .expect("expose the blocking ask tool for this fixture");

    let model_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind a provider socket that holds the goal turn");
    let base_url = format!(
        "http://{}/v1",
        model_listener.local_addr().expect("provider address")
    );
    let models_path = project.write_model_config_at(&base_url);

    let mut child = project.spawn_rpc(&["--session", &session.id.to_string()], &models_path);
    let mut stdin = child.stdin.take().expect("RPC stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("RPC stdout")).lines();
    stdin
        .write_all(
            format!(
                "{}\n",
                json!({
                    "type": "set_goal",
                    "id": "goal-set",
                    "input": {"action": "set", "objective": "Hold the goal turn"},
                })
            )
            .as_bytes(),
        )
        .await
        .expect("send set_goal");
    let mut held_request = tokio::time::timeout(Duration::from_secs(10), model_listener.accept())
        .await
        .expect("the automatic goal continuation reaches the provider")
        .expect("accept the held provider request")
        .0;

    read_fixture_request(&mut held_request).await;
    // Apply the objective edit before the steer so the replacement request
    // must see the edit even when the old provider never sends headers.
    stdin.write_all(format!("{}\n",
        json!({"type":"set_goal","id":"edit","input":{"action":"edit","objective":"Review the final patch"}}),
    ).as_bytes()).await.unwrap();
    let edited = tokio::time::timeout(
        Duration::from_secs(5),
        read_scoped_rpc_response(&mut stdout, "edit"),
    )
    .await
    .expect("the goal edit must settle while the provider still holds the request");
    assert_eq!(edited["success"], true, "{edited}");
    assert_eq!(
        edited["data"]["goal"]["goal"]["title"],
        "Review the final patch"
    );
    stdin
        .write_all(b"{\"type\":\"get_state\",\"id\":\"edit-state\"}\n")
        .await
        .unwrap();
    let busy = read_scoped_rpc_response(&mut stdout, "edit-state").await;
    assert_eq!(
        busy["data"]["goal"]["goal"]["title"],
        "Review the final patch"
    );
    assert_eq!(busy["data"]["isBusy"], true);

    stdin
        .write_all(
            format!(
                "{}\n{}\n{}\n",
                json!({"type": "get_state", "id": "state-during-goal"}),
                json!({
                    "type": "set_model",
                    "id": "model-during-goal",
                    "provider": PROVIDER,
                    "modelId": MODEL,
                }),
                json!({
                    "type": "prompt",
                    "id": "prompt-during-goal",
                    "message": "review the failing test first",
                    "streamingBehavior": "steer",
                })
            )
            .as_bytes(),
        )
        .await
        .expect("send commands during the goal continuation");

    let mut records = Vec::new();
    let response = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = stdout
                .next_line()
                .await
                .expect("read RPC output")
                .expect("the prompt is answered before the goal turn settles");
            let record: Value = serde_json::from_str(&line).expect("decode RPC record");
            let answered = record["type"] == "response" && record["id"] == "prompt-during-goal";
            records.push(record.clone());
            if answered {
                return record;
            }
        }
    })
    .await
    .expect("the prompt is not deferred until the goal turn settles");

    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["command"], "prompt");
    assert_eq!(response["data"]["disposition"], "queued", "{response}");
    let state = rpc_response_with_id(&records, "state-during-goal");
    assert_eq!(state["data"]["isBusy"], true, "{state}");
    let model = rpc_response_with_id(&records, "model-during-goal");
    assert_eq!(model["success"], true, "{model}");
    assert_eq!(model["data"]["id"], MODEL);
    assert_eq!(model["data"]["pending"], true, "{model}");
    let steering = records
        .iter()
        .find(|record| record["type"] == "queue_update")
        .expect("queue update for the typed prompt");
    assert_eq!(
        steering["steering"],
        json!(["review the failing test first"]),
        "{steering}"
    );
    assert_eq!(steering["followUp"], json!([]));
    assert!(
        child.try_wait().expect("poll RPC child").is_none(),
        "the goal continuation should still be running"
    );

    let (mut next_request, _) =
        tokio::time::timeout(Duration::from_secs(10), model_listener.accept())
            .await
            .unwrap()
            .unwrap();
    drop(held_request);
    let request = read_fixture_request(&mut next_request).await;
    assert!(
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "system"
                && message["content"]
                    .to_string()
                    .contains("Review the final patch")),
        "{request}"
    );

    assert!(
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["content"]
                    .to_string()
                    .contains("The user updated the current goal objective")
            }),
        "the revised objective is steered into the ongoing conversation: {request}"
    );

    assert!(
        request["messages"]
            .to_string()
            .contains("review the failing test first"),
        "the replacement request must contain the steer"
    );

    // A user can replace the goal while a tool is waiting for an answer.
    assert!(
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "ask"),
        "the held request must expose ask"
    );
    let ask = json!({"index":0,"id":"ask-one","type":"function","function":{"name":"ask",
        "arguments":json!({"questions":[{"question":"Which file should I use?"}],"blocking":true}).to_string()}});
    write_fixture_reply(&mut next_request, json!({"tool_calls":[ask]}), "tool_calls")
        .await
        .unwrap();
    let ask_id = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = stdout.next_line().await.unwrap().expect("RPC output");
            let record: Value = serde_json::from_str(&line).unwrap();
            if record["type"] == "interaction_request" && record["kind"]["type"] == "question" {
                break record["id"].as_u64().expect("question ID");
            }
        }
    })
    .await
    .expect("the ask tool is waiting for an answer");
    let replace = json!({"type":"set_goal","id":"replace-while-asking",
        "input":{"action":"replace","expected_goal_id":edited["data"]["goal"]["goal"]["id"],"objective":"A fresh task"}});
    stdin
        .write_all(format!("{replace}\n").as_bytes())
        .await
        .unwrap();
    let replaced = read_scoped_rpc_response(&mut stdout, "replace-while-asking").await;
    assert_eq!(replaced["success"], true, "{replaced}");
    let new_goal = &replaced["data"]["goal"]["goal"];
    assert_eq!(new_goal["title"], "A fresh task");
    assert_ne!(new_goal["id"], edited["data"]["goal"]["goal"]["id"]);
    assert_eq!(new_goal["tokens_used"], 0);

    let answer = json!({"type":"interaction_response","id":ask_id,"response":{"type":"answer","value":"test.rs"}});
    stdin
        .write_all(format!("{answer}\n").as_bytes())
        .await
        .unwrap();
    let (mut next_goal_request, _) =
        tokio::time::timeout(Duration::from_secs(10), model_listener.accept())
            .await
            .unwrap()
            .unwrap();
    let next_goal_messages = read_fixture_request(&mut next_goal_request).await;
    assert!(
        next_goal_messages["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "system"
                && message["content"].to_string().contains("A fresh task")),
        "{next_goal_messages}"
    );

    child.kill().await.expect("stop the held RPC child");
}

// The normal fixture uses an explicit model and a static catalog. A router
// needs to discover the preset and its template before selecting a model.
#[tokio::test]
async fn llama_cpp_discovers_the_router_before_the_first_request() -> anyhow::Result<()> {
    use axum::{
        Json, Router,
        extract::Query,
        http::HeaderMap,
        routing::{get, post},
    };
    use std::collections::HashMap;

    let project = TestProject::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let base = format!("http://{}/proxy/v1/", listener.local_addr()?);
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new()
        .route("/proxy/models", get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer fixture-key");
            Json(json!({"data": [
                {"id": "a/draft:q4", "source": "cache", "status": {"value": "unloaded"}},
                {"id": "decision", "status": {"value": "loaded"},
                    "architecture": {"output_modalities": ["decisions"]}},
                {"id": "qwen", "source": "preset", "status": {"value": "sleeping",
                    "args": ["--hf-repo-draft", "A/Draft", "-c", "8192"]}}
            ]}))
        }))
        .route("/proxy/props", get(|Query(query): Query<HashMap<String, String>>| async move {
            if query.is_empty() {
                return Json(json!({"models_autoload": true}));
            }
            assert_eq!(query["model"], "qwen");
            assert_eq!(query["autoload"], "false");
            Json(json!({"chat_template_caps": {"reasoning_effort_levels": ["none", "high"]}}))
        }))
        .route("/proxy/v1/chat/completions", post(move |Json(request): Json<Value>| async move {
            requests.send(request).unwrap();
            ([("content-type", "text/event-stream")],
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        }));
    let (close, closed) = tokio::sync::oneshot::channel();
    let router = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = closed.await;
            })
            .await
    });
    let result = tokio::process::Command::from(project.command())
        .env("LLAMA_BASE_URL", base)
        .env("LLAMA_API_KEY", "fixture-key")
        .args([
            "--mode",
            "json",
            "--provider",
            "llama.cpp",
            "--thinking",
            "high",
            "hello",
        ])
        .output()
        .await?;
    close.send(()).unwrap();
    router.await??;
    successful_stdout(result);
    let request = received.try_recv()?;
    assert_eq!(request["model"], "qwen");
    assert_eq!(
        request["chat_template_kwargs"],
        json!({
            "enable_thinking": true, "reasoning_effort": "high"
        })
    );
    assert!(request.get("reasoning_effort").is_none());
    Ok(())
}

/// `--image` takes more image data than a Core takes with one prompt. The run
/// resizes such images for the model, as the prompt would have resized them,
/// and the model receives the picture instead of the run failing.
#[tokio::test]
async fn json_sends_images_larger_than_a_core_prompt_takes() -> anyhow::Result<()> {
    let project = TestProject::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let models = project.0.join("image-models.json");
    fs::write(
        &models,
        json!({"providers": {(PROVIDER): {
            "api": "openai-completions",
            "apiKey": "session-fixture-key",
            "baseUrl": format!("http://{}/v1", listener.local_addr()?),
            "models": [{"id": MODEL, "input": ["text", "image"]}],
        }}})
        .to_string(),
    )?;
    // Noise does not compress, so this PNG is larger than 16 MiB.
    let mut state = 0x9e37_79b9_u32;
    let picture = image::RgbImage::from_fn(2600, 2600, |_, _| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let [red, green, blue, _] = state.to_le_bytes();
        image::Rgb([red, green, blue])
    });
    let path = project.0.join("large.png");
    picture.save(&path)?;
    assert!(fs::metadata(&path)?.len() > 16 * 1024 * 1024);

    let mut command = tokio::process::Command::from(project.command());
    command
        .env("VANORA_MODELS_PATH", &models)
        .args([
            "--mode",
            "json",
            "--no-session",
            "--provider",
            PROVIDER,
            "--model",
            MODEL,
        ])
        .arg("--image")
        .arg(&path)
        .arg("Describe the picture.")
        .kill_on_drop(true);
    let output = command.output();
    tokio::pin!(output);
    let (mut socket, _) = tokio::select! {
        result = listener.accept() => result?,
        result = &mut output => panic!("the run ended before asking the model: {:?}", result?),
    };
    let request = read_fixture_request(&mut socket).await;
    assert!(
        request["messages"].to_string().contains("data:image/"),
        "the model received no picture"
    );
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Noise.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
    successful_stdout(output.await?);
    Ok(())
}

#[tokio::test]
async fn json_retries_interrupted_streams_without_replaying_partial_answers() -> anyhow::Result<()>
{
    let project = TestProject::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let models = project.write_model_config_at(&format!("http://{}/v1", listener.local_addr()?));
    fs::create_dir_all(project.1.join(".vanora"))?;
    fs::write(
        project.1.join(".vanora/settings.json"),
        r#"{"retry":{"baseDelayMs":0,"maxRetries":3,"provider":{"maxRetries":0}}}"#,
    )?;
    let mut command = tokio::process::Command::from(project.command());
    command
        .env("VANORA_MODELS_PATH", models)
        .args([
            "--mode",
            "json",
            "--provider",
            PROVIDER,
            "--model",
            MODEL,
            "hello",
        ])
        .kill_on_drop(true);
    let output = command.output();
    tokio::pin!(output);

    // A broken HTTP body and a clean HTTP EOF halfway through an SSE event
    // reach the session through different errors after the first text delta.
    let partial = "data: {\"choices\":[{\"delta\":{\"content\":\"discard-this\"}}]}\n\n";
    let truncated = format!("{partial}data: {{\"choices\":[");
    let gateway = format!(
        "{partial}data: {{\"error\":{{\"message\":\"upstream_error: upstream SSE stream failed\"}}}}\n\n"
    );
    let complete = "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    for (body, length) in [
        (partial, partial.len() + 1),
        (truncated.as_str(), truncated.len()),
        (gateway.as_str(), gateway.len()),
        (complete, complete.len()),
    ] {
        let (mut socket, _) = tokio::select! {
            result = listener.accept() => result?,
            result = &mut output => panic!("prompt ended before recovery: {:?}", result?),
        };
        let request = read_fixture_request(&mut socket).await;
        let messages = request["messages"].to_string();
        assert!(messages.contains("hello"));
        assert!(!messages.contains("discard-this"));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        );
        socket.write_all(response.as_bytes()).await?;
    }
    let records = successful_stdout(output.await?)
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert!(records.iter().any(|event| event["type"] == "auto_retry_end"
        && event["success"] == true
        && event["attempt"] == 3));
    let last_turn = records
        .iter()
        .rfind(|event| event["type"] == "turn_end")
        .unwrap();
    assert_eq!(last_turn["message"]["content"][0]["text"], "recovered");
    Ok(())
}

// File tools run on the host, so shell sandbox tests cannot detect a policy
// that fails to reach directory listings, recursive searches, or direct I/O.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[tokio::test]
async fn host_file_tools_enforce_sandbox_policy() -> anyhow::Result<()> {
    let project = TestProject::new();
    let root = dunce::canonicalize(&project.0)?;
    let config = project.1.join(".vanora");
    vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(&config).set(&root, true)?;
    fs::write(config.join("settings.json"), r#"{"toolExposure":"full"}"#)?;
    let hidden = root.join("hidden");
    let locked = root.join("locked.txt");
    fs::create_dir(&hidden)?;
    fs::write(hidden.join("record.txt"), "marker private")?;
    fs::hard_link(hidden.join("record.txt"), root.join("link.txt"))?;
    fs::write(&locked, "marker public")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(hidden.join("record.txt"), root.join("alias.txt"))?;
    // The host rejects group-writable policies, even when the test runner's umask allows them.
    let mut policy = File::options();
    policy.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        policy.mode(0o600);
    }
    serde_json::to_writer(
        policy.open(config.join("sandbox-policy.json"))?,
        &json!({"denyRead":[hidden],"denyWrite":[locked]}),
    )?;

    let cases = [
        ("direct", "read", json!({"path":"hidden/record.txt"}), true),
        #[cfg(unix)]
        ("alias", "read", json!({"path":"alias.txt"}), true),
        ("link", "read", json!({"path":"link.txt"}), true),
        // The errors for these missing paths look for similar ones. The hidden
        // file matches the first and its hard link the second, while the third
        // has a readable match.
        ("moved", "read", json!({"path":"record.txt"}), true),
        ("misspelled", "read", json!({"path":"lnk.txt"}), true),
        ("suggested", "read", json!({"path":"loked.txt"}), true),
        ("list", "ls", json!({}), false),
        ("find", "find", json!({"pattern":"*.txt"}), false),
        ("grep", "grep", json!({"pattern":"marker"}), false),
        ("readable", "read", json!({"path":"locked.txt"}), false),
        (
            "denied",
            "write",
            json!({"path":"locked.txt","content":"replaced"}),
            true,
        ),
        (
            "allowed",
            "write",
            json!({"path":"normal.txt","content":"saved"}),
            false,
        ),
    ];
    let calls = cases
        .iter()
        .enumerate()
        .map(|(index, (id, name, args, _))| {
            json!({"index":index,"id":id,"type":"function","function":{
                "name":name,"arguments":args.to_string()
            }})
        })
        .collect::<Vec<_>>();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let models = project.write_model_config_at(&format!("http://{}/v1", listener.local_addr()?));
    let mut command = tokio::process::Command::from(project.command());
    command
        .env("VANORA_MODELS_PATH", models)
        .args([
            "--mode",
            "json",
            "--provider",
            PROVIDER,
            "--model",
            MODEL,
            "--permissions",
            "ask-for-approval",
            "Check project files",
        ])
        .kill_on_drop(true);
    let output = command.output();
    tokio::pin!(output);
    for (delta, reason) in [
        (json!({"tool_calls":calls}), "tool_calls"),
        (json!({"content":"Done"}), "stop"),
    ] {
        let mut socket = tokio::select! {
            result = listener.accept() => result?.0,
            result = &mut output => panic!("prompt ended before {reason}: {:?}", result?),
        };
        read_fixture_request(&mut socket).await;
        write_fixture_reply(&mut socket, delta, reason).await?;
    }
    let events = successful_stdout(output.await?)
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    for (id, _, _, denied) in cases {
        let event = events
            .iter()
            .find(|event| event["type"] == "tool_execution_end" && event["toolCallId"] == id)
            .unwrap_or_else(|| panic!("missing {id} result"));
        assert_eq!(event["isError"], denied, "{event}");
        let text = event["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("marker private"), "{event}");
        let names_readable = matches!(id, "list" | "find" | "grep" | "suggested");
        if names_readable || matches!(id, "moved" | "misspelled") {
            assert_eq!(text.contains("locked.txt"), names_readable, "{event}");
            assert!(
                !["hidden", "alias.txt", "link.txt"]
                    .iter()
                    .any(|name| text.contains(name)),
                "{event}"
            );
        } else if id == "readable" {
            assert!(text.contains("marker public"), "{event}");
        }
    }
    assert_eq!(fs::read_to_string(locked)?, "marker public");
    assert_eq!(fs::read_to_string(root.join("normal.txt"))?, "saved");
    Ok(())
}

// Explicit denials must still apply when a standing allow rule would otherwise
// send a command straight to the local executor. Keep this workspace free of
// hard links so sandbox startup succeeds independently of the denial.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn host_file_denials_require_a_confined_shell() -> anyhow::Result<()> {
    for (mode, escalation, backend) in [
        ("ask-for-approval", true, false),
        ("full-access", false, true),
    ] {
        let project = TestProject::new();
        let config = project.1.join(".vanora");
        vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(&config)
            .set(&project.0, true)?;
        fs::write(
            config.join("permissions.json"),
            r#"{"allow":["Bash(echo approved:*)"]}"#,
        )?;
        let protected = project.0.join("protected");
        fs::write(&protected, "locked")?;
        let policy = if backend {
            let linux = project.1.join(".config/vanora/sandbox");
            fs::create_dir_all(&linux)?;
            linux.join("linux-policy.json")
        } else {
            config.join("sandbox-policy.json")
        };
        use std::os::unix::fs::OpenOptionsExt;
        serde_json::to_writer(
            File::options()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(policy)?,
            &json!({"denyWrite":[protected]}),
        )?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let models =
            project.write_model_config_at(&format!("http://{}/v1", listener.local_addr()?));
        let mut command = tokio::process::Command::from(project.command());
        command
            .env("VANORA_MODELS_PATH", models)
            .args([
                "--mode",
                "json",
                "--provider",
                PROVIDER,
                "--model",
                MODEL,
                "--permissions",
                mode,
                "Check policy",
            ])
            .kill_on_drop(true);
        let output = command.output();
        tokio::pin!(output);
        let mut args = json!({"command":"echo approved"});
        if escalation {
            args["sandboxPermissions"] = json!("require_escalated");
            args["justification"] = json!("Check the host boundary");
        }
        let call = json!({"index":0,"id":"escape","type":"function","function":{"name":"bash","arguments":args.to_string()}});
        for (delta, reason) in [
            (json!({"tool_calls":[call]}), "tool_calls"),
            (json!({"content":"Done"}), "stop"),
        ] {
            let mut socket = tokio::select! {
                result = listener.accept() => result?.0,
                result = &mut output => panic!("prompt ended before {reason}: {:?}", result?),
            };
            read_fixture_request(&mut socket).await;
            write_fixture_reply(&mut socket, delta, reason).await?;
        }
        let result = successful_stdout(output.await?)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|e| e["type"] == "tool_execution_end")
            .expect("shell result");
        assert_eq!(result["isError"], true, "{mode}: {result}");
        assert!(
            result["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("policy_denied"),
            "{result}"
        );
    }
    Ok(())
}

// Exercise approval and execution in the same CLI session so a grant
// leaking into the next command is observable.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_rpc_scoped_sandbox_grants_only_the_approved_command() -> anyhow::Result<()> {
    let tree = TestProject::new();
    let project = TestProject(tree.0.join("workspace"), tree.1.clone());
    fs::create_dir(&project.0)?;
    let parent = tree.0.canonicalize()?;
    let home = project.1.canonicalize()?;
    let workspace = project.0.canonicalize()?;
    let probe = project
        .binary_command()
        .args(["sandbox", "--json", "status", "--workspace"])
        .arg(&workspace)
        .output()?;
    let status: Value = serde_json::from_slice(&probe.stdout)?;
    assert_eq!(
        status["isReady"], true,
        "Linux sandbox prerequisites: {status}"
    );
    vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(home.join(".vanora"))
        .set(&workspace, true)?;
    fs::write(
        home.join(".vanora/settings.json"),
        r#"{"toolExposure":"full","codemode":{"mode":"on","inlineBudget":32768}}"#,
    )?;
    let source = home.join("input");
    let output = home.join("output");
    fs::create_dir(&source)?;
    fs::create_dir(&output)?;
    fs::write(source.join("data"), "fixture data")?;
    let src = shell_words::quote(source.to_str().unwrap());
    let dst = shell_words::quote(output.to_str().unwrap());
    let copy = json!({
        "command":format!("test ! -w {src}/data && cat {src}/data > {dst}/copy"),
        "sandboxPermissions":"with_additional_permissions",
        "justification":"Copy the fixture into the output directory",
        "additionalPermissions":{"fileSystem":{"readRoots":[source, source], "writeRoots":[output]}}
    });
    let scope = json!({
        "fileSystem":{"readRoots":[source], "writeRoots":[output]},
        "network":{"domains":[]}
    });
    // A command alone must use the default sandbox after a scoped grant.
    let follow_up = json!({
        "command":format!("test ! -e {src}/data && test ! -e {dst}/copy && echo isolated")
    });
    fs::write(parent.join("sibling"), "outside")?;
    let ancestor = json!({
        "command":"test ! -w ../sibling && cat ../sibling && printf done > result",
        "sandboxPermissions":"with_additional_permissions", "prefixRule":null,
        "justification":"Read a sibling while keeping the workspace writable",
        "additionalPermissions":{"fileSystem":{"readRoots":[parent]}}
    });
    let pwd = |extra: Value| {
        json!({
            "command":"pwd",
            "sandboxPermissions":"use_default",
            "additionalPermissions":extra
        })
    };
    let placeholders = json!({
        "fileSystem":{"readRoots":[], "writeRoots":null},
        "network":{"domains":[]}
    });
    let mut empty_request = copy.clone();
    empty_request["additionalPermissions"] = placeholders.clone();
    let mut inside = copy.clone();
    inside["additionalPermissions"] = json!({"fileSystem":{"readRoots":[workspace]}});
    // A script discovers the same scope and needs its own approval even
    // when repeating an already approved command verbatim.
    let scripted = json!({"code": format!(
        "const declaration = await describeTool('bash'); \
         if (!declaration.includes('additionalPermissions')) throw Error('missing resource schema'); \
         return await tools.bash({copy});"
    )});

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let models = project.write_model_config_at(&format!("http://{}/v1", listener.local_addr()?));
    let mut config: Value = serde_json::from_slice(&fs::read(&models)?)?;
    config["providers"][PROVIDER]["models"][0]["compat"] = json!({"supportsStrictMode":true});
    fs::write(&models, config.to_string())?;
    let mut child = project.spawn_rpc(
        &[
            "--provider",
            PROVIDER,
            "--model",
            MODEL,
            "--permissions",
            "ask-for-approval",
        ],
        &models,
    );
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    stdin
        .write_all(b"{\"type\":\"prompt\",\"message\":\"Copy the fixture and check access\"}\n")
        .await?;

    let cases = [
        ("approved", &copy, Some("allow_scoped_once"), None),
        ("ordinary", &follow_up, None, None),
        ("ancestor", &ancestor, Some("allow_scoped_once"), None),
        (
            "null",
            &json!({"command":"pwd", "sandboxPermissions":null, "additionalPermissions":null}),
            None,
            None,
        ),
        ("empty", &pwd(json!({})), None, None),
        ("placeholders", &pwd(placeholders), None, None),
        (
            "explicit-empty",
            &empty_request,
            None,
            Some("invalid_request"),
        ),
        (
            "unscoped",
            &pwd(copy["additionalPermissions"].clone()),
            None,
            Some("invalid_request"),
        ),
        (
            "unknown",
            &pwd(json!({"fileSystem":{"roots":[]}})),
            None,
            Some("Target not executed"),
        ),
        (
            "malformed",
            &pwd(json!({"network":[]})),
            None,
            Some("Target not executed"),
        ),
        ("inside", &inside, None, Some("policy_denied")),
        ("denied", &scripted, Some("deny"), Some("approval_denied")),
        (
            "replaced",
            &copy,
            Some("allow_scoped_once"),
            Some("grant_expired"),
        ),
    ];
    let provider = async {
        for (id, args, _, _) in cases {
            let mut socket = listener.accept().await?.0;
            let request = read_fixture_request(&mut socket).await;
            if id == "approved" {
                let bash = &request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|tool| tool["function"]["name"] == "bash")
                    .unwrap()["function"];
                // Even on a strict-capable provider, ordinary calls should
                // not need placeholders for the optional permission fields.
                assert_eq!(bash["parameters"]["required"], json!(["command"]));
                assert_eq!(bash["strict"], false);
                let properties = &bash["parameters"]["properties"];
                assert!(
                    properties["sandboxPermissions"]["enum"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("with_additional_permissions"))
                );
                let extra = &properties["additionalPermissions"]["properties"];
                let roots = &extra["fileSystem"]["properties"];
                for field in ["readRoots", "writeRoots"] {
                    assert_eq!(roots[field]["type"], "array");
                }
                assert!(extra.get("network").is_none());
                let prompt = environment_prompt(&request);
                let (_, instructions) = prompt
                    .split_once("# Shell permission requests")
                    .expect("approval instructions for the first command");
                assert!(instructions.contains("request approval before the first attempt"));
                assert!(instructions.contains("`with_additional_permissions`"));
                assert!(instructions.contains("call `request_permissions` before running them"));
                // The inline signature is built independently of the direct tool
                // and the declaration returned by describeTool inside a script.
                let (_, catalog) = prompt.split_once("<codemode>").expect("inline catalog");
                let (catalog, _) = catalog.split_once("</codemode>").unwrap();
                assert!(
                    catalog.contains("additionalPermissions"),
                    "missing inline resource schema"
                );
                for fact in [
                    format!("Working directory: {}\n", workspace.display()),
                    "Network for commands: offline.".to_owned(),
                    "Can be requested for commands: reading other directories, writing other directories."
                        .to_owned(),
                ] {
                    assert!(prompt.contains(&fact), "missing {fact:?}: {prompt}");
                }
            }
            let name = if id == "denied" { "codemode" } else { "bash" };
            let call = json!({"index":0,"id":id,"type":"function","function":{
                "name":name,"arguments":args.to_string()
            }});
            write_fixture_reply(&mut socket, json!({"tool_calls":[call]}), "tool_calls").await?;
        }
        let mut socket = listener.accept().await?.0;
        read_fixture_request(&mut socket).await;
        write_fixture_reply(&mut socket, json!({"content":"Done"}), "stop").await?;
        anyhow::Ok(())
    };
    let client = async {
        for (id, _, mut pending, error) in cases {
            let event = loop {
                let line = stdout.next_line().await?.expect("RPC output");
                let record: Value = serde_json::from_str(&line)?;
                match record["type"].as_str() {
                    Some("interaction_request") => {
                        let kind = &record["kind"];
                        assert_eq!(kind["owner_only"], true, "{record}");
                        let input = &kind["input"];
                        if id == "ancestor" {
                            assert_eq!(input["command"], ancestor["command"]);
                            assert_eq!(
                                input["additionalPermissions"]["fileSystem"]["readRoots"],
                                json!([parent])
                            );
                        } else {
                            assert_eq!(input["command"], copy["command"]);
                            assert_eq!(input["additionalPermissions"], scope);
                        }
                        let approval = &input["approvalScope"];
                        assert_eq!(approval["workspace"], json!(workspace));
                        assert_eq!(approval["mode"], "workspace-write");
                        assert_eq!(approval["backend"], "bubblewrap-seccomp");
                        assert!(
                            approval["policyVersion"]
                                .as_str()
                                .is_some_and(|s| !s.is_empty())
                        );
                        if id == "replaced" {
                            // A different directory now occupies the approved path.
                            fs::rename(&output, home.join("old-output"))?;
                            fs::create_dir(&output)?;
                        }
                        let value = pending.take().expect("unexpected approval");
                        let reply = json!({"type":"interaction_response","id":record["id"],
                        "response":{"type":"permission","value":value}});
                        stdin.write_all(format!("{reply}\n").as_bytes()).await?;
                    }
                    Some("tool_execution_end") => break record,
                    Some("response") if record["success"] == false => panic!("{record}"),
                    Some("agent_error" | "agent_end") => panic!("missing {id} result: {record}"),
                    _ => {}
                }
            };
            assert_eq!(event["toolCallId"], id);
            assert_eq!(event["isError"], error.is_some(), "{event}");
            assert!(pending.is_none(), "missing {id} approval: {event}");
            let result = &event["result"];
            let text = result["content"][0]["text"].as_str().unwrap();
            if let Some(code) = error {
                assert!(text.contains(code), "{event}");
                let detail = match id {
                    "inside" => "use_default",
                    "explicit-empty" => "at least one resource",
                    "unscoped" => "with_additional_permissions",
                    "unknown" => "additionalPermissions.fileSystem contains undeclared fields",
                    "malformed" => "additionalPermissions.network",
                    _ => code,
                };
                assert!(text.contains(detail), "{event}");
                assert!(!output.join("copy").exists());
                assert!(!home.join("old-output/copy").exists());
            } else if id == "approved" {
                assert_eq!(result["details"]["effectiveAdditionalPermissions"], scope);
                assert_eq!(fs::read_to_string(output.join("copy"))?, "fixture data");
            } else if id == "ordinary" {
                assert!(text.contains("isolated"), "{event}");
                fs::remove_file(output.join("copy"))?;
            } else if id == "ancestor" {
                assert!(text.contains("outside"), "{event}");
                assert_eq!(fs::read_to_string(workspace.join("result"))?, "done");
            } else {
                assert!(text.contains(workspace.to_str().unwrap()), "{event}");
            }
        }
        loop {
            let line = stdout.next_line().await?.expect("RPC output");
            if serde_json::from_str::<Value>(&line)?["type"] == "agent_end" {
                break;
            }
        }
        anyhow::Ok(())
    };
    tokio::try_join!(provider, client)?;
    drop(stdin);
    successful_stdout(child.wait_with_output().await?);
    Ok(())
}

#[cfg(target_os = "linux")]
fn environment_prompt(request: &Value) -> &str {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "system")
        .filter_map(|message| message["content"].as_str())
        .find(|prompt| prompt.contains("# Environment"))
        .expect("system prompt with an environment section")
}

// An explicit offline setting changes what a user can grant, even when
// the same Linux backend and host policy support proxy destinations.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_reports_host_support_separately_from_allowed_requests() -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let project = TestProject::new();
    let policy = project.1.join(".config/vanora/sandbox");
    fs::create_dir_all(&policy)?;
    fs::write(
        policy.join("linux-policy.json"),
        r#"{"network":"proxy-only","proxyDomains":{"packages.example.org":"allow"}}"#,
    )?;
    let config = project.1.join(".vanora");
    vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(&config)
        .set(&project.0, true)?;
    serde_json::to_writer(
        File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(config.join("sandbox.json"))?,
        &json!({"network":{"mode":"offline"}}),
    )?;
    let output = project
        .binary_command()
        .args(["sandbox", "--json", "status", "--workspace"])
        .arg(&project.0)
        .output()?;
    let status: Value = serde_json::from_str(&successful_stdout(output))?;
    let session = project.rpc_state(&["--permissions", "read-only"]).await;
    for caps in [&status["capabilities"], &session["sandboxCapabilities"]] {
        assert_eq!(caps["supported"]["domains"], true, "{caps}");
        assert_eq!(caps["allowed"]["domains"], false);
        assert_eq!(caps["allowed"]["writeRoots"], true);
        assert_eq!(caps["requestable"]["writeRoots"], false);
        assert_eq!(caps["requestable"]["domains"], false);
        assert_eq!(caps["effective"]["network"], "offline");
    }
    assert_eq!(status["capabilities"]["requestable"]["readRoots"], false);
    assert_eq!(
        session["sandboxCapabilities"]["requestable"]["readRoots"],
        true
    );
    Ok(())
}

// A one-command grant cannot exercise the lifetime boundary between two
// prompts, or independently approved and denied resources in a single request.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn rpc_resource_grants_follow_owner_decisions_across_turns() -> anyhow::Result<()> {
    let tree = TestProject::new();
    let project = TestProject(tree.0.join("workspace"), tree.1.clone());
    fs::create_dir(&project.0)?;
    let parent = tree.0.canonicalize()?;
    let home = project.1.canonicalize()?;
    let input = home.join("input");
    let denied = home.join("other");
    fs::create_dir(&input)?;
    fs::create_dir(&denied)?;
    fs::write(input.join("file"), "fixture")?;
    let config = home.join(".vanora");
    vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(&config)
        .set(&project.0, true)?;
    let policy = home.join(".config/vanora/sandbox");
    fs::create_dir_all(&policy)?;
    fs::write(
        policy.join("linux-policy.json"),
        r#"{"network":"proxy-only","proxyDomains":{"packages.example.org":"allow"}}"#,
    )?;
    let args = json!({"justification":"Read an input and write sibling output for this build",
        "additionalPermissions":{"fileSystem":{"readRoots":[input,denied], "writeRoots":[parent]},
            "network":{"domains":["Packages.Example.org"]}}});
    let src = shell_words::quote(input.to_str().unwrap());
    let hidden = shell_words::quote(denied.to_str().unwrap());
    let first = json!({"command":format!("test ! -e {hidden} && test -n \"$HTTPS_PROXY\" && cat {src}/file > ../copy")});
    let next =
        json!({"command":format!("test ! -w .. && test -z \"$HTTPS_PROXY\" && cat {src}/file")});
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let models = project.write_model_config_at(&format!("http://{}/v1", listener.local_addr()?));
    let mut child = project.spawn_rpc(
        &[
            "--provider",
            PROVIDER,
            "--model",
            MODEL,
            "--permissions",
            "ask-for-approval",
        ],
        &models,
    );
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let provider = async {
        for step in [
            Some(("resources", "request_permissions", args)),
            Some(("copy", "bash", first)),
            None,
            Some(("read", "bash", next)),
            None,
        ] {
            let mut socket = listener.accept().await?.0;
            let request = read_fixture_request(&mut socket).await;
            if let Some((id, name, arguments)) = step {
                assert!(
                    request["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["function"]["name"] == name),
                    "missing {name}"
                );
                if name == "bash" {
                    let prompt = environment_prompt(&request);
                    let (network, approved) = if id == "copy" {
                        (
                            "limited to the approved hosts",
                            format!(
                                "read {}; write {}; connect to packages.example.org:443",
                                input.display(),
                                parent.display()
                            ),
                        )
                    } else {
                        ("offline", format!("read {}", input.display()))
                    };
                    for fact in [
                        format!("Network for commands: {network}."),
                        format!("Approved for commands: {approved}."),
                    ] {
                        assert!(prompt.contains(&fact), "missing {fact:?}: {prompt}");
                    }
                }
                let call = json!({"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}});
                write_fixture_reply(&mut socket, json!({"tool_calls":[call]}), "tool_calls")
                    .await?;
            } else {
                write_fixture_reply(&mut socket, json!({"content":"Done"}), "stop").await?;
            }
        }
        anyhow::Ok(())
    };
    let client = async {
        for id in ["copy", "read"] {
            let prompt = json!({"type":"prompt","message":id});
            stdin.write_all(format!("{prompt}\n").as_bytes()).await?;
            let mut seen = false;
            loop {
                let line = stdout.next_line().await?.expect("RPC output");
                let record: Value = serde_json::from_str(&line)?;
                match record["type"].as_str() {
                    Some("interaction_request") => {
                        assert_eq!(id, "copy");
                        let kind = &record["kind"];
                        assert_eq!(kind["owner_only"], true);
                        assert_eq!(kind["tool_name"], "request_permissions");
                        let scope = &kind["input"]["additionalPermissions"];
                        let fs = &scope["fileSystem"];
                        let value = if fs["readRoots"] == json!([input]) {
                            "allow_resources_session"
                        } else if fs["readRoots"] == json!([denied]) {
                            "deny"
                        } else {
                            assert!(
                                fs["writeRoots"] == json!([parent])
                                    || scope["network"]["domains"]
                                        == json!(["packages.example.org:443"]),
                                "{record}"
                            );
                            "allow_turn"
                        };
                        let reply = json!({"type":"interaction_response","id":record["id"],"response":{"type":"permission","value":value}});
                        stdin.write_all(format!("{reply}\n").as_bytes()).await?;
                    }
                    Some("tool_execution_end") => {
                        assert_eq!(record["isError"], false, "{record}");
                        if record["toolCallId"] == "resources" {
                            assert!(
                                record["result"]["content"][0]["text"]
                                    .as_str()
                                    .unwrap()
                                    .contains(denied.to_str().unwrap())
                            );
                            continue;
                        }
                        assert_eq!(record["toolCallId"], id);
                        seen = true;
                        let scope = &record["result"]["details"]["effectiveAdditionalPermissions"];
                        assert_eq!(scope["fileSystem"]["readRoots"], json!([input]));
                        if id == "copy" {
                            assert_eq!(fs::read_to_string(parent.join("copy"))?, "fixture");
                            assert_eq!(
                                scope["network"]["domains"],
                                json!(["packages.example.org:443"])
                            );
                        } else {
                            assert_eq!(scope["network"]["domains"], json!([]));
                            assert_eq!(scope["fileSystem"]["writeRoots"], json!([]));
                            assert!(
                                record["result"]["content"][0]["text"]
                                    .as_str()
                                    .unwrap()
                                    .contains("fixture")
                            );
                        }
                    }
                    Some("agent_end") => break,
                    Some("response") if record["success"] == false => panic!("{record}"),
                    _ => {}
                }
            }
            assert!(seen, "missing {id} result");
        }
        anyhow::Ok(())
    };
    tokio::try_join!(provider, client)?;
    drop(stdin);
    successful_stdout(child.wait_with_output().await?);
    Ok(())
}

async fn write_fixture_reply(
    socket: &mut tokio::net::TcpStream,
    delta: Value,
    reason: &str,
) -> std::io::Result<()> {
    let chunk = json!({"id":"fixture-tool","object":"chat.completion.chunk","model":MODEL,
        "choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
    let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    socket.write_all(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
    ).as_bytes()).await
}

async fn read_fixture_request(socket: &mut tokio::net::TcpStream) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut reader = BufReader::new(socket);
        let mut header = String::new();
        let mut content_length = None;
        loop {
            header.clear();
            assert!(reader.read_line(&mut header).await.unwrap() > 0);
            if header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; content_length.expect("fixture request content length")];
        reader.read_exact(&mut body).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    })
    .await
    .expect("fixture provider received a complete request")
}

fn rpc_response_with_id<'a>(records: &'a [Value], id: &str) -> &'a Value {
    records
        .iter()
        .find(|record| record["type"] == "response" && record["id"] == id)
        .unwrap_or_else(|| panic!("missing RPC response {id:?} in {records:?}"))
}

fn successful_stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "Vanora exited with {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("CLI prints UTF-8")
}

#[tokio::test]
async fn rpc_set_goal_applies_persists_and_reports_the_codex_command_input() {
    let project = TestProject::new();
    let store = project.store();
    let session = create_session(&store, None);
    // Setting a goal starts a continuation. Answer its provider request with a
    // permanent 400 so the automatic turn fails fast instead of retrying, and
    // the session can report its state.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind a rejecting provider socket");
    let base_url = format!(
        "http://{}/v1",
        listener.local_addr().expect("provider address")
    );
    let rejecting = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            read_fixture_request(&mut socket).await;
            // Quota wording is permanent: the automatic turn stops instead of retrying.
            let body = r#"{"error":{"message":"insufficient_quota: the fixture quota is exhausted","type":"insufficient_quota"}}"#;
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let models_path = project.write_model_config_at(&base_url);
    let records = project
        .rpc_records_with_models(
            &["--session", &session.id.to_string()],
            concat!(
                r#"{"type":"set_goal","id":"goal-set","input":{"action":"set","objective":"Align /goal with Codex"}}"#,
                "\n",
                r#"{"type":"get_state","id":"state"}"#,
                "\n",
            )
            .as_bytes(),
            &models_path,
        )
        .await;
    rejecting.abort();

    let set_goal = records
        .iter()
        .find(|record| record["id"] == "goal-set")
        .expect("set_goal response");
    assert_eq!(set_goal["success"], true, "{set_goal}");
    assert_eq!(
        set_goal["data"]["goal"]["goal"]["title"],
        "Align /goal with Codex"
    );
    assert_eq!(set_goal["data"]["goal"]["goal"]["status"], "active");
    assert!(
        set_goal["data"]["message"]
            .as_str()
            .unwrap()
            .contains("Align /goal with Codex")
    );

    let state = records
        .iter()
        .find(|record| record["id"] == "state")
        .unwrap_or_else(|| panic!("get_state response missing; records: {records:#?}"));
    assert_eq!(
        state["data"]["goal"]["goal"]["title"],
        "Align /goal with Codex"
    );

    let persisted = store.load(session.id).expect("load persisted session");
    let goal_entry = persisted
        .entries
        .iter()
        .rev()
        .find(|entry| entry.kind == "goal_state")
        .expect("persisted goal_state entry");
    assert_eq!(goal_entry.data["goal"]["title"], "Align /goal with Codex");
    // Running the goal records usage checkpoints, so a refused replacement must
    // be checked against the entry count it started from.
    let goal_entries_before = persisted
        .entries
        .iter()
        .filter(|entry| entry.kind == "goal_state")
        .count();

    // A second goal is refused, like Codex, without touching the stored goal.
    let records = project
        .rpc_records(
            &["--session", &session.id.to_string()],
            br#"{"type":"set_goal","id":"goal-bad","input":{"action":"set","objective":"Replace it"}}
"#,
        )
        .await;
    let failed = records
        .iter()
        .find(|record| record["id"] == "goal-bad")
        .expect("failed set_goal response");
    assert_eq!(failed["success"], false, "{failed}");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("unfinished goal"),
        "{failed}"
    );
    let persisted = store.load(session.id).expect("load persisted session");
    assert_eq!(
        persisted
            .entries
            .iter()
            .filter(|entry| entry.kind == "goal_state")
            .count(),
        goal_entries_before
    );
}

#[tokio::test]
async fn rpc_surfaces_invalid_models_json_provider_warning_on_stderr() {
    let project = TestProject::new();
    let models = json!({
        "providers": {
            (PROVIDER): {
                "api": "openai-completions",
                "apiKey": "session-fixture-key",
                "baseUrl": "http://127.0.0.1:9/v1",
                "models": [{"id": MODEL}],
            },
            "broken-provider": {
                "api": "openai-completions",
                "baseUrl": "http://127.0.0.1:9/v1",
                "models": [{"id": "bad", "contextWindow": "32000"}],
            },
        },
    });
    let models_path = project.0.join("models-with-typo.json");
    fs::write(&models_path, models.to_string()).expect("write models.json fixture");

    let mut child = project.spawn_rpc(&["--provider", PROVIDER, "--model", MODEL], &models_path);
    let mut stdin = child.stdin.take().expect("rpc stdin");
    stdin
        .write_all(b"{\"type\":\"get_state\",\"id\":\"state\"}\n")
        .await
        .expect("write get_state request");
    drop(stdin);

    let output = child.wait_with_output().await.expect("wait for rpc exit");
    assert!(
        output.status.success(),
        "rpc should succeed despite broken sibling provider; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let records: Vec<Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("stdout must stay pure JSONL"))
        .collect();
    let state = records
        .iter()
        .find(|record| record["id"] == "state")
        .expect("get_state response");
    assert_eq!(state["success"], true, "{state}");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ignoring invalid model provider") && stderr.contains("broken-provider"),
        "expected models.json warning on stderr, got: {stderr:?}"
    );
}

#[tokio::test]
async fn json_admin_subcommands_cover_auth_plugin_trust_sandbox_and_im_setup() {
    let project = TestProject::new();
    let agent_dir = project.1.join(".vanora");
    fs::create_dir_all(&agent_dir).expect("create agent dir");

    // 1. `vanora auth list` reports built-in OAuth + API-key providers and custom models.json providers.
    let models_path = project.write_model_config();
    let auth_list_out = project
        .binary_command()
        .env("VANORA_AGENT_DIR", &agent_dir)
        .env("VANORA_MODELS_PATH", &models_path)
        .args(["auth", "list"])
        .stdin(Stdio::null())
        .output()
        .expect("run vanora auth list");
    let stdout = successful_stdout(auth_list_out);
    let parsed: Value = serde_json::from_str(stdout.trim()).expect("parse auth list JSON");
    let providers = parsed["providers"].as_array().expect("providers array");
    assert!(
        providers.len() >= 30,
        "expected >=30 providers, got {}",
        providers.len()
    );
    let anthropic = providers
        .iter()
        .find(|item| item["id"] == "anthropic")
        .expect("anthropic provider");
    assert_eq!(anthropic["oauthSupported"], true);
    assert_eq!(anthropic["apiKeySupported"], true);
    let custom = providers
        .iter()
        .find(|item| item["id"] == PROVIDER)
        .expect("custom models.json provider");
    assert_eq!(custom["custom"], true);
    assert_eq!(custom["configured"], true);

    // 2. `vanora auth login anthropic --auth-type api_key` + `vanora auth logout anthropic`
    let mut login_child = tokio::process::Command::new(env!("CARGO_BIN_EXE_vanora"))
        .current_dir(&project.0)
        .env("HOME", &project.1)
        .env("USERPROFILE", &project.1)
        .env("VANORA_AGENT_DIR", &agent_dir)
        .args([
            "auth",
            "login",
            "anthropic",
            "--auth-type",
            "api_key",
            "--no-browser",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn vanora auth login");
    let mut login_stdin = login_child.stdin.take().expect("login stdin");
    login_stdin
        .write_all(b"{\"type\":\"answer\",\"id\":1,\"value\":\"sk-ant-test-key-12345\"}\n")
        .await
        .expect("write api key answer");
    // A client may leave its end of the pipe open; the command still finishes.
    let login_out = tokio::time::timeout(Duration::from_secs(30), login_child.wait_with_output())
        .await
        .expect("auth login waited for its input to close")
        .expect("wait for auth login");
    drop(login_stdin);
    assert!(
        login_out.status.success(),
        "auth login failed: stdout={} stderr={}",
        String::from_utf8_lossy(&login_out.stdout),
        String::from_utf8_lossy(&login_out.stderr)
    );
    let login_events: Vec<Value> = String::from_utf8_lossy(&login_out.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("parse auth login JSONL"))
        .collect();
    assert!(
        login_events
            .iter()
            .any(|ev| ev["type"] == "prompt" && ev["kind"] == "secret"),
        "{login_events:?}"
    );
    assert!(
        login_events
            .iter()
            .any(|ev| ev["type"] == "logged_in" && ev["provider"] == "anthropic"),
        "{login_events:?}"
    );

    let logout_out = project
        .binary_command()
        .env("VANORA_AGENT_DIR", &agent_dir)
        .args(["auth", "logout", "anthropic"])
        .stdin(Stdio::null())
        .output()
        .expect("run vanora auth logout");
    let logout_json: Value =
        serde_json::from_str(successful_stdout(logout_out).trim()).expect("logout JSON");
    assert_eq!(logout_json["type"], "logged_out");
    assert_eq!(logout_json["removed"], true);

    // 3. `vanora plugin-trust status|trust|revoke`
    let plugin_dir = project.0.join(".vanora/plugins/demo-plugin");
    fs::create_dir_all(&plugin_dir).expect("create plugin dir");
    fs::write(
        plugin_dir.join("plugin.json"),
        r#"{"apiVersion":2,"id":"demo-plugin","name":"demo-plugin","version":"0.1.0","runtime":{"kind":"wasm","entry":"plugin.wasm"}}"#,
    )
    .expect("write plugin.json");
    fs::write(plugin_dir.join("plugin.wasm"), b"\0asm\x01\0\0\0").expect("write plugin.wasm");

    let pt_status = project
        .binary_command()
        .env("VANORA_AGENT_DIR", &agent_dir)
        .args([
            "plugin-trust",
            "status",
            "--workspace",
            project.0.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .output()
        .expect("plugin-trust status");
    let pt_status_json: Value =
        serde_json::from_str(successful_stdout(pt_status).trim()).expect("status JSON");
    assert_eq!(pt_status_json["plugins"][0]["name"], "demo-plugin");
    assert_eq!(pt_status_json["plugins"][0]["trusted"], false);
    assert!(
        pt_status_json["plugins"][0]["hash"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"),
        "{pt_status_json}"
    );

    let pt_trust = project
        .binary_command()
        .env("VANORA_AGENT_DIR", &agent_dir)
        .args([
            "plugin-trust",
            "trust",
            "--workspace",
            project.0.to_str().unwrap(),
            "--plugin",
            "demo-plugin",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("plugin-trust trust");
    let pt_trust_json: Value =
        serde_json::from_str(successful_stdout(pt_trust).trim()).expect("trust JSON");
    assert_eq!(pt_trust_json["plugins"][0]["trusted"], true);

    let pt_revoke = project
        .binary_command()
        .env("VANORA_AGENT_DIR", &agent_dir)
        .args([
            "plugin-trust",
            "revoke",
            "--workspace",
            project.0.to_str().unwrap(),
            "--plugin",
            "demo-plugin",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("plugin-trust revoke");
    let pt_revoke_json: Value =
        serde_json::from_str(successful_stdout(pt_revoke).trim()).expect("revoke JSON");
    assert_eq!(pt_revoke_json["plugins"][0]["trusted"], false);

    // 4. `vanora sandbox --json status`
    let sb_out = project
        .binary_command()
        .env("VANORA_AGENT_DIR", &agent_dir)
        .args([
            "sandbox",
            "--json",
            "status",
            "--workspace",
            project.0.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .output()
        .expect("sandbox --json status");
    let sb_stdout = String::from_utf8_lossy(&sb_out.stdout);
    let sb_json: Value = serde_json::from_str(sb_stdout.trim()).expect("sandbox status JSON");
    assert!(sb_json["ok"].is_boolean(), "{sb_json}");
    assert!(sb_json["networkRequest"].is_string(), "{sb_json}");
    assert_eq!(sb_json["isReady"], sb_json["capabilities"].is_object());
    if sb_json["isReady"] == true {
        let effective = &sb_json["capabilities"]["effective"];
        assert_eq!(effective["mode"], sb_json["mode"]);
        assert_eq!(effective["network"], sb_json["networkRequest"]);
    }
    assert!(sb_json["summary"].as_str().is_some_and(|s| !s.is_empty()));

    // 5. `vanora im-setup platforms | verify | save | inspect`
    let im_platforms_out = project
        .binary_command()
        .args(["im-setup", "platforms"])
        .stdin(Stdio::null())
        .output()
        .expect("im-setup platforms");
    let im_platforms: Value = serde_json::from_str(successful_stdout(im_platforms_out).trim())
        .expect("im-setup platforms JSON");
    assert_eq!(
        im_platforms["platforms"].as_array().unwrap().len(),
        5,
        "{im_platforms}"
    );

    let mut verify_child = tokio::process::Command::new(env!("CARGO_BIN_EXE_vanora"))
        .current_dir(&project.0)
        .args(["im-setup", "verify", "--platform", "telegram"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn im-setup verify");
    let mut verify_stdin = verify_child.stdin.take().unwrap();
    verify_stdin
        .write_all(b"{\"values\":{\"TELEGRAM_BOT_TOKEN\":\"bad-token\"}}\n")
        .await
        .unwrap();
    drop(verify_stdin);
    let verify_out = verify_child.wait_with_output().await.unwrap();
    assert!(verify_out.status.success());
    let verify_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&verify_out.stdout).trim()).unwrap();
    assert_eq!(verify_json["ok"], false);
    assert_eq!(verify_json["focus"], "TELEGRAM_BOT_TOKEN");

    let im_config_path = agent_dir.join("im.json");
    let mut save_child = tokio::process::Command::new(env!("CARGO_BIN_EXE_vanora"))
        .current_dir(&project.0)
        .args([
            "im-setup",
            "save",
            "--platform",
            "telegram",
            "--config",
            im_config_path.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn im-setup save");
    let mut save_stdin = save_child.stdin.take().unwrap();
    save_stdin
        .write_all(
            b"{\"values\":{\"TELEGRAM_BOT_TOKEN\":\"123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw\"},\"owners\":[\"telegram:42\"]}\n",
        )
        .await
        .unwrap();
    drop(save_stdin);
    let save_out = save_child.wait_with_output().await.unwrap();
    assert!(
        save_out.status.success(),
        "im-setup save failed: {}",
        String::from_utf8_lossy(&save_out.stderr)
    );
    let save_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&save_out.stdout).trim()).unwrap();
    assert_eq!(save_json["ok"], true);
    assert_eq!(save_json["created"], true);
}

// The other setup commands never launch an adapter. Pairing exercises both directions of
// the channel protocol with only the Vanora binary and a local Bot API endpoint.
#[tokio::test]
async fn telegram_pairing_receives_and_confirms_a_dm_in_process() {
    use axum::{Json, Router, routing::post};

    let project = TestProject::new();
    // A stale executable must not be able to intercept credentials for an internal platform.
    let plugins = project.1.join(".vanora/im/plugins");
    fs::create_dir_all(&plugins).unwrap();
    fs::write(
        plugins.join(format!(
            "vanora-channel-telegram{}",
            std::env::consts::EXE_SUFFIX
        )),
        b"stale",
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let input = json!({
        "telegramUsername": "test_bot",
        "values": {
            "TELEGRAM_BOT_TOKEN": "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw",
            "TELEGRAM_API_BASE": format!("http://{}", listener.local_addr().unwrap()),
        }
    });
    let mut child = tokio::process::Command::from(project.binary_command())
        .args(["im-setup", "pair", "telegram"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{input}\n").as_bytes())
        .await
        .unwrap();
    let mut events = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = events.next_line().await.unwrap().unwrap();
    let code = serde_json::from_str::<Value>(&first).unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned();
    let (sent, mut replies) = tokio::sync::mpsc::unbounded_channel();
    let api = Router::new()
        .route(
            "/{bot}/getMe",
            post(|| async { Json(json!({"ok": true, "result": {"id": 1}})) }),
        )
        .route(
            "/{bot}/getUpdates",
            post(move |Json(request): Json<Value>| async move {
                if request["offset"].as_i64().unwrap_or_default() > 0 {
                    return std::future::pending().await;
                }
                Json(json!({"ok": true, "result": [{"update_id": 1, "message": {
                    "message_id": 1, "text": code, "from": {"id": 42},
                    "chat": {"id": 42, "type": "private"}
                }}]}))
            }),
        )
        .route(
            "/{bot}/sendMessage",
            post(move |Json(body): Json<Value>| async move {
                sent.send(body).unwrap();
                Json(json!({"ok": true, "result": {"message_id": 2}}))
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let mut output = Vec::new();
    while let Some(line) = events.next_line().await.unwrap() {
        output.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    let status = child.wait().await.unwrap();
    server.abort();
    let _ = server.await;
    assert!(status.success(), "{output:?}");
    assert!(
        output
            .iter()
            .any(|e| e["type"] == "paired" && e["owner"] == "telegram:42"),
        "{output:?}"
    );
    let reply = replies.try_recv().expect("confirmation sent to the owner");
    assert_eq!(reply["chat_id"].as_str(), Some("42"));
    assert!(reply["text"].as_str().is_some_and(|text| !text.is_empty()));
}
