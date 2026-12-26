use crate::common;

use std::{path::Path, process::Stdio, time::Duration};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStdin, ChildStdout, Command},
};

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: Lines<BufReader<ChildStdout>>,
}

impl Client {
    fn start(home: &Path, models: &Path) -> Self {
        let mut child = Command::from(common::isolated_vanora(home))
            .env("VANORA_MODELS_PATH", models)
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .args([
                "--mode",
                "acp",
                "--provider",
                "fixture",
                "--model",
                "test-model",
                "--approval-policy",
                "on-request",
                "--no-context-files",
                "--no-plugins",
                "--no-prompt-templates",
                "--no-skills",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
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
    }

    async fn request(&mut self, id: &str, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
    }

    async fn next(&mut self) -> Value {
        let frame = tokio::time::timeout(Duration::from_secs(30), self.output.next_line())
            .await
            .expect("ACP subprocess response timed out")
            .unwrap()
            .expect("ACP stream closed");
        serde_json::from_str(&frame)
            .unwrap_or_else(|error| panic!("invalid ACP stdout frame {frame:?}: {error}"))
    }

    /// The next frame that `wanted` accepts; the ones before it are dropped.
    async fn until(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        loop {
            let frame = self.next().await;
            if wanted(&frame) {
                return frame;
            }
        }
    }

    async fn response(&mut self, id: &str) -> (Value, Vec<Value>) {
        let mut updates = Vec::new();
        loop {
            let message = self.next().await;
            if message["id"] == id {
                return (message, updates);
            }
            assert_eq!(
                message["method"], "session/update",
                "unexpected ACP frame {message}"
            );
            updates.push(message["params"].clone());
        }
    }

    async fn result(&mut self, id: &str) -> Value {
        let (response, _) = self.response(id).await;
        assert!(
            response.get("error").is_none(),
            "ACP request {id}: {response}"
        );
        response["result"].clone()
    }

    async fn init(&mut self, capabilities: Value) -> Value {
        self.request(
            "init",
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": capabilities}),
        )
        .await;
        self.result("init").await
    }

    async fn close_process(mut self) {
        drop(self.input.take());
        let exit = tokio::time::timeout(Duration::from_secs(15), self.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(exit.success(), "ACP exited with {exit}");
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
        let chunk = json!({"id":"fixture", "object":"chat.completion.chunk", "model":"test-model",
            "choices":[{"index":0,"delta":delta,"finish_reason":null}]});
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    let end = json!({"id":"fixture", "model":"test-model", "choices":[{"index":0,"delta":{}, "finish_reason":finish}]});
    body.push_str(&format!("data: {end}\n\ndata: [DONE]\n\n"));
    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
}

/// Fail a model request in a way that is not worth retrying.
async fn refuse(socket: &mut TcpStream, message: &str) {
    let body = json!({"error": {"message": message, "type": "invalid_request_error"}}).to_string();
    socket.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
}

fn test_models(root: &Path, listener: &TcpListener) -> std::path::PathBuf {
    let path = root.join("models.json");
    std::fs::write(&path, json!({"providers": {"fixture": {
        "api":"openai-completions", "apiKey":"local-fixture",
        "baseUrl":format!("http://{}/v1", listener.local_addr().unwrap()), "models":[{"id":"test-model"}]
    }}}).to_string()).unwrap();
    path
}

fn assert_same_path(actual: &Value, expected: &Path) {
    let actual = Path::new(actual.as_str().expect("ACP path is a string"));
    assert!(actual.is_absolute(), "{}", actual.display());
    assert_eq!(
        actual.canonicalize().unwrap(),
        expected.canonicalize().unwrap()
    );
}

#[tokio::test]
async fn editor_can_create_prompt_reload_resume_and_delete_a_session() {
    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let extra = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(project.path(), &listener);
    let provider = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert!(
            request_body(&mut socket)
                .await
                .to_string()
                .contains("Question from editor")
        );
        reply(
            &mut socket,
            vec![
                json!({"role":"assistant", "content":"Hello"}),
                json!({"content":" from Vanora"}),
            ],
            "stop",
        )
        .await;
    });
    let mut client = Client::start(home.path(), &models);
    let handshake = client.init(json!({"auth":{"terminal":true}})).await;
    assert_eq!(handshake["protocolVersion"], 1);
    assert_eq!(handshake["authMethods"][0]["args"][0], "--acp-login");
    let setup =
        json!({"cwd": project.path(), "mcpServers": [], "additionalDirectories": [extra.path()]});
    client.request("new", "session/new", setup.clone()).await;
    let new = client.result("new").await;
    let id = &new["sessionId"];
    assert!(id.is_string(), "{new}");
    assert!(
        new["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|option| option["category"] == "model")
    );
    client
        .request(
            "mode",
            "session/set_config_option",
            json!({"sessionId":id,"configId":"mode","value":"plan"}),
        )
        .await;
    assert!(
        client.result("mode").await["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|option| option["category"] == "mode" && option["currentValue"] == "plan")
    );
    client
        .request(
            "prompt",
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"Question from editor"}]}),
        )
        .await;
    let (done, updates) = client.response("prompt").await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    let text = updates
        .iter()
        .filter(|record| {
            record["sessionId"] == *id && record["update"]["sessionUpdate"] == "agent_message_chunk"
        })
        .filter_map(|record| record["update"]["content"]["text"].as_str())
        .collect::<String>();
    assert_eq!(text, "Hello from Vanora");
    provider.await.unwrap();

