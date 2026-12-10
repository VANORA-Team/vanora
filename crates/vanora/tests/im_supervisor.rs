//! Channel supervisor tests driven by the echo adapter.

use std::{collections::BTreeMap, time::Duration};

use serde_json::json;
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout},
};
use vanora::im::channel::{
    ActionOptions, AdapterRecord, BridgeRecord, Button, ButtonStyle, ChatKind, ChatRef, Document,
    PostAction,
};
use vanora::im::{ChannelConfig, ImConfig, ServerConfig, spawn_channels};

fn config(program: &str) -> ImConfig {
    ImConfig {
        server: Some(ServerConfig {
            url: "http://127.0.0.1:7717".into(),
            token: Some("test-token".into()),
            token_env: None,
        }),
        owners: vec!["echo:owner".into()],
        state: "~/.vanora/im/state.sqlite".into(),
        locale: "en".into(),
        spool_retention_days: 7,
        channels: vec![ChannelConfig {
            name: "echo".into(),
            adapter: None,
            presentation_service: None,
            command: vec![program.into()],
            env: BTreeMap::new(),
            enabled: true,
            inherit_env: true,
        }],
        groups: Vec::new(),
    }
}

fn post(id: &str, markdown: &str) -> BridgeRecord {
    BridgeRecord::Post(Box::new(PostAction {
        id: id.into(),
        chat: ChatRef {
            id: "echo-chat".into(),
            thread_id: None,
            kind: ChatKind::Dm,
            title: None,
        },
        document: Document {
            markdown: markdown.into(),
            buttons: Vec::new(),
            attachments: Vec::new(),
        },
        reply_to: None,
        options: ActionOptions::default(),
    }))
}

fn post_with_button(id: &str, markdown: &str, value: &str) -> BridgeRecord {
    BridgeRecord::Post(Box::new(PostAction {
        id: id.into(),
        chat: ChatRef {
            id: "echo-chat".into(),
            thread_id: None,
            kind: ChatKind::Dm,
            title: None,
        },
        document: Document {
            markdown: markdown.into(),
            buttons: vec![vec![Button {
                text: "Press".into(),
                value: value.into(),
                style: ButtonStyle::Default,
            }]],
            attachments: Vec::new(),
        },
        reply_to: None,
        options: ActionOptions::default(),
    }))
}

#[tokio::test]
async fn supervisor_handshakes_forwards_and_restarts_an_adapter() {
    let program = env!("CARGO_BIN_EXE_vanora-channel-echo");
    let config = config(program);
    let directory = tempfile::tempdir().expect("temp directory");
    let (inbound, mut inbound_rx) = mpsc::channel(16);
    let (shutdown, _) = watch::channel(false);

    let channels = spawn_channels(&config, inbound, &shutdown, directory.path())
        .await
        .expect("start echo channel");
    assert_eq!(channels.len(), 1);
    let channel = &channels[0];
    assert_eq!(channel.instance, "echo");
    assert_eq!(channel.capabilities.text.max_len, 4096);
    assert!(channel.capabilities.edit.supported);

    let ready = timeout(Duration::from_secs(5), inbound_rx.recv())
        .await
        .expect("ready message timeout")
        .expect("ready message");
    match ready.record {
        AdapterRecord::Message(message) => assert_eq!(message.text, "echo adapter ready"),
        other => panic!("unexpected inbound record: {other:?}"),
    }

    let reply = channel.send(post("a1", "hello")).await.expect("post");
    assert!(reply.ok);
    assert_eq!(reply.message_id.as_deref(), Some("echo-1"));

    let reply = channel
        .send(post_with_button("a2", "pick one", "opaque-token"))
        .await
        .expect("post with button");
    assert!(reply.ok);
    let action = timeout(Duration::from_secs(5), inbound_rx.recv())
        .await
        .expect("action timeout")
        .expect("action");
    match action.record {
        AdapterRecord::Action(action) => {
            assert_eq!(action.value, "opaque-token");
            assert_eq!(action.action_id, "opaque-token");
        }
        other => panic!("unexpected inbound record: {other:?}"),
    }

    let error = channel
        .send(post("a3", "__exit__"))
        .await
        .expect_err("adapter exits without replying");
    assert!(
        error.to_string().contains("disconnected") || error.to_string().contains("stopped"),
        "unexpected exit error: {error:#}"
    );

    sleep(Duration::from_millis(1200)).await;
    let reply = channel
        .send(post("a4", "after restart"))
        .await
        .expect("post after restart");
    assert!(reply.ok);

    let _ = shutdown.send(true);
}

#[tokio::test]
async fn a_duplicate_instance_is_rejected_in_the_handshake() {
    let directory = tempfile::tempdir().expect("temp directory");
    let mut config = config(env!("CARGO_BIN_EXE_vanora-channel-echo"));
    config.channels[0].inherit_env = false;
    config.channels[0]
        .env
        .insert("ECHO_INSTANCE".into(), "shared-id".into());
    config.owners = vec!["shared-id:echo-user".into()];
    let mut second = config.channels[0].clone();
    second.name = "second".into();
    config.channels.push(second);

    let (inbound, mut inbound_rx) = mpsc::channel(16);
    let (shutdown, _) = watch::channel(false);
    let error = spawn_channels(&config, inbound, &shutdown, directory.path())
        .await
        .expect_err("the duplicate must fail before its ready acknowledgement");
    let message = format!("{error:#}");
    assert!(
        message.contains(r#"adapter "second" reported instance "shared-id""#),
        "{message}"
    );
    assert!(message.contains("already claimed"), "{message}");
    assert!(
        *shutdown.borrow(),
        "startup failure stops existing adapters"
    );
    while let Ok(record) = inbound_rx.try_recv() {
        assert_eq!(
            record.channel, "echo",
            "only an acknowledged adapter sends inbound records"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_broken_adapter_fails_startup() {
    let config = config("false");
    let directory = tempfile::tempdir().expect("temp directory");
    let (inbound, _) = mpsc::channel(1);
    let (shutdown, _) = watch::channel(false);
    let error = spawn_channels(&config, inbound, &shutdown, directory.path())
        .await
        .expect_err("false exits before the handshake");
    assert!(
        format!("{error:#}").contains("hello") || format!("{error:#}").contains("handshake"),
        "unexpected startup error: {error:#}"
    );
}

#[test]
fn the_documented_example_configuration_is_valid() {
    // `CARGO_MANIFEST_DIR` is `crates/vanora`, which is two levels below the
    // workspace root the example lives under.
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/im/im.json");
    let config = ImConfig::load(std::path::Path::new(path)).expect("examples/im/im.json");
    assert!(
        config.server.is_none(),
        "the example runs inside the server"
    );
}

#[test]
fn sample_configuration_parses() {
    let config: ImConfig = serde_json::from_value(json!({
        "server": { "url": "http://127.0.0.1:7717", "tokenEnv": "VANORA_SERVER_TOKEN" },
        "owners": ["echo:owner"],
        "channels": [{ "name": "echo", "command": ["vanora-channel-echo"] }]
    }))
    .expect("parse");
    config.validate().expect("validate");
}
