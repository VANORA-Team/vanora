use crate::common;

use std::{path::Path, process::Stdio, time::Duration};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStdin, ChildStdout, Command},
};

struct McpTestClient {
    child: Child,
    input: Option<ChildStdin>,
    output: Lines<BufReader<ChildStdout>>,
}

impl McpTestClient {
    fn start(home: &Path, models: &Path, workspace: &Path, extra_args: &[&str]) -> Self {
        let mut command = Command::from(common::isolated_vanora(home));
        command
            .env("VANORA_MODELS_PATH", models)
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .args([
                "--mode",
                "mcp",
                "--provider",
                "fixture",
                "--model",
                "test-model",
                "--tool-dir",
            ])
            .arg(workspace)
            .args([
                "--no-context-files",
                "--no-plugins",
                "--no-prompt-templates",
                "--no-skills",
            ])
            .args(extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        Self {
            child,
            input,
            output,
        }
    }

    async fn send(&mut self, message: Value) {
        let mut bytes = serde_json::to_vec(&message).unwrap();
        bytes.push(b'\n');
        self.input
            .as_mut()
            .unwrap()
            .write_all(&bytes)
            .await
            .unwrap();
        self.input.as_mut().unwrap().flush().await.unwrap();
    }

    async fn request(&mut self, id: impl Into<Value>, method: &str, params: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id.into(),
            "method": method,
            "params": params,
        }))
        .await;
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await;
    }

    async fn next(&mut self) -> Value {
        let frame = tokio::time::timeout(Duration::from_secs(30), self.output.next_line())
            .await
            .expect("MCP subprocess response timed out")
            .unwrap()
            .expect("MCP stream closed");
        serde_json::from_str(&frame)
            .unwrap_or_else(|error| panic!("invalid MCP stdout frame {frame:?}: {error}"))
    }

    async fn response(&mut self, id: &Value) -> (Value, Vec<Value>) {
        let mut notifications = Vec::new();
        loop {
            let message = self.next().await;
            if message.get("id") == Some(id) {
                return (message, notifications);
            }
            assert!(
                message.get("method").is_some(),
                "unexpected MCP frame while waiting for {id}: {message}"
            );
            notifications.push(message);
        }
    }

    async fn initialize(&mut self) -> Value {
        self.request(
            "init",
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "mcp-test-client", "version": "1.0.0"}
            }),
        )
        .await;
        let (response, _) = self.response(&json!("init")).await;
        assert!(response.get("error").is_none(), "{response}");
        self.notify("notifications/initialized", json!({})).await;
        response["result"].clone()
    }

    async fn close_process(mut self) {
        drop(self.input.take());
        let exit = tokio::time::timeout(Duration::from_secs(15), self.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(exit.success(), "MCP exited with {exit}");
    }
}

