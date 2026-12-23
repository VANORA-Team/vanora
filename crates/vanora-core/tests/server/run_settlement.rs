use crate::common;

use std::{
    collections::VecDeque,
    convert::Infallible,
    net::Ipv4Addr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router, body::Body, extract::State, http::header, response::IntoResponse, routing::post,
};
use common::test_config;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use vanora_core::protocol::{
    NavigateTreeOptions, RpcCommand, RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcResponse,
    SessionEventEnvelope, SessionRunOutcome, SessionRunSummary, SessionSnapshotResponse,
    StreamingBehavior,
};
use vanora_core::remote::{
    RemoteGrantPermission, RemotePeer, RemoteSessionReader, RemoteSessionWriter,
};
use vanora_core::runtime::{ProviderApi, RunConfig, SessionStore, ThinkingSelection};
use vanora_core::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-run-settlement-test-token";
const MODEL: &str = "deepseek-chat";
const MODEL_ERROR: &str = "The model rejected this input.";
const PARTIAL_TEXT: &str = "The unfinished answer";
const FINAL_TEXT: &str = "The finished answer.";
const WAIT: Duration = Duration::from_secs(10);

type ModelReplies = Arc<Mutex<VecDeque<Body>>>;

#[tokio::test]
async fn run_outcomes_are_visible_to_other_peers_and_survive_restart() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let (release_aborted, pause_aborted) = oneshot::channel();
    let replies = Arc::new(Mutex::new(VecDeque::from([
        Body::from(format!(
            "data: {}\n\n",
            json!({ "error": { "type": "invalid_request_error", "message": MODEL_ERROR } })
        )),
        completion("Retried answer.", None),
        completion(PARTIAL_TEXT, Some(pause_aborted)),
        completion(FINAL_TEXT, None),
    ])));
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(model_reply))
        .with_state(Arc::clone(&replies));
    let model_task = tokio::spawn(async move { axum::serve(model_listener, model_routes).await });

    // Use a catalog model so the server knows the actual context window.
    let mut config = test_config(
        directory.path(),
        "deepseek-v4-pro",
        ThinkingSelection::Unspecified,
    );
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);

    let server = TestServer::start(directory.path(), config.clone()).await;
    let (session_id, view_token, finished) = {
        let owner = server.peer(OWNER_TOKEN);
        let session_id = owner.create_session().await.expect("create session");
        let view_token = owner
            .create_session_grant(&session_id, RemoteGrantPermission::View)
            .await
            .expect("issue view grant")
            .bearer_token;
        let viewer = server.peer(&view_token);
        let (mut writer, mut reader) = owner
            .connect_session(&session_id)
            .await
            .expect("connect owner")
            .into_parts();
        let (mut view_writer, mut view_reader) = viewer
            .connect_session(&session_id)
            .await
            .expect("connect viewer")
            .into_parts();

        let failed = prompt(&mut writer, &mut reader, "reject").await;
        let failure = next_event(&mut view_reader, "turn_end").await;
        assert_eq!(failure.event["runId"], failed);
        assert_eq!(failure.event["message"]["stopReason"], "error");
        assert!(
            failure.event["message"]["errorMessage"]
                .as_str()
                .is_some_and(|message| message.contains(MODEL_ERROR)),
            "{:?}",
            failure.event
        );
        let failed_settlement = settlement(
            &mut view_reader,
            "reject",
            &failed,
            SessionRunOutcome::Failed,
        )
        .await;
        let failed_snapshot = snapshot(&viewer, &session_id).await;
        assert_settled(
            &failed_snapshot,
            &failed,
            SessionRunOutcome::Failed,
            failed_settlement,
        );
        assert_eq!(last_assistant(&failed_snapshot)["stop_reason"], "error");

        let entry = failed_snapshot
            .entries
            .entries
            .iter()
            .rev()
            .find(|e| e["canRetry"] == true)
            .expect("failed entry ID");
        let command = serde_json::from_value(json!({
            "type": "prompt", "id": "manual", "message": "Exercise the reject scenario.",
            "intent": {"retry": entry["id"]}
        }))
        .unwrap();
        writer
            .send_record(RpcInputRecord::Command(command))
            .await
            .unwrap();
        let accepted = assert_success(&mut reader, "manual").await;
        settlement(
            &mut view_reader,
            "manual",
            accepted["runId"].as_str().unwrap(),
            SessionRunOutcome::Completed,
        )
        .await;
        let retried = snapshot(&viewer, &session_id).await;
        assert_eq!(last_assistant(&retried)["text"], "Retried answer.");
        let stats = request_success(
            &mut writer,
            &mut reader,
            RpcCommand::GetSessionStats {
                id: Some("usage".into()),
            },
        )
        .await;
        assert!(
            stats["contextUsage"]["tokens"]
                .as_u64()
                .is_some_and(|tokens| tokens > 0),
            "{stats}"
        );
        assert_eq!(json!(retried)["contextUsage"], stats["contextUsage"]);
        assert!(
            !retried
                .entries
                .entries
                .iter()
                .any(|e| e["kind"] == "message" && e["id"] == entry["id"])
        );

        let aborted = prompt(&mut writer, &mut reader, "cancel").await;
        assert_ne!(aborted, failed);
        let usage = next_event(&mut view_reader, "context_usage").await;
        let partial = next_text_delta(&mut view_reader).await;
        assert_eq!(partial.event["runId"], aborted);
        assert_eq!(
            partial.event["assistantMessageEvent"]["delta"],
            PARTIAL_TEXT
        );
        let running = snapshot(&viewer, &session_id).await;
        let active_usage = &json!(running)["contextUsage"];
        assert_eq!(active_usage["tokens"], usage.event["tokens"]);
        assert_eq!(active_usage["contextWindow"], usage.event["context_window"]);
        assert!(running.cursor >= partial.cursor);
        assert_eq!(running.state.is_busy, Some(true));
        assert_eq!(running.active_run.expect("active run").run_id, aborted);
        assert_eq!(running.last_run, retried.last_run);

        writer
            .send_record(RpcInputRecord::Command(RpcCommand::Abort {
                id: Some("abort".to_owned()),
            }))
            .await
            .expect("abort prompt");
        assert_success(&mut reader, "abort").await;
        let aborted_settlement = settlement(
            &mut view_reader,
            "cancel",
            &aborted,
            SessionRunOutcome::Aborted,
        )
        .await;
        let aborted_snapshot = snapshot(&viewer, &session_id).await;
        assert_settled(
            &aborted_snapshot,
            &aborted,
            SessionRunOutcome::Aborted,
            aborted_settlement,
        );
        let partial_answer = last_assistant(&aborted_snapshot);
        assert_eq!(partial_answer["stop_reason"], "aborted");
        assert_eq!(partial_answer["text"], PARTIAL_TEXT);
        drop(release_aborted);

        let completed = prompt(&mut writer, &mut reader, "finish").await;
        assert_ne!(completed, aborted);
        assert_ne!(completed, failed);
        let completed_settlement = settlement(
            &mut view_reader,
            "finish",
            &completed,
            SessionRunOutcome::Completed,
        )
        .await;
        let finished = snapshot(&viewer, &session_id).await;
        assert_settled(
            &finished,
            &completed,
            SessionRunOutcome::Completed,
            completed_settlement,
        );
        assert_eq!(last_assistant(&finished)["text"], FINAL_TEXT);

        writer.close().await.expect("close owner WebSocket");
        view_writer.close().await.expect("close viewer WebSocket");
        (session_id, view_token, finished)
    };
    server.stop().await;

    let reopened = TestServer::start(directory.path(), config).await;
    let viewer = reopened.peer(&view_token);
    let restored = snapshot(&viewer, &session_id).await;
    assert_eq!(restored.last_run, finished.last_run);
    assert_eq!(restored.entries, finished.entries);
    assert_eq!(restored.state.is_busy, Some(false));
    assert!(restored.active_run.is_none());
    assert!(replies.lock().expect("model replies").is_empty());
    drop(viewer);
    reopened.stop().await;

    model_task.abort();
    let _ = model_task.await;
}

