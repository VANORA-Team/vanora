use std::time::Duration;

use super::*;
use crate::runtime::{
    InteractionEvent, InteractionKind, InteractionResponse, LocalToolCommandExecutor,
    PermissionDecision, PermissionPreset, PermissionRules,
};
use serde_json::json;

#[tokio::test]
async fn parallel_read_finishes_while_bash_waits_for_permission() {
    for steer in [false, true] {
        finish_parallel_approval(steer).await;
    }
}

async fn finish_parallel_approval(steer: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("fixture.txt"), "readable before approval").unwrap();
    let workspace = ToolWorkspace::local(root).unwrap();
    let mcp = McpClientManager::empty(root.to_owned());
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mut permissions = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        false,
    );
    let tool_names = HashSet::from(["bash".to_owned(), "read".to_owned()]);
    let call = |id: &str, name: &str, input| ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        input,
        arguments_error: None,
    };
    let command = json!({
        "command": "echo approved",
        "sandboxPermissions": "require_escalated",
        "justification": "Test the approval flow for an escalated command"
    });
    let mut invalid = command.clone();
    invalid["justification"] = json!(" ");
    let calls = [
        call("invalid", "bash", invalid),
        call("first", "bash", command.clone()),
        call("read", "read", json!({"path": "fixture.txt"})),
        call("last", "bash", command),
    ];
    let (interaction, mut receiver) = InteractionClient::channel();
    let (events, mut event_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut grants = HashSet::new();
    let mut messages = Vec::new();
    let mut tool_results = Vec::new();
    let cancellation = CancellationToken::new();
    let queue = AgentQueueHandle::new_detached();
    let _run = queue
        .start(
            crate::runtime::queue::QueueRunState::Prompt,
            cancellation.clone(),
        )
        .unwrap();
    let steering = AgentQueueHandle::watch_steering(Some(&queue));
    let mut persist = |_: &Message| Ok(());
    let mut active = HashSet::new();
    let mut sink = |event| {
        match &event {
            AgentEvent::ToolCallStart { id, .. } => assert!(active.insert(id.clone())),
            AgentEvent::ToolCallEnd { id, .. } => assert!(active.remove(id)),
            _ => {}
        }
        Ok(events.send(event)?)
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        let batch = execute_parallel_tool_batch(
            &calls,
            &tool_names,
            &[],
            std::collections::HashMap::new(),
            root,
            &workspace,
            &executor,
            &mcp,
            &mut permissions,
            None,
            Some(&interaction),
            Some(&queue),
            &steering,
            &mut grants,
            &cancellation,
            None,
            None,
            "",
            None,
            None,
            &mut messages,
            &mut tool_results,
            &mut persist,
            &mut sink,
        );
        let frontend = async {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected a command approval request");
            };
            assert!(
                matches!(request.kind(), InteractionKind::Permission { tool_name, input, .. }
                if tool_name == "bash" && input == &calls[1].input)
            );
            let mut pending = HashSet::from(["invalid", "read"]);
            while !pending.is_empty() {
                if let AgentEvent::ToolCallEnd {
                    id,
                    content,
                    is_error,
                    ..
                } = event_receiver.recv().await.unwrap()
                {
                    assert!(pending.remove(id.as_str()), "{id}");
                    if id == "invalid" {
                        assert!(is_error && content.contains("invalid_request"), "{content}");
                    } else {
                        assert!(!is_error, "{content}");
                        assert!(content.contains("readable before approval"), "{content}");
                    }
                }
            }
            if steer {
                // Queue a reply in the same poll as the steer. Even a reply already
                // in transit must not allow either pending command to start.
                queue.steer("Change direction");
            }
            let id = request.id();
            request
                .respond(InteractionResponse::Permission(
                    PermissionDecision::AllowSession,
                ))
                .unwrap();
            id
        };
        let (batch_result, id) = tokio::join!(batch, frontend);
        assert!(!batch_result.unwrap().0);
        drop(interaction);
        if steer {
            assert!(
                matches!(receiver.recv().await, Some(InteractionEvent::Withdrawn(n)) if n == id)
            );
        }
    })
    .await
    .expect("the independent read or the session grant was blocked");

    let results = messages
        .iter()
        .map(|message| match message {
            Message::ToolResult { id, is_error, .. } => (id.as_str(), *is_error),
            _ => panic!("expected a tool result"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results,
        [
            ("invalid", true),
            ("first", steer),
            ("read", false),
            ("last", steer)
        ],
        "{messages:?}"
    );
    assert!(active.is_empty());
    assert_eq!(grants.is_empty(), steer);
}

#[tokio::test]
async fn parallel_batch_coerces_arguments_and_aborts_skipped_calls_with_operation_aborted() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("lines.txt"), "one\ntwo\nthree\n").unwrap();
    let workspace = ToolWorkspace::local(root).unwrap();
    let mcp = McpClientManager::empty(root.to_owned());
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mut permissions = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        false,
    );
    let tool_names = HashSet::from(["read".to_owned(), "bash".to_owned()]);
    let calls = [
        ToolCall {
            id: "coerced-read".to_owned(),
            name: "read".to_owned(),
            input: json!({"path": "lines.txt", "offset": "2", "limit": null}),
            arguments_error: None,
        },
        ToolCall {
            id: "aborted-bash".to_owned(),
            name: "bash".to_owned(),
            input: json!({
                "command": "echo never",
                "sandboxPermissions": "require_escalated",
                "justification": "Cancel before approval"
            }),
            arguments_error: None,
        },
    ];
    let (interaction, mut interactions) = InteractionClient::channel();
    let (events, mut event_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut session_allowed = HashSet::new();
    let cancellation = CancellationToken::new();
    let mut messages = Vec::new();
    let mut tool_result_values = Vec::new();
    let mut persist = |_: &Message| Ok(());
    let mut sink = |event| Ok(events.send(event)?);

    let (cancelled, _) = {
        let steering = SteeringSignal::default();
        let batch = execute_parallel_tool_batch(
            &calls,
            &tool_names,
            &[],
            std::collections::HashMap::new(),
            root,
            &workspace,
            &executor,
            &mcp,
            &mut permissions,
            None,
            Some(&interaction),
            None,
            &steering,
            &mut session_allowed,
            &cancellation,
            None,
            None,
            "",
            None,
            None,
            &mut messages,
            &mut tool_result_values,
            &mut persist,
            &mut sink,
        );
        let frontend = async {
            let Some(InteractionEvent::Request(_request)) = interactions.recv().await else {
                panic!("expected approval request");
            };
            loop {
                if let AgentEvent::ToolCallEnd { id, .. } = event_receiver.recv().await.unwrap()
                    && id == "coerced-read"
                {
                    break;
                }
            }
            cancellation.cancel();
        };
        let (cancelled, ()) = tokio::join!(batch, frontend);
        cancelled.unwrap()
    };
    assert!(cancelled);
    assert_eq!(messages.len(), 2);
    match &messages[0] {
        Message::ToolResult {
            id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(id, "coerced-read");
            assert!(!is_error, "{content}");
            assert!(content.contains("two\nthree"), "{content}");
        }
        other => panic!("expected read result, got {other:?}"),
    }
    match &messages[1] {
        Message::ToolResult {
            id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(id, "aborted-bash");
            assert!(*is_error);
            assert_eq!(content, "Operation aborted");
        }
        other => panic!("expected aborted bash result, got {other:?}"),
    }
}

