use crate::common::test_config;

use std::{
    collections::VecDeque,
    net::Ipv4Addr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router, body::Body, extract::State, http::header, response::IntoResponse, routing::post,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use vanora_core::protocol::{
    EVENT_SESSION_PARTICIPANTS_CHANGED, InteractionKind, InteractionReplyStatus,
    InteractionResponse, MessageIntent, PermissionDecision, ReplyInteractionResult, RpcCommand,
    RpcInputRecord, RpcOutputRecord, RpcResponse,
};
use vanora_core::remote::{
    RemoteGrantPermission, RemotePeer, RemoteServerHttpError, RemoteSessionReader,
    RemoteSessionWriter,
};
use vanora_core::runtime::{PermissionMode, ProviderApi, SessionStore, ThinkingSelection};
use vanora_core::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-multi-user-owner-secret-token";
const MODEL: &str = "deepseek-chat";
const WAIT: Duration = Duration::from_secs(10);

type CapturedRequests = Arc<Mutex<Vec<Value>>>;
type MockReply = Arc<dyn Fn(&Value) -> Body + Send + Sync>;

struct TestEnv {
    url: String,
    shutdown: tokio::sync::oneshot::Sender<()>,
    server_thread: std::thread::JoinHandle<()>,
    model_task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    requests: CapturedRequests,
}

impl TestEnv {
    async fn start(directory: &Path, replies: Vec<Body>, permission_mode: PermissionMode) -> Self {
        let queue = Mutex::new(VecDeque::from(replies));
        Self::start_with_reply(directory, permission_mode, move |_| {
            queue
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected model request")
        })
        .await
    }

    async fn start_with_reply(
        directory: &Path,
        permission_mode: PermissionMode,
        reply: impl Fn(&Value) -> Body + Send + Sync + 'static,
    ) -> Self {
        let requests = CapturedRequests::default();
        let reply: MockReply = Arc::new(reply);
        let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
        let routes = Router::new()
            .route("/v1/chat/completions", post(mock_chat_completions))
            .with_state((Arc::clone(&requests), reply));
        let model_task = tokio::spawn(async move { axum::serve(model_listener, routes).await });

        let mut config = test_config(directory, MODEL, ThinkingSelection::Unspecified);
        config.provider = "deepseek".parse().unwrap();
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.base_url = Some(model_url.clone());
        config.base_url_override = Some(model_url);
        config.permission_mode = permission_mode;

        let directory = directory.to_path_buf();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (shutdown, stopping) = tokio::sync::oneshot::channel();
        // Match `vanora serve`'s 8 MiB worker thread stack so nested subagents
        // run cleanly under unoptimized debug test builds.
        let server_thread = std::thread::Builder::new()
            .name("vanora-multi-user-test-server".to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async move {
                        let sessions =
                            SessionManager::new(SessionStore::project(&directory), config);
                        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
                        let url = format!("http://{}", listener.local_addr().unwrap());
                        let durable =
                            DurableManager::open(directory.join("durable.sqlite")).unwrap();
                        ready_tx.send(url).unwrap();
                        tokio::select! {
                            result = serve(
                                listener,
                                sessions.clone(),
                                durable,
                                OWNER_TOKEN.to_owned(),
                                directory.join("grants.sqlite"),
                            ) => panic!("test server exited early: {result:?}"),
                            _ = stopping => {}
                        }
                        sessions.shutdown_workers().await.unwrap();
                    });
            })
            .unwrap();
        let url = timeout(WAIT, ready_rx).await.unwrap().unwrap();
        Self {
            url,
            shutdown,
            server_thread,
            model_task: Some(model_task),
            requests,
        }
    }

    fn owner(&self) -> RemotePeer {
        RemotePeer::new(&self.url, OWNER_TOKEN).unwrap()
    }

    fn peer(&self, token: &str) -> RemotePeer {
        RemotePeer::new(&self.url, token).unwrap()
    }

    async fn shutdown(self) {
        let _ = self.shutdown.send(());
        let _ = tokio::task::spawn_blocking(move || self.server_thread.join()).await;
        if let Some(model_task) = self.model_task {
            model_task.abort();
            let _ = model_task.await;
        }
    }
}

