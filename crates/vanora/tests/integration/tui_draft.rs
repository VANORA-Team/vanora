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
    master: Box<dyn MasterPty + Send>,
}

impl Terminal {
    fn open(workspace: &Path, home: &Path, models: &Path, model_args: &[&str]) -> Self {
        Self::open_with(workspace, home, models, model_args, false)
    }

    /// A terminal on the shared Core when `shared_core` is set, which the terminal starts as a
    /// background process of the test's home; otherwise on a Core of its own.
    fn open_with(
        workspace: &Path,
        home: &Path,
        models: &Path,
        model_args: &[&str],
        shared_core: bool,
    ) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open PTY");
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_vanora"));
        // A terminal on its own Core leaves no background process behind.
        if !shared_core {
            command.arg("--no-daemon");
        }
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
            master: pair.master,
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

    /// Types `text` and presses Enter once the TUI shows `echo`. A Windows console delivers
    /// keystrokes that arrive together as one paste, which keeps a trailing Enter as text, so
    /// Enter waits until the typed text has landed.
    fn submit(&mut self, text: &str, echo: &str) {
        self.type_text(text);
        self.wait_for(echo);
        self.press_enter();
    }

    /// Makes the TUI write its whole screen again, as a resized terminal does, so text it
    /// already showed can be read even where its frame diff left those cells alone.
    fn repaint(&self) {
        let mut size = self.master.get_size().expect("read the PTY size");
        // Only a size the terminal does not have yet has an effect.
        size.cols = if size.cols == 120 { 121 } else { 120 };
        self.master.resize(size).expect("resize the PTY");
    }

    /// Waits for `text` in what the TUI writes from now on.
    fn wait_for(&mut self, text: &str) {
        self.wait_for_each(&[text]);
    }

    /// Waits for each of `texts` in what the TUI writes from now on, each one after the one
    /// before it, even when they arrive in the same chunk.
    fn wait_for_each(&mut self, texts: &[&str]) {
        let deadline = Instant::now() + TIMEOUT;
        let mut captured = Vec::new();
        for text in texts {
            loop {
                if let Some(start) = captured
                    .windows(text.len())
                    .position(|window| window == text.as_bytes())
                {
                    captured.drain(..start + text.len());
                    break;
                }
                if captured.len() > 16_384 {
                    let excess = captured.len() - 16_384;
                    captured.drain(..excess);
                }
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
                self.answer_cursor_queries(&mut captured);
            }
        }
    }

