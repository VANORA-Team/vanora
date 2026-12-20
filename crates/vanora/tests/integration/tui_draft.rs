//! Composer and session behavior in a real terminal using a loopback model.

use std::{
    fs,
    io::{Read, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc as async_mpsc},
};

const MODEL: &str = "draft-fixture-model";
const PROVIDER: &str = "draft-fixture";
const TIMEOUT: Duration = Duration::from_secs(45);
/// How long Enter has to send the draft once the run is over.
const SEND_TIMEOUT: Duration = Duration::from_secs(15);

struct Terminal {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: mpsc::Receiver<Vec<u8>>,
    _master: Box<dyn MasterPty + Send>,
}

impl Terminal {
    fn open(workspace: &Path, home: &Path, models: &Path, model_args: &[&str]) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open PTY");
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_vanora"));
        command.arg("--no-plugins");
        command.args(model_args);
        command.cwd(workspace);
        command.env("HOME", home);
        command.env("USERPROFILE", home);
        command.env("VANORA_AGENT_DIR", home.join(".vanora"));
        command.env_remove("VANORA_DAEMON_FILE");
        command.env_remove("VANORA_RELAY_URL");
        command.env_remove("VANORA_RELAY_ACCESS_TOKEN");
        command.env("TERM", "xterm-256color");
        command.env("VANORA_MODELS_PATH", models);
        command.env("AWS_EC2_METADATA_DISABLED", "true");
        let child = pair.slave.spawn_command(command).expect("start Vanora TUI");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let writer = pair.master.take_writer().unwrap();
        let (send, output) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = [0; 8192];
            while let Ok(count) = reader.read(&mut bytes) {
                if count == 0 || send.send(bytes[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            writer,
            output,
            _master: pair.master,
        }
    }

    /// `text` into the editor as the terminal delivers it: a bracketed paste where the terminal
    /// supports one, keystrokes through a Windows console.
    fn type_text(&mut self, text: &str) {
        if cfg!(windows) {
            write!(self.writer, "{text}").unwrap();
        } else {
            write!(self.writer, "\x1b[200~{text}\x1b[201~").unwrap();
        }
        self.writer.flush().unwrap();
    }

    fn press_enter(&mut self) {
        write!(self.writer, "\r").unwrap();
        self.writer.flush().unwrap();
    }

    /// Waits for `text` in what the TUI writes from now on.
    fn wait_for(&mut self, text: &str) {
        let deadline = Instant::now() + TIMEOUT;
        let mut captured = Vec::new();
        loop {
            let chunk = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| {
                    panic!(
                        "Vanora TUI did not write {text:?}; terminal tail: {:?}",
                        String::from_utf8_lossy(&captured)
                    )
                });
            captured.extend(chunk);
            if captured
                .windows(text.len())
                .any(|window| window == text.as_bytes())
            {
                return;
            }
            if captured.len() > 16_384 {
                let excess = captured.len() - 16_384;
                captured.drain(..excess);
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
    }
}

async fn request(stream: &mut BufReader<TcpStream>) -> Vec<u8> {
    let mut start = String::new();
    stream.read_line(&mut start).await.unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        let read = stream.read_line(&mut header).await.unwrap();
        if read == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.unwrap();
    body
}

fn chunk(delta: Value, finish_reason: Option<&str>) -> String {
    let value = json!({
        "id": "draft-tui-test",
        "object": "chat.completion.chunk",
        "model": MODEL,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
    });
    format!("data: {value}\n\n")
}

async fn send(stream: &mut BufReader<TcpStream>, text: &str) {
    let stream = stream.get_mut();
    stream.write_all(text.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
}

/// The text of the last user message `invocation` sends the model.
fn last_user_text(invocation: &Value) -> String {
    fn text(value: &Value) -> String {
        match value {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts.iter().map(text).collect(),
            Value::Object(fields) => fields.get("text").map(text).unwrap_or_default(),
            _ => String::new(),
        }
    }
    invocation["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|message| message["role"] == "user")
        .map(|message| text(&message["content"]))
        .unwrap_or_default()
}

/// A loopback model. A request without tools is the session's title, answered at once. Every
/// agent request reports its last user message; the first one's reply starts and then waits for
/// `release`, so the run stays open while the test types, and the later ones are answered at once.
async fn model(release: Arc<Notify>) -> (String, async_mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (prompts, received) = async_mpsc::unbounded_channel();
    let held = Arc::new(AtomicBool::new(false));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (prompts, release, held) =
                (prompts.clone(), Arc::clone(&release), Arc::clone(&held));
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let invocation: Value =
                    serde_json::from_slice(&request(&mut stream).await).unwrap();
                send(
                    &mut stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await;
                let agent = invocation["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty());
                if !agent {
                    let title = chunk(
                        json!({"role": "assistant", "content": "Draft fixture"}),
                        Some("stop"),
                    );
                    send(&mut stream, &format!("{title}data: [DONE]\n\n")).await;
                    return;
                }
                let _ = prompts.send(last_user_text(&invocation));
                send(
                    &mut stream,
                    &chunk(
                        json!({"role": "assistant", "content": "Working on it."}),
                        None,
                    ),
                )
                .await;
                if !held.swap(true, Ordering::SeqCst) {
                    release.notified().await;
                }
                let done = chunk(json!({"content": " Done."}), Some("stop"));
                send(&mut stream, &format!("{done}data: [DONE]\n\n")).await;
            });
        }
    });
    (base, received)
}

fn fixture_terminal(directory: &Path, base: &str, settings: Option<Value>) -> Terminal {
    let home = directory.join("home");
    let workspace = directory.join("workspace");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&workspace).unwrap();
    // A decided workspace opens without the trust dialog.
    vanora::runtime::workspace_trust::WorkspaceTrustStore::new(home.join(".vanora"))
        .set(&workspace, false)
        .unwrap();
    if let Some(settings) = settings {
        fs::write(home.join(".vanora/settings.json"), settings.to_string()).unwrap();
    }
    let models = directory.join("models.json");
    fs::write(
        &models,
        json!({
            "providers": {
                (PROVIDER): {
                    "api": "openai-completions",
                    "apiKey": "local-fixture",
                    "baseUrl": base,
                    "models": [{"id": MODEL}]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut terminal = Terminal::open(
        &workspace,
        &home,
        &models,
        &["--provider", PROVIDER, "--model", MODEL],
    );
    terminal.wait_for(MODEL);
    terminal
}

// A real terminal is needed to exercise the CLI's daemon launcher and the lifetime
// of the connection after the front end goes away.
#[tokio::test]
async fn im_reconnect_from_the_panel_survives_closing_the_terminal() -> anyhow::Result<()> {
    use vanora::remote::RemotePeer;
    use vanora::runtime::daemon;
    let tmp = tempfile::tempdir()?;
    let mut terminal = fixture_terminal(tmp.path(), "http://127.0.0.1:1/v1", None);
    let directory = tmp.path().join("home/.vanora");
    let path = daemon::default_daemon_path(&directory);
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::process::Command::new(env!("CARGO_BIN_EXE_vanora"))
                .env("VANORA_DAEMON_FILE", &self.0)
                .args(["daemon", "stop"])
                .output();
        }
    }
    let _cleanup = Cleanup(path.clone());
    fs::write(
        directory.join("im.json"),
        json!({
            "owners": ["feishu:local"],
            "channels": [{"name":"feishu","adapter":"feishu","managed":true,"enabled":false,
                "inheritEnv":false,"env":{"FEISHU_APP_ID":"cli_local","FEISHU_APP_SECRET":"local",
                "FEISHU_VERIFICATION_TOKEN":"test","FEISHU_LISTEN":"127.0.0.1:0"}}]
        })
        .to_string(),
    )?;
    terminal.type_text("/im");
    terminal.press_enter();
    terminal.wait_for("Disconnected");
    assert!(!path.exists());
    terminal.writer.write_all(b"\x1b[B\x1b[Br")?;
    // The terminal can paint only the changed suffix of the connection status.
    terminal.wait_for("disconnect and re-pair");
    drop(terminal);
    let endpoint = daemon::read_daemon_endpoint(&path)?.unwrap();
    let peer = RemotePeer::new(&endpoint.url, endpoint.token)?;
    assert_eq!(peer.im_accounts(false).await?["feishu"], "Connected");
    Ok(())
}

// The old Core had owner-only LAN administration but no Remote settings route.
// Run it in a separate process so the real launcher can stop it and reuse its socket.
#[cfg(unix)]
async fn serve_legacy_core(directory: &Path) -> anyhow::Result<()> {
    use axum::{Json, Router, routing::get};
    use vanora::runtime::daemon;

    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let keys = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let cert = keys.cert.pem();
    let key = keys.signing_key.serialize_pem();
    fs::create_dir_all(directory.join("identity"))?;
    fs::write(directory.join("identity/lan.pem"), cert.clone() + &key)?;
    let tls = axum_server::tls_rustls::RustlsConfig::from_pem(cert.into(), key.into()).await?;
    let app = Router::new().route("/v2/lan/devices", get(|| async { Json(json!([])) }));
    let path = daemon::default_daemon_path(directory);
    let pid = std::process::id();
    daemon::write_daemon_endpoint(
        &path,
        &daemon::DaemonEndpoint {
            url: format!("https://{}", listener.local_addr()?),
            additional_lan_addresses: vec![],
            token: "legacy-owner".into(),
            pid,
            pid_start_ticks: daemon::process_start_ticks(pid),
        },
    )?;
    println!("\nready");
    let server = axum_server::from_tcp_rustls(listener.into_std()?, tls)?;
    tokio::select! {
        result = server.serve(app.into_make_service()) => result?,
        _ = stop.recv() => daemon::remove_daemon_endpoint(&path)?,
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn relay_switch_replaces_legacy_core_only_after_confirmation() -> anyhow::Result<()> {
    use std::process::{Command, Stdio};
    use vanora::runtime::daemon;

    if let Some(directory) = std::env::var_os("VANORA_TEST_LEGACY_CORE_DIR") {
        return serve_legacy_core(Path::new(&directory)).await;
    }
    let temp = tempfile::tempdir()?;
    let mut terminal = fixture_terminal(temp.path(), "http://127.0.0.1:1/v1", None);
    let directory = temp.path().join("home/.vanora");
    let path = daemon::default_daemon_path(&directory);
    let switches = directory.join("remote-switches.json");
    fs::write(&switches, r#"{"enabled":true,"relay":false}"#)?;
    let mut legacy = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "tui_draft::relay_switch_replaces_legacy_core_only_after_confirmation",
            "--nocapture",
        ])
        .env("VANORA_TEST_LEGACY_CORE_DIR", &directory)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(legacy.stdout.take().unwrap()).lines();
    while lines.next_line().await?.as_deref() != Some("ready") {
        anyhow::ensure!(legacy.try_wait()?.is_none(), "legacy Core failed to start");
    }
    let old = daemon::read_daemon_endpoint(&path)?.unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = Command::new(env!("CARGO_BIN_EXE_vanora"))
                .env("VANORA_DAEMON_FILE", &self.0)
                .args(["daemon", "stop"])
                .output();
        }
    }
    let _cleanup = Cleanup(path.clone());
    terminal.type_text("/remote");
    terminal.press_enter();
    terminal.wait_for("Relay");
    terminal.writer.write_all(b"\x1b[B\r")?;
    terminal.wait_for("Restart");
    terminal.writer.write_all(b"n")?;
    terminal.wait_for("Relay");
    assert!(daemon::read_daemon_endpoint(&path)?.as_ref() == Some(&old));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&switches)?)?["relay"],
        false
    );

    terminal.press_enter();
    terminal.wait_for("Restart");
    terminal.writer.write_all(b"y")?;
    terminal.wait_for("Relay");
    let new = daemon::read_daemon_endpoint(&path)?.unwrap();
    assert_ne!(new.pid, old.pid);
    assert!(legacy.wait().await?.success());
    assert_eq!(new.url, old.url);
    let saved: Value = serde_json::from_slice(&fs::read(switches)?)?;
    assert_eq!(saved["enabled"], true);
    assert_eq!(saved["relay"], true);
    Ok(())
}