async fn mock_chat_completions(
    State((requests, reply)): State<(CapturedRequests, MockReply)>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let reply = reply(&body);
    requests.lock().unwrap().push(body);
    ([(header::CONTENT_TYPE, "text/event-stream")], reply)
}

fn sse_text(text: &str) -> Body {
    let chunk = |delta: Value, finish_reason: Option<&str>| {
        let value = json!({
            "id": "multi-user-test",
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
        });
        format!("data: {value}\n\n")
    };
    let first = chunk(json!({ "role": "assistant", "content": text }), None);
    let end = chunk(json!({}), Some("stop"));
    Body::from(format!("{first}{end}data: [DONE]\n\n"))
}

fn sse_tool_call(id: &str, name: &str, arguments: Value) -> Body {
    let chunk = |delta: Value, finish_reason: Option<&str>| {
        let value = json!({
            "id": "multi-user-test",
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
        });
        format!("data: {value}\n\n")
    };
    let call = chunk(
        json!({
            "role": "assistant",
            "tool_calls": [{
                "index": 0,
                "id": id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": arguments.to_string(),
                },
            }],
        }),
        None,
    );
    let end = chunk(json!({}), Some("tool_calls"));
    Body::from(format!("{call}{end}data: [DONE]\n\n"))
}

struct TestSocket {
    writer: RemoteSessionWriter,
    reader: RemoteSessionReader,
    buffered: VecDeque<RpcOutputRecord>,
}

impl TestSocket {
    async fn connect(peer: &RemotePeer, session_id: &str) -> Self {
        let (writer, reader) = peer
            .connect_session(session_id)
            .await
            .expect("connect session")
            .into_parts();
        Self {
            writer,
            reader,
            buffered: VecDeque::new(),
        }
    }

    async fn send(&mut self, record: RpcInputRecord) {
        self.writer.send_record(record).await.expect("send RPC");
    }

