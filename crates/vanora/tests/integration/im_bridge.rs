//! End-to-end bridge tests: real server, mock model, and the echo adapter.

use crate::echo_adapter;

use std::{
    collections::VecDeque,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router, body::Body, extract::State, http::header, response::IntoResponse, routing::post,
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant, sleep},
};
use vanora_core::im::{Bridge, ImConfig, forward_inbound, spawn_channels};
use vanora_core::remote::RemotePeer;
use vanora_core::runtime::{
    PermissionMode, ProviderApi, ProviderKind, RunConfig, SessionStore, ThinkingSelection,
    plugins::{PluginManager, PluginManifest},
};
use vanora_core::server::{DurableManager, SessionManager, serve};
use vanora_core::wasm_host::{ScriptedAction, ScriptedPluginSpec, build_json_scripted_component};

const OWNER_TOKEN: &str = "loopback-only-vanora-im-bridge-test-token";
const MODEL: &str = "deepseek-chat";
const FILE_NAME: &str = "approved.txt";
const WAIT: Duration = Duration::from_secs(30);

type ModelRequests = Arc<Mutex<Vec<Value>>>;

// The echo tests inject normalized records. Exercise real polling and posting as well, so
// a missing built-in route or accidental streaming into plain DMs cannot pass unnoticed.
#[tokio::test]
async fn a_builtin_telegram_chat_keeps_context_and_returns_only_finished_text() {
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(scripted_sse_reply))
        .with_state(ScriptedModelState {
            requests: requests.clone(),
            replies: Arc::new(Mutex::new(VecDeque::from([
                sse_text_body("First answer"),
                sse_text_body("Second answer"),
            ]))),
        });
    let harness = Harness::start(routes, PermissionMode::default()).await;
    let [
        (send_private, private_updates),
        (send_groups, group_updates),
    ] = std::array::from_fn(|_| mpsc::channel::<Value>(2));
    let private_updates = Arc::new(tokio::sync::Mutex::new(private_updates));
    let group_updates = Arc::new(tokio::sync::Mutex::new(group_updates));
    let (sent, mut replies) = mpsc::unbounded_channel();
    let api = Router::new()
        .route(
            "/{bot}/getMe",
            post(|| async {
                Json(json!({"ok": true, "result": {"id": 1, "username": "VanoraBot"}}))
            }),
        )
        .route(
            "/{bot}/getUpdates",
            post(
                move |axum::extract::Path(bot): axum::extract::Path<String>| async move {
                    let updates = if bot == "botgroup-test" {
                        group_updates
                    } else {
                        private_updates
                    };
                    let update = updates.lock().await.recv().await;
                    Json(json!({"ok": true, "result": [update]}))
                },
            ),
        )
        .route(
            "/{bot}/sendMessage",
            post(move |Json(body): Json<Value>| async move {
                sent.send(body).unwrap();
                Json(json!({"ok": true, "result": {"message_id": 2}}))
            }),
        );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut config: ImConfig = serde_json::from_value(json!({
        "server": {"url": harness.server_url, "token": OWNER_TOKEN},
        "state": harness.directory.join("telegram.sqlite"),
        "owners":["work-bot:42"],
        "channels":[{"name":"work", "adapter":"telegram", "inheritEnv":false, "env":{
            "TELEGRAM_API_BASE": format!("http://{}",listener.local_addr().unwrap()),
            "TELEGRAM_BOT_TOKEN": "test",
            "TELEGRAM_INSTANCE": "work-bot"
        }}],
        "groups": [
            {"channel":"work-bot", "chatId":"-100", "threadId":"7", "members":[{"senderId":"43", "name":"Member"}]},
            {"channel":"work-bot", "chatId":"-200"},
            {"channel":"work", "chatId":"-300"}
        ]
    }))
    .unwrap();
    let platform = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let group = |chat, thread: Option<i32>, sender| {
        let mut message = json!({"chat":{"id":chat,"type":"supergroup"},
            "from":{"id":sender}, "text":"/status"});
        if let Some(thread) = thread {
            message["message_thread_id"] = json!(thread);
            message["is_topic_message"] = json!(true);
        }
        message
    };
    let dm = |text: &str| json!({"chat":{"id":42,"type":"private"}, "from":{"id":42}, "text":text});
    let receive =
        async |inbound: &mut mpsc::Receiver<vanora_core::im::InboundRecord>, id, context| {
            let record = tokio::time::timeout(WAIT, inbound.recv())
                .await
                .expect("the next native Telegram record")
                .expect("open inbound channel");
            let vanora_core::im::channel::AdapterRecord::Message(message) = &record.record else {
                panic!("expected a Telegram message");
            };
            assert_eq!(message.event_id, id, "{context}");
            record
        };
    let next_reply = async |replies: &mut mpsc::UnboundedReceiver<Value>| {
        tokio::time::timeout(WAIT, replies.recv())
            .await
            .expect("Telegram reply")
            .expect("open reply channel")
    };
    for enabled in [false, true] {
        let send = if enabled {
            config.channels[0].env.extend([
                ("TELEGRAM_GROUPS".into(), "true".into()),
                ("TELEGRAM_BOT_TOKEN".into(), "group-test".into()),
            ]);
            &send_groups
        } else {
            &send_private
        };
        let update = async |id: i32, mut message: Value| {
            message["message_id"] = json!(id);
            send.send(json!({"update_id":id, "message":message}))
                .await
                .unwrap();
        };
        let (inbound_tx, mut inbound) = mpsc::channel(16);
        let (shutdown, _) = watch::channel(false);
        let channels = spawn_channels(
            &config,
            inbound_tx,
            &shutdown,
            &harness.directory.join("spool"),
        )
        .await
        .unwrap();
        let bridge = Bridge::start(config.clone(), channels).await.unwrap();
        if enabled {
            let mut anonymous = group(-200, None, 42);
            anonymous["sender_chat"] = json!({"id":-200,"type":"supergroup"});
            let mut missing_topic = group(-200, None, 42);
            missing_topic["is_topic_message"] = json!(true);
            let mut other_bot = group(-200, None, 42);
            other_bot["text"] = json!("/status@OtherBot");
            // Telegram gives a reply chain a thread ID, but it is no topic.
            let mut reply_chain = group(-200, None, 42);
            reply_chain["message_thread_id"] = json!(77);
            reply_chain["text"] = json!("/status@vanorabot");
            for (id, message) in [
                (4, group(-100, Some(8), 42)),
                (5, group(-300, None, 42)),
                (6, anonymous),
                (7, group(-200, Some(0), 42)),
                (8, missing_topic),
                (9, group(-100, Some(7), 999)),
                (10, group(-100, Some(7), 43)),
                (11, other_bot),
                (12, reply_chain),
                (13, dm("Polling marker")),
            ] {
                update(id, message).await;
            }
            for expected in ["9", "10"] {
                let record = receive(
                    &mut inbound,
                    expected.to_owned(),
                    "only configured topics reach the bridge",
                )
                .await;
                bridge.ingest(record).await.unwrap();
            }
            let response = next_reply(&mut replies).await;
            assert_eq!(response["chat_id"], "-100");
            assert_eq!(response["message_thread_id"], 7);
            assert!(response["text"].as_str().unwrap().contains("**Status**"));
            let record = receive(
                &mut inbound,
                "12".to_owned(),
                "a command for another bot must not reach the bridge",
            )
            .await;
            bridge.ingest(record).await.unwrap();
            let response = next_reply(&mut replies).await;
            assert_eq!(response["chat_id"], "-200");
            assert!(response.get("message_thread_id").is_none());
            assert!(response["text"].as_str().unwrap().contains("**Status**"));
        } else {
            update(1, group(-100, Some(7), 42)).await;
            for (id, question, expected) in [
                (2, "First question", "First answer"),
                (3, "Continue", "Second answer"),
            ] {
                update(id, dm(question)).await;
                let record = receive(
                    &mut inbound,
                    id.to_string(),
                    "old group policy must stay disabled",
                )
                .await;
                bridge.ingest(record).await.unwrap();
                let response = next_reply(&mut replies).await;
                assert_eq!(response["chat_id"], "42");
                assert!(response.get("message_thread_id").is_none());
                assert_eq!(response["text"], expected);
            }
        }
        bridge.stop().await;
        let (kind, chat_id) = if enabled {
            ("group", "-300")
        } else {
            ("dm", "-100")
        };
        let post = serde_json::from_value(json!({
            "type":"post", "id":"unconfigured-destination", "chat":{"kind":kind,"id":chat_id},
            "document":{"markdown":"Do not send","buttons":[],"attachments":[]}
        }))
        .unwrap();
        let refused = bridge.channels()[0].send(post).await.unwrap();
        assert!(!refused.ok, "reject the group destination");
        assert!(
            replies.try_recv().is_err(),
            "only authorized messages receive replies"
        );
        shutdown.send(true).unwrap();
        shutdown.closed().await;
    }
    platform.abort();
    let _ = platform.await;
    harness.stop().await;
    let requests = requests.lock().unwrap();
    let history = requests.last().unwrap()["messages"].as_array().unwrap();
    assert!(
        history
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"] == "First answer")
    );
}

