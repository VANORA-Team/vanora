mod common;

use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use common::test_config;
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use vanora_client::{
    RemoteGrantPermission, RemoteServerClient, RemoteSessionReader, RemoteSessionWriter,
};
use vanora_core::{PermissionMode, ProviderApi, SessionStore, ThinkingSelection};
use vanora_protocol::{
    COMMAND_REPLY_INTERACTION, InteractionKind, InteractionReplyStatus, InteractionRequestMessage,
    InteractionResponse, InteractionResponseMessage, InteractionResponseType, PermissionDecision,
    ReplyInteractionResult, RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse,
};
use vanora_server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-interaction-test-token";
const MODEL: &str = "deepseek-chat";
const QUESTION: &str = "Which label should the test file contain?";
const ANSWER: &str = "spring";
const FILE_NAME: &str = "approved.txt";
const WAIT: Duration = Duration::from_secs(10);

type ModelRequests = Arc<Mutex<Vec<Value>>>;

#[tokio::test]
async fn pending_questions_and_permissions_can_be_answered_after_reconnect() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let file = directory.path().join(FILE_NAME);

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
    let owner = RemoteServerClient::new(&server_url, OWNER_TOKEN).expect("owner client");
    let session_id = owner.create_session().await.expect("create session");
    let view_grant = owner
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .expect("create view grant");
    let full_grant = owner
        .create_session_grant(&session_id, RemoteGrantPermission::Full)
        .await
        .expect("create full grant");
    let viewer =
        RemoteServerClient::new(&server_url, &view_grant.bearer_token).expect("view client");
    let operator =
        RemoteServerClient::new(&server_url, &full_grant.bearer_token).expect("full client");

    let mut owner_socket = Socket::connect(&owner, &session_id).await;
    owner_socket
        .send(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some("prompt".to_owned()),
            message: "Ask for a label, then write it to the test file.".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
        }))
        .await;
    let question = owner_socket.interaction().await;
    assert_eq!(
        question.kind,
        InteractionKind::Question {
            question: QUESTION.to_owned(),
            choices: vec![ANSWER.to_owned(), "autumn".to_owned()],
        }
    );
    owner_socket.disconnect().await;

    let mut view = Socket::connect(&viewer, &session_id).await;
    assert_eq!(view.interaction().await, question);
    assert_forbidden(view.reply("view-answer", question.id, answer(), None).await);

    let mut full = Socket::connect(&operator, &session_id).await;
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
    assert_eq!(
        permission.kind,
        InteractionKind::Permission {
            tool_name: "write".to_owned(),
            input: json!({ "path": FILE_NAME, "content": ANSWER }),
        }
    );
    assert!(!file.try_exists().expect("check pending file"));

    full.disconnect().await;
    view.disconnect().await;
    let mut full = Socket::connect(&operator, &session_id).await;
    assert_eq!(full.interaction().await, permission);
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

    {
        let requests = model_requests.lock().expect("model requests");
        assert_eq!(requests.len(), 3);
        for request in &requests[1..] {
            assert_tool_result(request, "call_ask", ANSWER);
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

struct Socket {
    writer: RemoteSessionWriter,
    reader: RemoteSessionReader,
}

impl Socket {
    async fn connect(client: &RemoteServerClient, session_id: &str) -> Self {
        let (writer, reader) = client
            .connect_session(session_id)
            .await
            .expect("connect session")
            .into_parts();
        Self { writer, reader }
    }

    async fn send(&mut self, record: RpcInputRecord) {
        self.writer.send_record(record).await.expect("send RPC");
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
                if let Some(found) = find(record) {
                    return found;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    async fn interaction(&mut self) -> InteractionRequestMessage {
        self.receive("interaction request", |record| match record {
            RpcOutputRecord::InteractionRequest(request) => Some(request),
            _ => None,
        })
        .await
    }

    async fn reply(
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

    async fn disconnect(mut self) {
        self.writer.close().await.expect("close session socket");
    }
}

fn answer() -> InteractionResponse {
    InteractionResponse::Answer(ANSWER.to_owned())
}

fn approve() -> InteractionResponse {
    InteractionResponse::Permission(PermissionDecision::AllowOnce)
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
                json!({ "question": QUESTION, "choices": [ANSWER, "autumn"] }),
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

fn tool_call(id: &str, name: &str, args: Value) -> Value {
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