#[tokio::test]
async fn published_html_preview_updates_and_survives_restart() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let first = "<!doctype html><p>Layout A</p>";
    let second = "<!doctype html><p>Layout B</p><script>document.title = 'Layout B'</script>";
    let publish = |call_id, html| {
        function_completion(
            "Here's a preview.",
            call_id,
            "tool_call",
            json!({"name":"create_preview","arguments":{"id": "settings-layout", "title": "Settings layout", "html": html}}),
        )
    };
    let replies = Arc::new(Mutex::new(VecDeque::from([
        function_completion(
            "",
            "find-preview",
            "tool_search",
            json!({"query": "create_preview"}),
        ),
        publish("preview-first", first),
        completion(FINAL_TEXT, None),
        publish("preview-second", second),
        completion(FINAL_TEXT, None),
    ])));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (requests, mut model_requests) = mpsc::unbounded_channel();
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(capture_model_reply))
        .with_state((Arc::clone(&replies), requests));
    let model_task = tokio::spawn(async move { axum::serve(listener, model_routes).await });
    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().unwrap();
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let server = TestServer::start(directory.path(), config.clone()).await;
    let owner = server.peer(OWNER_TOKEN);
    let session = owner.create_session().await.unwrap();
    let other = owner.create_session().await.unwrap();
    let view = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .unwrap();
    let viewer = server.peer(&view.bearer_token);
    let (mut writer, mut reader) = owner.connect_session(&session).await.unwrap().into_parts();

    let mut revisions = Vec::new();
    for (prompt_id, expected) in [("preview", first), ("revise", second)] {
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some(prompt_id.to_owned()),
                message: format!("Exercise the {prompt_id} scenario."),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            }))
            .await
            .unwrap();
        let mut accepted = false;
        let mut published = None;
        let mut settled = false;
        let mut run_errors = Vec::new();
        let event = receive(&mut reader, prompt_id, |record| {
            match record {
                RpcOutputRecord::Response(response)
                    if response.id.as_deref() == Some(prompt_id) =>
                {
                    assert!(response.success, "{:?}", response.error);
                    accepted = true;
                }
                RpcOutputRecord::SessionEvent(envelope)
                    if envelope.event["promptId"] == prompt_id =>
                {
                    match envelope.event["type"].as_str() {
                        Some("tool_execution_end") => published = Some(envelope.event),
                        Some("agent_error" | "turn_end") => run_errors.push(envelope.event),
                        Some("session_settled") => {
                            assert_eq!(
                                envelope.event["outcome"], "completed",
                                "{envelope:?}, events: {run_errors:?}"
                            );
                            settled = true;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            if accepted && settled {
                published.take()
            } else {
                None
            }
        })
        .await;
        assert_eq!(event["isError"], false, "{event}");
        let metadata = &event["result"]["details"]["htmlPreview"];
        assert_eq!(metadata["id"], "settings-layout");
        assert_eq!(metadata["title"], "Settings layout");
        let revision = metadata["revision"].as_str().expect("preview revision");
        revisions.push(revision.to_owned());
        assert!(metadata.get("html").is_none());
        assert_eq!(
            viewer
                .download_html_preview(&session, "settings-layout")
                .await
                .unwrap(),
            expected,
        );
    }
    assert_ne!(revisions[0], revisions[1]);
    let first_request = model_requests.try_recv().unwrap();
    assert!(
        !first_request["messages"]
            .to_string()
            .contains("# Visualize")
    );
    let first_tools = first_request["tools"].as_array().unwrap();
    assert!(
        first_tools
            .iter()
            .all(|tool| tool["function"]["name"] != "create_preview")
    );
    let search = first_tools
        .iter()
        .find(|tool| tool["function"]["name"] == "tool_search")
        .unwrap();
    assert!(
        search["function"]["description"]
            .as_str()
            .unwrap()
            .contains("create_preview"),
        "tool_search must advertise the preview tool: {search}"
    );
    let request = model_requests.try_recv().unwrap();
    assert_eq!(request["tools"], first_request["tools"]);
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages[0], first_request["messages"][0]);
    let discovery = messages.last().unwrap();
    assert_eq!(discovery["role"], "tool");
    let content = discovery["content"].as_str().unwrap();
    assert!(content.contains("# Visualize") && content.contains("narrow-width behavior"));
    let error = viewer
        .download_html_preview(&other, "settings-layout")
        .await
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<vanora_core::remote::RemoteServerHttpError>()
            .unwrap()
            .status(),
        403
    );
    let error = owner
        .download_html_preview(&other, "settings-layout")
        .await
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<vanora_core::remote::RemoteServerHttpError>()
            .unwrap()
            .status(),
        404
    );
    writer.close().await.unwrap();
    drop(reader);
    server.stop().await;

    let reopened = TestServer::start(directory.path(), config).await;
    assert_eq!(
        reopened
            .peer(&view.bearer_token)
            .download_html_preview(&session, "settings-layout")
            .await
            .unwrap(),
        second,
    );
    reopened.stop().await;
    assert!(replies.lock().unwrap().is_empty());
    model_task.abort();
}