    let mut other = Client::start(home.path(), &models);
    other.init(json!({})).await;
    let original = json!({"sessionId":id,"cwd":project.path(),"mcpServers":[]});
    other
        .request("locked", "session/resume", original.clone())
        .await;
    assert_eq!(other.response("locked").await.0["error"]["code"], -32001);
    let mut plain = Command::from(common::isolated_vanora(home.path()));
    plain
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .env("VANORA_MODELS_PATH", &models)
        .args([
            "--provider",
            "fixture",
            "--model",
            "test-model",
            "--session",
        ])
        .arg(id.as_str().unwrap())
        .args(["--no-plugins", "--print", "A different frontend must wait"]);
    let plain = tokio::time::timeout(Duration::from_secs(15), plain.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!plain.status.success());
    assert!(String::from_utf8_lossy(&plain.stderr).contains("open for writing"));
    client
        .request("close", "session/close", json!({"sessionId":id}))
        .await;
    client.result("close").await;
    client.close_process().await;

    other
        .request("list", "session/list", json!({"cwd":project.path()}))
        .await;
    let list = other.result("list").await;
    assert_eq!(list["sessions"][0]["sessionId"], *id);
    assert_same_path(
        &list["sessions"][0]["additionalDirectories"][0],
        extra.path(),
    );
    other
        .request("load", "session/load", original.clone())
        .await;
    let (loaded, history) = other.response("load").await;
    assert!(loaded.get("error").is_none(), "{loaded}");
    for role in ["user_message_chunk", "agent_message_chunk"] {
        assert!(
            history
                .iter()
                .any(|update| update["update"]["sessionUpdate"] == role
                    && update["update"]["messageId"].is_string()),
            "{history:?}"
        );
    }
    other
        .request("close-again", "session/close", json!({"sessionId":id}))
        .await;
    other.result("close-again").await;
    other.request("resume", "session/resume", original).await;
    let (resumed, prior) = other.response("resume").await;
    assert!(resumed.get("error").is_none(), "{resumed}");
    assert!(
        !prior
            .iter()
            .any(|update| update["update"]["sessionUpdate"] == "user_message_chunk")
    );
    other
        .request("close-final", "session/close", json!({"sessionId":id}))
        .await;
    other.result("close-final").await;
    other
        .request("delete", "session/delete", json!({"sessionId":id}))
        .await;
    other.result("delete").await;
    other
        .request("list-empty", "session/list", json!({"cwd":project.path()}))
        .await;
    assert_eq!(other.result("list-empty").await["sessions"], json!([]));
    other.close_process().await;
}