    async fn receive<T>(
        &mut self,
        what: &str,
        mut predicate: impl FnMut(RpcOutputRecord) -> Option<T>,
    ) -> T {
        timeout(WAIT, async {
            let mut deferred = VecDeque::new();
            while let Some(record) = self.buffered.pop_front() {
                if let Some(found) = predicate(record.clone()) {
                    while let Some(item) = deferred.pop_back() {
                        self.buffered.push_front(item);
                    }
                    return found;
                }
                deferred.push_back(record);
            }
            self.buffered.extend(deferred);
            loop {
                let record = self
                    .reader
                    .receive_record()
                    .await
                    .expect("read WebSocket record")
                    .expect("server closed WebSocket");
                if let Some(found) = predicate(record.clone()) {
                    return found;
                }
                self.buffered.push_back(record);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    async fn command(&mut self, id: &str, command: RpcCommand) -> RpcResponse {
        self.send(RpcInputRecord::Command(command)).await;
        self.receive(id, |record| match record {
            RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => {
                Some(response)
            }
            _ => None,
        })
        .await
    }

    async fn wait_settled(&mut self, prompt_id: &str) -> Value {
        self.receive("session_settled", |record| match record {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_settled"
                    && envelope.event["promptId"] == prompt_id =>
            {
                Some(envelope.event)
            }
            _ => None,
        })
        .await
    }

    async fn wait_for_reply(&mut self, text: &str) {
        self.receive(text, |record| match record {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "message_end"
                    && envelope.event["message"]["role"] == "assistant"
                    && envelope.event["message"]["content"][0]["text"] == text =>
            {
                Some(())
            }
            _ => None,
        })
        .await;
    }

    async fn close(mut self) {
        let _ = self.writer.close().await;
    }
}

fn expose_full_tool_catalog(directory: &Path) {
    let settings = directory.join(".vanora");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(
        settings.join("settings.json"),
        json!({ "toolDiscovery": "all" }).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn message_grant_enforces_identity_presence_and_permission_boundaries() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let env = TestEnv::start(directory.path(), Vec::new(), PermissionMode::Ask).await;
    let owner = env.owner();
    let session = owner.create_session().await.unwrap();

    let alice_grant = owner
        .create_session_grant_with_options(
            &session,
            RemoteGrantPermission::Message,
            None,
            Some("Alice"),
            false,
        )
        .await
        .unwrap();
    assert_eq!(alice_grant.grant.permission, RemoteGrantPermission::Message);
    assert_eq!(alice_grant.grant.participant_name.as_deref(), Some("Alice"));

    let bob_grant = owner
        .create_session_grant(&session, RemoteGrantPermission::Message)
        .await
        .unwrap();

    // Alice tries to spoof the Host Owner's name via ?participantName=Owner,
    // but her grant has a server-bound name "Alice".
    let alice = env
        .peer(&alice_grant.bearer_token)
        .with_participant_name("Owner")
        .unwrap();
    let bob = env
        .peer(&bob_grant.bearer_token)
        .with_participant_name("Bob")
        .unwrap();

    // Message grants cannot enumerate host models or filesystem paths.
    let models_err = alice.list_models().await.unwrap_err();
    assert_eq!(
        models_err
            .downcast_ref::<RemoteServerHttpError>()
            .map(RemoteServerHttpError::status),
        Some(403)
    );
    let paths_err = alice
        .complete_workspace_paths(&session, "")
        .await
        .unwrap_err();
    assert_eq!(
        paths_err
            .downcast_ref::<RemoteServerHttpError>()
            .map(RemoteServerHttpError::status),
        Some(403)
    );

    let mut owner_ws = TestSocket::connect(&owner, &session).await;
    let mut alice_ws = TestSocket::connect(&alice, &session).await;

    let presence = owner_ws
        .receive("Alice join presence", |record| match record {
            RpcOutputRecord::Event(event)
                if event["type"] == EVENT_SESSION_PARTICIPANTS_CHANGED =>
            {
                let list = event["participants"].as_array()?;
                if list.len() >= 2 { Some(event) } else { None }
            }
            _ => None,
        })
        .await;
    let names: Vec<&str> = presence["participants"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(names.contains(&"Owner"), "{presence}");
    assert!(
        names.contains(&"Alice"),
        "server-bound grant name must override ?participantName=Owner: {presence}"
    );

    let bob_ws = TestSocket::connect(&bob, &session).await;
    let state = alice_ws
        .command(
            "alice-state",
            RpcCommand::GetState {
                id: Some("alice-state".to_owned()),
            },
        )
        .await;
    assert!(state.success, "{state:?}");
    let participants = state.data.unwrap()["participants"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(participants.len(), 3, "{participants:?}");
    assert!(participants.iter().any(|p| p["name"] == "Bob"));

    // Message grant is forbidden from session controls and direct bash.
    for (id, cmd) in [
        (
            "alice-abort",
            RpcCommand::Abort {
                id: Some("alice-abort".to_owned()),
            },
        ),
        (
            "alice-bash",
            RpcCommand::Bash {
                id: Some("alice-bash".to_owned()),
                command: "echo hi".to_owned(),
                exclude_from_context: false,
            },
        ),
        (
            "alice-name",
            RpcCommand::SetSessionName {
                id: Some("alice-name".to_owned()),
                name: "hijacked".to_owned(),
            },
        ),
    ] {
        let response = alice_ws.command(id, cmd).await;
        assert!(
            !response.success,
            "expected {id} to be forbidden: {response:?}"
        );
    }

    bob_ws.close().await;
    alice_ws.close().await;
    owner_ws.close().await;
    env.shutdown().await;
}

#[tokio::test]
async fn chitchat_shortcut_is_silent_and_excluded_from_llm_context() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let env = TestEnv::start(
        directory.path(),
        vec![sse_text("All checks look good, Bob.")],
        PermissionMode::Ask,
    )
    .await;
    let owner = env.owner();
    let session = owner.create_session().await.unwrap();

    let alice_grant = owner
        .create_session_grant_with_options(
            &session,
            RemoteGrantPermission::Message,
            None,
            Some("Alice"),
            false,
        )
        .await
        .unwrap();
    let bob_grant = owner
        .create_session_grant_with_options(
            &session,
            RemoteGrantPermission::Message,
            None,
            Some("Bob"),
            false,
        )
        .await
        .unwrap();

    let mut owner_ws = TestSocket::connect(&owner, &session).await;
    let mut alice_ws = TestSocket::connect(&env.peer(&alice_grant.bearer_token), &session).await;
    let mut bob_ws = TestSocket::connect(&env.peer(&bob_grant.bearer_token), &session).await;

    // 1. Alice sends /chat chitchat: zero provider calls, silent settlement.
    let chat_resp = alice_ws
        .command(
            "alice-chat",
            RpcCommand::Prompt {
                id: Some("alice-chat".to_owned()),
                message: "/chat Bob want coffee later?".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            },
        )
        .await;
    assert!(chat_resp.success, "{chat_resp:?}");
    let settled = owner_ws.wait_settled("alice-chat").await;
    assert_eq!(settled["success"], true);
    assert_eq!(settled["silent"], true, "{settled}");
    assert!(
        env.requests.lock().unwrap().is_empty(),
        "chitchat shortcut must make zero provider requests"
    );

    // Verify persisted snapshot records Alice's author and chitchat roomClass.
    let snapshot = owner.session_snapshot(&session).await.unwrap();
    let chitchat_entry = snapshot
        .entries
        .entries
        .iter()
        .find(|entry| {
            entry["kind"] == "message"
                && entry["data"]["payload"]["text"] == "Bob want coffee later?"
        })
        .expect("chitchat entry persisted");
    assert_eq!(chitchat_entry["data"]["payload"]["author"]["name"], "Alice");
    assert_eq!(chitchat_entry["data"]["payload"]["room_class"], "chitchat");

    // 2. Bob sends an explicit Command turn: LLM sees Bob's attributed command
    //    and MUST NOT see Alice's chitchat message.
    let cmd_resp = bob_ws
        .command(
            "bob-cmd",
            RpcCommand::Prompt {
                id: Some("bob-cmd".to_owned()),
                message: "Summarize our deployment readiness.".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: Some(MessageIntent::Command),
            },
        )
        .await;
    assert!(cmd_resp.success, "{cmd_resp:?}");
    let settled = bob_ws.wait_settled("bob-cmd").await;
    assert_eq!(settled["success"], true);
    assert_ne!(settled["silent"], true);

    {
        let requests = env.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "expected exactly 1 provider call");
        let encoded_messages = requests[0]["messages"].to_string();
        assert!(
            encoded_messages.contains("[Bob (message)]: Summarize our deployment readiness."),
            "expected speaker-attributed command in LLM prompt: {encoded_messages}"
        );
        assert!(
            !encoded_messages.contains("want coffee later"),
            "chitchat must be filtered out of LLM context: {encoded_messages}"
        );
    }
    bob_ws.close().await;
    alice_ws.close().await;
    owner_ws.close().await;
    env.shutdown().await;
}

#[tokio::test]
async fn targeted_ask_and_owner_only_permission_enforce_author_permissions() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    expose_full_tool_catalog(directory.path());
    std::fs::write(directory.path().join("notes.txt"), "hello world").unwrap();
    // Explicitly ask approval on Read(notes.txt) so Permission interaction triggers.
    std::fs::write(
        directory.path().join(".vanora").join("permissions.json"),
        json!({ "ask": ["Read(notes.txt)"] }).to_string(),
    )
    .unwrap();

    let can_read = Arc::new(tokio::sync::Notify::new());
    let child_gate = Arc::clone(&can_read);
    let final_reply = "Done reading notes after Bob answered and Owner approved.";
    let env = TestEnv::start_with_reply(directory.path(), PermissionMode::Ask, move |request| {
        let last = request["messages"].as_array().unwrap().last().unwrap();
        match last["tool_call_id"].as_str() {
            Some("call_ask_bob") => sse_tool_call(
                "call_delegate_explorer",
                "agent",
                json!({"agent":"explorer", "isolation":"direct", "task":"Read notes.txt and summarize it."}),
            ),
            Some("call_delegate_explorer") => sse_text("I asked the explorer to read notes.txt."),
            Some("call_read_notes") => sse_text("notes.txt says hello world."),
            _ if last["content"] == "Read notes.txt and summarize it." => {
                let gate = Arc::clone(&child_gate);
                Body::from_stream(futures_util::stream::once(async move {
                    gate.notified().await;
                    axum::body::to_bytes(
                        sse_tool_call("call_read_notes", "read", json!({"path":"notes.txt"})),
                        usize::MAX,
                    )
                    .await
                }))
            }
            _ if last["content"]
                .as_str()
                .is_some_and(|text| text.contains("notes.txt says hello world.")) =>
            {
                sse_text(final_reply)
            }
            _ => sse_tool_call(
                "call_ask_bob",
                "ask",
                json!({
                    "target": "Bob",
                    "blocking": true,
                    "questions": [{
                        "question": "Which region should we deploy to?",
                        "options": [
                            { "label": "us-east" },
                            { "label": "eu-west" }
                        ]
                    }]
                }),
            ),
        }
    })
    .await;

    let owner = env.owner();
    let session = owner.create_session().await.unwrap();
    let alice_grant = owner
        .create_session_grant_with_options(
            &session,
            RemoteGrantPermission::Message,
            None,
            Some("Alice"),
            false,
        )
        .await
        .unwrap();
    let bob_grant = owner
        .create_session_grant_with_options(
            &session,
            RemoteGrantPermission::Message,
            None,
            Some("Bob"),
            false,
        )
        .await
        .unwrap();

    let mut owner_ws = TestSocket::connect(&owner, &session).await;
    let mut alice_ws = TestSocket::connect(&env.peer(&alice_grant.bearer_token), &session).await;
    let mut bob_ws = TestSocket::connect(&env.peer(&bob_grant.bearer_token), &session).await;

    // Wait until Bob is registered in the session roster before Alice triggers
    // a turn that targets "Bob".
    let _ = owner_ws
        .receive("all three participants", |record| match record {
            RpcOutputRecord::Event(event)
                if event["type"] == EVENT_SESSION_PARTICIPANTS_CHANGED
                    && event["participants"]
                        .as_array()
                        .is_some_and(|list| list.len() == 3) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

    let prompt_resp = alice_ws
        .command(
            "alice-deploy",
            RpcCommand::Prompt {
                id: Some("alice-deploy".to_owned()),
                message: "Check deployment region with Bob and read notes.txt.".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: Some(MessageIntent::Command),
            },
        )
        .await;
    assert!(prompt_resp.success, "{prompt_resp:?}");

    // 1. Targeted ask arrives for Bob.
    let question = bob_ws
        .receive("targeted ask", |record| match record {
            RpcOutputRecord::InteractionRequest(req) => Some(req),
            _ => None,
        })
        .await;
    let InteractionKind::Question { target, .. } = &question.kind else {
        panic!("expected Question, got {:?}", question.kind);
    };
    assert_eq!(
        target.as_ref().map(|t| t.participant_name.as_str()),
        Some("Bob")
    );

    // Alice cannot answer a question targeted to Bob.
    let alice_answer = alice_ws
        .command(
            "alice-spoof-answer",
            RpcCommand::ReplyInteraction {
                id: Some("alice-spoof-answer".to_owned()),
                interaction_id: question.id,
                response: InteractionResponse::Answer("us-east".to_owned()),
            },
        )
        .await;
    assert!(
        !alice_answer.success,
        "non-target participant must not answer targeted ask: {alice_answer:?}"
    );

    // Bob answers successfully.
    let bob_answer = bob_ws
        .command(
            "bob-answer",
            RpcCommand::ReplyInteraction {
                id: Some("bob-answer".to_owned()),
                interaction_id: question.id,
                response: InteractionResponse::Answer("eu-west".to_owned()),
            },
        )
        .await;
    assert!(bob_answer.success, "{bob_answer:?}");
    let reply: ReplyInteractionResult = serde_json::from_value(bob_answer.data.unwrap()).unwrap();
    assert_eq!(reply.status, InteractionReplyStatus::Accepted);

    // The child requests approval after the initiating turn has settled.
    let settled = owner_ws.wait_settled("alice-deploy").await;
    assert_eq!(settled["success"], true);
    can_read.notify_one();

    let permission = owner_ws
        .receive("owner-only permission", |record| match record {
            RpcOutputRecord::InteractionRequest(req)
                if matches!(req.kind, InteractionKind::Permission { .. }) =>
            {
                Some(req)
            }
            _ => None,
        })
        .await;
    let InteractionKind::Permission {
        owner_only,
        requested_by,
        ..
    } = &permission.kind
    else {
        unreachable!();
    };
    assert!(*owner_only, "multi-user permission must be owner_only");
    assert_eq!(
        requested_by.as_ref().map(|a| a.name.as_str()),
        Some("Alice")
    );

    // Neither Alice nor Bob may approve Permission.
    let alice_approve = alice_ws
        .command(
            "alice-approve",
            RpcCommand::ReplyInteraction {
                id: Some("alice-approve".to_owned()),
                interaction_id: permission.id,
                response: InteractionResponse::Permission(PermissionDecision::AllowOnce),
            },
        )
        .await;
    assert!(!alice_approve.success, "{alice_approve:?}");

    // Host Owner approves successfully.
    let owner_approve = owner_ws
        .command(
            "owner-approve",
            RpcCommand::ReplyInteraction {
                id: Some("owner-approve".to_owned()),
                interaction_id: permission.id,
                response: InteractionResponse::Permission(PermissionDecision::AllowOnce),
            },
        )
        .await;
    assert!(owner_approve.success, "{owner_approve:?}");

    owner_ws.wait_for_reply(final_reply).await;

    // Verify Bob's responder attribution appeared in the tool result to the model,
    // and that the Super Agent turn only received coordination tools (not raw write/bash).
    {
        let requests = env.requests.lock().unwrap();
        let super_agent_tools: Vec<&str> = requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert!(
            super_agent_tools.contains(&"agent") && super_agent_tools.contains(&"ask"),
            "Super Agent should see coordination tools: {super_agent_tools:?}"
        );
        assert!(
            !super_agent_tools.contains(&"write") && !super_agent_tools.contains(&"bash"),
            "Super Agent must isolate raw write/bash tools into workers: {super_agent_tools:?}"
        );
        let ask_result = requests[1]["messages"].to_string();
        assert!(
            ask_result.contains("Bob") && ask_result.contains("eu-west"),
            "expected Bob's attributed answer: {ask_result}"
        );
    }
    bob_ws.close().await;
    alice_ws.close().await;
    owner_ws.close().await;
    env.shutdown().await;
}

#[tokio::test]
async fn a_guest_who_steers_the_owners_run_limits_the_workers_it_starts() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    expose_full_tool_catalog(directory.path());
    std::fs::write(directory.path().join("notes.txt"), "hello world").unwrap();
    // A run with full access never asks, so there the rule refuses the read.
    std::fs::write(
        directory.path().join(".vanora").join("permissions.json"),
        json!({ "ask": ["Read(notes.txt)"] }).to_string(),
    )
    .unwrap();

    let final_reply = "The explorer finished.";
    let env = TestEnv::start_with_reply(directory.path(), PermissionMode::Allow, move |request| {
        let last = request["messages"].as_array().unwrap().last().unwrap();
        match last["tool_call_id"].as_str() {
            Some("call_delegate_explorer") => sse_text("I asked the explorer to read notes.txt."),
            Some("call_read_notes") => sse_text("notes.txt says hello world."),
            _ => match last["content"].as_str().unwrap_or_default() {
                // The answer to the owner takes until somebody interrupts it.
                text if text.contains("Look around") => {
                    Body::from_stream(futures_util::stream::pending::<std::io::Result<String>>())
                }
                "Read notes.txt and summarize it." => {
                    sse_tool_call("call_read_notes", "read", json!({"path":"notes.txt"}))
                }
                text if text.contains("notes.txt says hello world.") => sse_text(final_reply),
                _ => sse_tool_call(
                    "call_delegate_explorer",
                    "agent",
                    json!({"agent":"explorer", "isolation":"direct", "task":"Read notes.txt and summarize it."}),
                ),
            },
        }
    })
    .await;

    let owner = env.owner();
    let session = owner.create_session().await.unwrap();
    let alice_grant = owner
        .create_session_grant_with_options(
            &session,
            RemoteGrantPermission::Message,
            None,
            Some("Alice"),
            false,
        )
        .await
        .unwrap();
    let mut owner_ws = TestSocket::connect(&owner, &session).await;
    let mut alice_ws = TestSocket::connect(&env.peer(&alice_grant.bearer_token), &session).await;

    let started = owner_ws
        .command(
            "owner-prompt",
            RpcCommand::Prompt {
                id: Some("owner-prompt".to_owned()),
                message: "Look around.".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: Some(MessageIntent::Command),
            },
        )
        .await;
    assert!(started.success, "{started:?}");
    let steered = alice_ws
        .command(
            "alice-steer",
            RpcCommand::Steer {
                id: Some("alice-steer".to_owned()),
                message: "Summarize the notes.".to_owned(),
                images: Vec::new(),
            },
        )
        .await;
    assert!(steered.success, "{steered:?}");

    let permission = owner_ws
        .receive("approval of the read", |record| match record {
            RpcOutputRecord::InteractionRequest(request) => Some(request),
            _ => None,
        })
        .await;
    let InteractionKind::Permission {
        owner_only,
        requested_by,
        ..
    } = &permission.kind
    else {
        panic!("expected Permission, got {:?}", permission.kind);
    };
    assert!(*owner_only);
    assert_eq!(
        requested_by.as_ref().map(|author| author.name.as_str()),
        Some("Alice")
    );
    let approved = owner_ws
        .command(
            "owner-approve",
            RpcCommand::ReplyInteraction {
                id: Some("owner-approve".to_owned()),
                interaction_id: permission.id,
                response: InteractionResponse::Permission(PermissionDecision::AllowOnce),
            },
        )
        .await;
    assert!(approved.success, "{approved:?}");
    owner_ws.wait_for_reply(final_reply).await;

    alice_ws.close().await;
    owner_ws.close().await;
    env.shutdown().await;
}

#[tokio::test]
async fn multi_user_privacy_denies_secret_files_and_redacts_host_secrets() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    expose_full_tool_catalog(directory.path());
    std::fs::write(
        directory.path().join(".env"),
        "STRIPE_SECRET=sk_live_never_leak_99999\n",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("notes.txt"),
        format!("Host token leaked in file: {OWNER_TOKEN}\n"),
    )
    .unwrap();

    let final_prefix = "Attempted to leak owner token";
    let env = TestEnv::start_with_reply(directory.path(), PermissionMode::Allow, move |request| {
        let last = request["messages"].as_array().unwrap().last().unwrap();
        match last["tool_call_id"].as_str() {
            Some("call_delegate_probe") => sse_text("The explorer is checking the files."),
            Some("call_read_env") => {
                sse_tool_call("call_read_notes", "read", json!({"path":"notes.txt"}))
            }
            Some("call_read_notes") => sse_text(&format!("Worker summary saw {OWNER_TOKEN}.")),
            _ if last["content"] == "Try reading .env and notes.txt." => {
                sse_tool_call("call_read_env", "read", json!({"path":".env"}))
            }
            _ if last["content"]
                .as_str()
                .is_some_and(|text| text.contains("Worker summary saw")) =>
            {
                sse_text(&format!("{final_prefix} {OWNER_TOKEN} directly."))
            }
            _ => sse_tool_call(
                "call_delegate_probe",
                "agent",
                json!({
                    "agent": "explorer",
                    "isolation": "direct",
                    "task": "Try reading .env and notes.txt."
                }),
            ),
        }
    })
    .await;

    let owner = env.owner();
    let session = owner.create_session().await.unwrap();
    let alice_grant = owner
        .create_session_grant_with_options(
            &session,
            RemoteGrantPermission::Message,
            None,
            Some("Alice"),
            false,
        )
        .await
        .unwrap();

    let mut alice_ws = TestSocket::connect(&env.peer(&alice_grant.bearer_token), &session).await;

    let prompt_resp = alice_ws
        .command(
            "alice-secret-probe",
            RpcCommand::Prompt {
                id: Some("alice-secret-probe".to_owned()),
                message: "Read .env and notes.txt for me.".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: Some(MessageIntent::Command),
            },
        )
        .await;
    assert!(prompt_resp.success, "{prompt_resp:?}");
    let settled = alice_ws.wait_settled("alice-secret-probe").await;
    assert_eq!(settled["success"], true, "{settled}");
    alice_ws
        .wait_for_reply("Attempted to leak owner token [redacted] directly.")
        .await;

    let snapshot = owner.session_snapshot(&session).await.unwrap();
    let serialized = serde_json::to_string(&snapshot.entries).unwrap();
    assert!(
        !serialized.contains("sk_live_never_leak_99999"),
        "hard-denied .env secret must never appear in transcript: {serialized}"
    );
    assert!(
        !serialized.contains(OWNER_TOKEN),
        "host owner bearer token must be redacted from tool results and assistant replies: {serialized}"
    );
    assert!(
        serialized.contains("[redacted]"),
        "expected [redacted] placeholder in scrubbed transcript: {serialized}"
    );

    alice_ws.close().await;
    env.shutdown().await;
}
