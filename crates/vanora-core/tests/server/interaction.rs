use crate::common;

use std::{
    collections::VecDeque,
    net::Ipv4Addr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use common::test_config;
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use vanora_core::protocol::{
    AskQuestion, COMMAND_REPLY_INTERACTION, InteractionKind, InteractionReplyStatus,
    InteractionRequestMessage, InteractionResponse, InteractionResponseMessage,
    InteractionResponseType, PermissionDecision, ReplyInteractionResult, RpcCommand,
    RpcInputRecord, RpcOutputRecord, RpcResponse,
    host_task::{HostCoordinationRequest, HostCoordinationResponse},
};
use vanora_core::remote::{
    RemoteGrantPermission, RemotePeer, RemoteSessionReader, RemoteSessionWriter,
};
use vanora_core::runtime::{
    AgentSession, PermissionMode, ProviderApi, SessionStore, ThinkingSelection, VanoraSettings,
};
use vanora_core::server::{DurableManager, SessionFrontend, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-interaction-test-token";
const MODEL: &str = "deepseek-chat";
const QUESTION: &str = "Which label should the test file contain?";
const ANSWER: &str = "spring";
const FILE_NAME: &str = "approved.txt";
const WAIT: Duration = Duration::from_secs(10);

type ModelRequests = Arc<Mutex<Vec<Value>>>;

#[tokio::test]
async fn host_coordination_hands_pending_requests_to_the_reconnected_owner() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    expose_full_tool_catalog(directory.path());
    let requests = ModelRequests::default();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let routes = Router::new()
        .route("/v1/chat/completions", post(host_coordination_model_reply))
        .with_state(requests.clone());
    let model_task = tokio::spawn(async move { axum::serve(listener, routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().unwrap();
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let sessions = SessionManager::new(SessionStore::project(directory.path()), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(serve(
        listener,
        sessions.clone(),
        DurableManager::open(directory.path().join("durable.sqlite")).unwrap(),
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let owner = RemotePeer::new(&url, OWNER_TOKEN).unwrap();
    let session = owner.create_session().await.unwrap();
    let grant = owner
        .create_session_grant(&session, RemoteGrantPermission::Full)
        .await
        .unwrap();
    let guest = RemotePeer::new(&url, &grant.bearer_token)
        .unwrap()
        .with_host_coordination();
    let mut plain = Socket::connect(&owner, &session).await;
    let mut guest = Socket::connect(&guest, &session).await;
    let coordinator = owner.with_host_coordination();
    let mut desktop = Socket::connect(&coordinator, &session).await;
    plain.ready_cursor().await;
    guest.ready_cursor().await;
    let cursor = desktop.ready_cursor().await;
    desktop
        .send(RpcInputRecord::Command(RpcCommand::NewSession {
            id: Some("coordinator-keeps-session".to_owned()),
            parent_session: None,
        }))
        .await;
    let rebind = desktop
        .receive(
            "reject rebind of the coordinating socket",
            |record| match record {
                RpcOutputRecord::Response(response)
                    if response.id.as_deref() == Some("coordinator-keeps-session") =>
                {
                    Some(response)
                }
                _ => None,
            },
        )
        .await;
    assert!(!rebind.success, "{rebind:?}");

    let prompt = |id: &str| {
        RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some(id.to_owned()),
            message: id.to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        })
    };
    plain.send(prompt("plain-without-coordination")).await;
    plain
        .settles_without_host_coordination("plain-without-coordination")
        .await;
    guest.send(prompt("grant-cannot-opt-in")).await;
    guest
        .settles_without_host_coordination("grant-cannot-opt-in")
        .await;

    desktop.send(prompt("authorized-discovery")).await;
    let request = desktop.interaction().await;
    assert_eq!(
        request.kind,
        InteractionKind::HostCoordination {
            request: HostCoordinationRequest::Discover,
        },
    );
    let mut reconnected = Socket::connect_after(&coordinator, &session, cursor).await;
    reconnected.ready_cursor().await;
    let replayed = reconnected.interaction().await;
    assert_eq!(replayed.id, request.id);
    assert_eq!(replayed.kind, request.kind);

    let answer = json!({"hosts": [{"name": "build-host", "capacity": {"totalMemoryBytes": 64_000_000_000u64}}]});
    let response = InteractionResponse::HostCoordination(HostCoordinationResponse {
        value: Some(answer.clone()),
        error: None,
    });
    for (socket, id) in [
        (&mut plain, "plain-cannot-reply"),
        (&mut guest, "grant-cannot-reply"),
        (&mut desktop, "old-connection-cannot-reply"),
    ] {
        socket
            .send(RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                id: Some(id.to_owned()),
                interaction_id: request.id,
                response: response.clone(),
            }))
            .await;
        let rejected = socket
            .receive(id, |record| match record {
                RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => {
                    Some(response)
                }
                record => {
                    assert_not_host_coordination_request(&record);
                    None
                }
            })
            .await;
        assert!(!rejected.success, "{rejected:?}");
        assert!(
            rejected
                .error
                .as_deref()
                .is_some_and(|error| error.contains("does not coordinate")),
            "{rejected:?}"
        );
    }

    desktop.disconnect().await;
    assert_reply(
        &reconnected
            .reply("authorized-reply", replayed.id, response.clone(), None)
            .await,
        request.id,
        InteractionReplyStatus::Accepted,
    );
    for socket in [&mut reconnected, &mut plain, &mut guest] {
        socket
            .settles_without_host_coordination("authorized-discovery")
            .await;
    }

    reconnected.send(prompt("discovery-after-handoff")).await;
    let next = reconnected.interaction().await;
    assert_ne!(next.id, request.id);
    assert_eq!(next.kind, request.kind);
    assert_reply(
        &reconnected
            .reply("reply-after-handoff", next.id, response, None)
            .await,
        next.id,
        InteractionReplyStatus::Accepted,
    );
    reconnected
        .settles_without_host_coordination("discovery-after-handoff")
        .await;

    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 6);
        let declared = |input: &Value| {
            input["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "host_tasks")
        };
        assert!(
            !declared(&requests[0]),
            "plain connection declared the tool"
        );
        assert!(!declared(&requests[1]), "session grant acquired the tool");
        assert!(declared(&requests[2]), "opted-in host omitted the tool");
        assert!(
            declared(&requests[4]),
            "old socket removed the new coordinator"
        );
        assert_tool_result(&requests[3], "call_host_tasks", &answer.to_string());
        assert_tool_result(
            &requests[5],
            "call_host_tasks_after_handoff",
            &answer.to_string(),
        );
    }

    reconnected.disconnect().await;
    plain.disconnect().await;
    guest.disconnect().await;
    server_task.abort();
    let _ = server_task.await;
    sessions.shutdown_workers().await.expect("stop workers");
    model_task.abort();
    let _ = model_task.await;
}

#[tokio::test]
async fn deferred_request_keeps_its_submission_reference_live_and_on_replay() {
    const FIRST_REFERENCE: &str =
        "ae7d58fc20ae21ef455ef4a0e83a575fe39bafa0d7f032eb98a557769d68c319";
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    expose_full_tool_catalog(directory.path());
    let requests = ModelRequests::default();
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let routes = Router::new()
        .route("/v1/chat/completions", post(two_deferred_questions))
        .with_state(requests.clone());
    let model_task = tokio::spawn(async move { axum::serve(model_listener, routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().unwrap();
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let sessions = SessionManager::new(SessionStore::project(directory.path()), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(serve(
        listener,
        sessions.clone(),
        DurableManager::open(directory.path().join("durable.sqlite")).unwrap(),
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));

    let peer = RemotePeer::new(&url, OWNER_TOKEN).unwrap();
    let session = peer.create_session().await.unwrap();
    let mut socket = Socket::connect(&peer, &session).await;

    // The first prompt leaves a deferred question pending.
    socket
        .writer
        .send_request(
            "first-prompt-envelope",
            RpcCommand::Prompt {
                id: Some("first".to_owned()),
                message: "Ask for a label while working.".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            },
        )
        .await
        .expect("submit the first prompt");
    let question = socket.interaction().await;
    assert!(question.deferred);
    assert_eq!(question.submission_ref.as_deref(), Some(FIRST_REFERENCE));
    socket.settles_without_host_coordination("first").await;

    // Correlation IDs and published references can be seen by other peers.
    // Reusing either one cannot impersonate the original private submission.
    socket
        .writer
        .send_request(
            FIRST_REFERENCE,
            RpcCommand::Prompt {
                id: Some("first".to_owned()),
                message: "Ask a second question.".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            },
        )
        .await
        .expect("submit a second prompt");
    let other = socket.interaction().await;
    assert_ne!(other.id, question.id);
    assert!(other.submission_ref.is_some());
    assert_ne!(other.submission_ref, question.submission_ref);
    socket.settles_without_host_coordination("first").await;

    socket.disconnect().await;
    let mut socket = Socket::connect(&peer, &session).await;
    let replayed = socket
        .receive("replay of the original question", |record| match record {
            RpcOutputRecord::InteractionRequest(request) if request.id == question.id => {
                Some(request)
            }
            _ => None,
        })
        .await;
    assert_eq!(replayed, question);
    assert_eq!(replayed.id, question.id);
    assert_eq!(replayed.submission_ref.as_deref(), Some(FIRST_REFERENCE));
    assert_reply(
        &socket
            .reply("deferred-answer", replayed.id, answer(), None)
            .await,
        replayed.id,
        InteractionReplyStatus::Accepted,
    );

    socket.disconnect().await;
    server_task.abort();
    let _ = server_task.await;
    sessions.shutdown_workers().await.expect("stop workers");
    model_task.abort();
    let _ = model_task.await;
}

#[tokio::test]
async fn a_session_that_replaced_its_conversation_still_asks_its_client() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    expose_full_tool_catalog(directory.path());
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let routes = Router::new()
        .route("/v1/chat/completions", post(two_deferred_questions))
        .with_state(ModelRequests::default());
    let model_task = tokio::spawn(async move { axum::serve(model_listener, routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().unwrap();
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    // A session of its embedder, as in `vanora --mode rpc`, keeps its worker
    // when its conversation is replaced.
    let store = SessionStore::project(directory.path());
    let mut agent = AgentSession::create(config.clone(), store.clone()).unwrap();
    agent.set_settings(Arc::new(VanoraSettings::read_for_workspace(
        directory.path(),
        &directory.path().join("user"),
    )));
    let sessions = SessionManager::new(store, config);
    let session = sessions
        .register_session(agent, SessionFrontend::default())
        .unwrap()
        .session_id()
        .to_string();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(serve(
        listener,
        sessions.clone(),
        DurableManager::open(directory.path().join("durable.sqlite")).unwrap(),
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let peer = RemotePeer::new(&url, OWNER_TOKEN).unwrap();
    let mut socket = Socket::connect(&peer, &session).await;

    for prompt_id in ["first", "second"] {
        socket
            .send(RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some(prompt_id.to_owned()),
                message: "Ask for a label while working.".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            }))
            .await;
        let question = socket.interaction().await;
        socket.settles_without_host_coordination(prompt_id).await;
        socket
            .query(
                "replace",
                RpcCommand::NewSession {
                    id: Some("replace".to_owned()),
                    parent_session: None,
                },
            )
            .await;
        // The question belonged to the conversation that was replaced.
        assert_reply(
            &socket
                .reply("late-answer", question.id, answer(), None)
                .await,
            question.id,
            InteractionReplyStatus::NotPending,
        );
    }

    socket.disconnect().await;
    server_task.abort();
    let _ = server_task.await;
    sessions.shutdown_workers().await.expect("stop workers");
    model_task.abort();
    let _ = model_task.await;
}

#[tokio::test]
async fn deferred_answer_resumes_the_session_after_the_original_run_settles() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    expose_full_tool_catalog(directory.path());
    let requests = ModelRequests::default();
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let routes = Router::new()
        .route("/v1/chat/completions", post(deferred_model_reply))
        .with_state(requests.clone());
    let model_task = tokio::spawn(async move { axum::serve(model_listener, routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().unwrap();
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let sessions = SessionManager::new(SessionStore::project(directory.path()), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(serve(
        listener,
        sessions.clone(),
        DurableManager::open(directory.path().join("durable.sqlite")).unwrap(),
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));

    let peer = RemotePeer::new(&url, OWNER_TOKEN).unwrap();
    let session = peer.create_session().await.unwrap();
    let mut socket = Socket::connect(&peer, &session).await;
    socket
        .send(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some("first".to_owned()),
            message: "Ask for a label while working.".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await;
    let question = socket.interaction().await;
    assert!(question.deferred);
    let settled = socket
        .receive(
            "initial turn settled without an answer",
            |record| match record {
                RpcOutputRecord::SessionEvent(event)
                    if event.event["type"] == "session_settled" =>
                {
                    Some(event.event)
                }
                _ => None,
            },
        )
        .await;
    assert_eq!(settled["promptId"], "first");
    assert_eq!(settled["success"], true);
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_tool_result(
            &requests[1],
            "call_ask",
            &json!({"status": "pending", "questionId": question.id}).to_string(),
        );
    }

    socket.disconnect().await;
    let mut socket = Socket::connect(&peer, &session).await;
    assert_eq!(socket.interaction().await, question);
    assert_reply(
        &socket
            .reply("deferred-answer", question.id, answer(), None)
            .await,
        question.id,
        InteractionReplyStatus::Accepted,
    );
    let initial_run = settled["runId"].clone();
    socket
        .receive("turn triggered by the answer", |record| match record {
            RpcOutputRecord::SessionEvent(event)
                if event.event["type"] == "session_settled"
                    && event.event["runId"] != initial_run =>
            {
                Some(())
            }
            _ => None,
        })
        .await;
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let messages = requests[2]["messages"].as_array().unwrap();
        assert!(
            messages.iter().any(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.contains(ANSWER) && text.contains(QUESTION))
            }),
            "{messages:?}"
        );
    }

    socket.disconnect().await;
    server_task.abort();
    let _ = server_task.await;
    sessions.shutdown_workers().await.unwrap();
    model_task.abort();
    let _ = model_task.await;
}

#[tokio::test]
async fn pending_questions_and_permissions_can_be_answered_after_reconnect() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    expose_full_tool_catalog(directory.path());
    let file = directory.path().join(FILE_NAME);
    // Workspace writes are allowed by the preset. Explicitly request approval
    // for the write this test needs to keep pending across reconnect.
    let settings = directory.path().join(".vanora");
    std::fs::create_dir_all(&settings).expect("create project settings");
    std::fs::write(
        settings.join("permissions.json"),
        json!({ "ask": [format!("Write({FILE_NAME})")] }).to_string(),
    )
    .expect("write explicit approval rule");

    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let model_requests = ModelRequests::default();
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(model_reply))
        .with_state(model_requests.clone());
    let model_task = tokio::spawn(async move { axum::serve(model_listener, model_routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    config.permission_mode = PermissionMode::Ask;
    let sessions = SessionManager::new(SessionStore::project(directory.path()), config);
    let server_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let server_url = format!("http://{}", server_listener.local_addr().unwrap());
    let server_task = tokio::spawn(serve(
        server_listener,
        sessions.clone(),
        DurableManager::open(directory.path().join("durable.sqlite")).expect("open Durable"),
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let owner = RemotePeer::new(&server_url, OWNER_TOKEN).expect("owner peer");
    let session_id = owner.create_session().await.expect("create session");
    let view_grant = owner
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .expect("create view grant");
    let full_grant = owner
        .create_session_grant(&session_id, RemoteGrantPermission::Full)
        .await
        .expect("create full grant");
    let viewer = RemotePeer::new(&server_url, &view_grant.bearer_token).expect("view peer");
    let operator = RemotePeer::new(&server_url, &full_grant.bearer_token).expect("full peer");

    let mut owner_socket = Socket::connect(&owner, &session_id).await;
    let owner_cursor = owner_socket.ready_cursor().await;
    owner_socket
        .send(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some("prompt".to_owned()),
            message: "Ask for a label, then write it to the test file.".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await;
    let question = owner_socket.interaction().await;
    assert_eq!(
        question.kind,
        InteractionKind::ask(vec![AskQuestion::with_choices(
            QUESTION,
            &[ANSWER.to_owned(), "autumn".to_owned()],
        )])
    );
    owner_socket.disconnect().await;

    let mut view = Socket::connect(&viewer, &session_id).await;
    assert_eq!(view.interaction().await, question);
    assert_forbidden(view.reply("view-answer", question.id, answer(), None).await);

    let mut full = Socket::connect(&operator, &session_id).await;
    let full_cursor = full.ready_cursor().await;
    assert_eq!(full.interaction().await, question);
    full.send(RpcInputRecord::InteractionResponse(
        InteractionResponseMessage {
            message_type: InteractionResponseType::Response,
            id: question.id,
            response: approve(),
        },
    ))
    .await;
    assert_reply(
        &full
            .reply("wrong-question-kind", question.id, approve(), None)
            .await,
        question.id,
        InteractionReplyStatus::WrongKind,
    );
    let accepted = full
        .reply("answer", question.id, answer(), Some("answer-question"))
        .await;
    assert_reply(&accepted, question.id, InteractionReplyStatus::Accepted);

    let permission = view.interaction().await;
    assert_ne!(permission.id, question.id);
    let InteractionKind::Permission {
        tool_name,
        input,
        reason,
        ..
    } = &permission.kind
    else {
        panic!("expected permission request, got {:?}", permission.kind);
    };
    assert_eq!(tool_name, "write");
    assert_eq!(*input, json!({ "path": FILE_NAME, "content": ANSWER }));
    assert!(reason.as_ref().is_some_and(|reason| !reason.is_empty()));
    assert!(!file.try_exists().expect("check pending file"));

    full.disconnect().await;
    view.disconnect().await;
    let mut full = Socket::connect_after(&operator, &session_id, full_cursor).await;
    assert_eq!(full.interaction().await, permission);
    let mut owner_again = Socket::connect_after(&owner, &session_id, owner_cursor).await;
    assert_eq!(owner_again.interaction().await, permission);
    let retry = full
        .reply(
            "answer-retry",
            question.id,
            answer(),
            Some("answer-question"),
        )
        .await;
    assert_eq!(
        retry,
        RpcResponse {
            id: Some("answer-retry".to_owned()),
            ..accepted
        }
    );
    assert_reply(
        &full
            .reply("answer-again", question.id, answer(), None)
            .await,
        question.id,
        InteractionReplyStatus::NotPending,
    );
    assert_reply(
        &full
            .reply("wrong-permission-kind", permission.id, answer(), None)
            .await,
        permission.id,
        InteractionReplyStatus::WrongKind,
    );
    assert_reply(
        &full
            .reply(
                "wrong-permission-scope",
                permission.id,
                InteractionResponse::Permission(PermissionDecision::AllowScopedOnce),
                None,
            )
            .await,
        permission.id,
        InteractionReplyStatus::WrongKind,
    );
    assert!(!file.try_exists().expect("check pending file"));

    let mut view = Socket::connect(&viewer, &session_id).await;
    assert_eq!(view.interaction().await, permission);
    assert_forbidden(
        view.reply("view-approve", permission.id, approve(), None)
            .await,
    );
    assert!(!file.try_exists().expect("check pending file"));

    assert_reply(
        &full.reply("approve", permission.id, approve(), None).await,
        permission.id,
        InteractionReplyStatus::Accepted,
    );
    let settled = view
        .receive("settled session", |record| match record {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_settled" =>
            {
                Some(envelope.event)
            }
            _ => None,
        })
        .await;
    assert_eq!(settled["promptId"], "prompt");
    assert_eq!(settled["success"], true, "{settled}");
    assert_eq!(
        std::fs::read_to_string(file).expect("approved file"),
        ANSWER
    );

    let owner_state = owner_again
        .query(
            "owner-state",
            RpcCommand::GetState {
                id: Some("owner-state".to_owned()),
            },
        )
        .await;
    let full_state = full
        .query(
            "full-state",
            RpcCommand::GetState {
                id: Some("full-state".to_owned()),
            },
        )
        .await;
    let view_state = view
        .query(
            "view-state",
            RpcCommand::GetState {
                id: Some("view-state".to_owned()),
            },
        )
        .await;
    assert_eq!(owner_state, full_state, "owner and full session state");
    assert_eq!(view_state, full_state, "view and full session state");
    assert_eq!(full_state["isBusy"], false, "{full_state}");

    let owner_messages = owner_again
        .query(
            "owner-messages",
            RpcCommand::GetMessages {
                id: Some("owner-messages".to_owned()),
                limit: None,
            },
        )
        .await;
    let full_messages = full
        .query(
            "full-messages",
            RpcCommand::GetMessages {
                id: Some("full-messages".to_owned()),
                limit: None,
            },
        )
        .await;
    let view_messages = view
        .query(
            "view-messages",
            RpcCommand::GetMessages {
                id: Some("view-messages".to_owned()),
                limit: None,
            },
        )
        .await;
    assert_eq!(owner_messages, full_messages, "owner and full messages");
    assert_eq!(view_messages, full_messages, "view and full messages");

    {
        let requests = model_requests.lock().expect("model requests");
        assert_eq!(requests.len(), 3);
        // The typed reply of a peer that predates forms picks the option it names.
        for request in &requests[1..] {
            assert_tool_result(
                request,
                "call_ask",
                &format!("The user answered:\n- {QUESTION} → {ANSWER}"),
            );
        }
        assert_tool_result(
            &requests[2],
            "call_write",
            &format!("Successfully wrote to {FILE_NAME}"),
        );
    }

    full.disconnect().await;
    view.disconnect().await;
    server_task.abort();
    let _ = server_task.await;
    sessions.shutdown_workers().await.expect("stop workers");
    model_task.abort();
    let _ = model_task.await;
}

pub(super) struct Socket {
    writer: RemoteSessionWriter,
    reader: RemoteSessionReader,
    buffered: VecDeque<RpcOutputRecord>,
}

impl Socket {
    pub(super) async fn connect(peer: &RemotePeer, session_id: &str) -> Self {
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

    async fn connect_after(peer: &RemotePeer, session_id: &str, cursor: u64) -> Self {
        let (writer, reader) = peer
            .connect_session_after(session_id, Some(cursor))
            .await
            .expect("reconnect session")
            .into_parts();
        Self {
            writer,
            reader,
            buffered: VecDeque::new(),
        }
    }

    pub(super) async fn send(&mut self, record: RpcInputRecord) {
        self.writer.send_record(record).await.expect("send RPC");
    }

    async fn ready_cursor(&mut self) -> u64 {
        let mut buffered = Vec::new();
        let cursor = timeout(WAIT, async {
            loop {
                let record = self
                    .reader
                    .receive_record()
                    .await
                    .expect("read WebSocket record")
                    .expect("server closed WebSocket");
                match record {
                    RpcOutputRecord::SessionEvent(envelope)
                        if envelope.event["type"] == "server_event_stream_ready" =>
                    {
                        return envelope.cursor;
                    }
                    other => buffered.push(other),
                }
            }
        })
        .await
        .expect("timed out waiting for session stream ready");
        self.buffered.extend(buffered);
        cursor
    }

    async fn query(&mut self, id: &str, command: RpcCommand) -> Value {
        self.send(RpcInputRecord::Command(command)).await;
        let response = self
            .receive(id, |record| match record {
                RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => {
                    Some(response)
                }
                _ => None,
            })
            .await;
        assert!(response.success, "{response:?}");
        response.data.unwrap_or(Value::Null)
    }

    pub(super) async fn receive<T>(
        &mut self,
        what: &str,
        mut find: impl FnMut(RpcOutputRecord) -> Option<T>,
    ) -> T {
        timeout(WAIT, async {
            while let Some(record) = self.buffered.pop_front() {
                if let Some(found) = find(record) {
                    return found;
                }
            }
            loop {
                let record = self
                    .reader
                    .receive_record()
                    .await
                    .expect("read WebSocket record")
                    .expect("server closed WebSocket");
                if let Some(found) = find(record) {
                    return found;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    pub(super) async fn interaction(&mut self) -> InteractionRequestMessage {
        self.receive("interaction request", |record| match record {
            RpcOutputRecord::InteractionRequest(request) => Some(request),
            _ => None,
        })
        .await
    }

    async fn settles_without_host_coordination(&mut self, prompt_id: &str) {
        self.receive(prompt_id, |record| {
            assert_not_host_coordination_request(&record);
            match record {
                RpcOutputRecord::SessionEvent(envelope)
                    if envelope.event["type"] == "session_settled"
                        && envelope.event["promptId"] == prompt_id =>
                {
                    assert_eq!(envelope.event["success"], true);
                    Some(())
                }
                _ => None,
            }
        })
        .await;
    }

    pub(super) async fn reply(
        &mut self,
        id: &str,
        interaction_id: u64,
        response: InteractionResponse,
        request_id: Option<&str>,
    ) -> RpcResponse {
        let command = RpcCommand::ReplyInteraction {
            id: Some(id.to_owned()),
            interaction_id,
            response,
        };
        if let Some(request_id) = request_id {
            self.writer
                .send_request(request_id, command)
                .await
                .expect("send retryable interaction reply");
        } else {
            self.send(RpcInputRecord::Command(command)).await;
        }
        let response = self
            .receive(id, |record| match record {
                RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => {
                    Some(response)
                }
                _ => None,
            })
            .await;
        assert_eq!(response.command, COMMAND_REPLY_INTERACTION);
        response
    }

    pub(super) async fn disconnect(mut self) {
        self.writer.close().await.expect("close session socket");
    }
}

fn answer() -> InteractionResponse {
    InteractionResponse::Answer(ANSWER.to_owned())
}

fn approve() -> InteractionResponse {
    InteractionResponse::Permission(PermissionDecision::AllowOnce)
}

pub(super) fn expose_full_tool_catalog(workspace: &Path) {
    let settings = workspace.join(".vanora");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(settings.join("settings.json"), r#"{"toolExposure":"full"}"#).unwrap();
}

fn assert_forbidden(response: RpcResponse) {
    assert!(!response.success);
    assert!(
        response
            .error
            .as_deref()
            .is_some_and(|error| error.contains("permission denied")),
        "{response:?}"
    );
}

fn assert_reply(response: &RpcResponse, interaction_id: u64, status: InteractionReplyStatus) {
    assert_eq!(
        response.success,
        status == InteractionReplyStatus::Accepted,
        "{response:?}"
    );
    let data = response.data.as_ref().expect("interaction reply result");
    let result = serde_json::from_value::<ReplyInteractionResult>(data.clone())
        .expect("decode interaction reply result");
    assert_eq!(
        result,
        ReplyInteractionResult {
            interaction_id,
            status,
        }
    );
}

async fn model_reply(
    State(requests): State<ModelRequests>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let step = {
        let mut requests = requests.lock().expect("model requests");
        requests.push(request);
        requests.len()
    };
    let (delta, reason) = match step {
        1 => (
            tool_call(
                "call_ask",
                "ask",
                json!({
                    "questions": [{
                        "question": QUESTION,
                        "options": [{ "label": ANSWER }, { "label": "autumn" }]
                    }],
                    "blocking": true
                }),
            ),
            "tool_calls",
        ),
        2 => (
            tool_call(
                "call_write",
                "write",
                json!({ "path": FILE_NAME, "content": ANSWER }),
            ),
            "tool_calls",
        ),
        3 => (json!({ "role": "assistant", "content": "Done." }), "stop"),
        _ => panic!("unexpected model request {step}"),
    };
    model_sse(step, delta, reason)
}

async fn deferred_model_reply(
    State(requests): State<ModelRequests>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let step = {
        let mut requests = requests.lock().unwrap();
        requests.push(request);
        requests.len()
    };
    let (delta, reason) = match step {
        1 => (
            tool_call(
                "call_ask",
                "ask",
                json!({"questions": [{"question": QUESTION}]}),
            ),
            "tool_calls",
        ),
        2 | 3 => (json!({"role": "assistant", "content": "Done."}), "stop"),
        _ => panic!("unexpected model request {step}"),
    };
    model_sse(step, delta, reason)
}

async fn two_deferred_questions(
    State(requests): State<ModelRequests>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let step = {
        let mut requests = requests.lock().unwrap();
        requests.push(request);
        requests.len()
    };
    if matches!(step, 1 | 3) {
        model_sse(
            step,
            tool_call(
                &format!("ask-{step}"),
                "ask",
                json!({"questions": [{"question": QUESTION}]}),
            ),
            "tool_calls",
        )
    } else {
        model_sse(
            step,
            json!({"role": "assistant", "content": "Done."}),
            "stop",
        )
    }
}

fn assert_not_host_coordination_request(record: &RpcOutputRecord) {
    assert!(
        !matches!(
            record,
            RpcOutputRecord::InteractionRequest(InteractionRequestMessage {
                kind: InteractionKind::HostCoordination { .. },
                ..
            })
        ),
        "unexpected Host coordination request: {record:?}"
    );
}

async fn host_coordination_model_reply(
    State(requests): State<ModelRequests>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let step = {
        let mut requests = requests.lock().unwrap();
        requests.push(request);
        requests.len()
    };
    match step {
        1 | 2 | 4 | 6 => model_sse(
            step,
            json!({"role": "assistant", "content": "Done."}),
            "stop",
        ),
        3 | 5 => model_sse(
            step,
            tool_call(
                if step == 3 {
                    "call_host_tasks"
                } else {
                    "call_host_tasks_after_handoff"
                },
                "host_tasks",
                json!({"operation": "discover"}),
            ),
            "tool_calls",
        ),
        _ => panic!("unexpected model request {step}"),
    }
}

pub(super) fn model_sse(step: usize, delta: Value, reason: &str) -> impl IntoResponse {
    let chunk = |delta: Value, finish_reason: Value| {
        json!({
            "id": format!("completion-{step}"),
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
        })
    };
    let data = chunk(delta, Value::Null);
    let end = chunk(json!({}), json!(reason));
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {data}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
}

pub(super) fn tool_call(id: &str, name: &str, args: Value) -> Value {
    json!({
        "role": "assistant",
        "tool_calls": [{
            "index": 0,
            "id": id,
            "type": "function",
            "function": { "name": name, "arguments": args.to_string() }
        }]
    })
}

fn assert_tool_result(request: &Value, call_id: &str, expected_content: &str) {
    let mut results = request["messages"]
        .as_array()
        .expect("model messages")
        .iter()
        .filter(|message| message["role"] == "tool" && message["tool_call_id"] == call_id);
    let result = results.next().expect("tool result");
    assert_eq!(result["content"], expected_content);
    assert!(results.next().is_none(), "duplicate result for {call_id}");
}