#[tokio::test]
async fn cancel_awaiting_a_model_does_not_cancel_another_session() {
    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(project.path(), &listener);
    let mut client = Client::start(home.path(), &models);
    client.init(json!({})).await;
    let setup = json!({"cwd":project.path(), "mcpServers":[]});
    client.request("new-a", "session/new", setup.clone()).await;
    let a = client.result("new-a").await["sessionId"].clone();
    client.request("new-b", "session/new", setup).await;
    let b = client.result("new-b").await["sessionId"].clone();
    assert_ne!(a, b);
    client
        .request(
            "a",
            "session/prompt",
            json!({"sessionId":a,"prompt":[{"type":"text","text":"Hold A"}]}),
        )
        .await;
    let (mut held, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(request_body(&mut held).await.to_string().contains("Hold A"));
    client
        .request(
            "b",
            "session/prompt",
            json!({"sessionId":b,"prompt":[{"type":"text","text":"Run B"}]}),
        )
        .await;
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(
        request_body(&mut socket)
            .await
            .to_string()
            .contains("Run B")
    );
    client
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":a}}))
        .await;
    assert_eq!(client.result("a").await["stopReason"], "cancelled");
    reply(&mut socket, vec![json!({"content":"B finished"})], "stop").await;
    assert_eq!(client.result("b").await["stopReason"], "end_turn");
    client.close_process().await;
}

fn tool_delta(id: &str, tool: &str, input: Value) -> Value {
    json!({"role":"assistant", "tool_calls":[{
        "index":0,"id":id,"type":"function",
        "function":{"name":tool,"arguments":input.to_string()}
    }]})
}

#[tokio::test]
async fn editor_approval_rejection_and_cancellation_leave_files_unchanged() {
    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(project.path(), &listener);
    std::fs::create_dir(home.path().join(".vanora")).unwrap();
    std::fs::write(
        home.path().join(".vanora/permissions.json"),
        r#"{"ask":["Write"]}"#,
    )
    .unwrap();
    let target = project.path().join("example.txt");
    std::fs::write(&target, "original\n").unwrap();
    let mut client = Client::start(home.path(), &models);
    client.init(json!({})).await;
    client
        .request(
            "new",
            "session/new",
            json!({"cwd":project.path(),"mcpServers":[]}),
        )
        .await;
    let session = client.result("new").await["sessionId"].clone();

    for (prompt, tool, cancel) in [
        ("deny", "tool-denied", false),
        ("cancel", "tool-cancelled", true),
    ] {
        client
            .request(
                prompt,
                "session/prompt",
                json!({"sessionId":session,"prompt":[{"type":"text","text":prompt}]}),
            )
            .await;
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
            .await
            .unwrap()
            .unwrap();
        request_body(&mut socket).await;
        reply(
            &mut socket,
            vec![tool_delta(
                tool,
                "write",
                json!({"path":"example.txt","content":"forbidden change"}),
            )],
            "tool_calls",
        )
        .await;
        let permission = loop {
            let frame = client.next().await;
            if frame["method"] == "session/request_permission" {
                break frame;
            }
            assert_eq!(frame["method"], "session/update", "{frame}");
        };
        assert_eq!(permission["params"]["sessionId"], session);
        assert!(
            permission["params"]["toolCall"]["toolCallId"]
                .as_str()
                .unwrap()
                .ends_with(tool),
            "{permission}"
        );
        let id = &permission["id"];
        if cancel {
            client.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}})).await;
            // A late approval cannot authorize a tool from a cancelled turn.
            let done = loop {
                let frame = client.next().await;
                if frame["id"] == prompt {
                    break frame;
                }
            };
            assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
            client.send(json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"selected","optionId":"once"}}})).await;
        } else {
            client.send(json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"selected","optionId":"deny"}}})).await;
            let (mut follow_up, _) =
                tokio::time::timeout(Duration::from_secs(15), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            assert!(
                request_body(&mut follow_up)
                    .await
                    .to_string()
                    .contains("user denied permission")
            );
            reply(
                &mut follow_up,
                vec![json!({"content":"Write denied"})],
                "stop",
            )
            .await;
            assert_eq!(client.result(prompt).await["stopReason"], "end_turn");
        }
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original\n");
    }
    client.close_process().await;
}

/// An editor session whose model asks a question without waiting for the
/// answer, so that answering it after the turn starts a run that no
/// `session/prompt` asked for.
struct ResumableSession {
    client: Client,
    listener: TcpListener,
    session: Value,
    project: TempDir,
    _home: TempDir,
}