#[test]
fn workspace_trust_cancellation_exits_before_resume_without_saving() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let workspace = temp.path().join("unreviewed-project");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&workspace).unwrap();
    let store = vanora::runtime::workspace_trust::WorkspaceTrustStore::new(home.join(".vanora"));
    // A missing session would fail if startup continued after cancelling the review.
    for keys in [b"\r".as_slice(), b"\x1b[B\x1b", b"\x03"] {
        let mut terminal = Terminal::open(
            &workspace,
            &home,
            &temp.path().join("models.json"),
            &["--resume", "50000000-0000-4000-8000-000000000001"],
        );
        terminal.wait_for("Trust this workspace?");
        terminal.writer.write_all(keys).unwrap();
        terminal.writer.flush().unwrap();
        assert!(terminal.child.wait().unwrap().success());
        assert_eq!(store.status(&workspace).unwrap().trusted, None);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_diagnostics_follow_alternate_screen_restoration() {
    let tmp = tempfile::tempdir().unwrap();
    let missing_prompt = tmp.path().join("missing-prompt.md");
    let settings = json!({"prompts": [missing_prompt]});
    let mut terminal = fixture_terminal(tmp.path(), "http://127.0.0.1:1/v1", Some(settings));
    terminal.type_text("/exit");
    terminal.press_enter();

    let diagnostic = "vanora: could not inspect prompt template";
    let deadline = Instant::now() + TIMEOUT;
    let mut captured = Vec::new();
    loop {
        let chunk = terminal
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("runtime diagnostic after leaving the TUI");
        captured.extend(chunk);
        let output = String::from_utf8_lossy(&captured);
        if let Some(warning) = output.find(diagnostic) {
            let restored = output.find("\x1b[?1049l").expect("restore primary screen");
            assert!(restored < warning, "{output:?}");
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tabs_opened_after_login_can_send_to_the_authenticated_model() {
    let (base, mut prompts) = model(Arc::new(Notify::new())).await;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&workspace).unwrap();
    let agent_dir = home.join(".vanora");
    vanora::runtime::workspace_trust::WorkspaceTrustStore::new(&agent_dir)
        .set(&workspace, false)
        .unwrap();
    fs::write(
        agent_dir.join("settings.json"),
        json!({"defaultModel": format!("groq/{MODEL}")}).to_string(),
    )
    .unwrap();
    let models = tmp.path().join("models.json");
    fs::write(
        &models,
        json!({"providers": {"groq": {
            "api": "openai-completions",
            "baseUrl": base,
            "models": [{"id": MODEL}],
        }}})
        .to_string(),
    )
    .unwrap();

    let mut terminal = Terminal::open(&workspace, &home, &models, &[]);
    terminal.wait_for("kind=login");
    terminal.writer.write_all(b"\x1b[B").unwrap();
    terminal.press_enter();
    terminal.wait_for("kind=login");
    terminal.type_text("groq");
    terminal.press_enter();
    terminal.wait_for("kind=login");
    terminal.type_text("local-fixture");
    terminal.press_enter();
    terminal.wait_for("ready");

    // Replace the first tab's status so the terminal diff writes the second tab's "ready".
    terminal.type_text("/goal");
    terminal.press_enter();
    terminal.wait_for("currently");
    terminal.type_text("/new");
    terminal.press_enter();
    terminal.wait_for("ready");
    terminal.type_text("Send from the second tab.");
    terminal.press_enter();
    let prompt = tokio::time::timeout(SEND_TIMEOUT, prompts.recv())
        .await
        .expect("the second tab sent its prompt to the authenticated model")
        .unwrap();
    assert_eq!(prompt, "Send from the second tab.");
}