    /// ConPTY asks the terminal for its cursor position before it starts the
    /// child; without the answer the TUI never gets to draw.
    fn answer_cursor_queries(&mut self, captured: &mut Vec<u8>) {
        const QUERY: &[u8] = b"\x1b[6n";
        const REPLY: &[u8] = b"\x1b[1;1R";
        let mut replies = 0;
        while let Some(index) = captured
            .windows(QUERY.len())
            .position(|window| window == QUERY)
        {
            captured.drain(index..index + QUERY.len());
            replies += 1;
        }
        if replies > 0 {
            let reply = REPLY.repeat(replies);
            let _ = self.writer.write_all(&reply);
            let _ = self.writer.flush();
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
/// agent request reports the model it asks for and its last user message; the first one's reply
/// starts and then waits for `release`, so the run stays open while the test types, and the later
/// ones are answered at once.
async fn model(release: Arc<Notify>) -> (String, async_mpsc::UnboundedReceiver<(String, String)>) {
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
                let model = invocation["model"].as_str().unwrap_or_default().to_owned();
                let _ = prompts.send((model, last_user_text(&invocation)));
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

/// A terminal on a provider of its own, for the tests that run only where a POSIX terminal does.
#[cfg(unix)]
fn fixture_terminal(directory: &Path, base: &str, settings: Option<Value>) -> Terminal {
    fixture_terminal_with(directory, base, settings, false)
}

fn fixture_terminal_with(
    directory: &Path,
    base: &str,
    settings: Option<Value>,
    shared_core: bool,
) -> Terminal {
    write_fixture(directory, base, settings);
    open_fixture_terminal(directory, shared_core)
}

/// A home, a workspace and a provider whose only model is the fixture at `base`.
fn write_fixture(directory: &Path, base: &str, settings: Option<Value>) {
    let home = directory.join("home");
    let workspace = directory.join("workspace");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir(&workspace).unwrap();
    // A decided workspace opens without the trust dialog.
    vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(home.join(".vanora"))
        .set(&workspace, false)
        .unwrap();
    if let Some(settings) = settings {
        fs::write(home.join(".vanora/settings.json"), settings.to_string()).unwrap();
    }
    fs::write(
        directory.join("models.json"),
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
}

fn open_fixture_terminal(directory: &Path, shared_core: bool) -> Terminal {
    let mut terminal = Terminal::open_with(
        &directory.join("workspace"),
        &directory.join("home"),
        &directory.join("models.json"),
        &["--provider", PROVIDER, "--model", MODEL],
        shared_core,
    );
    terminal.wait_for(MODEL);
    terminal
}

// A real terminal is needed to exercise the CLI's daemon launcher and the lifetime
// of the connection after the front end goes away.
#[cfg(unix)]
#[tokio::test]
async fn im_reconnect_from_the_panel_survives_closing_the_terminal() -> anyhow::Result<()> {
    use vanora_core::remote::RemotePeer;
    use vanora_core::runtime::daemon;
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
    use vanora_core::runtime::daemon;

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
            core_identity: None,
            local_socket: None,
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

/// Stops the shared Core a test's terminal started, so no Core outlives the test.
struct StopSharedCore(std::path::PathBuf);

impl Drop for StopSharedCore {
    fn drop(&mut self) {
        let _ = std::process::Command::new(env!("CARGO_BIN_EXE_vanora"))
            .env("VANORA_DAEMON_FILE", &self.0)
            .args(["daemon", "stop"])
            .output();
    }
}

/// Opening a tab attaches its conversation to the connection the terminal already has. The Core
/// itself reports how many sockets carry how many conversations.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tabs_on_the_shared_core_use_one_connection() -> anyhow::Result<()> {
    use anyhow::Context;
    use vanora_core::runtime::daemon;

    let release = Arc::new(Notify::new());
    release.notify_one();
    let (base, mut prompts) = model(Arc::clone(&release)).await;
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let path = daemon::default_daemon_path(&home.join(".vanora"));
    let _stop = StopSharedCore(path.clone());
    let mut terminal = fixture_terminal_with(temp.path(), &base, None, true);

    let endpoint = daemon::read_daemon_endpoint(&path)?.context("the terminal started no Core")?;
    let owner = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_pem(
            crate::common::core_certificate(&home.join(".vanora/identity/lan.pem"))?.as_bytes(),
        )?)
        .build()?;
    let attached = async |conversations: u64| -> anyhow::Result<()> {
        let report = async {
            loop {
                let report: Value = owner
                    .get(format!("{}/v2/diagnostics/queues", endpoint.url))
                    .bearer_auth(&endpoint.token)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                let report = &report["sessionConnections"];
                assert_eq!(report["open"], 1, "{report}");
                if report["attachedSessions"] == conversations {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(TIMEOUT, report).await?
    };

    attached(1).await?;
    for (tab, word) in [(2, "second"), (3, "third")] {
        terminal.submit("/new", "/new");
        terminal.wait_for(&format!("Session {tab}"));
        attached(tab).await?;
        // A tab moves its rows when it has loaded. A prompt drawn in the same frame reaches the
        // screen in pieces, because the frame diff skips the letters that were there before.
        terminal.repaint();
        terminal.wait_for("draft-fixture");
        let prompt = format!("Send from the {word} tab.");
        terminal.submit(&prompt, word);
        let sent = tokio::time::timeout(SEND_TIMEOUT, prompts.recv())
            .await?
            .context("the model fixture stopped")?;
        assert_eq!(sent, (MODEL.to_owned(), prompt));
        terminal.wait_for("Done.");
    }
    attached(3).await
}

/// Runs `vanora daemon <command>` with the environment of the fixture's terminal, which names
/// the fixture provider.
fn fixture_daemon(directory: &Path, command: &str) -> anyhow::Result<()> {
    let home = directory.join("home");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_vanora"))
        .args(["daemon", command])
        .current_dir(directory.join("workspace"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("VANORA_AGENT_DIR", home.join(".vanora"))
        .env("VANORA_MODELS_PATH", directory.join("models.json"))
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env_remove("VANORA_DAEMON_FILE")
        .output()?;
    anyhow::ensure!(output.status.success(), "daemon {command}: {output:?}");
    Ok(())
}

/// A conversation is only saved with its first message, so a Core that restarts before that has
/// never heard of it. The tab goes on in a new conversation instead of asking for the lost one
/// forever, and its first prompt reaches the model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_tab_gets_a_new_conversation_from_the_restarted_core() -> anyhow::Result<()> {
    use anyhow::Context;
    use vanora_core::runtime::daemon;

    let release = Arc::new(Notify::new());
    release.notify_one();
    let (base, mut prompts) = model(Arc::clone(&release)).await;
    let temp = tempfile::tempdir()?;
    let path = daemon::default_daemon_path(&temp.path().join("home/.vanora"));
    let _stop = StopSharedCore(path);
    let mut terminal = fixture_terminal_with(temp.path(), &base, None, true);
    fixture_daemon(temp.path(), "stop")?;
    fixture_daemon(temp.path(), "start")?;

    terminal.submit("First after the restart.", "First");
    let sent = tokio::time::timeout(TIMEOUT, prompts.recv())
        .await?
        .context("the model fixture stopped")?;
    assert_eq!(
        sent,
        (MODEL.to_owned(), "First after the restart.".to_owned())
    );
    Ok(())
}

/// A phone joins a turn the terminal started while it runs: it receives the run and the
/// question the turn waits on, steers the turn and answers the question, and the terminal shows
/// the reply they led to.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_joins_a_running_turn_steers_it_and_answers_its_question() -> anyhow::Result<()> {
    use anyhow::Context;
    use vanora_core::protocol::{
        InteractionKind, InteractionResponse, RpcCommand, RpcInputRecord, RpcOutputRecord,
    };
    use vanora_core::runtime::daemon;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let base = format!("http://{}/v1", listener.local_addr()?);
    let (answered, mut answers) = async_mpsc::unbounded_channel();
    tokio::spawn(async move {
        let asked = Arc::new(AtomicBool::new(false));
        while let Ok((stream, _)) = listener.accept().await {
            let (asked, answered) = (Arc::clone(&asked), answered.clone());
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
                let reply = if !agent {
                    chunk(
                        json!({"role": "assistant", "content": "Color"}),
                        Some("stop"),
                    )
                } else if !asked.swap(true, Ordering::SeqCst) {
                    // The turn waits for the answer to this question.
                    let arguments =
                        json!({"questions": [{"question": "Which color?"}], "blocking": true});
                    chunk(
                        json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "ask-color",
                            "type": "function",
                            "function": {"name": "ask", "arguments": arguments.to_string()}}]}),
                        Some("tool_calls"),
                    )
                } else {
                    let _ = answered.send(invocation["messages"].to_string());
                    chunk(
                        json!({"role": "assistant", "content": "Cerulean."}),
                        Some("stop"),
                    )
                };
                send(&mut stream, &format!("{reply}data: [DONE]\n\n")).await;
            });
        }
    });
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let path = daemon::default_daemon_path(&home.join(".vanora"));
    let _stop = StopSharedCore(path.clone());
    // The model calls `ask` directly instead of loading it first.
    let settings = json!({"toolExposure": "full"});
    let mut terminal = fixture_terminal_with(temp.path(), &base, Some(settings), true);
    terminal.submit("Pick a color.", "Pick");
    terminal.wait_for("Which color");

    // The phone reaches the same Core the way a paired device does, by its TLS identity.
    let endpoint = daemon::read_daemon_endpoint(&path)?.context("the terminal started no Core")?;
    let phone = vanora_core::remote::RemotePeer::with_core_pairing_certificate(
        &endpoint.url,
        endpoint.token,
        &crate::common::core_certificate(&home.join(".vanora/identity/lan.pem"))?,
    )?;
    let session = phone
        .list_session_summaries()
        .await?
        .into_iter()
        .find(|session| session.last_message_at_ms.is_some())
        .context("the terminal's conversation")?
        .session_id;
    let (mut writer, mut reader) = phone.connect_session(&session).await?.into_parts();
    let mut saw_run = false;
    let question = loop {
        let record = tokio::time::timeout(TIMEOUT, reader.receive_record())
            .await??
            .context("the Core closed the phone's stream")?;
        match record {
            RpcOutputRecord::Event(event) if event["type"] == "agent_start" => saw_run = true,
            RpcOutputRecord::SessionEvent(event) if event.event["type"] == "agent_start" => {
                saw_run = true;
            }
            RpcOutputRecord::InteractionRequest(request)
                if matches!(&request.kind, InteractionKind::Question { question, .. }
                    if question == "Which color?") =>
            {
                break request;
            }
            _ => {}
        }
    };
    assert!(saw_run, "the phone joined without the turn in progress");

    // The phone steers the waiting turn, then answers its question.
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Steer {
            id: Some("steer".to_owned()),
            message: "Prefer cool shades.".to_owned(),
            images: Vec::new(),
        }))
        .await?;
    loop {
        let record = tokio::time::timeout(TIMEOUT, reader.receive_record())
            .await??
            .context("the Core closed the phone's stream")?;
        if let RpcOutputRecord::Response(response) = record
            && response.id.as_deref() == Some("steer")
        {
            assert!(response.success, "{response:?}");
            break;
        }
    }
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::ReplyInteraction {
            id: Some("answer".to_owned()),
            interaction_id: question.id,
            response: InteractionResponse::Answer("blue".to_owned()),
        }))
        .await?;
    let messages = tokio::time::timeout(TIMEOUT, answers.recv())
        .await?
        .context("the model fixture stopped")?;
    assert!(messages.contains("blue"), "{messages}");
    assert!(messages.contains("Prefer cool shades."), "{messages}");
    terminal.wait_for("Cerulean");
    Ok(())
}

