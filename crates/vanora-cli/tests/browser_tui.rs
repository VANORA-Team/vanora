//! Native end-to-end browser checks use a PTY and a loopback model endpoint.

use std::{
    fs,
    io::{Read, Write},
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

const MODEL: &str = "browser-fixture-model";
const PROVIDER: &str = "browser-fixture";
const TIMEOUT: Duration = Duration::from_secs(45);

struct Terminal {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: mpsc::Receiver<Vec<u8>>,
    _master: Box<dyn MasterPty + Send>,
}

impl Terminal {
    fn open(workspace: &Path, home: &Path, models: &Path, runtime: &Path) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 45,
                cols: 128,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open PTY");
        let executable = std::env::var_os("VANORA_BROWSER_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_vanora").into());
        let mut command = CommandBuilder::new(executable);
        command.args([
            "--provider",
            PROVIDER,
            "--model",
            MODEL,
            "--permission-preset",
            "full-access",
            "--trust-project",
            "--no-plugins",
        ]);
        command.cwd(workspace);
        command.env("HOME", home);
        command.env("USERPROFILE", home);
        command.env("TMPDIR", runtime);
        command.env("TEMP", runtime);
        command.env("TMP", runtime);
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

    fn submit(&mut self, prompt: &str) {
        if cfg!(windows) {
            // Crossterm reads ConPTY keyboard records without bracketed paste events.
            write!(self.writer, "{prompt}\r").unwrap();
        } else {
            write!(self.writer, "\x1b[200~{prompt}\x1b[201~\r").unwrap();
        }
        self.writer.flush().unwrap();
    }

    fn wait_for(&mut self, text: &str) {
        let deadline = Instant::now() + TIMEOUT;
        let mut captured = Vec::new();
        loop {
            let chunk = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| {
                    panic!(
                        "Vanora TUI did not show {text:?}; terminal tail: {:?}",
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

    fn quit(&mut self) {
        self.submit("/quit");
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            assert!(Instant::now() < deadline, "Vanora TUI did not exit");
            std::thread::sleep(Duration::from_millis(25));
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

async fn request(stream: &mut BufReader<TcpStream>) -> (String, Vec<u8>) {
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
    assert!(length <= 24 * 1024 * 1024);
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.unwrap();
    (start, body)
}

async fn respond(stream: &mut BufReader<TcpStream>, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .get_mut()
        .write_all(response.as_bytes())
        .await
        .unwrap();
}

fn chunk(delta: Value, finish_reason: Option<&str>) -> String {
    let value = json!({
        "id": "browser-tui-test",
        "object": "chat.completion.chunk",
        "model": MODEL,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
    });
    format!("data: {value}\n\n")
}

fn tool_call(id: &str, name: &str, arguments: Value) -> String {
    let call = chunk(
        json!({
            "role": "assistant",
            "tool_calls": [{
                "index": 0, "id": id, "type": "function",
                "function": {"name":name, "arguments":arguments.to_string()},
            }],
        }),
        None,
    );
    let end = chunk(json!({}), Some("tool_calls"));
    format!("{call}{end}data: [DONE]\n\n")
}

fn strings(value: &Value) -> Box<dyn Iterator<Item = &str> + '_> {
    match value {
        Value::String(text) => Box::new(std::iter::once(text.as_str())),
        Value::Array(parts) => Box::new(parts.iter().flat_map(strings)),
        Value::Object(fields) => Box::new(fields.values().flat_map(strings)),
        _ => Box::new(std::iter::empty()),
    }
}

async fn model_loop() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let fixture = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let site = format!("http://{}", fixture.local_addr().unwrap());
    let fixture_task = tokio::spawn(async move {
        while let Ok((stream, _)) = fixture.accept().await {
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                request(&mut stream).await;
                respond(
                    &mut stream,
                    "text/html",
                    "<!doctype html><title>Vanora image fixture</title><style>html{background:#206040}</style><h1>Rendered fixture</h1>",
                )
                .await;
            });
        }
    });
    let task = tokio::spawn(async move {
        let mut opened = false;
        let mut searched = false;
        while let Ok(Ok((stream, _))) = tokio::time::timeout(TIMEOUT, listener.accept()).await {
            let mut stream = BufReader::new(stream);
            let (_, body) = request(&mut stream).await;
            let invocation: Value = serde_json::from_slice(&body).unwrap();
            if invocation["tools"].as_array().is_none_or(Vec::is_empty) {
                // A session title is generated with a separate, tool-free request.
                let title = chunk(
                    json!({"role":"assistant", "content":"Browser fixture session"}),
                    Some("stop"),
                );
                respond(
                    &mut stream,
                    "text/event-stream",
                    &format!("{title}data: [DONE]\n\n"),
                )
                .await;
                continue;
            }
            if !strings(&invocation["tools"]).any(|s| s == "browser") {
                assert!(!searched, "tool search did not expose the browser");
                searched = true;
                respond(
                    &mut stream,
                    "text/event-stream",
                    &tool_call("find-browser", "tool_search", json!({"query":"browser"})),
                )
                .await;
                continue;
            }
            if !opened {
                opened = true;
                respond(
                    &mut stream,
                    "text/event-stream",
                    &tool_call(
                        "fixture-open",
                        "browser",
                        json!({"action":"open","url":format!("{site}/page")}),
                    ),
                )
                .await;
                continue;
            }
            let image_data =
                strings(&invocation).find_map(|text| text.strip_prefix("data:image/png;base64,"));
            if let Some(data) = image_data {
                let bytes = STANDARD.decode(data).expect("model receives PNG bytes");
                let image = image::load_from_memory(&bytes).unwrap().to_rgb8();
                assert!(image.width() > 100 && image.height() > 100);
                assert_eq!(image.get_pixel(0, 0).0, [32, 96, 64]);
                let done = chunk(
                    json!({"role":"assistant", "content":"Browser image received."}),
                    Some("stop"),
                );
                respond(
                    &mut stream,
                    "text/event-stream",
                    &format!("{done}data: [DONE]\n\n"),
                )
                .await;
                fixture_task.abort();
                return;
            }
            let tab = strings(&invocation["messages"])
                .flat_map(str::lines)
                .filter_map(|text| serde_json::from_str::<Value>(text).ok())
                .find_map(|value| value["tab_id"].as_str().map(str::to_owned))
                .unwrap_or_else(|| {
                    let mut outputs = invocation["messages"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|message| message["role"] == "tool")
                        .filter_map(|message| message["content"].as_str());
                    panic!("browser open did not return a tab ID: {:?}", outputs.next());
                });
            respond(
                &mut stream,
                "text/event-stream",
                &tool_call(
                    "fixture-screenshot",
                    "browser",
                    json!({"action":"screenshot","tab_id":tab}),
                ),
            )
            .await;
        }
        panic!("The TUI did not forward a browser image to the model");
    });
    (format!("{root}/v1"), task)
}

async fn run_browser(engine: &str) {
    let (base, fixture) = model_loop().await;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    let runtime = if cfg!(target_os = "linux") && engine == "chromium" {
        // The browser should launch even when the user's temp path exceeds a socket address.
        tmp.path().join("x".repeat(108))
    } else {
        tmp.path().join("runtime")
    };
    fs::create_dir(&home).unwrap();
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&runtime).unwrap();
    vanora_core::workspace_trust::WorkspaceTrustStore::new(home.join(".vanora"))
        .set(&workspace, true)
        .unwrap();
    let models = tmp.path().join("models.json");
    fs::write(
        &models,
        json!({
            "providers": {
                (PROVIDER): {
                    "api": "openai-completions",
                    "apiKey": "local-fixture",
                    "baseUrl": base,
                    "models": [{"id": MODEL, "input":["text","image"]}]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut terminal = Terminal::open(&workspace, &home, &models, &runtime);
    terminal.wait_for(MODEL);
    let flag = if std::env::var_os("VANORA_BROWSER_TEST_VISIBLE").is_none() {
        " --headless"
    } else {
        ""
    };
    let start = format!("/browser start {engine}{flag} ");
    terminal.submit(&start);
    terminal.wait_for("Browser");
    let profiles = profile_paths(&runtime, engine);
    assert!(!profiles.is_empty(), "the binary created an owned profile");
    terminal.submit("Open the fixture page and take a browser screenshot.");
    tokio::time::timeout(TIMEOUT, fixture)
        .await
        .expect("screenshot reached the fixture model")
        .expect("fixture accepted the screenshot");
    wait_until("the fixture model completed its turn", || {
        session_text(&home)
            .iter()
            .any(|text| text.contains("Browser image received."))
    });
    // A complete slash argument followed by a space bypasses argument completion.
    terminal.submit("/browser stop ");
    wait_until("browser stop removed the actual profile", || {
        profiles.iter().all(|path| !path.exists())
    });
    terminal.wait_for("stopped.");

    terminal.submit(&start);
    terminal.wait_for("Browser");
    let profiles = profile_paths(&runtime, engine);
    assert!(!profiles.is_empty());
    terminal.quit();
    wait_until(
        "quitting the TUI removed the active browser profile",
        || profiles.iter().all(|path| !path.exists()),
    );

    let persisted = session_text(&home);
    assert!(!persisted.is_empty(), "the session recorded the turn");
    assert!(persisted.iter().any(|text| text.contains("screenshot")));
    assert!(persisted.iter().all(|text| {
        !text.contains("iVBORw0KGgo")
            && !text.contains("Vanora image fixture")
            && !text.contains("Rendered fixture")
    }));
}

fn profile_paths(runtime: &Path, engine: &str) -> Vec<std::path::PathBuf> {
    let prefix = format!("vanora-{engine}-");
    let root_name = format!("{prefix}profiles");
    let unix_root_prefix = format!("{root_name}-");
    fs::read_dir(runtime)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
        })
        .flat_map(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            if name == root_name || name.starts_with(&unix_root_prefix) {
                fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.is_dir())
                    .collect()
            } else {
                // Firefox on Unix owns a temporary directory directly under the runtime.
                vec![path]
            }
        })
        .collect()
}

#[test]
fn managed_profile_paths_exclude_persistent_roots() {
    let runtime = tempfile::tempdir().unwrap();
    let profiles = ["vanora-chromium-profiles", "vanora-chromium-profiles-1000"]
        .map(|root| runtime.path().join(root).join("profile-123-example"));
    for profile in &profiles {
        fs::create_dir_all(profile).unwrap();
    }

    let mut paths = profile_paths(runtime.path(), "chromium");
    paths.sort();
    assert_eq!(paths, profiles);

    let firefox_profile = runtime.path().join("vanora-firefox-example");
    fs::create_dir(&firefox_profile).unwrap();
    assert_eq!(profile_paths(runtime.path(), "firefox"), [firefox_profile]);
}

fn session_text(home: &Path) -> Vec<String> {
    fs::read_dir(home.join(".vanora/sessions"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|path| fs::read_to_string(path).ok())
        .collect()
}

fn wait_until(description: &str, predicate: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "Timed out waiting until {description}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an installed Chromium/Chrome and a real PTY"]
async fn chromium_tui_image() {
    run_browser("chromium").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires installed Firefox and geckodriver and a real PTY"]
async fn firefox_tui_image() {
    run_browser("firefox").await;
}
