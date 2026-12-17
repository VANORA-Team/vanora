//! Channel supervisor tests driven by the echo adapter.

#[path = "fixtures/echo_adapter.rs"]
mod echo_adapter;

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

fn config(command: &[&str]) -> ImConfig {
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
            behavior_service: None,
            agent_service: None,
            event_plugins: Vec::new(),
            command: command.iter().map(|arg| (*arg).to_owned()).collect(),
            env: BTreeMap::new(),
            enabled: true,
            managed: false,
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
    let config = config(&echo_adapter::COMMAND);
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
    let mut config = config(&echo_adapter::COMMAND);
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
    let config = config(&["false"]);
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

#[cfg(unix)]
#[tokio::test]
async fn a_standalone_adapter_gets_only_its_configured_environment() {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Stdio};
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::Command,
    };
    use vanora::im::channel::{Capabilities, Hello, PROTOCOL_VERSION};

    fn vanora(directory: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vanora"));
        command
            .current_dir(directory)
            .env_clear()
            .env("HOME", directory)
            .env("IM_TEST_PARENT_ONLY", "inherited")
            .env("IM_TEST_SERVER_TOKEN", "test-bridge-token")
            .kill_on_drop(true);
        command
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let agent_dir = root.join("agent");
    let adapter = root.join("standalone-adapter");
    let hello = serde_json::to_string(&AdapterRecord::Hello(Hello {
        protocol: PROTOCOL_VERSION,
        channel: "test-demo".to_owned(),
        instance: "standalone".to_owned(),
        account: None,
        capabilities: Capabilities::minimal(4096),
    }))
    .unwrap();
    // The configured command must not inherit the bridge's environment or its
    // token, and only a successful hello releases this notice.
    fs::write(&adapter, format!(r#"#!/bin/sh
printf '%s\n' '{hello}'
IFS= read -r hello_ok || exit 78
case "${{hello_ok}}" in
    *'"type":"hello_ok"'*) ;;
    *) exit 78 ;;
esac
printf '{{"type":"notice","level":"info","message":"env:%s:%s:%s"}}\n' "$IM_TEST_EXPLICIT" "${{IM_TEST_PARENT_ONLY-unset}}" "${{IM_TEST_SERVER_TOKEN-unset}}"
while IFS= read -r record; do :; done
"#))
    .unwrap();
    let mut mode = fs::metadata(&adapter).unwrap().permissions();
    mode.set_mode(0o700);
    fs::set_permissions(&adapter, mode).unwrap();

    let config = root.join("im.json");
    fs::write(
        &config,
        json!({
            "server": { "url": "http://127.0.0.1:9", "tokenEnv": "IM_TEST_SERVER_TOKEN" },
            "owners": ["standalone:owner"], "state": root.join("state.sqlite"),
            "channels": [{ "name": "standalone",
                "command": [adapter.to_string_lossy().into_owned()],
                "inheritEnv": false, "env": { "IM_TEST_EXPLICIT": "configured" } }],
        })
        .to_string(),
    )
    .unwrap();
    let bridge = || {
        let mut command = vanora(root);
        command
            .args(["im", "--agent-dir"])
            .arg(&agent_dir)
            .arg("--config")
            .arg(&config);
        command
    };
    let mut child = bridge().stderr(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    timeout(Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("env:configured:unset:unset") {
                return;
            }
            assert!(!line.contains("env:configured:inherited"), "{line}");
            assert!(!line.contains("test-bridge-token"), "{line}");
        }
        panic!("the standalone adapter did not complete its handshake");
    })
    .await
    .expect("adapter notice");
    child.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_retired_packaged_adapter_is_rejected_with_migration_guidance() {
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let agent_dir = root.join("agent");
    let config = root.join("im.json");
    fs::write(
        &config,
        json!({
            "server": { "url": "http://127.0.0.1:9", "tokenEnv": "IM_TEST_SERVER_TOKEN" },
            "owners": ["package-id:owner"], "state": root.join("state.sqlite"),
            "channels": [{ "name": "packaged", "adapter": "plugin:im-test-adapter" }],
        })
        .to_string(),
    )
    .unwrap();
    // Configuration validation runs before any adapter starts, so the process
    // exits instead of supervising a channel that could never connect.
    let rejected = tokio::process::Command::new(env!("CARGO_BIN_EXE_vanora"))
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("IM_TEST_SERVER_TOKEN", "test-bridge-token")
        .args(["im", "--agent-dir"])
        .arg(&agent_dir)
        .arg("--config")
        .arg(&config)
        .kill_on_drop(true)
        .output();
    let rejected = timeout(Duration::from_secs(10), rejected)
        .await
        .expect("the bridge rejects the retired adapter instead of waiting")
        .unwrap();
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        error.contains("plugin:im-test-adapter")
            && error.contains("`command`")
            && error.contains("standalone"),
        "the error must name the value and the replacement: {error}"
    );
}