/// A terminal on the shared Core keeps its conversation when that Core restarts: the tab reads
/// the endpoint and owner token the new Core publishes, reconnects, and its next prompt reaches
/// the model.
#[cfg(unix)]
#[tokio::test]
async fn a_tab_reconnects_to_the_restarted_shared_core() -> anyhow::Result<()> {
    use anyhow::Context;
    use vanora_core::runtime::daemon;

    let release = Arc::new(Notify::new());
    // The fixture holds its first reply until released; this test has nothing to wait for.
    release.notify_one();
    let (base, mut prompts) = model(Arc::clone(&release)).await;
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let path = daemon::default_daemon_path(&home.join(".vanora"));
    let _stop = StopSharedCore(path.clone());
    let mut terminal = fixture_terminal_with(temp.path(), &base, None, true);
    terminal.submit("Before the restart.", "Before");
    let before = tokio::time::timeout(SEND_TIMEOUT, prompts.recv())
        .await?
        .context("the model fixture stopped")?;
    assert_eq!(before, (MODEL.to_owned(), "Before the restart.".to_owned()));
    terminal.wait_for("Done.");
    let old =
        daemon::read_daemon_endpoint(&path)?.context("the terminal started no shared Core")?;

    fixture_daemon(temp.path(), "stop")?;
    fixture_daemon(temp.path(), "start")?;
    let new =
        daemon::read_daemon_endpoint(&path)?.context("the restarted Core published nothing")?;
    assert_ne!(new.pid, old.pid);

    // A tab that lost its Core still takes a prompt and sends it once it is back, so the prompt
    // reaching the model shows the tab reconnected; the status it shows meanwhile shares most
    // of its cells with the one before, which the frame diff does not write again.
    terminal.submit("After the restart.", "After");
    let after = tokio::time::timeout(TIMEOUT, prompts.recv())
        .await?
        .context("the model fixture stopped")?;
    assert_eq!(after, (MODEL.to_owned(), "After the restart.".to_owned()));
    Ok(())
}

