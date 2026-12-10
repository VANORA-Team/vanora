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
            command: command.iter().map(|arg| (*arg).to_owned()).collect(),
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
        "channels": [{ "name": "echo", "command": echo_adapter::COMMAND }]
    }))
    .expect("parse");
    config.validate().expect("validate");
}

#[cfg(unix)]
#[tokio::test]
async fn a_selected_installed_plugin_supplies_an_adapter_with_only_explicit_environment() {
    use std::{fs, path::Path, process::Stdio};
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
    let package = root.join("native-fixture");
    let agent_dir = root.join("agent");
    fs::create_dir_all(package.join("bin")).unwrap();
    fs::write(
        package.join("plugin.json"),
        json!({
            "apiVersion": 2, "id": "im-test-adapter", "version": "0.1.0",
            "resources": { "imAdapter": "bin/adapter" },
            "permissions": { "seams": ["im_channel"] },
        })
        .to_string(),
    )
    .unwrap();
    let hello = serde_json::to_string(&AdapterRecord::Hello(Hello {
        protocol: PROTOCOL_VERSION,
        channel: "test-demo".to_owned(),
        instance: "package-id".to_owned(),
        account: None,
        capabilities: Capabilities::minimal(4096),
    }))
    .unwrap();
    // The configured launch must not inherit the bridge's environment or its
    // token, and only a successful native hello should release this notice.
    fs::write(package.join("bin/adapter"), format!(r#"#!/bin/sh
printf '%s\n' '{hello}'
IFS= read -r hello_ok || exit 78
case "$hello_ok" in
    *'"type":"hello_ok"'*) ;;
    *) exit 78 ;;
esac
printf '{{"type":"notice","level":"info","message":"env:%s:%s:%s"}}\n' "$IM_TEST_EXPLICIT" "${{IM_TEST_PARENT_ONLY-unset}}" "${{IM_TEST_SERVER_TOKEN-unset}}"
while IFS= read -r record; do :; done
"#)).unwrap();
    let add = vanora(root)
        .args(["plugin", "add", "--agent-dir"])
        .arg(&agent_dir)
        .args(["--yes"])
        .arg(&package)
        .output()
        .await
        .unwrap();
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );

    let config = root.join("im.json");
    fs::write(&config, json!({
        "server": { "url": "http://127.0.0.1:9", "tokenEnv": "IM_TEST_SERVER_TOKEN" },
        "owners": ["package-id:owner"], "state": root.join("state.sqlite"),
        "channels": [{ "name": "packaged", "adapter": "plugin:im-test-adapter", "inheritEnv": true,
            "env": { "IM_TEST_EXPLICIT": "configured" } }],
    }).to_string()).unwrap();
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
        }
        panic!("the packaged adapter did not complete its handshake");
    })
    .await
    .expect("adapter notice");
    child.kill().await.unwrap();

    let disabled = vanora(root)
        .args(["plugin", "disable", "--agent-dir"])
        .arg(&agent_dir)
        .arg("im-test-adapter")
        .output()
        .await
        .unwrap();
    assert!(
        disabled.status.success(),
        "{}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    let rejected = timeout(Duration::from_secs(10), bridge().output())
        .await
        .unwrap()
        .unwrap();
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        error.contains("im-test-adapter")
            && (error.contains("disabled") || error.contains("not enabled")),
        "{error}"
    );
    assert!(!error.contains("env:configured"));
}