#[tokio::test]
async fn prompt_events_use_pi_lifecycle_shapes() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    std::fs::write(directory.path().join("note.txt"), "fixture note contents")
        .expect("write tool fixture");
    let replies = Arc::new(Mutex::new(VecDeque::from([
        tool_completion("Reading the note.", "note.txt"),
        completion(FINAL_TEXT, None),
    ])));
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(model_reply))
        .with_state(Arc::clone(&replies));
    let model_task = tokio::spawn(async move { axum::serve(model_listener, model_routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let server = TestServer::start(directory.path(), config).await;
    let peer = server.peer(OWNER_TOKEN);
    let session = peer.create_session().await.expect("create session");
    let (mut writer, mut reader) = peer
        .connect_session(&session)
        .await
        .expect("connect session")
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some("pi-events".to_owned()),
            message: "Read the note and finish.".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await
        .expect("send prompt");

    let mut all_events = Vec::new();
    let settled = receive(
        &mut reader,
        "pi-shaped prompt settlement",
        |record| match record {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_settled" =>
            {
                Some(envelope)
            }
            RpcOutputRecord::SessionEvent(envelope) => {
                all_events.push(envelope);
                None
            }
            _ => None,
        },
    )
    .await;
    assert_eq!(settled.event["promptId"], "pi-events");
    assert_eq!(settled.event["outcome"], "completed");

    let runtime = all_events
        .iter()
        .filter(|envelope| envelope.event["promptId"] == "pi-events")
        .collect::<Vec<_>>();
    assert!(!runtime.is_empty());
    let run_id = runtime[0].event["runId"].as_str().expect("runtime run ID");
    assert!(
        runtime
            .iter()
            .all(|envelope| envelope.event["runId"] == run_id)
    );
    let with_type = |event_type: &str| {
        runtime
            .iter()
            .find(|envelope| envelope.event["type"] == event_type)
            .unwrap_or_else(|| panic!("missing {event_type} event: {runtime:#?}"))
    };

    let agent_start = with_type("agent_start");
    assert_eq!(
        agent_start.event,
        json!({
            "type": "agent_start",
            "promptId": "pi-events",
            "runId": run_id,
        })
    );
    assert!(
        runtime
            .iter()
            .any(|envelope| { envelope.event["type"] == "turn_start" })
    );
    assert!(runtime.iter().any(|envelope| {
        envelope.event["type"] == "message_start" && envelope.event["message"]["role"] == "user"
    }));
    assert!(runtime.iter().any(|envelope| {
        envelope.event["type"] == "message_start"
            && envelope.event["message"]["role"] == "assistant"
            && envelope.event["message"]["content"].is_array()
    }));
    assert!(runtime.iter().any(|envelope| {
        envelope.event["type"] == "message_update"
            && envelope.event["assistantMessageEvent"]["type"] == "text_delta"
            && envelope.event["assistantMessageEvent"]["delta"] == "Reading the note."
    }));
    assert!(runtime.iter().any(|envelope| {
        envelope.event["type"] == "message_end"
            && envelope.event["message"]["role"] == "assistant"
            && envelope.event["message"]["stopReason"] == "toolUse"
    }));

    let tool_start = with_type("tool_execution_start");
    assert_eq!(tool_start.event["toolCallId"], "pi-events-read");
    assert_eq!(tool_start.event["toolName"], "read");
    assert_eq!(tool_start.event["args"], json!({ "path": "note.txt" }));
    let tool_end = with_type("tool_execution_end");
    assert_eq!(tool_end.event["toolCallId"], "pi-events-read");
    assert_eq!(tool_end.event["toolName"], "read");
    assert_eq!(tool_end.event["isError"], false);
    assert!(
        tool_end.event["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("fixture note contents")),
        "{}",
        tool_end.event
    );

    let turn_end = with_type("turn_end");
    assert!(
        turn_end.event["toolResults"]
            .as_array()
            .is_some_and(|results| !results.is_empty()),
        "{}",
        turn_end.event
    );
    let agent_end = with_type("agent_end");
    assert_eq!(agent_end.event["willRetry"], false);
    assert!(
        agent_end.event["messages"]
            .as_array()
            .is_some_and(|messages| !messages.is_empty())
    );

    for obsolete in [
        "text_delta",
        "tool_call_start",
        "tool_call_end",
        "assistant_stream",
        "tool_call_preview",
        "agent_cancelled",
        "warning",
    ] {
        assert!(
            runtime
                .iter()
                .all(|envelope| envelope.event["type"] != obsolete),
            "obsolete core event {obsolete} reached the WebSocket"
        );
    }

    writer.close().await.expect("close session connection");
    server.stop().await;
    model_task.abort();
    let _ = model_task.await;
}

#[tokio::test]
async fn a_late_title_charge_does_not_reload_the_next_turn() {
    // Before each turn Core rereads a conversation another Core wrote, and
    // every client reloads it. An automatic title that arrives after its turn
    // is this Core's own record: the next turn must run without that reload.
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let (release_title, title_gate) = oneshot::channel::<()>();
    let stub = TitleStub {
        replies: Arc::new(Mutex::new(VecDeque::from([
            completion("The first answer.", None),
            completion(FINAL_TEXT, None),
        ]))),
        title_gate: Arc::new(tokio::sync::Mutex::new(Some(title_gate))),
    };
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(title_or_model_reply))
        .with_state(stub);
    let model_task = tokio::spawn(async move { axum::serve(model_listener, model_routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let server = TestServer::start(directory.path(), config).await;
    let peer = server.peer(OWNER_TOKEN);
    let session = peer.create_session().await.expect("create session");
    let (mut writer, mut reader) = peer
        .connect_session(&session)
        .await
        .expect("connect session")
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::EnableAutomaticTitle {
            id: Some("titles".to_owned()),
        }))
        .await
        .expect("ask for titles");
    assert_success(&mut reader, "titles").await;

    prompt(&mut writer, &mut reader, "first").await;
    next_event(&mut reader, "session_settled").await;
    release_title.send(()).expect("release the title");
    let named = next_event(&mut reader, "session_info_changed").await;
    assert_eq!(named.event["name"], "Late title");
    // The next turn starts once the title's tokens are saved.
    let store = SessionStore::project(directory.path());
    let session_id = session.parse().expect("session ID");
    let title_charges = || {
        store
            .load(session_id)
            .expect("saved conversation")
            .entries
            .iter()
            .filter(|entry| entry.data["reason"] == "session_title")
            .count()
    };
    timeout(WAIT, async {
        while title_charges() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the title's tokens are saved");

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some("second".to_owned()),
            message: "Exercise the second scenario.".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await
        .expect("send the second prompt");
    let reloaded = receive(&mut reader, "second settlement", |record| match record {
        RpcOutputRecord::SessionEvent(envelope)
            if envelope.event["type"] == vanora_core::protocol::EVENT_SESSION_HISTORY_CHANGED =>
        {
            Some(true)
        }
        RpcOutputRecord::SessionEvent(envelope) if envelope.event["type"] == "session_settled" => {
            Some(false)
        }
        _ => None,
    })
    .await;
    assert!(
        !reloaded,
        "the title charge was taken for another Core's change"
    );
    assert_eq!(title_charges(), 1, "the title's tokens are recorded once");

    writer.close().await.expect("close session connection");
    server.stop().await;
    model_task.abort();
    let _ = model_task.await;
}

#[tokio::test]
async fn terminal_tools_reach_only_the_conversations_a_terminal_asks_for() {
    // A terminal on the Core's machine gives its conversations what it gave
    // them when it ran them itself: search over the saved sessions. Other
    // clients' conversations do not get it.
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let replies = Arc::new(Mutex::new(VecDeque::from([
        completion(FINAL_TEXT, None),
        completion(FINAL_TEXT, None),
    ])));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (requests, mut model_requests) = mpsc::unbounded_channel();
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(capture_model_reply))
        .with_state((Arc::clone(&replies), requests));
    let model_task = tokio::spawn(async move { axum::serve(listener, model_routes).await });
    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let server = TestServer::start(directory.path(), config).await;
    let peer = server.peer(OWNER_TOKEN);

    let mut offers_search = Vec::new();
    for terminal in [true, false] {
        let session = peer.create_session().await.expect("create session");
        let (mut writer, mut reader) = peer
            .connect_session(&session)
            .await
            .expect("connect session")
            .into_parts();
        if terminal {
            writer
                .send_record(RpcInputRecord::Command(RpcCommand::EnableTerminalTools {
                    id: Some("terminal".to_owned()),
                }))
                .await
                .expect("ask for the terminal's tools");
            assert_success(&mut reader, "terminal").await;
        }
        prompt(&mut writer, &mut reader, "turn").await;
        next_event(&mut reader, "session_settled").await;
        let request = timeout(WAIT, model_requests.recv())
            .await
            .expect("model request in time")
            .expect("a model request");
        offers_search.push(request.to_string().contains("session_search"));
        writer.close().await.expect("close session connection");
    }
    assert_eq!(offers_search, [true, false]);

    server.stop().await;
    model_task.abort();
    let _ = model_task.await;
}

#[tokio::test]
async fn shared_controls_replay_settings_and_restore_saved_switches() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let config = test_config(
        directory.path(),
        "chat-latest",
        ThinkingSelection::Unspecified,
    );
    let store = SessionStore::project(directory.path());
    let session_id = common::saved_session(&store, directory.path(), "chat-latest").to_string();
    let server = TestServer::start(directory.path(), config.clone()).await;
    let owner = server.peer(OWNER_TOKEN);
    let full = owner
        .create_session_grant(&session_id, RemoteGrantPermission::Full)
        .await
        .expect("issue full grant");
    let view = owner
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .expect("issue view grant");
    let viewer = server.peer(&view.bearer_token);
    let initial = snapshot(&viewer, &session_id).await;
    let (mut view_writer, mut view_reader) = viewer
        .connect_session_after(&session_id, Some(initial.cursor))
        .await
        .expect("connect viewer from snapshot")
        .into_parts();
    let ready = next_event(&mut view_reader, "server_event_stream_ready").await;
    assert_eq!(ready.cursor, initial.cursor);
    let denied = request(
        &mut view_writer,
        &mut view_reader,
        RpcCommand::SetSteeringMode {
            id: Some("denied-mode".into()),
            mode: RpcQueueMode::All,
        },
    )
    .await;
    assert!(!denied.success);
    assert_eq!(snapshot(&viewer, &session_id).await, initial);

    let (mut writer, mut reader) = server
        .peer(&full.bearer_token)
        .connect_session(&session_id)
        .await
        .expect("connect full participant")
        .into_parts();
    let mut cursor = initial.cursor;
    let mut projected = serde_json::to_value(&initial.state).expect("project snapshot state");
    let mut observed = Vec::new();
    for (command, setting, value) in [
        (
            RpcCommand::SetAutoRetry {
                id: Some("disable-retry".into()),
                enabled: false,
            },
            "autoRetryEnabled",
            json!(false),
        ),
        (
            RpcCommand::SetAutoCompaction {
                id: Some("disable-compaction".into()),
                enabled: false,
            },
            "autoCompactionEnabled",
            json!(false),
        ),
        (
            RpcCommand::SetSteeringMode {
                id: Some("steer-all".into()),
                mode: RpcQueueMode::All,
            },
            "steeringMode",
            json!("all"),
        ),
        (
            RpcCommand::SetFollowUpMode {
                id: Some("follow-up-all".into()),
                mode: RpcQueueMode::All,
            },
            "followUpMode",
            json!("all"),
        ),
    ] {
        request_success(&mut writer, &mut reader, command).await;
        let changed = snapshot(&viewer, &session_id).await;
        assert_eq!(
            changed.cursor,
            cursor + 1,
            "{setting} should publish exactly one event"
        );
        let live = next_event(&mut view_reader, "session_settings_changed").await;
        assert_eq!(live.session_id, session_id);
        assert!(!live.replayed);
        assert_eq!(live.cursor, changed.cursor);
        assert_eq!(
            live.event,
            json!({ "type": "session_settings_changed", "setting": setting, "value": value })
        );
        projected[setting] = live.event["value"].clone();
        assert_eq!(serde_json::to_value(&changed.state).unwrap(), projected);
        cursor = live.cursor;
        observed.push(live);
    }

    for unchanged in [
        RpcCommand::SetAutoRetry {
            id: Some("same-retry".into()),
            enabled: false,
        },
        RpcCommand::SetSteeringMode {
            id: Some("same-steering".into()),
            mode: RpcQueueMode::All,
        },
    ] {
        request_success(&mut writer, &mut reader, unchanged).await;
        assert_eq!(snapshot(&viewer, &session_id).await.cursor, cursor);
    }
    view_writer.close().await.expect("disconnect viewer");
    let (mut view_writer, mut view_reader) = viewer
        .connect_session_after(&session_id, Some(initial.cursor))
        .await
        .expect("replay changes from initial snapshot")
        .into_parts();
    for live in observed {
        let replay = next_event(&mut view_reader, "session_settings_changed").await;
        assert!(replay.replayed);
        assert_eq!((replay.cursor, replay.event), (live.cursor, live.event));
    }
    let ready = next_event(&mut view_reader, "server_event_stream_ready").await;
    assert_eq!(ready.cursor, cursor);
    view_writer.close().await.expect("close viewer");
    writer.close().await.expect("close participant");
    server.stop().await;

    let restarted = TestServer::start(directory.path(), config).await;
    let restored = snapshot(&restarted.peer(&view.bearer_token), &session_id).await;
    assert!(!restored.state.auto_compaction_enabled);
    assert!(!restored.state.auto_retry_enabled);
    assert_eq!(restored.state.steering_mode, initial.state.steering_mode);
    assert_eq!(restored.state.follow_up_mode, initial.state.follow_up_mode);
    restarted.stop().await;
}

#[tokio::test]
async fn shared_controls_report_queue_admission_delivery_and_idle_clear() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let (hold_first, pause) = oneshot::channel();
    let (release, pause_steered) = oneshot::channel();
    let (release_aborted, pause_aborted) = oneshot::channel();
    let replies = Arc::new(Mutex::new(VecDeque::from([
        completion(PARTIAL_TEXT, Some(pause)),
        completion("Steered answer.", Some(pause_steered)),
        completion(FINAL_TEXT, None),
        completion(PARTIAL_TEXT, Some(pause_aborted)),
        completion(FINAL_TEXT, None),
        completion(FINAL_TEXT, None),
    ])));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (requests, mut model_requests) = mpsc::unbounded_channel();
    let routes = Router::new()
        .route("/v1/chat/completions", post(capture_model_reply))
        .with_state((Arc::clone(&replies), requests));
    let model_task = tokio::spawn(async move { axum::serve(listener, routes).await });
    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);

    let server = TestServer::start(directory.path(), config).await;
    let owner = server.peer(OWNER_TOKEN);
    let session_id = owner.create_session().await.expect("create session");
    let view = owner
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .expect("issue view grant");
    let viewer = server.peer(&view.bearer_token);
    let (mut writer, mut reader) = owner
        .connect_session(&session_id)
        .await
        .expect("connect owner")
        .into_parts();
    let (mut view_writer, mut view_reader) = viewer
        .connect_session(&session_id)
        .await
        .expect("connect viewer")
        .into_parts();
    let run_id = prompt(&mut writer, &mut reader, "drain-queue").await;
    next_text_delta(&mut view_reader).await;
    model_requests.recv().await.expect("initial request");
    let before_queue = snapshot(&viewer, &session_id).await;
    view_writer.close().await.expect("disconnect viewer");

    let steering = "Apply this steering input.";
    let follow_up = "Then apply this follow-up.";
    let queued_follow_up = request_success(
        &mut writer,
        &mut reader,
        RpcCommand::Prompt {
            id: Some("queue-follow-up".into()),
            message: follow_up.into(),
            images: Vec::new(),
            streaming_behavior: Some(StreamingBehavior::FollowUp),
            intent: None,
        },
    )
    .await;
    assert_eq!(queued_follow_up["runId"], run_id);
    let steered = request_success(
        &mut writer,
        &mut reader,
        RpcCommand::Steer {
            id: Some("steer".into()),
            message: steering.into(),
            images: Vec::new(),
        },
    )
    .await;
    assert_eq!(steered["disposition"], "queued");
    assert_eq!(steered["runId"], run_id);
    // The first stream never finishes. Steering must start a new request in this
    // run, while the follow-up remains queued until the revised answer completes.
    let (mut view_writer, mut view_reader) = viewer
        .connect_session_after(&session_id, Some(before_queue.cursor))
        .await
        .expect("resume queue updates")
        .into_parts();
    let follow = assert_queue_event(&mut view_reader, 0, 1, true).await;
    let steer = assert_queue_event(&mut view_reader, 1, 1, true).await;
    assert!(follow.replayed && steer.replayed);
    assert!(before_queue.cursor < follow.cursor && follow.cursor < steer.cursor);
    let interrupted = next_event(&mut view_reader, "turn_end").await;
    assert_eq!(interrupted.event["message"]["stopReason"], "steered");
    assert_queue_event(&mut view_reader, 0, 1, true).await;
    let revised = next_text_delta(&mut view_reader).await;
    assert_eq!(revised.event["runId"], run_id);
    let request = model_requests.recv().await.expect("steered request");
    let messages = request["messages"].to_string();
    assert!(messages.contains("Exercise the drain-queue scenario."));
    assert!(messages.contains(steering));
    assert!(!messages.contains(PARTIAL_TEXT));
    assert!(!messages.contains(follow_up));
    drop(hold_first);

    let queued = snapshot(&viewer, &session_id).await;
    assert_eq!(last_assistant(&queued)["text"], PARTIAL_TEXT);
    assert_queue_snapshot(&queued, 0, 1, true);
    assert_eq!(queued.state.pending_steering, Some(Vec::new()));
    assert_eq!(
        queued.state.pending_follow_up,
        Some(vec![follow_up.to_owned()])
    );
    let queried = request_success(
        &mut view_writer,
        &mut view_reader,
        RpcCommand::GetState {
            id: Some("queued-state".into()),
        },
    )
    .await;
    assert_eq!(queried["pendingSteeringCount"], 0);
    assert_eq!(queried["pendingFollowUpCount"], 1);
    assert_eq!(queried["pendingMessageCount"], 1);
    assert_eq!(queried["pendingSteering"], json!([]));
    assert_eq!(queried["pendingFollowUp"], json!([follow_up]));

    request_success(
        &mut writer,
        &mut reader,
        RpcCommand::SetFollowUpMode {
            id: Some("mode-while-running".into()),
            mode: RpcQueueMode::All,
        },
    )
    .await;
    let mode = next_event(&mut view_reader, "session_settings_changed").await;
    assert!(!mode.replayed);
    assert_eq!(mode.event["setting"], "followUpMode");
    assert_eq!(mode.event["value"], "all");

    release.send(()).expect("finish steered model response");
    assert!(
        !assert_queue_event(&mut view_reader, 0, 0, true)
            .await
            .replayed
    );
    settlement(
        &mut view_reader,
        "drain-queue",
        &run_id,
        SessionRunOutcome::Completed,
    )
    .await;
    let delivered = snapshot(&viewer, &session_id).await;
    assert_queue_snapshot(&delivered, 0, 0, false);
    assert_eq!(delivered.state.pending_steering, Some(Vec::new()));
    assert_eq!(delivered.state.pending_follow_up, Some(Vec::new()));
    let user_messages = delivered
        .entries
        .entries
        .iter()
        .filter(|entry| entry["data"]["type"] == "user_at")
        .map(|entry| {
            entry["data"]["payload"]["text"]
                .as_str()
                .expect("user message")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        user_messages,
        ["Exercise the drain-queue scenario.", steering, follow_up]
    );

    let abort_run = prompt(&mut writer, &mut reader, "abort-queue").await;
    next_text_delta(&mut view_reader).await;
    let retained = "Retain this until clear.";
    let retained_follow_up = request_success(
        &mut writer,
        &mut reader,
        RpcCommand::FollowUp {
            id: Some("retain-follow-up".into()),
            message: retained.into(),
            images: Vec::new(),
            intent: None,
        },
    )
    .await;
    assert_eq!(retained_follow_up["disposition"], "queued");
    assert_eq!(retained_follow_up["runId"], abort_run);
    assert_queue_event(&mut view_reader, 0, 1, true).await;
    request_success(
        &mut writer,
        &mut reader,
        RpcCommand::Abort {
            id: Some("abort-queued-run".into()),
        },
    )
    .await;
    settlement(
        &mut view_reader,
        "abort-queue",
        &abort_run,
        SessionRunOutcome::Aborted,
    )
    .await;
    drop(release_aborted);
    let pending = snapshot(&viewer, &session_id).await;
    assert!(pending.active_run.is_none());
    assert_queue_snapshot(&pending, 0, 1, true);
    assert_eq!(pending.state.pending_steering, Some(Vec::new()));
    assert_eq!(
        pending.state.pending_follow_up,
        Some(vec![retained.to_owned()])
    );
    let cleared = request_success(
        &mut writer,
        &mut reader,
        RpcCommand::ClearQueue {
            id: Some("clear-retained".into()),
        },
    )
    .await;
    assert_eq!(cleared, json!({ "steering": [], "followUp": [retained] }));
    assert_queue_event(&mut view_reader, 0, 0, false).await;
    assert_queue_snapshot(&snapshot(&viewer, &session_id).await, 0, 0, false);

    // Without a run to join, each message starts its own.
    let idle = ["Steer the idle session.", "Follow up in the idle session."];
    for command in [
        RpcCommand::Steer {
            id: Some("idle-steer".into()),
            message: idle[0].into(),
            images: Vec::new(),
        },
        RpcCommand::FollowUp {
            id: Some("idle-follow-up".into()),
            message: idle[1].into(),
            images: Vec::new(),
            intent: None,
        },
    ] {
        let id = command.id().expect("command ID").to_owned();
        let accepted = request_success(&mut writer, &mut reader, command).await;
        assert_eq!(accepted["disposition"], "queued");
        let run_id = accepted["runId"].as_str().expect("run of the message");
        settlement(&mut view_reader, &id, run_id, SessionRunOutcome::Completed).await;
    }
    let settled = snapshot(&viewer, &session_id).await;
    assert_queue_snapshot(&settled, 0, 0, false);
    let user_messages = settled
        .entries
        .entries
        .iter()
        .filter(|entry| entry["data"]["type"] == "user_at")
        .filter_map(|entry| entry["data"]["payload"]["text"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(user_messages[user_messages.len() - 2..], idle);
    assert!(replies.lock().expect("model replies").is_empty());
    writer.close().await.expect("close owner");
    view_writer.close().await.expect("close viewer");
    server.stop().await;
    model_task.abort();
    let _ = model_task.await;
}

#[tokio::test]
async fn aborting_a_branch_summary_leaves_the_session_tree_as_it_was() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let (hold_summary, pause) = oneshot::channel();
    let replies = Arc::new(Mutex::new(VecDeque::from([
        completion("The first answer.", None),
        completion(PARTIAL_TEXT, Some(pause)),
        completion(FINAL_TEXT, None),
    ])));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (requests, mut model_requests) = mpsc::unbounded_channel();
    let routes = Router::new()
        .route("/v1/chat/completions", post(capture_model_reply))
        .with_state((Arc::clone(&replies), requests));
    let model_task = tokio::spawn(async move { axum::serve(listener, routes).await });
    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);

    let server = TestServer::start(directory.path(), config).await;
    let owner = server.peer(OWNER_TOKEN);
    let session_id = owner.create_session().await.expect("create session");
    let (mut writer, mut reader) = owner
        .connect_session(&session_id)
        .await
        .expect("connect client")
        .into_parts();
    let (mut watcher, mut events) = owner
        .connect_session(&session_id)
        .await
        .expect("connect watcher")
        .into_parts();
    let first = prompt(&mut writer, &mut reader, "first").await;
    settlement(&mut events, "first", &first, SessionRunOutcome::Completed).await;
    model_requests.recv().await.expect("request of the prompt");
    let before = snapshot(&owner, &session_id).await;
    let target = before
        .entries
        .entries
        .iter()
        .find(|entry| entry["data"]["type"] == "user_at")
        .and_then(|entry| entry["id"].as_str())
        .expect("entry of the prompt");

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::NavigateTree {
            id: Some("navigate".into()),
            entry_id: target.into(),
            options: NavigateTreeOptions {
                summarize: true,
                ..NavigateTreeOptions::default()
            },
        }))
        .await
        .expect("navigate");
    model_requests.recv().await.expect("request of the summary");
    // The session answers while the model writes, and keeps a prompt for later.
    let during = snapshot(&owner, &session_id).await;
    assert_eq!(during.entries, before.entries);
    for command in [
        RpcCommand::Prompt {
            id: Some("next".into()),
            message: "Go on.".into(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        },
        RpcCommand::Abort {
            id: Some("stop".into()),
        },
    ] {
        writer
            .send_record(RpcInputRecord::Command(command))
            .await
            .expect("send RPC");
    }
    let mut answers = Vec::new();
    receive(&mut reader, "three replies", |record| {
        if let RpcOutputRecord::Response(response) = record {
            answers.push(response);
        }
        (answers.len() == 3).then_some(())
    })
    .await;
    let answer = |id: &str| {
        answers
            .iter()
            .find(|answer| answer.id.as_deref() == Some(id))
            .expect("reply")
    };
    assert!(!answer("navigate").success);
    assert!(answer("stop").success);
    let next = &answer("next").data.as_ref().expect("prompt result")["runId"];
    settlement(
        &mut events,
        "next",
        next.as_str().expect("prompt run ID"),
        SessionRunOutcome::Completed,
    )
    .await;

    // The next turn follows the old one, with nothing between them.
    let after = snapshot(&owner, &session_id).await.entries.entries;
    let (kept, added) = after.split_at(before.entries.entries.len());
    assert_eq!(kept, before.entries.entries);
    assert_eq!(
        added[0]["parent_id"],
        json!(before.entries.leaf_id),
        "{added:?}"
    );
    drop(hold_summary);
    assert!(replies.lock().expect("model replies").is_empty());
    writer.close().await.expect("close client");
    watcher.close().await.expect("close watcher");
    server.stop().await;
    model_task.abort();
    let _ = model_task.await;
}

fn assert_queue_snapshot(
    snapshot: &SessionSnapshotResponse,
    steering: usize,
    follow_up: usize,
    busy: bool,
) {
    let state = serde_json::to_value(&snapshot.state).expect("encode session state");
    assert_eq!(
        state["pendingSteeringCount"], steering,
        "snapshot steering count"
    );
    assert_eq!(
        state["pendingFollowUpCount"], follow_up,
        "snapshot follow-up count"
    );
    assert_eq!(
        snapshot.state.pending_message_count,
        Some(steering + follow_up)
    );
    assert_eq!(snapshot.state.is_busy, Some(busy));
}

async fn assert_queue_event(
    reader: &mut RemoteSessionReader,
    steering: usize,
    follow_up: usize,
    busy: bool,
) -> SessionEventEnvelope {
    let event = next_event(reader, "session_queue_changed").await;
    assert_eq!(
        event.event,
        json!({
            "type": "session_queue_changed",
            "steeringCount": steering,
            "followUpCount": follow_up,
            "isBusy": busy
        })
    );
    event
}

async fn request_success(
    writer: &mut RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
    command: RpcCommand,
) -> Value {
    let response = request(writer, reader, command).await;
    assert!(response.success, "{:?}", response.error);
    response.data.unwrap_or(Value::Null)
}

async fn request(
    writer: &mut RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
    command: RpcCommand,
) -> RpcResponse {
    let id = command.id().expect("command ID").to_owned();
    let name = command.command_name();
    writer
        .send_record(RpcInputRecord::Command(command))
        .await
        .expect("send RPC");
    receive(reader, &id, |record| match record {
        RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id.as_str()) => {
            assert_eq!(response.command, name);
            Some(response)
        }
        _ => None,
    })
    .await
}

