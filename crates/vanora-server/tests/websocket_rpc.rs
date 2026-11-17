#![cfg(unix)]

mod common;

use std::{collections::HashMap, net::Ipv4Addr, time::Duration};

use common::test_config;
use tokio::{net::TcpListener, time::timeout};
use vanora_client::{RemoteServerClient, RemoteSessionReader};
use vanora_core::{SessionStore, ThinkingSelection};
use vanora_protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse};
use vanora_server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-websocket-test-token";
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

async fn next_record(reader: &mut RemoteSessionReader) -> RpcOutputRecord {
    timeout(RESPONSE_TIMEOUT, reader.receive_record())
        .await
        .expect("timed out waiting for a WebSocket record")
        .expect("read WebSocket record")
        .expect("server closed WebSocket without a response")
}

async fn next_response(reader: &mut RemoteSessionReader) -> RpcResponse {
    loop {
        if let RpcOutputRecord::Response(reply) = next_record(reader).await {
            assert!(reply.success, "{} failed: {:?}", reply.command, reply.error);
            return reply;
        }
    }
}

#[tokio::test]
async fn websocket_can_read_and_abort_while_bash_and_its_duplicate_are_pending() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let sessions = SessionManager::new(
        SessionStore::project(directory.path()),
        test_config(
            directory.path(),
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    let session_id = sessions
        .create_session()
        .expect("create session")
        .session_id();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let address = listener.local_addr().expect("local address");
    let durable = DurableManager::open(directory.path().join("durable.sqlite"))
        .expect("open Durable database");
    let server = tokio::spawn(serve(
        listener,
        sessions.clone(),
        durable,
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let client = RemoteServerClient::new(&format!("http://{address}"), OWNER_TOKEN)
        .expect("build remote client");
    let (mut writer, mut reader) = client
        .connect_session(&session_id.to_string())
        .await
        .expect("connect session")
        .into_parts();

    let bash = |id: &str| RpcCommand::Bash {
        id: Some(id.to_owned()),
        command: "printf 'started\\n'; exec sleep 60".to_owned(),
        exclude_from_context: false,
    };
    writer
        .send_request("bash-operation", bash("bash-first"))
        .await
        .expect("start bash");
    loop {
        match next_record(&mut reader).await {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "bash_execution_update"
                    && envelope.event["id"] == "bash-first" =>
            {
                break;
            }
            RpcOutputRecord::Response(reply) => panic!("bash returned before streaming: {reply:?}"),
            _ => {}
        }
    }

    writer
        .send_request("bash-operation", bash("bash-retry"))
        .await
        .expect("send duplicate bash");
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some("state".to_owned()),
        }))
        .await
        .expect("request state");
    let state = next_response(&mut reader).await;
    assert_eq!(state.id.as_deref(), Some("state"));
    assert_eq!(
        state.data.expect("state data")["sessionId"],
        session_id.to_string()
    );

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::AbortBash {
            id: Some("abort".to_owned()),
        }))
        .await
        .expect("abort through the same socket");
    let mut replies = HashMap::new();
    for _ in 0..3 {
        let reply = next_response(&mut reader).await;
        replies.insert(reply.id.clone().expect("correlation ID"), reply);
    }
    assert_eq!(replies["abort"].command, "abort_bash");
    let first_bash = replies["bash-first"].data.as_ref().expect("bash result");
    assert_eq!(first_bash["cancelled"], true);
    assert_eq!(replies["bash-retry"].data.as_ref(), Some(first_bash));

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
            id: Some("history".to_owned()),
        }))
        .await
        .expect("request transcript");
    let history = next_response(&mut reader)
        .await
        .data
        .expect("transcript data");
    assert_eq!(history["messages"].as_array().expect("messages").len(), 1);

    writer.close().await.expect("close WebSocket");
    server.abort();
    let _ = server.await;
    sessions.shutdown_workers().await.expect("stop workers");
}