#[tokio::test]
async fn parallel_tool_batch_invokes_plugin_tool_call_and_tool_result_hooks() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("original.txt"), "original file").unwrap();
    std::fs::write(root.join("rewritten.txt"), "rewritten file").unwrap();
    let mut spec = crate::wasm_host::component_builder::ScriptedPluginSpec::new();
    spec.activate = crate::wasm_host::component_builder::ScriptedAction::ok(
        json!({ "events": ["tool_call", "tool_result"] }).to_string(),
    );
    spec.hooks.insert(
        "tool_call".to_owned(),
        crate::wasm_host::component_builder::ScriptedAction::Sequence {
            steps: vec![
                crate::wasm_host::component_builder::ScriptedAction::ok(
                    r#"{"block":true,"reason":"denied by hook"}"#,
                ),
                crate::wasm_host::component_builder::ScriptedAction::ok(
                    r#"{"input":{"path":"rewritten.txt"}}"#,
                ),
            ],
        },
    );
    spec.hooks.insert(
        "tool_result".to_owned(),
        crate::wasm_host::component_builder::ScriptedAction::Sequence {
            steps: vec![
                crate::wasm_host::component_builder::ScriptedAction::ok("{}"),
                crate::wasm_host::component_builder::ScriptedAction::ok(
                    r#"{"content":"hooked:rewritten file"}"#,
                ),
            ],
        },
    );
    let has_blocked_wat = r#"
  (func $has_blocked (param $p i32) (param $l i32) (result i32)
(local $i i32)
(block $done
  (loop $scan
    (br_if $done (i32.gt_u (i32.add (local.get $i) (i32.const 7)) (local.get $l)))
    (if (i32.and
          (i32.eq (i32.load (i32.add (local.get $p) (local.get $i))) (i32.const 0x636f6c62))
          (i32.eq (i32.load (i32.add (local.get $p) (i32.add (local.get $i) (i32.const 3)))) (i32.const 0x64656b63)))
      (then (return (i32.const 1))))
    (local.set $i (i32.add (local.get $i) (i32.const 1)))
    (br $scan)))
(i32.const 0))
  (func $streq"#;
    let wat = crate::wasm_host::component_builder::render_scripted_wat(&spec)
        .replace("  (func $streq", has_blocked_wat)
        .replace(
            "(i32.load8_u (i32.const 64))",
            "(call $has_blocked (local.get $p_ptr) (local.get $p_len))",
        );
    let wasm = crate::wasm_host::component_builder::compile_wat_component(&wat).unwrap();
    std::fs::write(root.join("plugin.wasm"), wasm).unwrap();
    let manifest: crate::runtime::plugins::PluginManifest = serde_json::from_value(json!({
        "apiVersion": 2,
        "id": "parallel-hook-test",
        "version": "0.1.0",
        "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
    }))
    .unwrap();
    let mut manager = PluginManager::empty();
    manager
        .load_plugin(manifest, root.to_path_buf())
        .await
        .unwrap();

    let workspace = ToolWorkspace::local(root).unwrap();
    let mcp = McpClientManager::empty(root.to_owned());
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mut permissions = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        false,
    );
    let tool_names = HashSet::from(["read".to_owned()]);
    let calls = [
        ToolCall {
            id: "blocked".to_owned(),
            name: "read".to_owned(),
            input: json!({"path": "original.txt"}),
            arguments_error: None,
        },
        ToolCall {
            id: "rewritten".to_owned(),
            name: "read".to_owned(),
            input: json!({"path": "original.txt"}),
            arguments_error: None,
        },
    ];
    let mut grants = HashSet::new();
    let mut messages = Vec::new();
    let mut tool_results = Vec::new();
    let mut ended_events = Vec::new();
    let cancellation = CancellationToken::new();
    let mut persist = |_: &Message| Ok(());
    let mut sink = |event| {
        if let AgentEvent::ToolCallEnd {
            id,
            content,
            is_error,
            ..
        } = event
        {
            ended_events.push((id, content, is_error));
        }
        Ok(())
    };

    let (cancelled, _) = execute_parallel_tool_batch(
        &calls,
        &tool_names,
        &[],
        std::collections::HashMap::new(),
        root,
        &workspace,
        &executor,
        &mcp,
        &mut permissions,
        None,
        None,
        None,
        &SteeringSignal::default(),
        &mut grants,
        &cancellation,
        None,
        Some(&manager),
        "s-parallel",
        None,
        None,
        &mut messages,
        &mut tool_results,
        &mut persist,
        &mut sink,
    )
    .await
    .unwrap();
    assert!(!cancelled);
    assert_eq!(messages.len(), 2);

    match &messages[0] {
        Message::ToolResult {
            id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(id, "blocked");
            assert!(*is_error);
            assert!(content.contains("denied by hook"), "{content}");
        }
        other => panic!("expected blocked tool result, got {other:?}"),
    }
    match &messages[1] {
        Message::ToolResult {
            id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(id, "rewritten");
            assert!(!*is_error, "{content}");
            assert!(content.starts_with("hooked:"), "{content}");
            assert!(content.contains("rewritten file"), "{content}");
            assert!(!content.contains("original file"), "{content}");
        }
        other => panic!("expected rewritten tool result, got {other:?}"),
    }
    assert!(
        ended_events
            .iter()
            .any(|(id, content, is_error)| id == "rewritten"
                && !is_error
                && content.starts_with("hooked:")
                && content.contains("rewritten file")),
        "{ended_events:?}"
    );
}