#[test]
fn queued_images_do_not_block_controls_during_preflight() {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("build test runtime")
        .block_on(async {
            let directory =
                tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bind model stub");
            let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
            let replies = Arc::new(Mutex::new(VecDeque::from([completion(FINAL_TEXT, None)])));
            let routes = Router::new()
                .route("/v1/chat/completions", post(model_reply))
                .with_state(Arc::clone(&replies));
            let model_task = tokio::spawn(async move { axum::serve(listener, routes).await });
            let config = image_model_config(directory.path(), model_url);
            let sessions = SessionManager::new(SessionStore::project(directory.path()), config);
            let session = sessions.create_session().expect("create session");
            timeout(WAIT, session.snapshot())
                .await
                .expect("worker startup timeout")
                .expect("worker is ready");

            // Hold image normalization while the session handles queued commands.
            let (started, blocking_started) = oneshot::channel();
            let (release, blocked) = oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = blocked.blocking_recv();
            });
            timeout(WAIT, blocking_started)
                .await
                .expect("blocking worker startup timeout")
                .expect("hold blocking worker");

            let prompt = RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some("image-prompt".to_owned()),
                message: "Describe this pixel.".to_owned(),
                images: vec![fixture_image()],
                streaming_behavior: None,
                intent: None,
            });
            let follow_up_text = "Keep the description brief.";
            let follow_up = RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some("follow-up".to_owned()),
                message: follow_up_text.to_owned(),
                images: vec![fixture_image()],
                streaming_behavior: Some(StreamingBehavior::FollowUp),
                intent: None,
            });
            let get_state = RpcInputRecord::Command(RpcCommand::GetState {
                id: Some("preflight-state".to_owned()),
            });
            let abort = RpcInputRecord::Command(RpcCommand::Abort {
                id: Some("abort-preflight".to_owned()),
            });
            let (prompt, preflight, follow_up, state, abort, ()) = timeout(WAIT * 2, async {
                tokio::join!(
                    biased;
                    session.request(prompt),
                    session.snapshot(),
                    session.request(follow_up),
                    session.request(get_state),
                    session.request(abort),
                    async {
                        // The ordered snapshot fences the follow-up, get_state, and abort.
                        timeout(WAIT, session.snapshot())
                            .await
                            .expect("session controls must finish while image normalization is blocked")
                            .expect("snapshot after processing abort");
                        release.send(()).expect("release blocking worker");
                    },
                )
            })
            .await
            .expect("queued commands and prompt settle");
            blocker.await.expect("join blocking worker");

            let preflight = preflight.expect("snapshot during preflight");
            let active = preflight.active_run.expect("preflight belongs to active run");
            assert_eq!(active.prompt_id.as_deref(), Some("image-prompt"));
            assert_eq!(active.turn, None);
            assert_eq!(preflight.state.is_busy, Some(true));
            assert_eq!(preflight.state.pending_message_count, Some(0));

            let accepted = successful_command_response(prompt.expect("prompt response"), "image-prompt");
            let disposition = accepted.data.expect("prompt disposition");
            assert_eq!(disposition["disposition"], "started");
            assert_eq!(disposition["runId"], active.run_id);
            let queued = successful_command_response(follow_up.expect("follow-up response"), "follow-up");
            let disposition = queued.data.expect("queued prompt disposition");
            assert_eq!(disposition["disposition"], "queued");
            assert_eq!(disposition["runId"], active.run_id);
            let state = successful_command_response(state.expect("get state response"), "preflight-state");
            let state = state.data.expect("preflight session state");
            assert_eq!(state["isBusy"], true);
            assert_eq!(state["pendingMessageCount"], 1);
            successful_command_response(abort.expect("abort response"), "abort-preflight");

            let snapshot = session.snapshot().await.expect("snapshot after abort response");
            assert_eq!(
                snapshot.last_run,
                Some(SessionRunSummary {
                    run_id: active.run_id,
                    outcome: SessionRunOutcome::Aborted,
                    silent: false,
                })
            );
            assert!(snapshot.active_run.is_none());
            assert_eq!(snapshot.state.is_busy, Some(true));
            assert_eq!(snapshot.state.pending_message_count, Some(1));

            let cleared = session
                .request(RpcInputRecord::Command(RpcCommand::ClearQueue {
                    id: Some("clear-follow-up".to_owned()),
                }))
                .await
                .expect("clear pending follow-up");
            let cleared = successful_command_response(cleared, "clear-follow-up");
            assert_eq!(
                cleared.data.expect("cleared queue"),
                json!({ "steering": [], "followUp": [follow_up_text] })
            );
            let snapshot = session.snapshot().await.expect("snapshot after clear queue");
            assert_eq!(snapshot.state.is_busy, Some(false));
            assert_eq!(snapshot.state.pending_message_count, Some(0));

            // A JPEG signature is enough to pass format sniffing. Decoding
            // this incomplete image fails after the run reserves the queue.
            let invalid = RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some("invalid-image".to_owned()),
                message: "This prompt has an incomplete image.".to_owned(),
                images: vec![fixture_incomplete_jpeg()],
                streaming_behavior: None,
                intent: None,
            });
            let Some(RpcOutputRecord::Response(invalid)) = timeout(WAIT, session.request(invalid))
                .await
                .expect("failed preflight settles")
                .expect("failed prompt response")
            else {
                panic!("expected a failed command response");
            };
            assert!(!invalid.success);
            assert_eq!(invalid.id.as_deref(), Some("invalid-image"));
            let failed = session.snapshot().await.expect("snapshot after failed preflight");
            assert_eq!(failed.state.is_busy, Some(false));
            assert!(failed.active_run.is_none());
            assert_eq!(failed.entries, snapshot.entries);
            let run = failed.last_run.expect("failed preflight outcome");
            assert_eq!(run.outcome, SessionRunOutcome::Failed);
            assert_eq!(invalid.data.expect("failed preflight run ID")["runId"], run.run_id);
            assert_eq!(replies.lock().expect("model replies").len(), 1);

            sessions.shutdown_workers().await.expect("stop session worker");
            model_task.abort();
        });
}

