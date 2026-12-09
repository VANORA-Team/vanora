#![cfg(unix)]

use crate::common;

use std::{net::Ipv4Addr, time::Duration};

use common::test_config;
use serde_json::Value;
use tokio::{
    fs,
    net::TcpListener,
    time::{sleep, timeout},
};
use vanora::client::{RemoteGrantPermission, RemoteServerClient, RemoteSessionReader};
use vanora::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord};
use vanora::runtime::{SessionStore, ThinkingSelection};
use vanora::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-bash-snapshot-test-token";
const WAIT: Duration = Duration::from_secs(10);
const RPC_ID: &str = "original-bash";
const PREFIX: &str = "before disconnect\n";
const GAP: &str = "while disconnected\n";
const SUFFIX: &str = "after reconnect\n";
const COMMAND: &str = concat!(
    "printf 'execution\\n' >> bash-runs\n",
    "printf 'before disconnect\\n'\n",
    "while [ ! -f release-gap ]; do sleep 0.02; done\n",
    "printf 'while disconnected\\n'\n",
    "while [ ! -f release-end ]; do sleep 0.02; done\n",
    "printf 'after reconnect\\n'\n",
    "exit 7",
);

#[tokio::test]
async fn bash_activity_survives_websocket_disconnect_and_replays_after_the_snapshot() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let root = directory.path();
    let sessions = SessionManager::new(
        SessionStore::project(root),
        test_config(root, "chat-latest", ThinkingSelection::Unspecified),
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let url = format!("http://{}", listener.local_addr().expect("server address"));
    let durable = DurableManager::open(root.join("durable.sqlite")).expect("open Durable database");
    let server = tokio::spawn(serve(
        listener,
        sessions.clone(),
        durable,
        OWNER_TOKEN.to_owned(),
        root.join("grants.sqlite"),
    ));

    let owner = RemoteServerClient::new(&url, OWNER_TOKEN).expect("owner client");
    let session = owner.create_session().await.expect("create session");
    let grant = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("issue view grant");
    let viewer = RemoteServerClient::new(&url, &grant.bearer_token).expect("view client");
    let (mut writer, mut reader) = owner
        .connect_session(&session)
        .await
        .expect("connect owner")
        .into_parts();
    writer
        .send_request(
            "snapshot-bash-request",
            RpcCommand::Bash {
                id: Some(RPC_ID.to_owned()),
                command: COMMAND.to_owned(),
                exclude_from_context: true,
            },
        )
        .await
        .expect("start Bash command");

    let mut start = None;
    let mut output = String::new();
    let first = receive(&mut reader, "the initial Bash output", |record| {
        match record {
            RpcOutputRecord::SessionEvent(envelope) => match envelope.event["type"].as_str() {
                Some("bash_execution_start") => {
                    assert!(start.replace(envelope).is_none(), "duplicate start");
                }
                Some("bash_execution_update") => {
                    assert_eq!(envelope.event["id"], RPC_ID);
                    output.push_str(envelope.event["delta"].as_str().expect("output delta"));
                    if output.len() >= PREFIX.len() {
                        return Some(envelope);
                    }
                }
                _ => {}
            },
            RpcOutputRecord::Response(response) => panic!("Bash settled early: {response:?}"),
            _ => {}
        }
        None
    })
    .await;
    assert_eq!(output, PREFIX);
    writer
        .close()
        .await
        .expect("disconnect the initiating client");
    drop((writer, reader));

    let before = snapshot(&viewer, &session).await;
    assert_eq!(before["state"]["isBusy"], true, "running Bash snapshot");
    assert_eq!(before["state"]["isBashRunning"], true);
    assert_eq!(before["state"]["messageCount"], 0);
    assert_eq!(before["cursor"], first.cursor);
    let active = &before["activeBash"];
    let execution_id = active["executionId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .expect("Bash execution ID");
    let start = start.expect("Bash start event");
    assert!(start.cursor < first.cursor);
    assert_eq!(start.event["executionId"], execution_id);
    assert_eq!(start.event["id"], RPC_ID);
    assert_eq!(start.event["command"], COMMAND);
    assert_eq!(first.event["executionId"], execution_id);
    assert_eq!(active["id"], RPC_ID);
    assert_eq!(active["command"], COMMAND);
    assert_eq!(active["excludeFromContext"], true);
    assert_eq!(active["output"], PREFIX);
    assert_eq!(active["truncated"], false);
    assert!(before.get("lastBash").is_none());

    // Produce output between the HTTP snapshot and the WebSocket upgrade.
    fs::write(root.join("release-gap"), [])
        .await
        .expect("release the next Bash output");
    let expected = format!("{PREFIX}{GAP}");
    let gap_cursor = timeout(WAIT, async {
        loop {
            let current = snapshot(&viewer, &session).await;
            if current["activeBash"]["output"] == expected {
                return current["cursor"].as_u64().expect("gap cursor");
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("observe the disconnected output");
    assert!(gap_cursor > first.cursor);

    let (mut writer, mut reader) = viewer
        .connect_session_after(&session, Some(first.cursor))
        .await
        .expect("attach a view grant at the snapshot cursor")
        .into_parts();
    let mut replay = String::new();
    receive(&mut reader, "the replay boundary", |record| {
        let RpcOutputRecord::SessionEvent(event) = record else {
            return None;
        };
        match event.event["type"].as_str() {
            Some("server_event_stream_ready") => {
                assert_eq!(event.cursor, gap_cursor);
                return Some(());
            }
            Some("server_resync_required") => panic!("unexpected gap after the snapshot cursor"),
            Some("bash_execution_update") => {
                assert!(event.replayed);
                assert!(event.cursor > first.cursor);
                assert_eq!(event.event["executionId"], execution_id);
                assert_eq!(event.event["id"], RPC_ID);
                replay.push_str(event.event["delta"].as_str().expect("output delta"));
            }
            Some("bash_execution_start") => panic!("snapshot already covered the start event"),
            _ => {}
        }
        None
    })
    .await;
    assert_eq!(replay, GAP);

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some("live-state".to_owned()),
        }))
        .await
        .expect("read state while Bash is running");
    let state = receive(
        &mut reader,
        "the running Bash state",
        |record| match record {
            RpcOutputRecord::Response(response) if response.id.as_deref() == Some("live-state") => {
                assert!(response.success, "{response:?}");
                response.data
            }
            _ => None,
        },
    )
    .await;
    assert_eq!(state["isBusy"], true);
    assert_eq!(state["isBashRunning"], true);

    fs::write(root.join("release-end"), [])
        .await
        .expect("finish the Bash command");
    let mut live = String::new();
    let end = receive(&mut reader, "the Bash completion", |record| {
        let RpcOutputRecord::SessionEvent(event) = record else {
            return None;
        };
        match event.event["type"].as_str() {
            Some("bash_execution_update") => {
                assert!(!event.replayed);
                assert!(event.cursor > gap_cursor);
                assert_eq!(event.event["executionId"], execution_id);
                assert_eq!(event.event["id"], RPC_ID);
                live.push_str(event.event["delta"].as_str().expect("output delta"));
            }
            Some("bash_execution_end") => return Some(event),
            Some("server_resync_required") => panic!("unexpected resync while completing Bash"),
            _ => {}
        }
        None
    })
    .await;
    assert_eq!(live, SUFFIX);
    assert!(!end.replayed);
    assert!(end.cursor > gap_cursor);
    assert_eq!(end.event["executionId"], execution_id);
    assert_eq!(end.event["id"], RPC_ID);
    assert_eq!(end.event["success"], true);
    assert_eq!(end.event["cancelled"], false);
    assert_eq!(end.event["exitCode"], 7);
    assert!(end.event.get("error").is_none());

    let after = snapshot(&viewer, &session).await;
    assert_eq!(after["cursor"], end.cursor);
    assert_eq!(after["state"]["isBusy"], false);
    assert_eq!(after["state"]["isBashRunning"], false);
    assert!(after.get("activeBash").is_none());
    let mut end_summary = end.event;
    end_summary
        .as_object_mut()
        .expect("end event")
        .remove("type");
    assert_eq!(after["lastBash"], end_summary);
    assert_eq!(after["state"]["messageCount"], 1);
    let entries = after["entries"].as_array().expect("session entries");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["kind"], "message");
    assert_eq!(entries[0]["data"]["type"], "user");
    let result = entries[0]["data"]["payload"].as_str().expect("Bash result");
    assert!(
        result.contains(&format!("{PREFIX}{GAP}{SUFFIX}")),
        "{result}"
    );
    assert_eq!(entries[1]["kind"], "context_edit");
    assert_eq!(entries[1]["data"]["excludeEntryIds"][0], entries[0]["id"]);
    assert_eq!(
        fs::read_to_string(root.join("bash-runs"))
            .await
            .expect("read executions"),
        "execution\n"
    );

    writer.close().await.expect("close the viewer connection");
    server.abort();
    let _ = server.await;
    sessions.shutdown_workers().await.expect("stop workers");
}

async fn snapshot(client: &RemoteServerClient, session: &str) -> Value {
    let response = timeout(WAIT, client.session_snapshot(session))
        .await
        .expect("snapshot timeout")
        .expect("read session snapshot");
    serde_json::to_value(response).expect("snapshot JSON")
}

async fn receive<T>(
    reader: &mut RemoteSessionReader,
    what: &str,
    mut select: impl FnMut(RpcOutputRecord) -> Option<T>,
) -> T {
    timeout(WAIT, async {
        loop {
            let record = reader
                .receive_record()
                .await
                .expect("read WebSocket record")
                .expect("unexpected WebSocket close");
            if let Some(found) = select(record) {
                return found;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}
