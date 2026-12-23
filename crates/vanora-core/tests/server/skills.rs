use crate::common;

use std::{
    fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use common::test_config;
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use vanora_core::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse, SessionRunOutcome,
};
use vanora_core::remote::{
    RemoteGrantPermission, RemotePeer, RemoteSessionReader, RemoteSessionWriter,
};
use vanora_core::runtime::{PermissionMode, ProviderApi, SessionStore, ThinkingSelection};
use vanora_core::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-skill-test-token";
const MODEL: &str = "deepseek-chat";
const WAIT: Duration = Duration::from_secs(10);
const INSPECT_DESCRIPTION: &str = "Inspect modules & dependencies";
const INSPECT_BODY: &str = "Check the exported types before reviewing this module.";
const MANUAL_DESCRIPTION: &str = "Prepare manual notes";
const MANUAL_BODY: &str = "Compose the requested notes from the selected changes.";
const BLOCKED_FILE: &str = "blocked-notes.txt";

#[tokio::test]
async fn skills_are_discoverable_and_loaded_on_demand_over_websocket() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let root = directory.path();
    let inspect = write_skill(root, "inspect", INSPECT_DESCRIPTION, INSPECT_BODY, "");
    let manual = write_skill(
        root,
        "manual-notes",
        MANUAL_DESCRIPTION,
        MANUAL_BODY,
        "disable-model-invocation: true\nallowed-tools: write\n",
    );
    let prompts = root.join(".vanora/prompts");
    fs::create_dir_all(&prompts).expect("create prompts directory");
    fs::write(
        prompts.join("review.md"),
        "---\ndescription: Review one item\n---\nReview $1.",
    )
    .expect("write prompt template");

    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let requests = ModelRequests::default();
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(model_reply))
        .with_state(requests.clone());
    let model_task = tokio::spawn(async move { axum::serve(model_listener, model_routes).await });

    let mut config = test_config(root, MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    config.permission_mode = PermissionMode::ReadOnly;
    let sessions = SessionManager::new(SessionStore::project(root), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(serve(
        listener,
        sessions.clone(),
        DurableManager::open(root.join("durable.sqlite")).expect("open Durable"),
        OWNER_TOKEN.to_owned(),
        root.join("grants.sqlite"),
    ));
    let owner = RemotePeer::new(&server_url, OWNER_TOKEN).expect("owner peer");
    let session = owner.create_session().await.expect("create session");
    let grant = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("issue view grant");
    let viewer = RemotePeer::new(&server_url, &grant.bearer_token).expect("view peer");
    let mut view = Socket::connect(&viewer, &session).await;

    let response = view
        .request(RpcCommand::GetCommands {
            id: Some("commands".into()),
        })
        .await;
    assert!(response.success, "{response:?}");
    let catalog = response.data.expect("command catalog");
    let commands = catalog["commands"].as_array().expect("commands array");
    assert_eq!(commands.len(), 3, "{commands:?}");
    for (name, description, source, file, priority) in [
        (
            "skill:inspect",
            INSPECT_DESCRIPTION,
            "skill",
            "SKILL.md",
            10,
        ),
        (
            "skill:manual-notes",
            MANUAL_DESCRIPTION,
            "skill",
            "SKILL.md",
            10,
        ),
        ("review", "Review one item", "prompt", "review.md", 20),
    ] {
        assert!(
            commands.contains(&json!({
                "name": name,
                "description": description,
                "source": source,
                "aliases": [],
                "availability": "available",
                "conflictPriority": priority,
                "sourceInfo": {
                    "path": file,
                    "source": "auto",
                    "scope": "project",
                    "origin": "top-level",
                },
            })),
            "missing {name}: {commands:?}"
        );
    }

    let manual_prompt = "/skill:manual-notes Review the public API changes";
    let response = view.request(prompt("view-manual", manual_prompt)).await;
    assert!(!response.success, "{response:?}");
    assert!(
        response
            .error
            .as_deref()
            .is_some_and(|error| error.contains("permission denied")),
        "{response:?}"
    );
    view.close().await;

    let mut socket = Socket::connect(&owner, &session).await;
    let normal_prompt = "Inspect this module's public API.";
    socket.run_prompt("inspect", normal_prompt).await;
    socket.run_prompt("manual", manual_prompt).await;

    let expanded = format!(
        "<skill name=\"manual-notes\" location=\"{}\">\nReferences are relative to {}.\n\n{MANUAL_BODY}\n</skill>\n\nReview the public API changes",
        manual.display(),
        manual.parent().expect("skill directory").display(),
    );
    {
        let requests = requests.lock().expect("model requests");
        assert_eq!(requests.len(), 4);
        let system = system_prompt(&requests[0]);
        let skills = xml_element(system, "available_skills");
        assert!(skills.contains("<name>inspect</name>"), "{skills}");
        assert!(
            skills.contains("Inspect modules &amp; dependencies"),
            "{skills}"
        );
        assert_eq!(xml_element(skills, "location"), inspect.to_string_lossy(),);
        assert!(!system.contains("manual-notes"), "{system}");
        assert!(!system.contains(MANUAL_DESCRIPTION), "{system}");
        assert!(!requests[0].to_string().contains(INSPECT_BODY));
        assert!(!requests[0].to_string().contains(MANUAL_BODY));

        assert_eq!(latest_user_message(&requests[0]), normal_prompt);
        assert!(tool_result(&requests[1], "read_skill").contains(INSPECT_BODY));
        assert!(!requests[1].to_string().contains(MANUAL_BODY));
        assert_eq!(latest_user_message(&requests[2]), expanded);
        assert!(tool_result(&requests[3], "write_notes").contains("read-only"));
    }
    assert!(
        !root
            .join(BLOCKED_FILE)
            .try_exists()
            .expect("check denied write")
    );

    let snapshot = viewer
        .session_snapshot(&session)
        .await
        .expect("read persisted session");
    let persisted = snapshot
        .entries
        .entries
        .iter()
        .filter(|entry| entry["kind"] == "message" && entry["data"]["type"] == "user_at")
        .map(|entry| {
            entry["data"]["payload"]["text"]
                .as_str()
                .expect("persisted user text")
        })
        .collect::<Vec<_>>();
    assert_eq!(persisted, [normal_prompt, expanded.as_str()]);

    socket.close().await;
    server_task.abort();
    let _ = server_task.await;
    sessions.shutdown_workers().await.expect("stop workers");
    model_task.abort();
    let _ = model_task.await;
}

fn write_skill(root: &Path, name: &str, description: &str, body: &str, metadata: &str) -> PathBuf {
    let folder = root.join(".vanora/skills").join(name);
    fs::create_dir_all(&folder).expect("create skill directory");
    let file = folder.join("SKILL.md");
    fs::write(
        &file,
        format!("---\nname: {name}\ndescription: {description}\n{metadata}---\n\n{body}\n"),
    )
    .expect("write skill");
    dunce::canonicalize(&file).expect("absolute skill path")
}

type ModelRequests = Arc<Mutex<Vec<Value>>>;

async fn model_reply(
    State(requests): State<ModelRequests>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let mut requests = requests.lock().expect("model requests");
    let step = requests.len() + 1;
    let (delta, reason) = match step {
        1 => {
            let skills = xml_element(system_prompt(&request), "available_skills");
            let path = xml_element(skills, "location");
            (
                tool_call("read_skill", "read", json!({ "path": path })),
                "tool_calls",
            )
        }
        2 => (
            json!({ "role": "assistant", "content": "Inspected." }),
            "stop",
        ),
        3 => (
            tool_call(
                "write_notes",
                "write",
                json!({ "path": BLOCKED_FILE, "content": "notes" }),
            ),
            "tool_calls",
        ),
        4 => (
            json!({ "role": "assistant", "content": "Prepared." }),
            "stop",
        ),
        _ => panic!("unexpected model request {step}"),
    };
    requests.push(request);
    let chunk = |delta: Value, finish_reason: Value| {
        json!({
            "id": format!("completion-{step}"),
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }],
        })
    };
    let data = chunk(delta, Value::Null);
    let end = chunk(json!({}), json!(reason));
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {data}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
}