#[tokio::test]
async fn queued_images_are_normalized_for_their_follow_up_turns() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let (resume, pause) = oneshot::channel();
    let replies = Arc::new(Mutex::new(VecDeque::from([
        completion(PARTIAL_TEXT, Some(pause)),
        completion("I received the valid image.", None),
        completion(FINAL_TEXT, None),
    ])));
    let (capture, mut requests) = mpsc::unbounded_channel();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let routes = Router::new()
        .route("/v1/chat/completions", post(capture_model_reply))
        .with_state((Arc::clone(&replies), capture));
    let model_task = tokio::spawn(async move { axum::serve(listener, routes).await });
    let config = image_model_config(directory.path(), model_url);
    let server = TestServer::start(directory.path(), config).await;
    let peer = server.peer(OWNER_TOKEN);
    let session = peer.create_session().await.expect("create session");
    let (mut writer, mut reader) = peer
        .connect_session(&session)
        .await
        .expect("connect session")
        .into_parts();

    let run_id = prompt(&mut writer, &mut reader, "initial").await;
    let partial = next_text_delta(&mut reader).await;
    assert_eq!(partial.event["runId"], run_id);

    let valid_text = "Describe the pixel in this follow-up.";
    let invalid_text = "Continue even if this image cannot be decoded.";
    let valid_image = fixture_image();
    let image_url = format!(
        "data:image/png;base64,{}",
        valid_image["data"].as_str().expect("fixture base64")
    );
    for (id, message, image) in [
        ("valid-image", valid_text, valid_image),
        ("invalid-image", invalid_text, fixture_incomplete_jpeg()),
    ] {
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some(id.to_owned()),
                message: message.to_owned(),
                images: vec![image],
                streaming_behavior: Some(StreamingBehavior::FollowUp),
                intent: None,
            }))
            .await
            .expect("send follow-up");
        assert_eq!(
            assert_success(&mut reader, id).await,
            json!({ "disposition": "queued", "runId": run_id })
        );
    }

    resume.send(()).expect("finish initial model response");
    settlement(
        &mut reader,
        "initial",
        &run_id,
        SessionRunOutcome::Completed,
    )
    .await;
    assert!(replies.lock().expect("model replies").is_empty());

    let requests = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
    let newest_user_message = |index: usize| {
        let message = requests[index]["messages"]
            .as_array()
            .expect("model request messages")
            .last()
            .expect("model request has a user message");
        assert_eq!(message["role"], "user");
        &message["content"]
    };
    assert_eq!(requests.len(), 3);
    assert_eq!(newest_user_message(0), "Exercise the initial scenario.");
    assert_eq!(
        newest_user_message(1),
        &json!([
            {"type": "text", "text": valid_text},
            {"type": "image_url", "image_url": {"url": image_url}},
        ])
    );
    let fallback = newest_user_message(2).as_str().expect("text-only fallback");
    assert!(
        fallback.starts_with(&format!("{invalid_text}\n\n[Image attachment 1 omitted: ")),
        "{fallback:?}"
    );

    writer.close().await.expect("close WebSocket");
    server.stop().await;
    model_task.abort();
}