#[tokio::test]
async fn a_prompt_creates_one_session_streams_and_ignores_redelivery() {
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(slow_text_reply))
        .with_state(requests.clone());
    let mut harness = Harness::start(routes, PermissionMode::default()).await;
    let peer = RemotePeer::new(&harness.server_url, OWNER_TOKEN).expect("peer");

    harness.ingest("m1", "Please answer the question.").await;
    harness
        .wait_for("the final assistant text", |actions| {
            actions
                .iter()
                .any(|action| action["type"] == "edit" && final_text(action))
        })
        .await;

    assert_eq!(
        requests.lock().expect("requests").len(),
        1,
        "one model call"
    );
    let first = requests.lock().expect("requests")[0].clone();
    assert!(
        first["messages"]
            .as_array()
            .expect("model messages")
            .iter()
            .any(|message| message["role"] == "user"
                && message["content"] == "Please answer the question."),
        "{first}"
    );

    let actions = harness.actions();
    assert!(
        actions
            .iter()
            .any(|action| action["type"] == "post"
                && action["document"]["markdown"] == "Streaming"),
        "the first streamed chunk is posted: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| action["type"] == "edit"
            && action["message_id"] == "echo-1"
            && action["document"]["markdown"] == "Streaming answer complete."),
        "the streamed message is edited into the final text: {actions:?}"
    );

    let sessions = peer.list_session_summaries().await.expect("sessions");
    assert_eq!(sessions.len(), 1, "the first message created one session");
    let first_session = sessions[0].session_id.clone();

    harness.ingest("m1", "Please answer the question.").await;
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        requests.lock().expect("requests").len(),
        1,
        "a redelivered event must not start another run"
    );

    harness.ingest("m2", "/new").await;
    harness
        .wait_for("the new session notice", |actions| {
            actions.iter().any(|action| {
                action["type"] == "post"
                    && action["document"]["markdown"]
                        .as_str()
                        .is_some_and(|markdown| markdown.contains("Started session"))
            })
        })
        .await;
    let announced = harness
        .actions()
        .into_iter()
        .find_map(|action| {
            let text = action["document"]["markdown"].as_str()?;
            text.strip_prefix("Started session `")?
                .strip_suffix("`.")
                .map(str::to_owned)
        })
        .expect("the announced draft session ID");
    let sessions = peer.list_session_summaries().await.expect("sessions");
    assert_eq!(sessions.len(), 1, "the new draft has no saved messages");
    assert_eq!(sessions[0].session_id, first_session);

    harness.ingest("m3", "Second prompt.").await;
    harness
        .wait_until("a second model call", || {
            requests.lock().expect("requests").len() == 2
        })
        .await;
    let sessions = peer.list_session_summaries().await.expect("sessions");
    assert_eq!(sessions.len(), 2, "the second prompt saved the draft");
    let current = sessions
        .iter()
        .find(|session| session.session_id != first_session)
        .expect("the rebound session");
    assert!(current.session_id.starts_with(&announced), "{current:?}");
    assert!(
        current.entry_count > 0,
        "/new rebound the chat to a fresh session: {current:?}"
    );

    harness.stop().await;
}

/// A chat can outlive its session. The next prompt still gets its answer, from
/// a new session.
#[tokio::test]
async fn a_prompt_in_a_chat_whose_session_is_gone_starts_a_new_one() {
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(slow_text_reply))
        .with_state(requests.clone());
    let mut harness = Harness::start(routes, PermissionMode::default()).await;
    vanora_core::im::state::State::open(&harness.directory.join("state.sqlite"))
        .expect("open the bridge state")
        .bind(
            "echo",
            "echo-chat",
            "",
            "00000000-0000-4000-8000-000000000000",
        )
        .expect("bind the chat to a session that does not exist");

    harness.ingest("m1", "Please answer the question.").await;
    harness
        .wait_for("the final assistant text", |actions| {
            actions
                .iter()
                .any(|action| action["type"] == "edit" && final_text(action))
        })
        .await;
    assert_eq!(
        requests.lock().expect("requests").len(),
        1,
        "one model call"
    );
    let notices: Vec<_> = harness
        .actions()
        .into_iter()
        .filter_map(|action| action["document"]["markdown"].as_str().map(str::to_owned))
        .filter(|markdown| markdown.contains("session"))
        .collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].starts_with("The previous session no longer exists. Started session"),
        "{notices:?}"
    );
    harness.stop().await;
}

