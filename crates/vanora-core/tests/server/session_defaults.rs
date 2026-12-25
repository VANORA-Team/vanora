use crate::common;

use std::{fs, net::Ipv4Addr, path::Path, time::Duration};

use common::test_config;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use vanora_core::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcResponse, RpcSessionState,
};
use vanora_core::remote::{RemotePeer, RemoteSessionReader, RemoteSessionWriter};
use vanora_core::runtime::{
    CodeModeMode, QueueMode, SessionDefaults, SessionStore, ThinkingSelection,
};
use vanora_core::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-session-defaults-token";
const CREATE_REQUEST: &str = "create-with-session-defaults";
const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn captures_startup_defaults_for_new_sessions_and_restores_session_settings() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let prompts = directory.path().join(".vanora/prompts");
    fs::create_dir_all(&prompts).expect("create project prompt directory");
    fs::write(prompts.join("review.md"), "Review the changes.").expect("write project template");
    let initial = SessionDefaults {
        steering_mode: QueueMode::All,
        follow_up_mode: QueueMode::All,
        auto_compaction_enabled: false,
        auto_retry_enabled: false,
        codemode_mode: CodeModeMode::On,
        codemode_inline_budget: None,
        ..SessionDefaults::default()
    };
    let mut updated = SessionDefaults {
        auto_retry_enabled: true,
        ultracode_enabled: true,
        ..initial
    };
    updated.steering_mode = initial.steering_mode;
    let restarted = SessionDefaults {
        steering_mode: QueueMode::OneAtATime,
        follow_up_mode: QueueMode::OneAtATime,
        auto_compaction_enabled: true,
        auto_retry_enabled: false,
        codemode_mode: CodeModeMode::On,
        codemode_inline_budget: None,
        ..SessionDefaults::default()
    };

    let server = TestServer::start(directory.path(), initial).await;
    let peer = server.peer();
    let ordinary = peer.create_session().await.expect("create session");
    let reserved = peer
        .create_session_with_request_id(CREATE_REQUEST)
        .await
        .expect("create session with stable request ID");
    assert_ne!(ordinary, reserved);
    for session_id in [&ordinary, &reserved] {
        assert_snapshot(&peer, session_id, initial).await;
        let mut socket = SessionSocket::connect(&peer, session_id).await;
        socket.assert_state(initial).await;
        let commands = socket
            .request(RpcCommand::GetCommands {
                id: Some("get-commands".into()),
            })
            .await
            .data
            .expect("get_commands data");
        assert_eq!(
            commands
                .pointer("/commands/0/name")
                .and_then(serde_json::Value::as_str),
            Some("review"),
            "missing project template on {session_id}"
        );
        socket.close().await;
    }
    let store = SessionStore::project(directory.path());
    assert!(store.list_session_ids().unwrap().is_empty());

    let mut socket = SessionSocket::connect(&peer, &ordinary).await;
    socket
        .request(RpcCommand::SetAutoRetry {
            id: Some("enable-retry".into()),
            enabled: true,
        })
        .await;
    socket
        .request(RpcCommand::SetUltracode {
            id: Some("enable-ultracode".into()),
            enabled: true,
        })
        .await;
    socket
        .request(RpcCommand::SetSteeringMode {
            id: Some("change-steering".into()),
            mode: RpcQueueMode::OneAtATime,
        })
        .await;
    socket
        .assert_state(SessionDefaults {
            steering_mode: QueueMode::OneAtATime,
            ..updated
        })
        .await;
    assert!(
        store.list_session_ids().unwrap().is_empty(),
        "settings alone do not save a draft"
    );
    socket.start_history().await;
    socket.close().await;
    let mut reserved_socket = SessionSocket::connect(&peer, &reserved).await;
    reserved_socket.start_history().await;
    reserved_socket.close().await;
    let saved = store.list_session_ids().unwrap();
    assert_eq!(saved.len(), 2);
    assert!(saved.contains(&ordinary.parse().unwrap()));
    assert!(saved.contains(&reserved.parse().unwrap()));
    server.stop().await;

    let server = TestServer::start(directory.path(), restarted).await;
    let peer = server.peer();
    assert_eq!(
        peer.create_session_with_request_id(CREATE_REQUEST)
            .await
            .expect("replay reserved create after restart"),
        reserved
    );
    let fresh = peer
        .create_session()
        .await
        .expect("create under new startup defaults");
    let fork = peer
        .fork_session(&ordinary, None, None)
        .await
        .expect("fork after runtime settings change");

    for (session_id, expected) in [
        (&ordinary, updated),
        (&reserved, initial),
        (&fresh, restarted),
        (&fork.session_id, updated),
    ] {
        assert_snapshot(&peer, session_id, expected).await;
        let mut socket = SessionSocket::connect(&peer, session_id).await;
        socket.assert_state(expected).await;
        socket.close().await;
    }
    server.stop().await;
}

