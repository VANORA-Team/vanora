//! The adapter as the bridge runs it: a child process with open pipes.

use std::{path::PathBuf, process::Stdio, time::Duration};

use axum::{Json, Router, http::StatusCode, routing::any};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};
use vanora_plugin_sdk::channel::{
    BridgeRecord, HelloOk, PROTOCOL_VERSION, sdk::FATAL_EXIT_CODE, write_record,
};

#[tokio::test]
async fn a_revoked_token_ends_the_process_although_its_input_stays_open() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let api = format!("http://{}", listener.local_addr().expect("address"));
    // The token is revoked after the adapter has looked up its account.
    let telegram = Router::new()
        .route(
            "/{bot}/getMe",
            any(|| async { Json(json!({ "ok": true, "result": { "id": 1 } })) }),
        )
        .fallback(|| async {
            let refusal = json!({ "ok": false, "error_code": 401, "description": "Unauthorized" });
            (StatusCode::UNAUTHORIZED, Json(refusal))
        });
    tokio::spawn(async move { axum::serve(listener, telegram).await });

    let mut adapter = Command::new(env!("CARGO_BIN_EXE_vanora-channel-telegram"))
        .env("TELEGRAM_BOT_TOKEN", "1:revoked")
        .env("TELEGRAM_API_BASE", api)
        .env("NO_PROXY", "127.0.0.1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start the adapter");
    let mut bridge = adapter.stdin.take().expect("adapter input");
    let mut records = BufReader::new(adapter.stdout.take().expect("adapter output")).lines();
    let ended = async {
        let hello = records.next_line().await.expect("read the hello");
        assert!(hello.is_some(), "the adapter introduces itself");
        let hello_ok = HelloOk {
            protocol: PROTOCOL_VERSION,
            bridge: "test".into(),
            durable_inbound: false,
            spool_dir: PathBuf::from(env!("CARGO_TARGET_TMPDIR")),
            locale: "en".into(),
            allowed_senders: None,
        };
        write_record(&mut bridge, &BridgeRecord::HelloOk(hello_ok))
            .await
            .expect("answer the hello");
        let mut last = String::new();
        while let Some(record) = records.next_line().await.expect("read a record") {
            last = record;
        }
        (last, adapter.wait().await.expect("exit status"))
    };
    let (last, status) = timeout(Duration::from_secs(30), ended)
        .await
        .expect("the adapter ends by itself");
    assert!(last.contains("rejected the bot token"), "{last}");
    assert_eq!(status.code(), Some(FATAL_EXIT_CODE));
    drop(bridge);
}