fn image_model_config(directory: &Path, model_url: String) -> RunConfig {
    let mut config = test_config(
        directory,
        "openai/gpt-4o-mini",
        ThinkingSelection::Unspecified,
    );
    config.provider = "openrouter".parse().expect("OpenRouter provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    config
}

fn fixture_incomplete_jpeg() -> Value {
    json!({ "type": "image", "mimeType": "image/jpeg", "data": "/9j/4A==" })
}

fn fixture_image() -> Value {
    json!({
        "type": "image", "mimeType": "image/png",
        "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="
    })
}

fn successful_command_response(
    record: Option<RpcOutputRecord>,
    id: &str,
) -> vanora_core::protocol::RpcResponse {
    let Some(RpcOutputRecord::Response(response)) = record else {
        panic!("expected command response for {id}");
    };
    assert_eq!(response.id.as_deref(), Some(id));
    assert!(response.success, "{:?}", response.error);
    response
}

struct TestServer {
    url: String,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl TestServer {
    async fn start(directory: &Path, config: RunConfig) -> Self {
        let directory = directory.to_path_buf();
        let (ready, address) = oneshot::channel();
        let (shutdown, stopping) = oneshot::channel();
        // The spawned listener holds database handles until its runtime stops.
        let task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build server runtime")
                .block_on(async move {
                    let sessions = SessionManager::new(SessionStore::project(&directory), config);
                    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                        .await
                        .expect("bind server");
                    let url = format!("http://{}", listener.local_addr().expect("local address"));
                    let durable = DurableManager::open(directory.join("durable.sqlite"))
                        .expect("open Durable");
                    ready.send(url).expect("report server address");
                    tokio::select! {
                        result = serve(
                            listener,
                            sessions.clone(),
                            durable,
                            OWNER_TOKEN.to_owned(),
                            directory.join("grants.sqlite"),
                        ) => panic!("test server stopped early: {result:?}"),
                        _ = stopping => {},
                    }
                    sessions.shutdown_workers().await.expect("stop workers");
                });
        });
        let url = timeout(WAIT, address)
            .await
            .expect("server startup timeout")
            .expect("server address");
        Self {
            url,
            shutdown,
            task,
        }
    }

    fn peer(&self, token: &str) -> RemotePeer {
        RemotePeer::new(&self.url, token).expect("build remote peer")
    }

    async fn stop(self) {
        self.shutdown.send(()).expect("stop server");
        timeout(WAIT, self.task)
            .await
            .expect("server shutdown timeout")
            .expect("join server runtime");
    }
}