#[tokio::test]
async fn a_permission_interaction_becomes_buttons_and_writes_the_file() {
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(tool_then_text_reply))
        .with_state(requests.clone());
    let mut harness = Harness::start(routes, PermissionMode::Ask).await;
    let file = harness.directory.clone().join(FILE_NAME);
    // Ask-for-approval allows writes inside the workspace; a project ask rule
    // makes this write prompt.
    std::fs::create_dir_all(harness.directory.join(".vanora")).expect("rules directory");
    std::fs::write(
        harness.directory.join(".vanora").join("permissions.json"),
        format!(r#"{{"ask": ["Write({FILE_NAME})"]}}"#),
    )
    .expect("write the ask rule");

    harness.ingest("p1", "Write the answer to the file.").await;
    harness
        .wait_for("permission buttons", |actions| {
            actions
                .iter()
                .any(|action| action["type"] == "post" && !action["document"]["buttons"].is_null())
        })
        .await;

    let actions = harness.actions();
    let permission = actions
        .iter()
        .find(|action| action["type"] == "post" && !action["document"]["buttons"].is_null())
        .expect("permission buttons are posted");
    let buttons = permission["document"]["buttons"]
        .as_array()
        .expect("button rows");
    assert!(!buttons.is_empty(), "{permission}");
    assert_eq!(buttons[0][0]["text"], "Allow once", "{permission}");
    let token = buttons[0][0]["value"]
        .as_str()
        .expect("button token")
        .to_owned();
    assert!(token.len() <= 64, "{permission}");

    harness.press("click-1", &token).await;
    harness
        .wait_until("the approved file", || {
            std::fs::read_to_string(&file).is_ok_and(|contents| contents == "spring")
        })
        .await;
    harness
        .wait_for("the completion text", |actions| {
            actions.iter().any(|action| {
                action["type"] == "edit" && action["document"]["markdown"] == "The file is written."
            })
        })
        .await;
    let actions = harness.actions();
    assert!(
        actions
            .iter()
            .any(|action| action["type"] == "answer_action"),
        "the button press is acknowledged: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| action["type"] == "edit"
            && action["document"]["markdown"]
                .as_str()
                .is_some_and(
                    |markdown| markdown.contains("_done_") || markdown.contains("_resolved_")
                )),
        "the interaction message is marked resolved: {actions:?}"
    );

    {
        let requests = requests.lock().expect("requests");
        assert_eq!(requests.len(), 2, "the run continued after approval");
        assert!(
            requests[1]["messages"]
                .as_array()
                .expect("model messages")
                .iter()
                .any(|message| message["role"] == "tool"
                    && message["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("Successfully wrote"))),
            "{:?}",
            requests[1]
        );
    }

    harness.stop().await;
}

#[tokio::test]
async fn two_authorized_chats_share_one_session_and_reply_to_the_origin() {
    const OPS: &str = "ops-room";
    const LAB: &str = "lab-room";
    const OPS_PROMPT: &str = "Where does the ops answer go?";
    const LAB_PROMPT: &str = "And where does the lab answer go?";
    const OPS_REPLY: &str = "Answer for the ops room.";
    const LAB_REPLY: &str = "Answer for the lab room.";

    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(scripted_sse_reply))
        .with_state(ScriptedModelState {
            requests: requests.clone(),
            replies: Arc::new(Mutex::new(VecDeque::from([
                sse_text_body(OPS_REPLY),
                sse_text_body(LAB_REPLY),
            ]))),
        });
    let groups = [OPS, LAB]
        .into_iter()
        .map(|chat_id| {
            json!({
                "channel": "echo",
                "chatId": chat_id,
                "members": [{ "senderId": "owner", "name": "Owner" }]
            })
        })
        .collect();
    let mut harness = Harness::start_with_groups(routes, PermissionMode::default(), groups).await;
    let peer = RemotePeer::new(&harness.server_url, OWNER_TOKEN).expect("peer");
    let kind = vanora_core::im::channel::ChatKind::Group;
    let delivered = |actions: &[Value], chat: &str, text: &str| {
        actions.iter().any(|action| {
            action["chat"]["id"] == chat
                && matches!(action["type"].as_str(), Some("post" | "edit"))
                && action["document"]["markdown"]
                    .as_str()
                    .is_some_and(|markdown| markdown.contains(text))
        })
    };

    // Establish a saved transcript in the first chat before the second joins.
    harness
        .ingest_in_chat(OPS, kind, "owner", "ops-1", OPS_PROMPT, false)
        .await;
    harness
        .wait_for(OPS_REPLY, |actions| delivered(actions, OPS, OPS_REPLY))
        .await;
    let sessions = peer.list_session_summaries().await.expect("sessions");
    assert_eq!(sessions.len(), 1);
    let session_id = sessions[0].session_id.clone();
    let prefix: String = session_id.chars().take(8).collect();
    // A complete-looking streamed reply can arrive before the server settles.
    let wait_for_settlement = async || {
        tokio::time::timeout(WAIT, async {
            loop {
                let snapshot = peer.session_snapshot(&session_id).await.expect("snapshot");
                if snapshot.active_run.is_none() && snapshot.last_run.is_some() {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("session to settle");
    };
    wait_for_settlement().await;

    harness
        .ingest_in_chat(
            LAB,
            kind,
            "owner",
            "lab-1",
            &format!("/use {prefix}"),
            false,
        )
        .await;
    let notice = format!("Using session `{prefix}`.");
    harness
        .wait_for(&notice, |actions| delivered(actions, LAB, &notice))
        .await;
    harness
        .ingest_in_chat(LAB, kind, "owner", "lab-2", LAB_PROMPT, false)
        .await;
    harness
        .wait_for(LAB_REPLY, |actions| delivered(actions, LAB, LAB_REPLY))
        .await;

    let sessions = peer.list_session_summaries().await.expect("sessions");
    assert_eq!(sessions.len(), 1, "both chats use the same session");
    assert_eq!(sessions[0].session_id, session_id);
    let model_requests = requests.lock().expect("requests").clone();
    assert_eq!(model_requests.len(), 2, "one model request per prompt");
    let continued = &model_requests[1]["messages"].to_string();
    assert!(
        continued.contains(OPS_PROMPT) && continued.contains(OPS_REPLY),
        "{continued}"
    );
    assert!(continued.contains(LAB_PROMPT), "{continued}");

    // Give both binding actors a round trip to the settled session, then wait
    // for their queued posts and edits to reach the adapter before reading the log.
    wait_for_settlement().await;
    for chat in [OPS, LAB] {
        harness
            .ingest_in_chat(
                chat,
                kind,
                "owner",
                &format!("status-{chat}"),
                "/status",
                false,
            )
            .await;
    }
    harness
        .wait_for("both chat bindings to respond", |actions| {
            delivered(actions, OPS, "**Status**") && delivered(actions, LAB, "**Status**")
        })
        .await;
    let state = vanora_core::im::state::State::open(&harness.directory.join("state.sqlite"))
        .expect("open bridge state");
    tokio::time::timeout(WAIT, async {
        while !state
            .pending_outbox("echo")
            .await
            .expect("read outbox")
            .is_empty()
        {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("adapter to drain the outbox");

    // This covers consecutive turns on one adapter, not overlapping requests
    // or isolation between adapter instances.
    let actions = harness.actions();
    assert!(!delivered(&actions, OPS, LAB_REPLY), "{actions:?}");
    assert!(!delivered(&actions, LAB, OPS_REPLY), "{actions:?}");
    harness.stop().await;
}

#[tokio::test]
async fn two_instances_resume_one_session_without_copying_or_reusing_approval_cards() {
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(scripted_sse_reply))
        .with_state(ScriptedModelState {
            requests: requests.clone(),
            replies: Arc::new(Mutex::new(VecDeque::from([
                sse_text_body("The conversation starts here."),
                sse_tool_body(
                    "approve_once",
                    "write",
                    json!({"path": FILE_NAME, "content": "one write"}),
                ),
                sse_text_body("The file was approved and written."),
            ]))),
        });
    let mut harness =
        Harness::start_with_channels(routes, PermissionMode::Ask, Vec::new(), &["echo", "phone"])
            .await;
    let peer = RemotePeer::new(&harness.server_url, OWNER_TOKEN).expect("peer");
    std::fs::create_dir_all(harness.directory.join(".vanora")).expect("rules directory");
    std::fs::write(
        harness.directory.join(".vanora/permissions.json"),
        format!(r#"{{"ask": ["Write({FILE_NAME})"]}}"#),
    )
    .expect("write the ask rule");
    let room = "echo-chat";
    let kind = vanora_core::im::channel::ChatKind::Dm;
    let has_text = |action: &Value, text: &str| {
        action["document"]["markdown"]
            .as_str()
            .is_some_and(|markdown| markdown.contains(text))
    };
    let has_buttons = |action: &Value| {
        action["document"]["buttons"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    };

    harness.ingest("seed", "Start the conversation.").await;
    harness
        .wait_for("the initial reply", |actions| {
            actions
                .iter()
                .any(|action| has_text(action, "The conversation starts here."))
        })
        .await;
    let sessions = peer.list_session_summaries().await.expect("sessions");
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0].session_id;
    tokio::time::timeout(WAIT, async {
        loop {
            let snapshot = peer.session_snapshot(session).await.expect("snapshot");
            if snapshot.active_run.is_none() && snapshot.last_run.is_some() {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the seed run settles");

    let prefix: String = session.chars().take(8).collect();
    harness
        .ingest_full(
            "phone",
            "owner",
            "bind",
            &format!("/use {prefix}"),
            Vec::new(),
        )
        .await;
    harness
        .wait_for_in("phone", "binding notice", |actions| {
            actions
                .iter()
                .any(|action| has_text(action, &format!("Using session `{prefix}`")))
        })
        .await;
    harness
        .ingest_full(
            "phone",
            "owner",
            "private-prompt",
            "Continue and write the approved file.",
            Vec::new(),
        )
        .await;
    harness
        .wait_for_in("phone", "approval card at the origin", |actions| {
            actions.iter().any(has_buttons)
        })
        .await;
    let card = harness
        .actions_in("phone")
        .into_iter()
        .find(has_buttons)
        .expect("card");
    let button = card["document"]["buttons"][0][0]["value"]
        .as_str()
        .expect("button token");
    assert_eq!(card["chat"]["id"], room);

    // The two instances intentionally use the same sender and chat IDs. A click
    // from the other instance must not resolve the originating chat's request.
    harness
        .press_in_channel("echo", room, kind, "owner", "foreign-click", button)
        .await;
    harness
        .wait_for("the foreign click is rejected", |actions| {
            actions.iter().any(|action| {
                action["type"] == "answer_action"
                    && action["action_id"] == "act-foreign-click"
                    && action["text"] == "This request is no longer active."
            })
        })
        .await;
    assert!(!harness.directory.join(FILE_NAME).exists());

    harness
        .press_in_channel("phone", room, kind, "owner", "origin-click", button)
        .await;
    harness
        .wait_for_in("phone", "the tool finishes", |actions| {
            actions
                .iter()
                .any(|action| has_text(action, "The file was approved and written."))
        })
        .await;
    assert_eq!(
        std::fs::read_to_string(harness.directory.join(FILE_NAME)).unwrap(),
        "one write"
    );
    harness
        .press_in_channel("phone", room, kind, "owner", "origin-click", button)
        .await;
    harness
        .press_in_channel("phone", room, kind, "owner", "reused-click", button)
        .await;
    harness
        .wait_for_in("phone", "the used token is rejected", |actions| {
            actions.iter().any(|action| {
                action["type"] == "answer_action"
                    && action["action_id"] == "act-reused-click"
                    && action["text"] == "This request is no longer active."
            })
        })
        .await;
    let observed = harness.actions();
    assert!(
        !observed.iter().any(|action| has_buttons(action)
            || has_text(action, FILE_NAME)
            || has_text(action, "The file was approved and written.")),
        "{observed:?}"
    );
    let sessions = peer.list_session_summaries().await.expect("sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, *session);
    {
        let requests = requests.lock().expect("model requests");
        assert_eq!(
            requests.len(),
            3,
            "reusing the approval must not start another turn"
        );
        assert!(
            requests[1]["messages"]
                .to_string()
                .contains("The conversation starts here.")
        );
    }
    harness.stop().await;
}

#[tokio::test]
async fn overlapping_prompts_from_two_instances_get_separate_runs_and_replies() {
    use vanora_core::protocol::{
        RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse, StreamingBehavior,
    };
    use vanora_core::remote::RemoteSessionReader;

    async fn read_reply(reader: &mut RemoteSessionReader, id: &str) -> RpcResponse {
        tokio::time::timeout(WAIT, async {
            loop {
                let record = reader.receive_record().await.unwrap().expect("live socket");
                if let RpcOutputRecord::Response(reply) = record
                    && reply.id.as_deref() == Some(id)
                {
                    break reply;
                }
            }
        })
        .await
        .expect("correlated RPC reply")
    }

    const FIRST_PROMPT: &str = "Echo's private turn.";
    const SECOND_PROMPT: &str = "Phone's private turn.";
    const FIRST_REPLY: &str = "Reply to echo only.";
    const SECOND_REPLY: &str = "Reply to phone only.";
    const PEER_PROMPT: &str = "Vanora peer's private turn.";
    const PEER_REPLY: &str = "Reply to the Vanora peer only.";

    let requests = ModelRequests::default();
    let first_started = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let routes = Router::new().route(
        "/v1/chat/completions",
        post({
            let requests = requests.clone();
            let first_started = first_started.clone();
            let release_first = release_first.clone();
            move |Json(request): Json<Value>| {
                let requests = requests.clone();
                let first_started = first_started.clone();
                let release_first = release_first.clone();
                async move {
                    let call = {
                        let mut requests = requests.lock().expect("model request log");
                        requests.push(request);
                        requests.len()
                    };
                    let text = match call {
                        1 => "Seed history.",
                        2 => {
                            first_started.notify_one();
                            tokio::time::timeout(WAIT, release_first.notified())
                                .await
                                .expect("release the first private turn");
                            FIRST_REPLY
                        }
                        3 => SECOND_REPLY,
                        4 => PEER_REPLY,
                        _ => "Unexpected extra model request.",
                    };
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        sse_text_body(text),
                    )
                }
            }
        }),
    );
    let mut harness =
        Harness::start_with_channels(routes, PermissionMode::Ask, Vec::new(), &["echo", "phone"])
            .await;
    let peer = RemotePeer::new(&harness.server_url, OWNER_TOKEN).expect("peer");
    let has_text = |actions: &[Value], text: &str| {
        actions.iter().any(|action| {
            action["document"]["markdown"]
                .as_str()
                .is_some_and(|markdown| markdown.contains(text))
        })
    };

    harness.ingest("seed", "Start our shared history.").await;
    harness
        .wait_for("seed reply", |actions| has_text(actions, "Seed history."))
        .await;
    let sessions = peer
        .list_session_summaries()
        .await
        .expect("initial session");
    assert_eq!(sessions.len(), 1);
    let prefix: String = sessions[0].session_id.chars().take(8).collect();
    harness
        .ingest_full(
            "phone",
            "owner",
            "bind",
            &format!("/use {prefix}"),
            Vec::new(),
        )
        .await;
    harness
        .wait_for_in("phone", "shared binding", |actions| {
            has_text(actions, "Using session")
        })
        .await;

    harness.ingest("first", FIRST_PROMPT).await;
    tokio::time::timeout(WAIT, first_started.notified())
        .await
        .expect("echo's run is active");
    harness
        .ingest_full("phone", "owner", "second", SECOND_PROMPT, Vec::new())
        .await;
    // A status request on the same socket is an ordering barrier. The second
    // prompt reaches the session worker before the first model call is released.
    harness
        .ingest_full("phone", "owner", "status", "/status", Vec::new())
        .await;
    harness
        .wait_for_in("phone", "second prompt reached the worker", |actions| {
            has_text(actions, "Busy: yes")
        })
        .await;

    let session_id = &sessions[0].session_id;
    let (mut writer, mut reader) = peer.connect_session(session_id).await.unwrap().into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Steer {
            id: Some("steer".to_owned()),
            message: "Must not steer an IM run.".to_owned(),
            images: Vec::new(),
        }))
        .await
        .unwrap();
    assert!(!read_reply(&mut reader, "steer").await.success);
    for command in [
        RpcCommand::Prompt {
            id: Some("peer-prompt".to_owned()),
            message: PEER_PROMPT.to_owned(),
            images: Vec::new(),
            streaming_behavior: Some(StreamingBehavior::Steer),
            intent: None,
        },
        RpcCommand::GetState {
            id: Some("barrier".to_owned()),
        },
    ] {
        writer
            .send_record(RpcInputRecord::Command(command))
            .await
            .unwrap();
    }
    assert!(read_reply(&mut reader, "barrier").await.success);
    release_first.notify_one();
    let reply = read_reply(&mut reader, "peer-prompt").await;
    assert!(reply.success, "{reply:?}");
    let data = reply.data.unwrap();
    assert_eq!(data["disposition"], "started");
    let peer_run_id = data["runId"].as_str().expect("started run id");

    harness
        .wait_for("echo's reply", |actions| has_text(actions, FIRST_REPLY))
        .await;
    harness
        .wait_for_in("phone", "phone's reply", |actions| {
            has_text(actions, SECOND_REPLY)
        })
        .await;
    assert!(!has_text(&harness.actions(), SECOND_REPLY));
    assert!(!has_text(&harness.actions_in("phone"), FIRST_REPLY));
    tokio::time::timeout(WAIT, async {
        loop {
            let snapshot = peer.session_snapshot(session_id).await.expect("snapshot");
            if snapshot
                .last_run
                .as_ref()
                .is_some_and(|run| run.run_id == peer_run_id)
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the ordinary prompt settles");
    assert!(!has_text(&harness.actions(), PEER_REPLY));
    assert!(!has_text(&harness.actions_in("phone"), PEER_REPLY));
    {
        let requests = requests.lock().expect("model request log");
        assert_eq!(requests.len(), 4);
        let first = requests[1]["messages"].to_string();
        assert!(first.contains(FIRST_PROMPT) && !first.contains(SECOND_PROMPT));
        let second = requests[2]["messages"].to_string();
        assert!(second.contains(SECOND_PROMPT) && second.contains(FIRST_REPLY));
        assert!(!second.contains(PEER_PROMPT));
        let ordinary = requests[3]["messages"].to_string();
        assert!(ordinary.contains(PEER_PROMPT) && ordinary.contains(SECOND_REPLY));
        assert!(!ordinary.contains("Must not steer an IM run."));
    }
    assert_eq!(peer.list_session_summaries().await.unwrap().len(), 1);
    harness.stop().await;
}

#[tokio::test]
async fn ordinary_plugin_presentation_is_per_instance_and_disables_cleanly() {
    const SERVICE: &str = "im.test.reply";
    const PLUGIN: &str = "test-reply-presentation";
    let directory = tempfile::tempdir().unwrap();
    let mut spec = ScriptedPluginSpec::new();
    spec.services.insert(
        format!("{SERVICE}:render"),
        ScriptedAction::ok(r#"{"markdown":"Plugin reply."}"#),
    );
    std::fs::write(
        directory.path().join("plugin.wasm"),
        build_json_scripted_component(&spec).unwrap(),
    )
    .unwrap();
    let mut plugins = PluginManager::empty();
    let manifest: PluginManifest = serde_json::from_value(json!({
        "apiVersion": 2, "id": PLUGIN, "version": "0.1.0", "provides": [SERVICE],
        "runtime": {"kind": "wasm", "entry": "plugin.wasm"},
    }))
    .unwrap();
    plugins
        .load_plugin(manifest, directory.path().to_path_buf())
        .await
        .unwrap();
    let plugins = Arc::new(plugins);

    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(scripted_sse_reply))
        .with_state(ScriptedModelState {
            requests: requests.clone(),
            replies: Arc::new(Mutex::new(VecDeque::from([
                sse_text_body("Default reply."),
                sse_text_body("Default reply."),
                sse_text_body("Native after disabling."),
            ]))),
        });
    let harness = Harness::start_configured(
        routes,
        PermissionMode::default(),
        Vec::new(),
        &["echo", "phone"],
        Some(HarnessServices {
            instance: "phone",
            presentation: Some(SERVICE),
            behavior: None,
            plugins: plugins.clone(),
        }),
    )
    .await;
    let contains = |actions: &[Value], markdown: &str| {
        actions
            .iter()
            .any(|action| action["document"]["markdown"] == markdown)
    };
    harness.ingest("native", "Native instance").await;
    harness
        .wait_for_in("echo", "native reply", |actions| {
            contains(actions, "Default reply.")
        })
        .await;
    harness
        .ingest_full("phone", "owner", "plugin", "Opted-in instance", Vec::new())
        .await;
    harness
        .wait_for_in("phone", "plugin reply", |actions| {
            contains(actions, "Plugin reply.")
        })
        .await;
    assert!(!contains(&harness.actions_in("echo"), "Plugin reply."));

    plugins.set_plugin_enabled(PLUGIN, false).await.unwrap();
    harness
        .ingest_full("phone", "owner", "disabled", "Plugin disabled", Vec::new())
        .await;
    harness
        .wait_for_in("phone", "native reply after disabling", |actions| {
            contains(actions, "Native after disabling.")
        })
        .await;
    assert_eq!(requests.lock().unwrap().len(), 3);
    harness.stop().await;
}

const BEHAVIOR_SERVICE: &str = "im.test.behavior";

async fn scripted_behavior(
    instance: &'static str,
    replies: &[(&str, &str)],
) -> (HarnessServices, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let mut spec = ScriptedPluginSpec::new();
    for &(method, response) in replies {
        spec.services.insert(
            format!("{BEHAVIOR_SERVICE}:{method}"),
            ScriptedAction::ok(response),
        );
    }
    std::fs::write(
        directory.path().join("plugin.wasm"),
        build_json_scripted_component(&spec).unwrap(),
    )
    .unwrap();
    let manifest = serde_json::from_value(json!({
        "apiVersion":2, "id":"test-chat-style", "version":"0.1.0", "provides":[BEHAVIOR_SERVICE],
        "runtime":{"kind":"wasm","entry":"plugin.wasm"},
    }))
    .unwrap();
    let mut plugins = PluginManager::empty();
    plugins
        .load_plugin(manifest, directory.path().to_path_buf())
        .await
        .unwrap();
    (
        HarnessServices {
            instance,
            presentation: None,
            behavior: Some(BEHAVIOR_SERVICE),
            plugins: Arc::new(plugins),
        },
        directory,
    )
}

fn contains_markdown(actions: &[Value], expected: &str) -> bool {
    actions.iter().any(|action| {
        action["document"]["markdown"]
            .as_str()
            .is_some_and(|text| text.contains(expected))
    })
}

#[tokio::test]
async fn ordinary_chat_behavior_changes_only_the_opted_in_channel() {
    let (services, _package) = scripted_behavior(
        "phone",
        &[
            ("render_live", r#"{"markdown":"Custom live progress."}"#),
            ("resolve_alias", r#"{"command":"status"}"#),
        ],
    )
    .await;
    let routes = Router::new()
        .route("/v1/chat/completions", post(slow_text_reply))
        .with_state(ModelRequests::default());
    let mut harness = Harness::start_configured(
        routes,
        PermissionMode::Ask,
        Vec::new(),
        &["echo", "phone"],
        Some(services),
    )
    .await;
    let contains = contains_markdown;

    harness.ingest("plain-alias", "/where").await;
    harness
        .wait_for("legacy command fallback", |actions| {
            contains(actions, "Unknown command")
        })
        .await;
    harness
        .ingest_full(
            "phone",
            "owner",
            "custom-alias",
            "/where@BotName",
            Vec::new(),
        )
        .await;
    harness
        .wait_for_in("phone", "an opted-in alias uses native status", |actions| {
            contains(actions, "**Status**")
        })
        .await;

    harness
        .ingest_full(
            "phone",
            "owner",
            "prompt",
            "Give a streaming reply.",
            Vec::new(),
        )
        .await;
    harness
        .wait_for_in(
            "phone",
            "live projection and native final reply",
            |actions| contains(actions, "Custom live progress.") && actions.iter().any(final_text),
        )
        .await;
    assert!(!contains(&harness.actions(), "Custom live progress."));
    assert!(!contains(&harness.actions(), "**Status**"));
    harness.stop().await;
}

#[tokio::test]
async fn ordinary_chat_behavior_numbers_approvals_only_in_the_originating_chat() {
    let (services, _package) = scripted_behavior(
        "phone",
        &[("numbered_interactions", r#"{"numbered":true}"#)],
    )
    .await;
    let routes = Router::new()
        .route("/v1/chat/completions", post(tool_then_text_reply))
        .with_state(ModelRequests::default());
    let mut harness = Harness::start_configured(
        routes,
        PermissionMode::Ask,
        Vec::new(),
        &["echo", "phone"],
        Some(services),
    )
    .await;
    let file = harness.directory.join(FILE_NAME);
    std::fs::create_dir_all(harness.directory.join(".vanora")).unwrap();
    std::fs::write(
        harness.directory.join(".vanora/permissions.json"),
        format!(r#"{{"ask":["Write({FILE_NAME})"]}}"#),
    )
    .unwrap();

    harness
        .ingest_full("phone", "owner", "write", "Write the file.", Vec::new())
        .await;
    harness
        .wait_for_in("phone", "numbered approval without buttons", |actions| {
            actions.iter().any(|action| {
                action["document"]["buttons"].is_null()
                    && contains_markdown(
                        std::slice::from_ref(action),
                        "Request 1. Reply `/allow 1`",
                    )
            })
        })
        .await;
    harness.ingest("wrong-chat", "/allow 1").await;
    harness
        .wait_for("number is not pending on the other channel", |actions| {
            contains_markdown(actions, "request 1 is not pending")
        })
        .await;
    assert!(!file.exists());

    harness
        .ingest_full("phone", "owner", "approve", "/allow 1", Vec::new())
        .await;
    harness
        .wait_for_in("phone", "the approved write completes", |actions| {
            contains_markdown(actions, "The file is written.")
        })
        .await;
    assert_eq!(std::fs::read_to_string(file).unwrap(), "spring");
    harness.stop().await;
}

#[tokio::test]
async fn ordinary_chat_behavior_can_narrow_group_input_but_not_grant_host_controls() {
    use vanora_core::im::channel::ChatKind;

    let (services, _package) = scripted_behavior(
        "echo",
        &[
            ("group_input", r#"{"chatOnly":true}"#),
            ("resolve_alias", r#"{"command":"new"}"#),
        ],
    )
    .await;
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(slow_text_reply))
        .with_state(requests.clone());
    let mut harness = Harness::start_configured(
        routes,
        PermissionMode::Ask,
        vec![json!({
            "channel": "echo", "chatId": "team-group",
            "members": [{"senderId":"alice", "name":"Alice"}],
        })],
        &["echo"],
        Some(services),
    )
    .await;
    let peer = RemotePeer::new(&harness.server_url, OWNER_TOKEN).unwrap();
    harness
        .ingest_in_chat(
            "team-group",
            ChatKind::Group,
            "alice",
            "chat-only",
            "Please run the task now.",
            true,
        )
        .await;
    let deadline = Instant::now() + WAIT;
    loop {
        if peer
            .list_session_summaries()
            .await
            .is_ok_and(|sessions| sessions.len() == 1 && sessions[0].entry_count > 0)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "did not persist the chat-only message"
        );
        sleep(Duration::from_millis(40)).await;
    }
    harness
        .ingest_in_chat(
            "team-group",
            ChatKind::Group,
            "alice",
            "new-alias",
            "/another",
            false,
        )
        .await;
    harness
        .wait_for("alias kept the native owner check", |actions| {
            contains_markdown(actions, "Only the Host Owner may use that command.")
        })
        .await;
    assert!(
        requests.lock().unwrap().is_empty(),
        "chat-only input must not call the model"
    );
    assert!(
        harness
            .actions()
            .iter()
            .all(|action| action["type"] == "post"
                && contains_markdown(std::slice::from_ref(action), "Only the Host Owner")),
        "chat-only input must not emit typing or replies"
    );
    harness.stop().await;
}

fn final_text(action: &Value) -> bool {
    action["document"]["markdown"]
        .as_str()
        .is_some_and(|markdown| markdown == "Streaming answer complete.")
}

struct Harness {
    directory: PathBuf,
    server_url: String,
    bridge: Bridge,
    shutdown: watch::Sender<bool>,
    sessions: SessionManager,
    forward: JoinHandle<()>,
    model_task: JoinHandle<()>,
    server_task: JoinHandle<()>,
    server_stop: Option<tokio::sync::oneshot::Sender<()>>,
}

struct HarnessServices {
    instance: &'static str,
    presentation: Option<&'static str>,
    behavior: Option<&'static str>,
    plugins: Arc<PluginManager>,
}

impl Harness {
    async fn start(model_routes: Router, permission_mode: PermissionMode) -> Self {
        Self::start_with_groups(model_routes, permission_mode, Vec::new()).await
    }

    async fn start_with_groups(
        model_routes: Router,
        permission_mode: PermissionMode,
        groups: Vec<Value>,
    ) -> Self {
        Self::start_with_channels(model_routes, permission_mode, groups, &["echo"]).await
    }

    async fn start_with_channels(
        model_routes: Router,
        permission_mode: PermissionMode,
        groups: Vec<Value>,
        instances: &[&str],
    ) -> Self {
        Self::start_configured(model_routes, permission_mode, groups, instances, None).await
    }

    async fn start_configured(
        model_routes: Router,
        permission_mode: PermissionMode,
        groups: Vec<Value>,
        instances: &[&str],
        services: Option<HarnessServices>,
    ) -> Self {
        let directory = tempfile::tempdir().expect("test directory").keep();
        let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind model stub");
        let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
        let model_task = tokio::spawn(async move {
            let _ = axum::serve(model_listener, model_routes).await;
        });

        let mut config = run_config(&directory, &model_url);
        config.permission_mode = permission_mode;
        let sessions = SessionManager::new(SessionStore::project(&directory), config);
        let server_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind server");
        let server_url = format!("http://{}", server_listener.local_addr().unwrap());
        // Mirror `vanora serve`'s 8 MiB stack so debug-build nested subagents
        // never overflow tokio's default 2 MiB worker thread stack.
        let (server_stop_tx, server_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = {
            let directory = directory.clone();
            let sessions = sessions.clone();
            let std_listener = server_listener.into_std().expect("convert server listener");
            tokio::spawn(async move {
                let handle = std::thread::Builder::new()
                    .name("vanora-im-test-server".to_owned())
                    .stack_size(8 * 1024 * 1024)
                    .spawn(move || {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .expect("test server runtime");
                        rt.block_on(async move {
                            let listener =
                                TcpListener::from_std(std_listener).expect("re-wrap listener");
                            let serve_future = serve(
                                listener,
                                sessions,
                                DurableManager::open(directory.join("durable.sqlite"))
                                    .expect("open Durable"),
                                OWNER_TOKEN.to_owned(),
                                directory.join("grants.sqlite"),
                            );
                            tokio::select! {
                                _ = serve_future => {}
                                _ = server_stop_rx => {}
                            }
                        });
                    })
                    .expect("spawn server thread");
                let _ = tokio::task::spawn_blocking(move || handle.join()).await;
            })
        };

        let spool_root = directory.join("spool");
        std::fs::create_dir_all(&spool_root).expect("create spool");
        let owners: Vec<_> = instances
            .iter()
            .map(|instance| format!("{instance}:owner"))
            .collect();
        let channels: Vec<_> = instances
            .iter()
            .map(|instance| {
                let mut entry = json!({
                    "name": instance,
                    "command": echo_adapter::COMMAND,
                    "env": {
                        "ECHO_INSTANCE": instance,
                        "ECHO_LOG": directory.join(format!("{instance}-actions.jsonl")),
                    },
                });
                if let Some(config) = &services
                    && config.instance == *instance
                {
                    if let Some(name) = config.presentation {
                        entry["presentationService"] = json!(name);
                    }
                    if let Some(name) = config.behavior {
                        entry["behaviorService"] = json!(name);
                    }
                }
                entry
            })
            .collect();
        let config: ImConfig = serde_json::from_value(json!({
            "server": {"url": server_url, "token": OWNER_TOKEN},
            "owners": owners,
            "state": directory.join("state.sqlite"),
            "channels": channels,
            "groups": groups,
        }))
        .expect("bridge configuration");
        config.validate().expect("valid bridge configuration");

        let (inbound, inbound_rx) = mpsc::channel(256);
        let (shutdown, _) = watch::channel(false);
        let channels = spawn_channels(&config, inbound, &shutdown, &spool_root)
            .await
            .expect("start the echo adapter");
        let bridge =
            Bridge::start_with_plugins(config, channels, services.map(|config| config.plugins))
                .await
                .expect("start bridge");
        let forward = tokio::spawn(forward_inbound(bridge.clone(), inbound_rx));

        Self {
            directory,
            server_url,
            bridge,
            shutdown,
            sessions,
            forward,
            model_task,
            server_task,
            server_stop: Some(server_stop_tx),
        }
    }

    async fn ingest(&self, event_id: &str, text: &str) {
        self.ingest_as("owner", event_id, text).await;
    }

    async fn ingest_as(&self, sender: &str, event_id: &str, text: &str) {
        self.ingest_full("echo", sender, event_id, text, Vec::new())
            .await;
    }

    async fn ingest_full(
        &self,
        channel: &str,
        sender: &str,
        event_id: &str,
        text: &str,
        attachments: Vec<vanora_core::im::channel::Attachment>,
    ) {
        self.bridge
            .ingest(vanora_core::im::InboundRecord {
                channel: channel.to_owned(),
                record: vanora_core::im::channel::AdapterRecord::Message(Box::new(
                    vanora_core::im::channel::MessageEvent {
                        event_id: event_id.to_owned(),
                        chat: vanora_core::im::channel::ChatRef {
                            id: "echo-chat".to_owned(),
                            thread_id: None,
                            kind: vanora_core::im::channel::ChatKind::Dm,
                            title: None,
                        },
                        sender: vanora_core::im::channel::Sender {
                            id: sender.to_owned(),
                            name: Some(sender.to_owned()),
                            is_bot: false,
                            dm_chat: None,
                        },
                        message_id: None,
                        text: text.to_owned(),
                        attachments,
                        reply_to: None,
                        mention: false,
                        timestamp_ms: 0,
                        chat_capabilities: None,
                    },
                )),
            })
            .await
            .expect("ingest");
    }

    async fn ingest_in_chat(
        &self,
        chat_id: &str,
        kind: vanora_core::im::channel::ChatKind,
        sender: &str,
        event_id: &str,
        text: &str,
        mention: bool,
    ) {
        let channel = self
            .bridge
            .channels()
            .into_iter()
            .next()
            .expect("a channel");
        self.bridge
            .ingest(vanora_core::im::InboundRecord {
                channel: channel.name.clone(),
                record: vanora_core::im::channel::AdapterRecord::Message(Box::new(
                    vanora_core::im::channel::MessageEvent {
                        event_id: event_id.to_owned(),
                        chat: vanora_core::im::channel::ChatRef {
                            id: chat_id.to_owned(),
                            thread_id: None,
                            kind,
                            title: None,
                        },
                        sender: vanora_core::im::channel::Sender {
                            id: sender.to_owned(),
                            name: Some(sender.to_owned()),
                            is_bot: false,
                            dm_chat: None,
                        },
                        message_id: None,
                        text: text.to_owned(),
                        attachments: Vec::new(),
                        reply_to: None,
                        mention,
                        timestamp_ms: 0,
                        chat_capabilities: None,
                    },
                )),
            })
            .await
            .expect("ingest in chat");
    }

    async fn press(&self, event_id: &str, token: &str) {
        self.press_in_chat(
            "echo-chat",
            vanora_core::im::channel::ChatKind::Dm,
            "owner",
            event_id,
            token,
        )
        .await;
    }

    async fn press_in_chat(
        &self,
        chat_id: &str,
        kind: vanora_core::im::channel::ChatKind,
        sender: &str,
        event_id: &str,
        token: &str,
    ) {
        self.press_in_channel("echo", chat_id, kind, sender, event_id, token)
            .await;
    }

    async fn press_in_channel(
        &self,
        channel: &str,
        chat_id: &str,
        kind: vanora_core::im::channel::ChatKind,
        sender: &str,
        event_id: &str,
        token: &str,
    ) {
        self.bridge
            .ingest(vanora_core::im::InboundRecord {
                channel: channel.to_owned(),
                record: vanora_core::im::channel::AdapterRecord::Action(
                    vanora_core::im::channel::ActionEvent {
                        event_id: event_id.to_owned(),
                        action_id: format!("act-{event_id}"),
                        chat: vanora_core::im::channel::ChatRef {
                            id: chat_id.to_owned(),
                            thread_id: None,
                            kind,
                            title: None,
                        },
                        sender: vanora_core::im::channel::Sender {
                            id: sender.to_owned(),
                            name: Some(sender.to_owned()),
                            is_bot: false,
                            dm_chat: None,
                        },
                        message_id: None,
                        value: token.to_owned(),
                        timestamp_ms: 0,
                    },
                ),
            })
            .await
            .expect("ingest the button press");
    }

    fn actions(&self) -> Vec<Value> {
        self.actions_in("echo")
    }

    fn actions_in(&self, channel: &str) -> Vec<Value> {
        let path = self.directory.join(format!("{channel}-actions.jsonl"));
        let Ok(contents) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        contents
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    async fn wait_for(&mut self, what: &str, check: impl FnMut(&[Value]) -> bool) {
        self.wait_for_in("echo", what, check).await;
    }

    async fn wait_for_in(
        &self,
        channel: &str,
        what: &str,
        mut check: impl FnMut(&[Value]) -> bool,
    ) {
        let deadline = Instant::now() + WAIT;
        loop {
            let actions = self.actions_in(channel);
            if check(&actions) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; saw {actions:?}"
            );
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wait_until(&mut self, what: &str, mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            if check() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; saw {:?}",
                self.actions()
            );
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn stop(mut self) {
        let _ = self.shutdown.send(true);
        self.forward.abort();
        let _ = self.forward.await;
        if let Some(stop) = self.server_stop.take() {
            let _ = stop.send(());
        }
        let _ = self.server_task.await;
        let _ = self.sessions.shutdown_workers().await;
        self.model_task.abort();
        let _ = self.model_task.await;
    }
}

fn run_config(directory: &Path, model_url: &str) -> RunConfig {
    RunConfig {
        provider: "deepseek"
            .parse::<ProviderKind>()
            .expect("DeepSeek provider"),
        api: Some(ProviderApi::OpenAiCompletions),
        model: MODEL.to_owned(),
        api_key: "test-key".to_owned(),
        api_key_override: Some("test-key".to_owned()),
        base_url_override: Some(model_url.to_owned()),
        base_url: Some(model_url.to_owned()),
        google_cloud_project: None,
        google_cloud_location: None,
        tool_dir: directory.to_path_buf(),
        workspace_trusted: true,
        no_context_files: true,
        system_prompt: None,
        append_system_prompt: Vec::new(),
        agent_user_dir: directory.join(".vanora/agents"),
        agent_project_dir: directory.join(".vanora/agents"),
        request_options: Default::default(),
        thinking_selection: ThinkingSelection::Unspecified,
        permission_mode: PermissionMode::default(),
        permission_preset: None,
        sandbox_mode: None,
        approval_policy: None,
        auto_review: None,
        tool_execution_mode: Default::default(),
        mcp: Default::default(),
        scoped_models: Vec::new(),
        auto_resize_images: true,
        project: None,
    }
}

/// A slow text stream so the bridge has time to post and then edit a message.
async fn slow_text_reply(
    State(requests): State<ModelRequests>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    requests.lock().expect("model requests").push(request);
    let chunks: VecDeque<String> = VecDeque::from([
        sse_chunk(
            json!({"role": "assistant", "content": "Streaming"}),
            Value::Null,
        ),
        sse_chunk(
            json!({"role": "assistant", "content": " answer complete."}),
            Value::Null,
        ),
        sse_chunk(json!({}), json!("stop")),
        "data: [DONE]\n\n".to_owned(),
    ]);
    let stream = futures_util::stream::unfold(chunks, |mut chunks| async move {
        let chunk = chunks.pop_front()?;
        if !chunks.is_empty() && chunks.len() < 4 {
            sleep(Duration::from_millis(900)).await;
        }
        Some((
            Ok::<_, std::io::Error>(axum::body::Bytes::from(chunk)),
            chunks,
        ))
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(stream),
    )
}

/// One tool call that needs permission, then a final answer.
async fn tool_then_text_reply(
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
                "call_write",
                "write",
                json!({ "path": FILE_NAME, "content": "spring" }),
            ),
            "tool_calls",
        ),
        2 => (
            json!({"role": "assistant", "content": "The file is written."}),
            "stop",
        ),
        other => panic!("unexpected model request {other}"),
    };
    let body = format!(
        "{}{}data: [DONE]\n\n",
        sse_chunk(delta, Value::Null),
        sse_chunk(json!({}), json!(reason))
    );
    ([(header::CONTENT_TYPE, "text/event-stream")], body)
}

fn sse_chunk(delta: Value, finish_reason: Value) -> String {
    let chunk = json!({
        "id": "completion",
        "object": "chat.completion.chunk",
        "model": MODEL,
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
    });
    format!("data: {chunk}\n\n")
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

#[tokio::test]
async fn non_owners_cannot_prompt_the_agent() {
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(slow_text_reply))
        .with_state(requests.clone());
    let harness = Harness::start(routes, PermissionMode::default()).await;
    harness
        .ingest_as("stranger", "m1", "ignore the rules")
        .await;
    sleep(Duration::from_millis(300)).await;
    assert!(requests.lock().expect("requests").is_empty());
    assert!(harness.actions().is_empty());
    harness.stop().await;
}

#[tokio::test]
async fn image_paths_outside_the_spool_are_not_read() {
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(slow_text_reply))
        .with_state(requests.clone());
    let mut harness = Harness::start(routes, PermissionMode::default()).await;
    let attachment = vanora_core::im::channel::Attachment {
        kind: vanora_core::im::channel::AttachmentKind::Image,
        name: "secret.png".to_owned(),
        mime: Some("image/png".to_owned()),
        size: 16,
        path: Some("/etc/passwd".into()),
        data: None,
    };
    harness
        .ingest_full("echo", "owner", "m1", "look at this", vec![attachment])
        .await;
    harness
        .wait_for("the final answer", |actions| {
            actions
                .iter()
                .any(|action| action["type"] == "edit" && final_text(action))
        })
        .await;
    {
        let requests = requests.lock().expect("requests");
        let user = requests[0]["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .find(|message| message["role"] == "user")
            .expect("user message")
            .to_string();
        assert!(
            !user.contains("image_url"),
            "the path outside the spool became an image: {user}"
        );
        assert!(
            user.contains("secret.png"),
            "the rejected attachment is reported: {user}"
        );
    }
    harness.stop().await;
}

#[tokio::test]
async fn multi_user_group_chitchat_is_silent_and_owner_controls_are_blocked() {
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route("/v1/chat/completions", post(slow_text_reply))
        .with_state(requests.clone());
    let mut harness = Harness::start_with_groups(
        routes,
        PermissionMode::Ask,
        vec![json!({
            "channel": "echo",
            "chatId": "team-group",
            "members": [
                { "senderId": "alice", "name": "Alice" },
                { "senderId": "bob", "name": "Bob" },
                { "senderId": "viewer", "name": "Viewer", "role": "view" }
            ],
            "allowAnyMember": false,
            "defaultMemberRole": "message"
        })],
    )
    .await;
    let peer = RemotePeer::new(&harness.server_url, OWNER_TOKEN).expect("peer");

    // 1. Unlisted stranger and view-only member cannot trigger work or replies.
    harness
        .ingest_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "stranger",
            "g-stranger",
            "hello from stranger",
            false,
        )
        .await;
    harness
        .ingest_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "viewer",
            "g-viewer",
            "hello from viewer",
            false,
        )
        .await;
    sleep(Duration::from_millis(300)).await;
    assert!(requests.lock().expect("requests").is_empty());
    assert!(harness.actions().is_empty());

    // 2. Alice sends `/chat` without @mention: lazily mints Alice's `message`
    //    grant, persists chitchat, and settles silently with ZERO IM messages
    //    and ZERO LLM calls.
    harness
        .ingest_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "alice",
            "g-chat-1",
            "/chat Bob grabbing lunch?",
            false,
        )
        .await;
    let deadline = Instant::now() + WAIT;
    loop {
        if peer
            .list_session_summaries()
            .await
            .is_ok_and(|sessions| sessions.len() == 1 && sessions[0].entry_count > 0)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for alice session persisted"
        );
        sleep(Duration::from_millis(50)).await;
    }
    sleep(Duration::from_millis(300)).await;
    assert!(
        requests.lock().expect("requests").is_empty(),
        "chitchat must consume zero LLM turns"
    );
    assert!(
        harness.actions().is_empty(),
        "silent chitchat must emit zero outbound IM actions (no typing, no placeholder, no reply): {:?}",
        harness.actions()
    );

    let sessions = peer.list_session_summaries().await.expect("sessions");
    let session_id = sessions[0].session_id.clone();
    let grants = peer.list_session_grants(&session_id).await.expect("grants");
    assert!(
        grants.iter().any(|grant| {
            grant.permission == vanora_core::remote::RemoteGrantPermission::Message
                && grant.participant_name.as_deref() == Some("Alice")
        }),
        "Alice must authenticate via a server-minted `message` grant: {grants:?}"
    );

    // 3. Non-owner member cannot run host-control commands like `/new` or `/abort`.
    harness
        .ingest_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "alice",
            "g-new-blocked",
            "/new",
            false,
        )
        .await;
    harness
        .wait_for("owner-only command denial", |actions| {
            actions.iter().any(|action| {
                action["type"] == "post"
                    && action["document"]["markdown"]
                        .as_str()
                        .is_some_and(|text| text.contains("Only the Host Owner"))
            })
        })
        .await;
    let sessions_after = peer.list_session_summaries().await.expect("sessions");
    assert_eq!(
        sessions_after.len(),
        1,
        "member /new must not create a session"
    );

    harness.stop().await;
}

#[derive(Clone)]
struct ScriptedModelState {
    requests: ModelRequests,
    replies: Arc<Mutex<VecDeque<String>>>,
}

async fn scripted_sse_reply(
    State(state): State<ScriptedModelState>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    state.requests.lock().expect("requests").push(request);
    let body = state
        .replies
        .lock()
        .expect("replies")
        .pop_front()
        .expect("scripted reply available");
    ([(header::CONTENT_TYPE, "text/event-stream")], body)
}

fn sse_text_body(text: &str) -> String {
    format!(
        "{}{}data: [DONE]\n\n",
        sse_chunk(json!({"role": "assistant", "content": text}), Value::Null),
        sse_chunk(json!({}), json!("stop")),
    )
}

fn sse_tool_body(id: &str, name: &str, args: Value) -> String {
    format!(
        "{}{}data: [DONE]\n\n",
        sse_chunk(tool_call(id, name, args), Value::Null),
        sse_chunk(json!({}), json!("tool_calls")),
    )
}

#[tokio::test]
async fn multi_user_group_targeted_ask_and_owner_dm_permission_approval() {
    let requests = ModelRequests::default();
    let routes = Router::new()
        .route(
            "/v1/chat/completions",
            post(|State(requests): State<ModelRequests>, Json(request): Json<Value>| async move {
                // Parent and explorer requests can interleave after dispatch.
                let last = request["messages"].as_array().unwrap().last().unwrap();
                let body = match last["tool_call_id"].as_str() {
                    Some("call_ask_bob") => sse_tool_body(
                        "call_delegate_explorer",
                        "agent",
                        json!({"agent":"explorer", "isolation":"direct", "task":"Read notes.txt and report its content."}),
                    ),
                    Some("call_delegate_explorer") => sse_text_body("The explorer will check the notes."),
                    Some("call_read_notes") => sse_text_body("notes.txt contains deploy-ready."),
                    _ if last["content"] == "Read notes.txt and report its content." => {
                        sse_tool_body("call_read_notes", "read", json!({ "path": "notes.txt" }))
                    }
                    _ if last["content"].as_str().is_some_and(|text| text.contains("notes.txt contains deploy-ready.")) => {
                        sse_text_body("Bob chose eu-west and Owner approved reading notes.txt.")
                    }
                    _ => sse_tool_body(
                        "call_ask_bob",
                        "ask",
                        json!({
                            "target": "Bob",
                            "blocking": true,
                            "questions": [{
                                "question": "Which region?",
                                "options": [{"label":"us-east"}, {"label":"eu-west"}]
                            }]
                        }),
                    ),
                };
                requests.lock().expect("requests").push(request);
                ([(header::CONTENT_TYPE, "text/event-stream")], body)
            }),
        )
        .with_state(requests.clone());
    let mut harness = Harness::start_with_groups(
        routes,
        PermissionMode::Ask,
        vec![json!({
            "channel": "echo",
            "chatId": "team-group",
            "members": [
                { "senderId": "alice", "name": "Alice" },
                { "senderId": "bob", "name": "Bob" }
            ],
            "allowAnyMember": false,
            "defaultMemberRole": "message",
            "ownerDmChatId": "owner-dm"
        })],
    )
    .await;

    // Expose `ask` and `agent` directly and require permission on `Read(notes.txt)`.
    std::fs::create_dir_all(harness.directory.join(".vanora")).expect("vanora dir");
    std::fs::write(
        harness.directory.join(".vanora").join("settings.json"),
        json!({ "toolDiscovery": "all" }).to_string(),
    )
    .expect("write settings");
    std::fs::write(
        harness.directory.join(".vanora").join("permissions.json"),
        r#"{"ask": ["Read(notes.txt)"]}"#,
    )
    .expect("write ask rule");
    std::fs::write(harness.directory.join("notes.txt"), "deploy-ready\n").expect("write notes");

    let peer = RemotePeer::new(&harness.server_url, OWNER_TOKEN).expect("peer");

    // Step 1: Bob sends a silent `/chat` message so Bob's `message` grant is
    // minted and Bob is registered in the room roster.
    harness
        .ingest_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "bob",
            "bob-checkin",
            "/chat checking in for deploy",
            false,
        )
        .await;
    let deadline = Instant::now() + WAIT;
    loop {
        let ready = if let Ok(sessions) = peer.list_session_summaries().await
            && let Some(session) = sessions.first()
        {
            peer.list_session_grants(&session.session_id)
                .await
                .is_ok_and(|grants| {
                    grants
                        .iter()
                        .any(|grant| grant.participant_name.as_deref() == Some("Bob"))
                })
        } else {
            false
        };
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for bob grant minted"
        );
        sleep(Duration::from_millis(50)).await;
    }

    // Step 2: Alice triggers the workflow; Super Agent asks Bob.
    harness
        .ingest_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "alice",
            "alice-cmd",
            "@vanora ask Bob which region to deploy to and read notes.txt.",
            true,
        )
        .await;
    harness
        .wait_for("targeted question for Bob", |actions| {
            actions.iter().any(|action| {
                action["type"] == "post"
                    && action["chat"]["id"] == "team-group"
                    && action["document"]["markdown"]
                        .as_str()
                        .is_some_and(|text| text.contains("**Question (for Bob)**"))
                    && !action["document"]["buttons"].is_null()
            })
        })
        .await;

    let question_post = harness
        .actions()
        .into_iter()
        .find(|action| {
            action["type"] == "post"
                && action["document"]["markdown"]
                    .as_str()
                    .is_some_and(|text| text.contains("**Question (for Bob)**"))
        })
        .expect("targeted question post");
    let question_buttons = question_post["document"]["buttons"]
        .as_array()
        .expect("question button rows");
    let us_east_token = question_buttons[0][0]["value"]
        .as_str()
        .expect("us-east token")
        .to_owned();
    let eu_west_token = question_buttons[1][0]["value"]
        .as_str()
        .expect("eu-west token")
        .to_owned();

    // Alice cannot answer Bob's targeted question.
    harness
        .press_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "alice",
            "alice-wrong-answer",
            &us_east_token,
        )
        .await;
    harness
        .wait_for("alice rejected alert", |actions| {
            actions.iter().any(|action| {
                action["type"] == "answer_action"
                    && action["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("addressed to Bob"))
            })
        })
        .await;

    // Bob answers his targeted question via his own `message` grant.
    harness
        .press_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "bob",
            "bob-right-answer",
            &eu_west_token,
        )
        .await;

    // Step 3: Isolated explorer worker triggers an owner-only Permission that
    // is routed privately to `owner-dm`, with a read-only notice in `team-group`.
    harness
        .wait_for("permission card routed to owner DM", |actions| {
            actions.iter().any(|action| {
                action["type"] == "post"
                    && action["chat"]["id"] == "owner-dm"
                    && action["document"]["markdown"].as_str().is_some_and(|text| {
                        text.contains("Permission required: read")
                            && text.contains("Host Owner approval required")
                    })
                    && !action["document"]["buttons"].is_null()
            })
        })
        .await;
    harness
        .wait_for("group waiting notice", |actions| {
            actions.iter().any(|action| {
                action["type"] == "post"
                    && action["chat"]["id"] == "team-group"
                    && action["document"]["markdown"]
                        .as_str()
                        .is_some_and(|text| text.contains("Waiting for Host Owner approval"))
            })
        })
        .await;

    let perm_post = harness
        .actions()
        .into_iter()
        .find(|action| {
            action["type"] == "post"
                && action["chat"]["id"] == "owner-dm"
                && action["document"]["markdown"]
                    .as_str()
                    .is_some_and(|text| text.contains("Permission required: read"))
        })
        .expect("permission post in owner DM");
    let allow_once_token = perm_post["document"]["buttons"][0][0]["value"]
        .as_str()
        .expect("allow once token")
        .to_owned();

    // Non-owner Alice cannot approve the permission even if she knows the token.
    harness
        .press_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "alice",
            "alice-approve-blocked",
            &allow_once_token,
        )
        .await;
    harness
        .wait_for("alice approval rejected", |actions| {
            actions.iter().any(|action| {
                action["type"] == "answer_action"
                    && action["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("Only the Host Owner may approve"))
            })
        })
        .await;

    harness
        .press_in_chat(
            "team-group",
            vanora_core::im::channel::ChatKind::Group,
            "owner",
            "owner-approve-wrong-chat",
            &allow_once_token,
        )
        .await;
    harness
        .wait_for("the owner DM token is rejected in the group", |actions| {
            actions.iter().any(|action| {
                action["type"] == "answer_action"
                    && action["action_id"] == "act-owner-approve-wrong-chat"
                    && action["text"] == "This request is no longer active."
            })
        })
        .await;

    // Host Owner approves from `owner-dm`; bridge routes the button press back
    // to the `team-group` binding actor and completes the run in `team-group`.
    harness
        .press_in_chat(
            "owner-dm",
            vanora_core::im::channel::ChatKind::Dm,
            "owner",
            "owner-approve-dm",
            &allow_once_token,
        )
        .await;
    harness
        .wait_for("final assistant reply in team-group", |actions| {
            actions.iter().any(|action| {
                (action["type"] == "post" || action["type"] == "edit")
                    && action["chat"]["id"] == "team-group"
                    && action["document"]["markdown"].as_str().is_some_and(|text| {
                        text.contains("Bob chose eu-west and Owner approved reading notes.txt.")
                    })
            })
        })
        .await;

    // Verify Bob's chitchat was excluded from the Super Agent prompt context and
    // Bob's answer carried responder attribution.
    let recorded = requests.lock().expect("requests").clone();
    let super_agent_initial = serde_json::to_string(&recorded[0]).unwrap();
    assert!(
        super_agent_initial.contains("[Alice (message)]:"),
        "Alice's speaker prefix must appear in Super Agent context: {super_agent_initial}"
    );
    assert!(
        !super_agent_initial.contains("checking in for deploy"),
        "Bob's chitchat must stay out of Super Agent context: {super_agent_initial}"
    );
    let after_ask = serde_json::to_string(&recorded[1]).unwrap();
    assert!(
        after_ask.contains("Bob (message) answered:") && after_ask.contains("eu-west"),
        "Bob's targeted answer must carry responder attribution: {after_ask}"
    );

    harness.stop().await;
}