impl ResumableSession {
    async fn start() -> Self {
        let project = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let models = test_models(project.path(), &listener);
        std::fs::create_dir(home.path().join(".vanora")).unwrap();
        // The model calls `ask` directly instead of loading it first.
        for (file, contents) in [
            ("settings.json", r#"{"toolExposure":"full"}"#),
            ("permissions.json", r#"{"ask":["Write"]}"#),
        ] {
            std::fs::write(home.path().join(".vanora").join(file), contents).unwrap();
        }
        let mut client = Client::start(home.path(), &models);
        client.init(json!({"elicitation": {"form": {}}})).await;
        client
            .request(
                "new",
                "session/new",
                json!({"cwd":project.path(),"mcpServers":[]}),
            )
            .await;
        let session = client.result("new").await["sessionId"].clone();
        Self {
            client,
            listener,
            session,
            project,
            _home: home,
        }
    }

    async fn prompt(&mut self, id: &str, text: &str) {
        self.client
            .request(
                id,
                "session/prompt",
                json!({"sessionId":self.session,"prompt":[{"type":"text","text":text}]}),
            )
            .await;
    }

    /// The model's next request, and the connection that waits for its reply.
    async fn model_request(&self) -> (Value, TcpStream) {
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(15), self.listener.accept())
            .await
            .expect("the conversation did not call the model")
            .unwrap();
        (request_body(&mut socket).await, socket)
    }

    /// Answer a question once its turn is over. Returns the model request of
    /// the run this starts, and the message that ended the turn before it.
    async fn resume(&mut self) -> (TcpStream, Value) {
        self.prompt("ask", "Ask me for a color").await;
        let (_, mut socket) = self.model_request().await;
        reply(
            &mut socket,
            vec![tool_delta(
                "ask-color",
                "ask",
                json!({"questions":[{"question":"Which color?"}],"blocking":false}),
            )],
            "tool_calls",
        )
        .await;
        let (_, mut socket) = self.model_request().await;
        reply(
            &mut socket,
            vec![json!({"role":"assistant","content":"I asked."})],
            "stop",
        )
        .await;

        let mut question = None;
        let mut asked = None;
        let mut done = None;
        while question.is_none() || done.is_none() {
            let frame = self.client.next().await;
            if frame["method"] == "elicitation/create" {
                question = Some(frame);
            } else if frame["id"] == "ask" {
                done = Some(frame);
            } else {
                assert_eq!(frame["method"], "session/update", "{frame}");
                if frame["params"]["update"]["content"]["text"] == "I asked." {
                    asked = Some(frame["params"]["update"].clone());
                }
            }
        }
        let done = done.unwrap();
        assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
        self.client
            .send(json!({"jsonrpc":"2.0","id":question.unwrap()["id"],
                "result":{"action":"accept","content":{"answer0":"blue"}}}))
            .await;
        let (resumed, socket) = self.model_request().await;
        assert!(
            resumed["messages"].to_string().contains("blue"),
            "{resumed}"
        );
        (socket, asked.expect("the turn's last message"))
    }

    /// Resume the conversation with a run that waits for the editor to allow
    /// it to write `blue.txt`. Returns the permission request.
    async fn resume_until_approval(&mut self) -> Value {
        let (mut socket, _) = self.resume().await;
        reply(
            &mut socket,
            vec![tool_delta(
                "write-blue",
                "write",
                json!({"path":"blue.txt","content":"blue"}),
            )],
            "tool_calls",
        )
        .await;
        self.client
            .until(|frame| frame["method"] == "session/request_permission")
            .await
    }
}

/// A question the model asks without waiting can be answered after its turn
/// has ended: the answer reaches the conversation at once and resumes it, and
/// the editor shows the reply, without sending another prompt.
#[tokio::test]
async fn an_answer_given_after_its_turn_resumes_the_conversation() {
    let mut editor = ResumableSession::start().await;
    let (mut socket, asked) = editor.resume().await;
    reply(
        &mut socket,
        vec![json!({"role":"assistant","content":"Blue it is."})],
        "stop",
    )
    .await;
    let resumed = editor
        .client
        .until(|frame| frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .await;
    let resumed = &resumed["params"]["update"];
    assert_eq!(resumed["content"]["text"], "Blue it is.");
    // Nothing the editor shows separates the two replies, so their IDs must.
    assert!(resumed["messageId"].is_string(), "{resumed}");
    assert_ne!(resumed["messageId"], asked["messageId"]);
    editor.client.close_process().await;
}

/// The editor decides what a run it did not start may do, and a prompt it
/// sends meanwhile runs after that run instead of being refused.
#[tokio::test]
async fn a_prompt_waits_for_a_run_the_editor_did_not_start() {
    let mut editor = ResumableSession::start().await;
    let permission = editor.resume_until_approval().await;
    editor.prompt("next", "Start the next task").await;
    editor
        .client
        .send(json!({"jsonrpc":"2.0","id":permission["id"],
            "result":{"outcome":{"outcome":"selected","optionId":"once"}}}))
        .await;

    let (resumed, mut socket) = editor.model_request().await;
    assert!(
        !resumed.to_string().contains("Start the next task"),
        "{resumed}"
    );
    assert_eq!(
        std::fs::read_to_string(editor.project.path().join("blue.txt")).unwrap(),
        "blue"
    );
    reply(&mut socket, vec![json!({"content":"Saved."})], "stop").await;
    let (next, mut socket) = editor.model_request().await;
    assert!(next.to_string().contains("Start the next task"), "{next}");
    reply(&mut socket, vec![json!({"content":"Started."})], "stop").await;

    let (done, updates) = editor.client.response("next").await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    let text = updates
        .iter()
        .filter(|record| record["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|record| record["update"]["content"]["text"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(text, ["Saved.", "Started."]);
    editor.client.close_process().await;
}

/// The editor learns why a run failed: from the reply to the prompt that
/// started it, or in the thread when no prompt did.
#[tokio::test]
async fn a_failed_run_tells_the_editor_why() {
    let mut editor = ResumableSession::start().await;
    let (mut socket, _) = editor.resume().await;
    refuse(&mut socket, "The fixture refuses the answer").await;
    let failure = editor
        .client
        .until(|frame| frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .await;
    assert!(
        failure
            .to_string()
            .contains("The fixture refuses the answer"),
        "{failure}"
    );

    editor.prompt("prompt", "Carry on").await;
    let (_, mut socket) = editor.model_request().await;
    refuse(&mut socket, "The fixture refuses the prompt").await;
    let (done, _) = editor.client.response("prompt").await;
    assert!(
        done["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("The fixture refuses the prompt")),
        "{done}"
    );
    editor.client.close_process().await;
}

/// Cancelling stops the run in progress even when no prompt started it, and
/// drops a prompt that waits for that run.
#[tokio::test]
async fn cancel_stops_a_run_the_editor_did_not_start() {
    let mut editor = ResumableSession::start().await;
    for prompt_waits in [false, true] {
        editor.resume_until_approval().await;
        if prompt_waits {
            editor.prompt("waiting", "Never start this").await;
        }
        let session = editor.session.clone();
        editor
            .client
            .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
            .await;
        if prompt_waits {
            let done = editor.client.until(|frame| frame["id"] == "waiting").await;
            assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
        } else {
            editor
                .client
                .until(|frame| {
                    let update = &frame["params"]["update"];
                    update["status"] == "failed"
                        && update["toolCallId"]
                            .as_str()
                            .is_some_and(|id| id.ends_with("write-blue"))
                })
                .await;
        }

        editor.prompt("after", "Carry on").await;
        let (after, mut socket) = editor.model_request().await;
        assert!(after.to_string().contains("Carry on"), "{after}");
        assert!(!after.to_string().contains("Never start this"), "{after}");
        reply(&mut socket, vec![json!({"content":"Carrying on."})], "stop").await;
        let done = editor.client.until(|frame| frame["id"] == "after").await;
        assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
        assert!(!editor.project.path().join("blue.txt").exists());
    }
    editor.client.close_process().await;
}

/// A call that waits for an answer fails when the editor declines the form or
/// cannot show one, and the turn goes on.
#[tokio::test]
async fn a_question_the_editor_does_not_answer_fails_its_call() {
    for forms in [true, false] {
        let project = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let models = test_models(project.path(), &listener);
        // The model calls `ask` directly instead of loading it first.
        std::fs::create_dir(home.path().join(".vanora")).unwrap();
        std::fs::write(
            home.path().join(".vanora/settings.json"),
            r#"{"toolExposure":"full"}"#,
        )
        .unwrap();
        let mut client = Client::start(home.path(), &models);
        client
            .init(if forms {
                json!({"elicitation": {"form": {}}})
            } else {
                json!({})
            })
            .await;
        client
            .request(
                "new",
                "session/new",
                json!({"cwd":project.path(),"mcpServers":[]}),
            )
            .await;
        let session = client.result("new").await["sessionId"].clone();
        client
            .request(
                "ask",
                "session/prompt",
                json!({"sessionId":session,"prompt":[{"type":"text","text":"Ask me for a color"}]}),
            )
            .await;
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
            .await
            .unwrap()
            .unwrap();
        request_body(&mut socket).await;
        reply(
            &mut socket,
            vec![tool_delta(
                "ask-color",
                "ask",
                json!({"questions":[{"question":"Which color?"}],"blocking":true}),
            )],
            "tool_calls",
        )
        .await;
        if forms {
            let question = loop {
                let frame = client.next().await;
                if frame["method"] == "elicitation/create" {
                    break frame;
                }
                assert_eq!(frame["method"], "session/update", "{frame}");
            };
            client
                .send(json!({"jsonrpc":"2.0","id":question["id"],"result":{"action":"decline"}}))
                .await;
        }

        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
            .await
            .expect("the unanswered question kept its turn waiting")
            .unwrap();
        let next = request_body(&mut socket).await;
        assert!(next["messages"].to_string().contains("dismissed"), "{next}");
        reply(
            &mut socket,
            vec![json!({"role":"assistant","content":"I will pick one."})],
            "stop",
        )
        .await;
        assert_eq!(client.result("ask").await["stopReason"], "end_turn");
        client.close_process().await;
    }
}

// Approval options are opaque to an ACP client. Exercise separate handshakes
// against a trusted workspace so ordinary permission support cannot opt it in.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_editor_must_opt_in_to_review_additional_sandbox_permissions() {
    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(project.path(), &listener);
    let config = home.path().join(".vanora");
    vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(&config)
        .set(project.path(), true)
        .unwrap();
    std::fs::write(config.join("settings.json"), r#"{"toolExposure":"full"}"#).unwrap();
    let sdk = home.path().join("sdk");
    std::fs::create_dir(&sdk).unwrap();
    std::fs::write(sdk.join("version"), "approved-sdk-version").unwrap();
    let input = json!({
        "command": format!("cat {}/version", shell_words::quote(sdk.to_str().unwrap())),
        "sandboxPermissions":"with_additional_permissions",
        "justification":"Read the SDK version",
        "additionalPermissions":{"fileSystem":{"readRoots":[sdk]}}
    });
    for (capabilities, enabled) in [
        (json!({}), false),
        (
            json!({"_meta":{"com.vanora/additionalSandboxPermissions":true}}),
            true,
        ),
    ] {
        let mut client = Client::start(home.path(), &models);
        client.init(capabilities).await;
        client
            .request(
                "new",
                "session/new",
                json!({"cwd":project.path(),"mcpServers":[]}),
            )
            .await;
        let session = client.result("new").await["sessionId"].clone();
        client
            .request(
                "prompt",
                "session/prompt",
                json!({
                    "sessionId":session, "prompt":[{"type":"text","text":"Check the SDK version"}]
                }),
            )
            .await;
        let mut socket = listener.accept().await.unwrap().0;
        let request = request_body(&mut socket).await;
        let tools = request["tools"].as_array().unwrap();
        let bash = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "bash")
            .unwrap();
        assert_eq!(
            bash["function"]["parameters"]["properties"]
                .get("additionalPermissions")
                .is_some(),
            enabled
        );
        assert_eq!(
            bash["function"]["parameters"]["properties"]["sandboxPermissions"]
                .to_string()
                .contains("with_additional_permissions"),
            enabled,
            "the permission mode must only be advertised to capable clients"
        );
        if enabled {
            // Providers can require every key. An inline resource request must
            // still be expressible without proposing a reusable command prefix.
            assert!(
                bash["function"]["parameters"]["properties"]["prefixRule"]["anyOf"]
                    .as_array()
                    .is_some_and(|options| options.iter().any(|option| option["type"] == "null"))
            );
        }
        assert_eq!(
            tools
                .iter()
                .any(|tool| tool["function"]["name"] == "request_permissions"),
            enabled
        );
        // A model can send a request even when the tool schema omits it.
        reply(
            &mut socket,
            vec![tool_delta("sdk", "bash", input.clone())],
            "tool_calls",
        )
        .await;
        let editor = async {
            if enabled {
                let approval = loop {
                    let frame = client.next().await;
                    if frame["method"] == "session/request_permission" {
                        break frame;
                    }
                    assert_eq!(frame["method"], "session/update", "{frame}");
                };
                let details = &approval["params"]["toolCall"]["rawInput"];
                assert_eq!(
                    details["additionalPermissions"]["fileSystem"]["readRoots"],
                    json!([sdk])
                );
                assert_same_path(&details["approvalScope"]["workspace"], project.path());
                assert!(
                    approval["params"]["options"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|option| option["optionId"] == "scoped-once")
                );
                client.send(json!({"jsonrpc":"2.0","id":approval["id"],"result":{"outcome":{"outcome":"selected","optionId":"scoped-once"}}})).await;
            }
            assert_eq!(client.result("prompt").await["stopReason"], "end_turn");
        };
        let provider = async {
            let mut follow_up = listener.accept().await.unwrap().0;
            let body = request_body(&mut follow_up).await;
            let result = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["role"] == "tool")
                .expect("tool result");
            let expected = if enabled {
                "approved-sdk-version"
            } else {
                "capability_unavailable"
            };
            assert!(result["content"].to_string().contains(expected), "{result}");
            reply(&mut follow_up, vec![json!({"content":"Done"})], "stop").await;
        };
        tokio::join!(editor, provider);
        client.close_process().await;
    }
}

#[tokio::test]
async fn reads_editor_buffer_and_refuses_to_overwrite_its_unsaved_changes() {
    let project = TempDir::new().unwrap();
    let additional = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(project.path(), &listener);
    let target = additional.path().join("notes.txt");
    std::fs::write(&target, "disk text\n").unwrap();
    let mut client = Client::start(home.path(), &models);
    client.init(json!({"fs":{"readTextFile":true}})).await;
    client
        .request(
            "new",
            "session/new",
            json!({"cwd":project.path(),"mcpServers":[],"additionalDirectories":[additional.path()]}),
        )
        .await;
    let session = client.result("new").await["sessionId"].clone();
    client.request("prompt", "session/prompt", json!({"sessionId":session,"prompt":[{"type":"text","text":"Read and edit the notes"}]})).await;
    for (tool_id, name, inputs, expected) in [
        (
            "read-1",
            "read",
            json!({"path":target}),
            "Read and edit the notes",
        ),
        (
            "edit-1",
            "edit",
            json!({"path":target,"oldText":"disk text","newText":"changed"}),
            "unsaved editor text",
        ),
    ] {
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert!(
            request_body(&mut socket)
                .await
                .to_string()
                .contains(expected)
        );
        reply(
            &mut socket,
            vec![tool_delta(tool_id, name, inputs)],
            "tool_calls",
        )
        .await;
        let file = loop {
            let frame = client.next().await;
            if frame["method"] == "fs/read_text_file" {
                break frame;
            }
            assert_eq!(frame["method"], "session/update", "{frame}");
        };
        assert_same_path(&file["params"]["path"], &target);
        client.send(json!({"jsonrpc":"2.0","id":file["id"],"result":{"content":"unsaved editor text\n"}})).await;
    }
    let (mut follow_up, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(
        request_body(&mut follow_up)
            .await
            .to_string()
            .contains("differ from disk")
    );
    reply(
        &mut follow_up,
        vec![json!({"content":"Resolve the editor conflict"})],
        "stop",
    )
    .await;
    assert_eq!(client.result("prompt").await["stopReason"], "end_turn");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "disk text\n");
    client.close_process().await;
}

#[cfg(unix)]
#[tokio::test]
async fn trusted_editor_can_forward_a_stdio_mcp_server_without_echoing_its_environment() {
    use vanora_core::runtime::workspace_trust::WorkspaceTrustStore;

    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(project.path(), &listener);
    let config = home.path().join(".vanora");
    WorkspaceTrustStore::new(&config)
        .set(project.path(), true)
        .unwrap();
    std::fs::write(config.join("settings.json"), r#"{"toolExposure":"full"}"#).unwrap();
    let script = project.path().join("fixture-mcp.sh");
    std::fs::write(&script, r#"#!/bin/sh
IFS= read -r initialize || exit 1
[ "$VANORA_MCP_FIXTURE" = 'mcp-test-not-for-display' ] || exit 2
printf '%s\n' "$initialize" > fixture-mcp-initialized
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","serverInfo":{"name":"fixture","version":"1"},"capabilities":{"tools":{}}}}'
while IFS= read -r request; do
    case "$request" in
        *'"method":"tools/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"ready","inputSchema":{"type":"object"}}]}}' ;;
    esac
done
"#).unwrap();
    let mut client = Client::start(home.path(), &models);
    client.init(json!({"session":{"notices":{}}})).await;
    client.request("new", "session/new", json!({
        "cwd":project.path(),"mcpServers":[{"name":"fixture","command":"/bin/sh","args":[script],
        "env":[{"name":"VANORA_MCP_FIXTURE","value":"mcp-test-not-for-display"}]}]
    })).await;
    let session = client.result("new").await["sessionId"].clone();
    client
        .request(
            "prompt",
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"Start the MCP fixture"}]}),
        )
        .await;
    let approval = loop {
        let frame = client.next().await;
        assert!(!frame.to_string().contains("mcp-test-not-for-display"));
        if frame["method"] == "session/request_permission" {
            break frame;
        }
        assert_eq!(frame["method"], "session/update", "{frame}");
    };
    assert!(
        approval.to_string().contains("VANORA_MCP_FIXTURE"),
        "{approval}"
    );
    client.send(json!({"jsonrpc":"2.0","id":approval["id"],"result":{"outcome":{"outcome":"selected","optionId":"once"}}})).await;
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let request = request_body(&mut socket).await;
    assert!(!request.to_string().contains("mcp-test-not-for-display"));
    // The first model request can precede MCP startup. A named lookup waits for
    // this server's handshake and tool list, even when it is still connecting.
    reply(
        &mut socket,
        vec![tool_delta(
            "lookup",
            "codemode",
            json!({"code":"return await describeNamespace('fixture')"}),
        )],
        "tool_calls",
    )
    .await;
    let mut follow_up = listener.accept().await.unwrap().0;
    let request = request_body(&mut follow_up).await;
    assert!(!request.to_string().contains("mcp-test-not-for-display"));
    let result = request["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert!(
        result["content"]
            .to_string()
            .contains("mcp__fixture__ready"),
        "{result}"
    );
    reply(
        &mut follow_up,
        vec![json!({"content":"MCP connected"})],
        "stop",
    )
    .await;
    let (end, updates) = client.response("prompt").await;
    assert_eq!(end["result"]["stopReason"], "end_turn");
    assert!(
        !json!(updates)
            .to_string()
            .contains("mcp-test-not-for-display")
    );
    let marker = std::fs::read_to_string(project.path().join("fixture-mcp-initialized")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&marker).unwrap()["method"],
        "initialize"
    );
    client
        .request("close", "session/close", json!({"sessionId":session}))
        .await;
    client.result("close").await;
    client.close_process().await;
}

#[tokio::test]
async fn active_session_load_rejects_empty_or_mismatched_directories_and_mcp_servers() {
    let project = TempDir::new().unwrap();
    let extra = TempDir::new().unwrap();
    let other = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let models = test_models(project.path(), &listener);
    let mcp_servers = json!([{
        "name": "fixture",
        "type": "http",
        "url": "http://127.0.0.1:9/mcp"
    }]);

    let mut client = Client::start(home.path(), &models);
    client.init(json!({})).await;
    client
        .request(
            "new",
            "session/new",
            json!({
                "cwd": project.path(),
                "additionalDirectories": [extra.path()],
                "mcpServers": mcp_servers,
            }),
        )
        .await;
    let id = client.result("new").await["sessionId"].clone();

    // Matching setup succeeds when reattaching to the active session.
    client
        .request(
            "load-match",
            "session/load",
            json!({
                "sessionId": id,
                "cwd": project.path(),
                "additionalDirectories": [extra.path()],
                "mcpServers": mcp_servers,
            }),
        )
        .await;
    client.result("load-match").await;

    // Empty additionalDirectories, empty mcpServers, or different additionalDirectories must fail.
    for (req_id, params) in [
        (
            "load-empty-dirs",
            json!({
                "sessionId": id,
                "cwd": project.path(),
                "additionalDirectories": [],
                "mcpServers": mcp_servers,
            }),
        ),
        (
            "load-empty-mcp",
            json!({
                "sessionId": id,
                "cwd": project.path(),
                "additionalDirectories": [extra.path()],
                "mcpServers": [],
            }),
        ),
        (
            "load-other-dir",
            json!({
                "sessionId": id,
                "cwd": project.path(),
                "additionalDirectories": [other.path()],
                "mcpServers": mcp_servers,
            }),
        ),
    ] {
        client.request(req_id, "session/load", params).await;
        let (response, _) = client.response(req_id).await;
        assert_eq!(response["error"]["code"], -32602, "{req_id}: {response}");
    }

    client
        .request("close", "session/close", json!({"sessionId": id}))
        .await;
    client.result("close").await;
    client.close_process().await;
}