/// A terminal on Windows finds the shared Core, talks to it and follows it across a restart over
/// the native local socket alone. A decoy takes the place of the loopback URL in the discovery
/// file: a terminal that still used it would connect to the decoy, take the Core for dead, or
/// run its conversation in a private Core.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_terminal_uses_the_shared_core_without_loopback() -> anyhow::Result<()> {
    use anyhow::Context;
    use vanora_core::{remote::RemotePeer, runtime::daemon};

    let decoy = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    decoy.set_nonblocking(true)?;
    let decoy_url = format!("https://{}", decoy.local_addr()?);
    let release = Arc::new(Notify::new());
    release.notify_one();
    let (base, mut prompts) = model(Arc::clone(&release)).await;
    let temp = tempfile::tempdir()?;
    write_fixture(temp.path(), &base, None);
    let path = daemon::default_daemon_path(&temp.path().join("home/.vanora"));
    let _stop = StopSharedCore(path.clone());
    let start_behind_decoy = || -> anyhow::Result<daemon::DaemonEndpoint> {
        fixture_daemon(temp.path(), "start")?;
        let mut document: Value = serde_json::from_slice(&fs::read(&path)?)?;
        document["url"] = json!(decoy_url);
        fs::write(&path, document.to_string())?;
        daemon::read_daemon_endpoint(&path)?.context("the Core published nothing")
    };

    let core = start_behind_decoy()?;
    let mut terminal = open_fixture_terminal(temp.path(), true);
    terminal.submit("Before the restart.", "Before");
    let before = tokio::time::timeout(SEND_TIMEOUT, prompts.recv())
        .await?
        .context("the model fixture stopped")?;
    assert_eq!(before, (MODEL.to_owned(), "Before the restart.".to_owned()));
    terminal.wait_for("Done.");
    assert_eq!(
        daemon::read_daemon_endpoint(&path)?.as_ref(),
        Some(&core),
        "the terminal replaced a Core that was running"
    );
    let socket = core.local_socket.as_ref().context("no local socket")?;
    let sessions = RemotePeer::local_unix(socket, &core.token)?
        .list_sessions()
        .await?;
    assert_eq!(
        sessions.len(),
        1,
        "the conversation runs in the shared Core"
    );

    fixture_daemon(temp.path(), "stop")?;
    assert!(!socket.exists(), "a stopped Core leaves no socket behind");
    // Windows may give the new process the old ID; the owner token is always new.
    assert_ne!(start_behind_decoy()?.token, core.token);
    terminal.submit("After the restart.", "After");
    let after = tokio::time::timeout(TIMEOUT, prompts.recv())
        .await?
        .context("the model fixture stopped")?;
    assert_eq!(after, (MODEL.to_owned(), "After the restart.".to_owned()));

    let contacted = decoy.accept();
    assert!(
        matches!(&contacted, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "something connected to the loopback address: {contacted:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn relay_switch_replaces_legacy_core_only_after_confirmation() -> anyhow::Result<()> {
    use std::process::{Command, Stdio};
    use vanora_core::runtime::daemon;

    if let Some(directory) = std::env::var_os("VANORA_TEST_LEGACY_CORE_DIR") {
        return serve_legacy_core(Path::new(&directory)).await;
    }
    let temp = tempfile::tempdir()?;
    let directory = temp.path().join("home/.vanora");
    fs::create_dir_all(&directory)?;
    let path = daemon::default_daemon_path(&directory);
    let switches = directory.join("remote-switches.json");
    // The old Core is already the shared one when the terminal starts, as after an upgrade, so
    // the terminal runs its own Core next to it and Remote still reaches the old one.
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
    let mut terminal = fixture_terminal(temp.path(), "http://127.0.0.1:1/v1", None);
    fs::write(&switches, r#"{"enabled":true,"relay":false}"#)?;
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
    let store =
        vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(home.join(".vanora"));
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
    let release = Arc::new(Notify::new());
    let (base, mut prompts) = model(Arc::clone(&release)).await;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&workspace).unwrap();
    let agent_dir = home.join(".vanora");
    vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(&agent_dir)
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
    terminal.submit("groq", "groq");
    terminal.wait_for("kind=login");
    terminal.submit("local-fixture", &"•".repeat("local-fixture".len()));
    // "Signed in · selected … · ready for your prompt" ends the login's model switch; the
    // words end where the statuses before it leave nothing the frame diff could skip.
    terminal.wait_for("your prompt");

    // The signed-in conversation takes the model the user saved as the default.
    terminal.submit("Send from the first tab.", "first");
    let first = tokio::time::timeout(SEND_TIMEOUT, prompts.recv())
        .await
        .expect("the first tab sent its prompt after signing in")
        .unwrap();
    assert_eq!(
        first,
        (MODEL.to_owned(), "Send from the first tab.".to_owned())
    );
    release.notify_one();
    terminal.wait_for("Done.");

    terminal.submit("/new", "/new");
    // The new tab shows its model once its conversation has loaded, which is when it takes a
    // prompt. A tab that loads before its first frame shows the same model label as the first
    // tab, which the frame diff does not write again, so a repaint writes the screen as it is;
    // a tab still loading writes its model's name when it loads.
    terminal.wait_for("Session 2");
    terminal.repaint();
    terminal.wait_for("draft-fixture");
    // The frame diff skips a blank cell that did not change, so the echo is one word.
    terminal.submit("Send from the second tab.", "second");
    let second = tokio::time::timeout(SEND_TIMEOUT, prompts.recv())
        .await
        .expect("the second tab sent its prompt to the authenticated model")
        .unwrap();
    assert_eq!(
        second,
        (MODEL.to_owned(), "Send from the second tab.".to_owned())
    );
}