async fn assert_snapshot(peer: &RemotePeer, session_id: &str, expected: SessionDefaults) {
    let snapshot = timeout(WAIT, peer.session_snapshot(session_id))
        .await
        .expect("HTTP snapshot timeout")
        .expect("read HTTP session snapshot");
    assert_eq!(snapshot.state.session_id.as_deref(), Some(session_id));
    assert_state(&snapshot.state, expected);
}

fn assert_state(state: &RpcSessionState, expected: SessionDefaults) {
    let rpc_mode = |mode| match mode {
        QueueMode::All => Some(RpcQueueMode::All),
        QueueMode::OneAtATime => Some(RpcQueueMode::OneAtATime),
    };
    assert_eq!(state.steering_mode, rpc_mode(expected.steering_mode));
    assert_eq!(state.follow_up_mode, rpc_mode(expected.follow_up_mode));
    assert_eq!(
        state.auto_compaction_enabled,
        expected.auto_compaction_enabled
    );
    assert_eq!(state.auto_retry_enabled, expected.auto_retry_enabled);
    assert_eq!(state.ultracode_enabled, expected.ultracode_enabled);
    // An attached queue reports an empty queue as empty texts, never as
    // missing texts.
    assert_eq!(state.pending_steering, Some(Vec::new()));
    assert_eq!(state.pending_follow_up, Some(Vec::new()));
}

struct SessionSocket {
    writer: RemoteSessionWriter,
    reader: RemoteSessionReader,
}

impl SessionSocket {
    async fn connect(peer: &RemotePeer, session_id: &str) -> Self {
        let (writer, reader) = timeout(WAIT, peer.connect_session(session_id))
            .await
            .expect("WebSocket connection timeout")
            .expect("connect WebSocket")
            .into_parts();
        Self { writer, reader }
    }

    async fn assert_state(&mut self, expected: SessionDefaults) {
        let response = self
            .request(RpcCommand::GetState {
                id: Some("get-state".into()),
            })
            .await;
        let state = serde_json::from_value(response.data.expect("get_state data"))
            .expect("decode WebSocket session state");
        assert_state(&state, expected);
    }

    async fn request(&mut self, command: RpcCommand) -> RpcResponse {
        let id = command.id().expect("command ID").to_owned();
        let name = command.command_name();
        timeout(WAIT, async {
            self.writer
                .send_record(RpcInputRecord::Command(command))
                .await
                .expect("send WebSocket command");
            loop {
                let record = self
                    .reader
                    .receive_record()
                    .await
                    .expect("read WebSocket record")
                    .expect("WebSocket closed without a response");
                if let RpcOutputRecord::Response(response) = record {
                    assert_eq!(response.id.as_deref(), Some(id.as_str()));
                    assert_eq!(response.command, name);
                    assert!(response.success, "{name} failed: {:?}", response.error);
                    return response;
                }
            }
        })
        .await
        .expect("WebSocket response timeout")
    }

    async fn start_history(&mut self) {
        self.request(RpcCommand::Prompt {
            id: Some("first-message".into()),
            message: "Save the current session settings with this first message.".into(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        })
        .await;
        timeout(WAIT, async {
            while let Some(record) = self.reader.receive_record().await.unwrap() {
                if let RpcOutputRecord::SessionEvent(event) = record
                    && event.event["type"] == "session_settled"
                {
                    return;
                }
            }
            panic!("WebSocket closed before the first turn settled");
        })
        .await
        .expect("the first turn settles after the fixture rejects the model request");
    }

    async fn close(mut self) {
        self.writer.close().await.expect("close WebSocket");
    }
}

struct TestServer {
    url: String,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl TestServer {
    async fn start(directory: &Path, defaults: SessionDefaults) -> Self {
        let directory = directory.to_path_buf();
        let (ready, address) = oneshot::channel();
        let (shutdown, stopping) = oneshot::channel();
        // Dropping the dedicated runtime releases the listener and database handles.
        let task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build server runtime")
                .block_on(async move {
                    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                        .await
                        .expect("bind model stub");
                    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
                    let model = tokio::spawn(async move {
                        let routes = axum::Router::new()
                            .fallback(|| async { axum::http::StatusCode::BAD_REQUEST });
                        axum::serve(model_listener, routes).await
                    });
                    let mut config =
                        test_config(&directory, "chat-latest", ThinkingSelection::Unspecified);
                    config.base_url = Some(model_url.clone());
                    config.base_url_override = Some(model_url);
                    let sessions = SessionManager::new(SessionStore::project(&directory), config)
                        .with_session_defaults(defaults);
                    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                        .await
                        .expect("bind server");
                    let url = format!("http://{}", listener.local_addr().expect("local address"));
                    let durable = DurableManager::open(directory.join("durable.sqlite"))
                        .expect("open Durable database");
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
                    model.abort();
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

    fn peer(&self) -> RemotePeer {
        RemotePeer::new(&self.url, OWNER_TOKEN).expect("build remote peer")
    }

    async fn stop(self) {
        self.shutdown.send(()).expect("stop server");
        timeout(WAIT, self.task)
            .await
            .expect("server shutdown timeout")
            .expect("join server runtime");
    }
}