fn system_prompt(request: &Value) -> &str {
    request["messages"]
        .as_array()
        .expect("model messages")
        .iter()
        .find(|message| message["role"] == "system")
        .expect("system message")["content"]
        .as_str()
        .expect("system prompt")
}

fn xml_element<'a>(text: &'a str, name: &str) -> &'a str {
    text.split_once(&format!("<{name}>"))
        .and_then(|(_, rest)| rest.split_once(&format!("</{name}>")))
        .unwrap_or_else(|| panic!("missing {name} element"))
        .0
}

fn tool_call(id: &str, name: &str, args: Value) -> Value {
    json!({
        "role": "assistant",
        "tool_calls": [{
            "index": 0,
            "id": id,
            "type": "function",
            "function": { "name": name, "arguments": args.to_string() },
        }],
    })
}

fn latest_user_message(request: &Value) -> &str {
    request["messages"]
        .as_array()
        .expect("model messages")
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .expect("user message")["content"]
        .as_str()
        .expect("user text")
}

fn tool_result<'a>(request: &'a Value, call_id: &str) -> &'a str {
    request["messages"]
        .as_array()
        .expect("model messages")
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == call_id)
        .expect("tool result")["content"]
        .as_str()
        .expect("tool result text")
}

fn prompt(id: &str, message: &str) -> RpcCommand {
    RpcCommand::Prompt {
        id: Some(id.to_owned()),
        message: message.to_owned(),
        images: Vec::new(),
        streaming_behavior: None,
        intent: None,
    }
}

