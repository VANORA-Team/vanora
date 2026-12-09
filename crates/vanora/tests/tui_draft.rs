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
/// What the reader types while the agent works. It shares no cell with the editor's placeholder,
/// which it replaces, so the frame that shows it writes it in one piece.
const DRAFT: &str = "draft-typed-mid-run";
/// How long Enter has to send the draft once the run is over.
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
/// The OSC 7501 program status the TUI reports once a run has settled.
const RUN_DONE: &str = "\x1b]7501;state=done";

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_typed_while_the_agent_works_is_still_in_the_editor_when_the_run_ends() {
    let release = Arc::new(Notify::new());
    let (base, mut prompts) = model(Arc::clone(&release)).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut terminal = fixture_terminal(tmp.path(), &base, None);
    terminal.type_text("Start the task.");
    terminal.press_enter();
    let first = tokio::time::timeout(TIMEOUT, prompts.recv())
        .await
        .expect("the prompt reached the model")
        .unwrap();
    assert_eq!(first, "Start the task.");

    // The reply is open, so the run is still going while the draft is typed.
    terminal.type_text(DRAFT);
    terminal.wait_for(DRAFT);
    release.notify_one();
    terminal.wait_for(RUN_DONE);

    // Enter sends what the editor holds; an editor the run's end had cleared sends nothing.
    terminal.press_enter();
    let next = tokio::time::timeout(SEND_TIMEOUT, prompts.recv())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the editor was empty after the run: the draft {DRAFT:?} typed during it was lost"
            )
        })
        .unwrap();
    assert_eq!(next, DRAFT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_summary_editor_and_literal_objective_work_through_the_composer() {
    let (base, mut requests) = model(Arc::new(Notify::new())).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut terminal = fixture_terminal(tmp.path(), &base, None);
    terminal.type_text("/goal");
    terminal.press_enter();
    // The renderer can position each word separately with terminal cursor escapes.
    terminal.wait_for("currently");

    // The summary leaves the composer ready. The extra word makes the whole argument an objective.
    terminal.type_text("/goal edit wiring");
    terminal.press_enter();
    tokio::time::timeout(TIMEOUT, requests.recv())
        .await
        .expect("the new goal reached the provider")
        .expect("fixture still running");
    terminal.wait_for("\x1b]7501;state=working");
    terminal.type_text("/goal edit");
    terminal.press_enter();
    terminal.wait_for("Edit");
    terminal.type_text(" discarded");
    terminal.wait_for("discarded");
    terminal.writer.write_all(b"\x1b").unwrap();
    terminal.writer.flush().unwrap();
    terminal.wait_for("Closed");

    terminal.type_text("/goal edit next");
    terminal.press_enter();
    terminal.wait_for("Replace");
    let store = vanora::runtime::SessionStore::from_data_dir(tmp.path().join("home/.vanora"));
    let sessions = store.list_session_ids().unwrap();
    assert_eq!(sessions.len(), 1);
    let snapshot = store.load(sessions[0]).unwrap();
    let latest = snapshot
        .entries
        .iter()
        .rev()
        .find(|entry| entry.kind == "goal_state")
        .unwrap();
    assert_eq!(latest.data["goal"]["title"], "edit wiring");
    assert_eq!(latest.data["goal"]["status"], "active");
}