async fn model_reply(State(replies): State<ModelReplies>) -> impl IntoResponse {
    let body = replies
        .lock()
        .expect("model replies")
        .pop_front()
        .expect("unexpected model request");
    ([(header::CONTENT_TYPE, "text/event-stream")], body)
}

/// A model that answers turns from a queue and automatic-title requests with a
/// fixed title, held until the test releases it.
#[derive(Clone)]
struct TitleStub {
    replies: ModelReplies,
    title_gate: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
}

async fn title_or_model_reply(
    State(stub): State<TitleStub>,
    Json(request): Json<Value>,
) -> axum::response::Response {
    if request.to_string().contains("You name conversations") {
        let gate = stub.title_gate.lock().await.take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            completion("Late title", None),
        )
            .into_response();
    }
    model_reply(State(stub.replies)).await.into_response()
}

async fn capture_model_reply(
    State((replies, requests)): State<(ModelReplies, mpsc::UnboundedSender<Value>)>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    requests.send(request).expect("capture model request");
    model_reply(State(replies)).await
}

fn tool_completion(text: &str, path: &str) -> Body {
    function_completion(text, "pi-events-read", "read", json!({ "path": path }))
}

fn function_completion(text: &str, id: &str, name: &str, arguments: Value) -> Body {
    let chunk = |delta: Value, finish_reason: Option<&str>| {
        let value = json!({
            "id": "run-outcome-test",
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
        });
        format!("data: {value}\n\n")
    };
    let content = chunk(json!({ "role": "assistant", "content": text }), None);
    let call = chunk(
        json!({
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
    Body::from(format!("{content}{call}{end}data: [DONE]\n\n"))
}

fn completion(text: &str, pause: Option<oneshot::Receiver<()>>) -> Body {
    let chunk = |delta: Value, finish_reason: Option<&str>| {
        let value = json!({
            "id": "run-outcome-test",
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
        });
        format!("data: {value}\n\n")
    };
    let first = chunk(json!({ "role": "assistant", "content": text }), None);
    let end = chunk(json!({}), Some("stop"));
    let rest = stream::once(async move {
        if let Some(pause) = pause
            && pause.await.is_err()
        {
            return Ok(String::new());
        }
        Ok(format!("{end}data: [DONE]\n\n"))
    });
    Body::from_stream(stream::iter([Ok::<_, Infallible>(first)]).chain(rest))
}

async fn prompt(
    writer: &mut RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
    id: &str,
) -> String {
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some(id.to_owned()),
            message: format!("Exercise the {id} scenario."),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await
        .expect("send prompt");
    assert_success(reader, id).await["runId"]
        .as_str()
        .expect("prompt run ID")
        .to_owned()
}

async fn assert_success(reader: &mut RemoteSessionReader, id: &str) -> Value {
    receive(reader, id, |record| match record {
        RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => {
            assert!(response.success, "{:?}", response.error);
            Some(response.data.unwrap_or(Value::Null))
        }
        _ => None,
    })
    .await
}

async fn next_event(reader: &mut RemoteSessionReader, event_type: &str) -> SessionEventEnvelope {
    receive(reader, event_type, |record| match record {
        RpcOutputRecord::SessionEvent(envelope) if envelope.event["type"] == event_type => {
            Some(envelope)
        }
        _ => None,
    })
    .await
}

async fn next_text_delta(reader: &mut RemoteSessionReader) -> SessionEventEnvelope {
    receive(reader, "text delta", |record| match record {
        RpcOutputRecord::SessionEvent(envelope)
            if envelope.event["type"] == "message_update"
                && envelope.event["assistantMessageEvent"]["type"] == "text_delta" =>
        {
            Some(envelope)
        }
        _ => None,
    })
    .await
}

async fn settlement(
    reader: &mut RemoteSessionReader,
    prompt_id: &str,
    run_id: &str,
    outcome: SessionRunOutcome,
) -> u64 {
    let envelope = next_event(reader, "session_settled").await;
    assert_eq!(envelope.event["promptId"], prompt_id);
    assert_eq!(envelope.event["runId"], run_id);
    assert_eq!(envelope.event["success"], true);
    assert_eq!(envelope.event["outcome"], json!(outcome));
    envelope.cursor
}

async fn receive<T>(
    reader: &mut RemoteSessionReader,
    what: &str,
    mut find: impl FnMut(RpcOutputRecord) -> Option<T>,
) -> T {
    timeout(WAIT, async {
        loop {
            let record = reader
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

async fn snapshot(peer: &RemotePeer, session_id: &str) -> SessionSnapshotResponse {
    timeout(WAIT, peer.session_snapshot(session_id))
        .await
        .expect("snapshot timeout")
        .expect("read snapshot")
}

fn assert_settled(
    snapshot: &SessionSnapshotResponse,
    run_id: &str,
    outcome: SessionRunOutcome,
    event_cursor: u64,
) {
    assert!(snapshot.cursor >= event_cursor);
    assert_eq!(snapshot.state.is_busy, Some(false));
    assert!(snapshot.active_run.is_none());
    assert_eq!(
        snapshot.last_run,
        Some(SessionRunSummary {
            run_id: run_id.to_owned(),
            outcome,
            silent: false,
        })
    );
}

fn last_assistant(snapshot: &SessionSnapshotResponse) -> &Value {
    snapshot
        .entries
        .entries
        .iter()
        .rev()
        .find(|entry| entry["kind"] == "message" && entry["data"]["type"] == "assistant")
        .map(|entry| &entry["data"]["payload"])
        .expect("last assistant in transcript")
}