struct Socket {
    writer: RemoteSessionWriter,
    reader: RemoteSessionReader,
}

impl Socket {
    async fn connect(peer: &RemotePeer, session: &str) -> Self {
        let (writer, reader) = peer
            .connect_session(session)
            .await
            .expect("connect session")
            .into_parts();
        Self { writer, reader }
    }

    async fn send(&mut self, command: RpcCommand) {
        self.writer
            .send_record(RpcInputRecord::Command(command))
            .await
            .expect("send RPC");
    }

    async fn request(&mut self, command: RpcCommand) -> RpcResponse {
        let id = command.id().expect("command ID").to_owned();
        self.send(command).await;
        self.receive(&id, |record| match record {
            RpcOutputRecord::Response(response) if response.id.as_deref() == Some(&id) => {
                Some(response)
            }
            _ => None,
        })
        .await
    }

    async fn run_prompt(&mut self, id: &str, message: &str) {
        self.send(prompt(id, message)).await;
        let mut started = None;
        let mut settled = None;
        self.receive(id, |record| {
            match record {
                RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => {
                    assert!(response.success, "{response:?}");
                    let data = response.data.expect("accepted prompt data");
                    assert_eq!(data["disposition"], "started");
                    started = Some(data["runId"].as_str().expect("started run ID").to_owned());
                }
                RpcOutputRecord::SessionEvent(envelope)
                    if envelope.event["type"] == "session_settled"
                        && envelope.event["promptId"] == id =>
                {
                    assert_eq!(
                        envelope.event["outcome"],
                        json!(SessionRunOutcome::Completed)
                    );
                    settled = Some(
                        envelope.event["runId"]
                            .as_str()
                            .expect("settled run ID")
                            .to_owned(),
                    );
                }
                _ => {}
            }
            started
                .as_ref()
                .zip(settled.as_ref())
                .map(|(started, settled)| assert_eq!(started, settled))
        })
        .await;
    }

    async fn receive<T>(
        &mut self,
        what: &str,
        mut find: impl FnMut(RpcOutputRecord) -> Option<T>,
    ) -> T {
        timeout(WAIT, async {
            loop {
                let record = self
                    .reader
                    .receive_record()
                    .await
                    .expect("read WebSocket record")
                    .expect("server closed WebSocket");
                if let Some(value) = find(record) {
                    return value;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    async fn close(mut self) {
        self.writer.close().await.expect("close session socket");
    }
}