async fn request_body(socket: &mut TcpStream) -> Value {
    let mut reader = BufReader::new(socket);
    let mut content_length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap();
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

async fn reply(socket: &mut TcpStream, deltas: Vec<Value>, finish: &str) {
    let mut body = String::new();
    for delta in deltas {
        let chunk = json!({
            "id": "fixture",
            "object": "chat.completion.chunk",
            "model": "test-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
        });
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    let end = json!({
        "id": "fixture",
        "model": "test-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]
    });
    body.push_str(&format!("data: {end}\n\ndata: [DONE]\n\n"));
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

fn test_models(root: &Path, listener: &TcpListener) -> std::path::PathBuf {
    let path = root.join("models.json");
    std::fs::write(
        &path,
        json!({
            "providers": {
                "fixture": {
                    "api": "openai-completions",
                    "apiKey": "local-fixture",
                    "baseUrl": format!("http://{}/v1", listener.local_addr().unwrap()),
                    "models": [{"id": "test-model"}]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    path
}

#[tokio::test]
async fn starts_session_continues_in_memory_and_rehydrates_across_process_restart() {
    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(home.path(), &listener);

    let provider = tokio::spawn(async move {
        // Turn 1: initial `vanora` call.
        let (mut first_socket, _) = listener.accept().await.unwrap();
        let first_body = request_body(&mut first_socket).await.to_string();
        assert!(
            first_body.contains("Initial delegated task"),
            "{first_body}"
        );
        reply(
            &mut first_socket,
            vec![json!({"role": "assistant", "content": "First turn completed."})],
            "stop",
        )
        .await;

        // Turn 2: hot in-memory `vanora_reply` in the same MCP server process.
        let (mut second_socket, _) = listener.accept().await.unwrap();
        let second_body = request_body(&mut second_socket).await.to_string();
        assert!(
            second_body.contains("Initial delegated task"),
            "{second_body}"
        );
        assert!(
            second_body.contains("First turn completed."),
            "{second_body}"
        );
        assert!(second_body.contains("Hot follow-up"), "{second_body}");
        reply(
            &mut second_socket,
            vec![json!({"role": "assistant", "content": "Second turn completed."})],
            "stop",
        )
        .await;

        // Turn 3: cold `vanora_reply` rehydrated from SessionStore after restart.
        let (mut third_socket, _) = listener.accept().await.unwrap();
        let third_body = request_body(&mut third_socket).await.to_string();
        assert!(third_body.contains("First turn completed."), "{third_body}");
        assert!(
            third_body.contains("Second turn completed."),
            "{third_body}"
        );
        assert!(
            third_body.contains("Cold follow-up after restart"),
            "{third_body}"
        );
        assert!(third_body.contains("Answer like a pirate"), "{third_body}");
        reply(
            &mut third_socket,
            vec![json!({"role": "assistant", "tool_calls": [{
                "index": 0,
                "id": "write",
                "type": "function",
                "function": {
                    "name": "write",
                    "arguments": json!({"path": "written.txt", "content": "text"}).to_string()
                }
            }]})],
            "tool_calls",
        )
        .await;
        let (mut fourth_socket, _) = listener.accept().await.unwrap();
        request_body(&mut fourth_socket).await;
        reply(
            &mut fourth_socket,
            vec![json!({"role": "assistant", "content": "Third turn completed."})],
            "stop",
        )
        .await;
    });

    let mut client = McpTestClient::start(home.path(), &models, project.path(), &[]);
    let init = client.initialize().await;
    assert_eq!(init["protocolVersion"], "2025-11-25");
    assert_eq!(init["serverInfo"]["name"], "vanora");

    client.request("list", "tools/list", json!({})).await;
    let (list_response, _) = client.response(&json!("list")).await;
    let tools = list_response["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "vanora");
    assert_eq!(tools[1]["name"], "vanora_reply");

    client
        .request(
            "call-1",
            "tools/call",
            json!({
                "name": "vanora",
                "arguments": {
                    "prompt": "Initial delegated task",
                    "sandbox": "read-only",
                    "developerInstructions": "Answer like a pirate"
                },
                "_meta": {"progressToken": "p-1"}
            }),
        )
        .await;
    let (first_call, notifications) = client.response(&json!("call-1")).await;
    assert!(
        notifications
            .iter()
            .any(|frame| frame["method"] == "notifications/progress"
                && frame["params"]["progressToken"] == "p-1"),
        "expected progress notification in {notifications:?}"
    );
    assert_eq!(first_call["result"]["isError"], false, "{first_call}");
    let structured = &first_call["result"]["structuredContent"];
    let session_id = structured["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(structured["content"], "First turn completed.");
    assert_eq!(structured["stopReason"], "end_turn");
    assert!(
        first_call["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&format!("[vanora sessionId: {session_id}]"))
    );

    client
        .request(
            "call-2",
            "tools/call",
            json!({
                "name": "vanora_reply",
                "arguments": {
                    "sessionId": session_id,
                    "prompt": "Hot follow-up"
                }
            }),
        )
        .await;
    let (second_call, _) = client.response(&json!("call-2")).await;
    assert_eq!(second_call["result"]["isError"], false, "{second_call}");
    assert_eq!(
        second_call["result"]["structuredContent"]["content"],
        "Second turn completed."
    );
    client.close_process().await;

    // Restart the MCP server subprocess and continue the persisted session from disk.
    let mut restarted = McpTestClient::start(home.path(), &models, project.path(), &[]);
    restarted.initialize().await;
    restarted
        .request(
            "call-3",
            "tools/call",
            json!({
                "name": "vanora_reply",
                "arguments": {
                    "sessionId": session_id,
                    "prompt": "Cold follow-up after restart"
                }
            }),
        )
        .await;
    let (third_call, _) = restarted.response(&json!("call-3")).await;
    assert_eq!(third_call["result"]["isError"], false, "{third_call}");
    assert_eq!(
        third_call["result"]["structuredContent"]["content"],
        "Third turn completed."
    );
    // The new process may write to the workspace, the session still may not.
    assert!(!project.path().join("written.txt").exists());
    restarted.close_process().await;
    provider.await.unwrap();
}

/// `params` of a request that describes its client itself, as 2026-07-28 requires.
fn described(mut params: Value) -> Value {
    let meta = &mut params["_meta"];
    meta["io.modelcontextprotocol/protocolVersion"] = "2026-07-28".into();
    meta["io.modelcontextprotocol/clientInfo"] =
        json!({"name": "mcp-test-client", "version": "1.0.0"});
    meta["io.modelcontextprotocol/clientCapabilities"] = json!({});
    params
}

/// Clients of the stateless revision have no handshake to fall back on, so the
/// tests above, which all initialize first, say nothing about them.
#[tokio::test]
async fn serves_stateless_clients_that_never_initialize() {
    let project = TempDir::new().unwrap();
    std::fs::write(project.path().join("notes.txt"), "Remember the milk").unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(home.path(), &listener);

    // Each turn reads a file first, which the server reports as log messages.
    let provider = tokio::spawn(async move {
        let mut last_request = String::new();
        for answer in ["Started.", "Continued."] {
            let (mut socket, _) = listener.accept().await.unwrap();
            request_body(&mut socket).await;
            reply(
                &mut socket,
                vec![json!({"role": "assistant", "tool_calls": [{
                    "index": 0,
                    "id": "read",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": json!({"path": "notes.txt"}).to_string()
                    }
                }]})],
                "tool_calls",
            )
            .await;
            let (mut socket, _) = listener.accept().await.unwrap();
            last_request = request_body(&mut socket).await.to_string();
            reply(
                &mut socket,
                vec![json!({"role": "assistant", "content": answer})],
                "stop",
            )
            .await;
        }
        last_request
    });

    let mut client = McpTestClient::start(home.path(), &models, project.path(), &[]);

    // A client of a later revision learns which one to use instead.
    let mut later = described(json!({}));
    later["_meta"]["io.modelcontextprotocol/protocolVersion"] = "2099-01-01".into();
    client.request("later", "server/discover", later).await;
    let (rejected, _) = client.response(&json!("later")).await;
    assert_eq!(rejected["error"]["code"], -32022, "{rejected}");
    assert_eq!(
        rejected["error"]["data"],
        json!({"supported": ["2026-07-28"], "requested": "2099-01-01"})
    );

    client
        .request("discover", "server/discover", described(json!({})))
        .await;
    let (discovered, _) = client.response(&json!("discover")).await;
    assert_eq!(
        discovered["result"]["supportedVersions"],
        json!(["2026-07-28"]),
        "{discovered}"
    );
    assert!(discovered["result"]["capabilities"]["tools"].is_object());
    assert!(discovered["result"]["capabilities"]["logging"].is_object());

    client
        .request("list", "tools/list", described(json!({})))
        .await;
    let (listed, _) = client.response(&json!("list")).await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools[0]["name"], "vanora");
    assert_eq!(tools[1]["name"], "vanora_reply");
    for cacheable in [&discovered["result"], &listed["result"]] {
        assert!(cacheable["ttlMs"].is_u64(), "{cacheable}");
        assert_eq!(cacheable["cacheScope"], "private");
    }

    client
        .request(
            "start",
            "tools/call",
            described(json!({
                "name": "vanora",
                "arguments": {"prompt": "Read the notes"},
                "_meta": {"progressToken": "p-1"}
            })),
        )
        .await;
    let (started, notifications) = client.response(&json!("start")).await;
    assert_eq!(started["result"]["isError"], false, "{started}");
    assert_eq!(
        started["result"]["structuredContent"]["content"],
        "Started."
    );
    // The request named no log level, so it gets progress and nothing else.
    assert!(!notifications.is_empty());
    assert!(
        notifications
            .iter()
            .all(|frame| frame["method"] == "notifications/progress"
                && frame["params"]["progressToken"] == "p-1"),
        "{notifications:?}"
    );

    client
        .request(
            "continue",
            "tools/call",
            described(json!({
                "name": "vanora_reply",
                "arguments": {
                    "sessionId": started["result"]["structuredContent"]["sessionId"],
                    "prompt": "Read them again"
                },
                "_meta": {"io.modelcontextprotocol/logLevel": "info"}
            })),
        )
        .await;
    let (continued, notifications) = client.response(&json!("continue")).await;
    assert_eq!(continued["result"]["isError"], false, "{continued}");
    assert_eq!(
        continued["result"]["structuredContent"]["content"],
        "Continued."
    );
    assert!(
        notifications
            .iter()
            .any(|frame| frame["method"] == "notifications/message"
                && frame["params"]["data"]["event"] == "tool_start"),
        "{notifications:?}"
    );

    for response in [&discovered, &listed, &started, &continued] {
        assert_eq!(response["result"]["resultType"], "complete", "{response}");
        assert_eq!(
            response["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "vanora"
        );
    }
    client.close_process().await;
    let last_request = provider.await.unwrap();
    assert!(last_request.contains("Started."), "{last_request}");
}

#[tokio::test]
async fn enforces_sandbox_and_cwd_ceilings_and_cancels_in_flight_turn() {
    let project = TempDir::new().unwrap();
    let subdir = project.path().join("nested");
    std::fs::create_dir_all(&subdir).unwrap();
    let outside = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(home.path(), &listener);

    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
    let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
    let provider = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = request_body(&mut socket).await;
        let _ = accepted_tx.send(());
        let _ = hold_rx.await;
    });

    let mut client = McpTestClient::start(
        home.path(),
        &models,
        project.path(),
        &["--sandbox-mode", "workspace-write"],
    );
    client.initialize().await;

    // Attempt to escalate sandbox past `workspace-write`.
    client
        .request(
            "escalate",
            "tools/call",
            json!({
                "name": "vanora",
                "arguments": {
                    "prompt": "Try full access",
                    "sandbox": "danger-full-access"
                }
            }),
        )
        .await;
    let (escalated, _) = client.response(&json!("escalate")).await;
    assert_eq!(escalated["result"]["isError"], true, "{escalated}");
    assert!(
        escalated["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("ceiling")
    );

    // Attempt to escape the server's root directory via `cwd`.
    client
        .request(
            "escape-cwd",
            "tools/call",
            json!({
                "name": "vanora",
                "arguments": {
                    "prompt": "Escape root",
                    "cwd": outside.path()
                }
            }),
        )
        .await;
    let (escaped, _) = client.response(&json!("escape-cwd")).await;
    assert_eq!(escaped["result"]["isError"], true, "{escaped}");
    assert!(
        escaped["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("outside the MCP server root")
    );

    // Start a valid narrowed `read-only` call in a relative subdirectory, verify
    // `ping` completes while stalled, then cancel it cleanly.
    client
        .request(
            "stalled",
            "tools/call",
            json!({
                "name": "vanora",
                "arguments": {
                    "prompt": "Long analysis",
                    "cwd": "nested",
                    "sandbox": "read-only"
                }
            }),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(15), accepted_rx)
        .await
        .unwrap()
        .unwrap();

    client.request("ping-1", "ping", json!({})).await;
    let (ping_reply, _) = client.response(&json!("ping-1")).await;
    assert_eq!(ping_reply["result"], json!({}));

    client
        .notify(
            "notifications/cancelled",
            json!({"requestId": "stalled", "reason": "caller timeout"}),
        )
        .await;

    client.request("ping-2", "ping", json!({})).await;
    let (ping_after, intermediate) = client.response(&json!("ping-2")).await;
    assert_eq!(ping_after["result"], json!({}));
    assert!(
        intermediate
            .iter()
            .all(|frame| frame.get("id") != Some(&json!("stalled"))),
        "cancelled request must not emit a response: {intermediate:?}"
    );

    client.close_process().await;
    provider.abort();
}

#[tokio::test]
async fn runs_distinct_sessions_concurrently_and_rejects_same_session_collision() {
    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(home.path(), &listener);

    let (both_parallel_tx, both_parallel_rx) = tokio::sync::oneshot::channel();
    let (reply_started_tx, reply_started_rx) = tokio::sync::oneshot::channel();
    let (release_reply_tx, release_reply_rx) = tokio::sync::oneshot::channel();

    let provider = tokio::spawn(async move {
        // Accept TWO concurrent `vanora` connections before replying to either,
        // proving the server dispatches independent sessions in parallel.
        let (mut first_socket, _) = listener.accept().await.unwrap();
        let first_body = request_body(&mut first_socket).await.to_string();
        let (mut second_socket, _) = listener.accept().await.unwrap();
        let second_body = request_body(&mut second_socket).await.to_string();
        let _ = both_parallel_tx.send(());

        for (mut socket, body) in [(first_socket, first_body), (second_socket, second_body)] {
            let label = if body.contains("Parallel task A") {
                "Done A"
            } else {
                "Done B"
            };
            reply(
                &mut socket,
                vec![json!({"role": "assistant", "content": label})],
                "stop",
            )
            .await;
        }

        // Hold one `vanora_reply` in flight while a second concurrent call targets the same session.
        let (mut busy_socket, _) = listener.accept().await.unwrap();
        let _ = request_body(&mut busy_socket).await;
        let _ = reply_started_tx.send(());
        let _ = release_reply_rx.await;
        reply(
            &mut busy_socket,
            vec![json!({"role": "assistant", "content": "Finished reply"})],
            "stop",
        )
        .await;
    });

    let mut client = McpTestClient::start(home.path(), &models, project.path(), &[]);
    client.initialize().await;

    client
        .request(
            "par-a",
            "tools/call",
            json!({"name": "vanora", "arguments": {"prompt": "Parallel task A", "mode": "plan"}}),
        )
        .await;
    client
        .request(
            "par-b",
            "tools/call",
            json!({"name": "vanora", "arguments": {"prompt": "Parallel task B"}}),
        )
        .await;

    tokio::time::timeout(Duration::from_secs(15), both_parallel_rx)
        .await
        .expect("two sessions should reach the provider concurrently")
        .unwrap();

    let mut session_a = None;
    let mut seen = 0;
    while seen < 2 {
        let frame = client.next().await;
        match frame.get("id").and_then(Value::as_str) {
            Some("par-a") => {
                assert_eq!(frame["result"]["structuredContent"]["content"], "Done A");
                session_a = frame["result"]["structuredContent"]["sessionId"]
                    .as_str()
                    .map(str::to_owned);
                seen += 1;
            }
            Some("par-b") => {
                assert_eq!(frame["result"]["structuredContent"]["content"], "Done B");
                seen += 1;
            }
            _ => {}
        }
    }
    let session_a = session_a.expect("session A ID");

    // Start one `vanora_reply` on session_a, then send a colliding `vanora_reply` on session_a.
    client
        .request(
            "reply-active",
            "tools/call",
            json!({
                "name": "vanora_reply",
                "arguments": {"sessionId": session_a, "prompt": "First reply"}
            }),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(15), reply_started_rx)
        .await
        .unwrap()
        .unwrap();

    client
        .request(
            "reply-collide",
            "tools/call",
            json!({
                "name": "vanora_reply",
                "arguments": {"sessionId": session_a, "prompt": "Colliding reply"}
            }),
        )
        .await;
    let (collision, _) = client.response(&json!("reply-collide")).await;
    assert_eq!(collision["result"]["isError"], true, "{collision}");
    assert!(
        collision["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("already running")
    );

    let _ = release_reply_tx.send(());
    let (active_done, _) = client.response(&json!("reply-active")).await;
    assert_eq!(active_done["result"]["isError"], false, "{active_done}");
    assert_eq!(
        active_done["result"]["structuredContent"]["content"],
        "Finished reply"
    );

    client.close_process().await;
    provider.await.unwrap();
}
