//! Comprehensive Wave-2 integration tests for the Tenon plugin kernel, Wasm Component host,
//! 6 openness layers, capability security gates, and extension seams.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::wasm_host::{
    ContextProjectionPatch, HostHttpRequest, QueueMode,
    component_builder::{
        ScriptedAction, ScriptedContextAction, ScriptedPluginSpec, ScriptedUnitAction,
        build_json_scripted_component,
    },
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;
use crate::runtime::{
    AgentSession, ProviderApi, ProviderRequestOptions, RunConfig, SessionStore, ThinkingSelection,
    classifier::test_support::{MockResponse, MockTransport},
    permissions::{
        ApprovalPolicy, AutoReviewer, Boundary, PermissionAxes, ReviewDecision, ReviewRequest,
        SandboxMode,
    },
    provider::ProviderClient,
    settings::VanoraSettings,
    tool_command::{SandboxPermissions, ToolCommandExecutor, ToolCommandRequest},
    tool_fs::{ToolFileSystem, ToolPath},
};

fn write_wasm_package(
    root: &Path,
    id: &str,
    manifest_val: Value,
    spec: &ScriptedPluginSpec,
) -> PathBuf {
    let pkg = root.join(id);
    fs::create_dir_all(&pkg).expect("create plugin dir");
    fs::write(pkg.join("plugin.json"), manifest_val.to_string()).expect("write plugin.json");
    let wasm = build_json_scripted_component(spec).expect("compile scripted wasm component");
    fs::write(pkg.join("plugin.wasm"), wasm).expect("write plugin.wasm");
    pkg
}

fn anthropic_sse_response(blocks: &[Value], stop_reason: &str) -> MockResponse {
    fn sse(kind: &str, value: Value) -> String {
        format!("event: {kind}\ndata: {value}\n\n")
    }
    let mut body = sse(
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": "msg-wave2",
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": "claude-sonnet-4-6",
                "stop_reason": null,
                "usage": { "input_tokens": 25, "output_tokens": 0 }
            }
        }),
    );
    for (index, block) in blocks.iter().enumerate() {
        body.push_str(&sse(
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": index,
                "content_block": block,
            }),
        ));
        body.push_str(&sse(
            "content_block_stop",
            json!({
                "type": "content_block_stop",
                "index": index,
            }),
        ));
    }
    body.push_str(&sse(
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason },
            "usage": { "output_tokens": 12 }
        }),
    ));
    body.push_str(&sse("message_stop", json!({ "type": "message_stop" })));
    MockResponse::new(200, body)
}

fn test_session_run_config(workspace: &Path, transport: Arc<MockTransport>) -> RunConfig {
    let req_opts = ProviderRequestOptions {
        http_transport: Some(transport),
        ..Default::default()
    };
    RunConfig {
        provider: "anthropic".parse().expect("anthropic provider"),
        api: Some(ProviderApi::AnthropicMessages),
        model: "claude-sonnet-4-6".to_owned(),
        api_key: "test-key".to_owned(),
        api_key_override: None,
        base_url_override: None,
        base_url: None,
        google_cloud_project: None,
        google_cloud_location: None,
        tool_dir: workspace.to_path_buf(),
        workspace_trusted: true,
        no_context_files: true,
        system_prompt: Some("BASE_SYSTEM_PROMPT".to_owned()),
        append_system_prompt: Vec::new(),
        agent_user_dir: workspace.join("user-agents"),
        agent_project_dir: workspace.join("project-agents"),
        request_options: req_opts,
        thinking_selection: ThinkingSelection::Unspecified,
        permission_mode: Default::default(),
        permission_preset: None,
        sandbox_mode: None,
        approval_policy: None,
        auto_review: None,
        tool_execution_mode: Default::default(),
        mcp: Default::default(),
        scoped_models: Vec::new(),
        auto_resize_images: true,
    }
}

fn stage_source_built_grill_me(raw_manifest: &str) -> tempfile::TempDir {
    let path = PathBuf::from(std::env::var_os("VANORA_GRILL_ME_CORE_WASM").expect(
        "set VANORA_GRILL_ME_CORE_WASM to the guest `cargo build --target wasm32-unknown-unknown` \
         emits; see examples/plugins/grill-me/README.md",
    ));
    let core = fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "cannot read VANORA_GRILL_ME_CORE_WASM {}: {err}",
            path.display()
        )
    });
    assert!(
        core.starts_with(b"\0asm\x01\0\0\0"),
        "expected a core module built for wasm32-unknown-unknown"
    );
    // Use the guest's own metadata: re-embedding the WIT would hide a broken SDK build.
    let component = wit_component::ComponentEncoder::default()
        .module(&core)
        .expect("read the SDK guest's component metadata")
        .validate(true)
        .encode()
        .expect("encode the source-built grill-me component");
    let package = tempdir().expect("temporary plugin directory");
    fs::write(package.path().join("plugin.json"), raw_manifest).expect("stage manifest");
    fs::write(package.path().join("plugin.wasm"), component).expect("stage component");
    package
}

/// Smoke check that the SDK's own Rust guest registers and runs in the real `PluginManager`.
///
/// The test encodes the guest supplied in `VANORA_GRILL_ME_CORE_WASM`, so the ordinary
/// suite never needs the `wasm32-unknown-unknown` target. Linux CI builds the guest in a
/// separate step and runs this test with `--ignored`.
#[tokio::test]
#[ignore = "needs a source-built guest in VANORA_GRILL_ME_CORE_WASM (Linux CI runs it with --ignored)"]
async fn real_grill_me_wasm_plugin_executes_command_records_turns_and_writes_confined_markdown() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    // Only the package's manifest is read from the source tree; the guest binary is built
    // elsewhere so that no test reads or writes `plugin.wasm` next to the sources.
    let grill_dir = repo_root.join("examples/plugins/grill-me");
    let raw_manifest =
        fs::read_to_string(grill_dir.join("plugin.json")).expect("grill-me plugin.json");
    let manifest: PluginManifest =
        serde_json::from_str(&raw_manifest).expect("parse grill-me manifest");
    assert_eq!(manifest.api_version, 2);
    assert_eq!(manifest.id, "grill-me");

    let package = stage_source_built_grill_me(&raw_manifest);

    let mut manager = PluginManager::empty();
    manager
        .load_plugin(manifest, package.path().to_path_buf())
        .await
        .expect("load the source-built grill-me guest");
    assert_eq!(manager.len(), 1);
    assert!(manager.commands().any(|c| c.name == "grill-me"));
    assert!(manager.tools().any(|t| t.name == "grill_record_turns"));
    assert!(manager.tools().any(|t| t.name == "grill_save_results"));

    let workspace = tempdir().expect("workspace tempdir");
    fs::create_dir_all(workspace.path().join(".git")).expect("create .git");

    let cmd = manager
        .execute_command_with_actions(
            "grill-me",
            "Migrate plugins to WebAssembly Components",
            workspace.path(),
            "sess-grill-1",
            None,
        )
        .await
        .expect("execute /grill-me");
    let prompt = cmd.prompt.expect("grill-me returns interview prompt");
    assert!(prompt.contains("Migrate plugins to WebAssembly Components"));

    let record_res = manager
        .execute_tool_with_actions(
            "grill_record_turns",
            json!({
                "turns": [{
                    "question": "How should untrusted plugins be sandboxed?",
                    "recommendedAnswer": "Wasmtime Component Model with fuel and epoch bounds",
                    "userAnswer": "Use Wasmtime Component Model",
                    "decisionStatus": "resolved",
                    "notes": "Confirmed in Wave 1"
                }]
            }),
            workspace.path(),
            "sess-grill-1",
            None,
        )
        .await
        .expect("grill_record_turns");
    assert!(!record_res.is_error, "{}", record_res.content);

    let save_res = manager
        .execute_tool_with_actions(
            "grill_save_results",
            json!({
                "summary": "All openness layers run over Wasm.",
                "agreedDecisions": ["Use Wasmtime Component Model"],
                "openRisks": ["Monitor compile cache disk usage"],
                "nextDecisionNeeded": "Ship Wave 2"
            }),
            workspace.path(),
            "sess-grill-1",
            None,
        )
        .await
        .expect("grill_save_results");
    assert!(!save_res.is_error, "{}", save_res.content);

    let written =
        fs::read_to_string(workspace.path().join("GRILL-ME.md")).expect("GRILL-ME.md written");
    assert!(written.contains("# Grill Me Results"));
    assert!(written.contains("Migrate plugins to WebAssembly Components"));
    assert!(written.contains("Use Wasmtime Component Model"));

    // Path traversal and `.git` writes are strictly rejected.
    let escape_err = manager
        .execute_tool_with_actions(
            "grill_save_results",
            json!({ "path": "../outside.md" }),
            workspace.path(),
            "sess-grill-1",
            None,
        )
        .await
        .err()
        .expect("path traversal must fail");
    assert_eq!(escape_err.code, PluginErrorCode::InvalidParams);

    let git_err = manager
        .execute_tool_with_actions(
            "grill_save_results",
            json!({ "path": ".git/GRILL.md" }),
            workspace.path(),
            "sess-grill-1",
            None,
        )
        .await
        .err()
        .expect(".git write must be denied");
    assert_eq!(git_err.code, PluginErrorCode::PermissionDenied);

    manager.shutdown_all().await;
}

#[tokio::test]
async fn live_reload_enable_disable_volatile_config_and_cross_plugin_call_service() {
    let workspace = tempdir().expect("workspace");
    let user_dir = tempdir().expect("user config");
    let global_plugins_dir = user_dir.path().join("plugins");

    // Upstream service provider with volatile `/greeting` config.
    let mut provider_spec = ScriptedPluginSpec::new();
    provider_spec.activate = ScriptedAction::ok(json!({}).to_string());
    provider_spec.on_config_change = ScriptedUnitAction::Ok;
    provider_spec.services.insert(
        "quote.service:current".to_owned(),
        ScriptedAction::HostGetConfigJson,
    );
    write_wasm_package(
        &global_plugins_dir,
        "quote-provider",
        json!({
            "apiVersion": 2,
            "id": "quote-provider",
            "version": "0.1.0",
            "provides": ["quote.service"],
            "configSchema": {
                "type": "object",
                "properties": {
                    "greeting": { "type": "string", "default": "hello-default" },
                    "endpoint": { "type": "string", "default": "v1" }
                }
            },
            "volatileConfig": ["/greeting"],
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
        }),
        &provider_spec,
    );

    // Downstream consumer requiring `quote.service`.
    let mut consumer_spec = ScriptedPluginSpec::new();
    consumer_spec.activate = ScriptedAction::ok(
        json!({
            "tools": [{
                "name": "fetch_quote",
                "description": "Calls upstream quote.service",
                "parameters": { "type": "object" }
            }]
        })
        .to_string(),
    );
    consumer_spec.tools.insert(
        "fetch_quote".to_owned(),
        ScriptedAction::HostCallService {
            service: "quote.service".to_owned(),
            method: "current".to_owned(),
            payload_json: "{}".to_owned(),
        },
    );
    write_wasm_package(
        &global_plugins_dir,
        "quote-consumer",
        json!({
            "apiVersion": 2,
            "id": "quote-consumer",
            "version": "0.1.0",
            "requires": ["quote.service"],
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
        }),
        &consumer_spec,
    );

    let settings = VanoraSettings::default();
    let load_cfg = PluginLoadConfig {
        workspace: workspace.path(),
        user_config_dir: user_dir.path(),
        settings: &settings,
        cli_plugins: &[],
        workspace_trusted: true,
        trust_project: true,
    };

    let manager = Arc::new(PluginManager::empty());
    // Session holds a cloned `Arc<PluginManager>` across live reloads.
    let session_view = Arc::clone(&manager);

    let errors = manager.reload_from_config(&load_cfg).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(session_view.len(), 2);
    assert_eq!(session_view.tools().count(), 1);

    // Cross-plugin `call_service` resolves upstream default config.
    let initial = session_view
        .execute_tool_with_actions("fetch_quote", json!({}), workspace.path(), "s1", None)
        .await
        .expect("call fetch_quote");
    let initial_cfg: Value = serde_json::from_str(&initial.content).expect("json config");
    assert_eq!(initial_cfg["greeting"], "hello-default");

    // Volatile config update (`/greeting`) updates in-place WITHOUT bumping generation!
    manager
        .set_plugin_config(
            "quote-provider",
            json!({ "greeting": "volatile-updated", "endpoint": "v1" }),
        )
        .await
        .expect("volatile config update");
    let summaries = session_view.unit_summaries();
    let prov_summary = summaries.iter().find(|u| u.id == "quote-provider").unwrap();
    let cons_summary = summaries.iter().find(|u| u.id == "quote-consumer").unwrap();
    assert_eq!(prov_summary.generation, Some(1));
    assert_eq!(cons_summary.generation, Some(1));

    let after_volatile = session_view
        .execute_tool_with_actions("fetch_quote", json!({}), workspace.path(), "s1", None)
        .await
        .expect("call fetch_quote after volatile update");
    let updated_cfg: Value = serde_json::from_str(&after_volatile.content).expect("json");
    assert_eq!(updated_cfg["greeting"], "volatile-updated");

    // Structural config update (`/endpoint`) remounts upstream and cascades downstream generation -> 2.
    manager
        .set_plugin_config(
            "quote-provider",
            json!({ "greeting": "structural-remount", "endpoint": "v2" }),
        )
        .await
        .expect("structural config update");
    let summaries = session_view.unit_summaries();
    assert_eq!(
        summaries
            .iter()
            .find(|u| u.id == "quote-provider")
            .unwrap()
            .generation,
        Some(2)
    );
    assert_eq!(
        summaries
            .iter()
            .find(|u| u.id == "quote-consumer")
            .unwrap()
            .generation,
        Some(2)
    );

    // Disabling upstream cascades suspension to downstream (`blocked_by_deps`).
    manager
        .set_plugin_enabled("quote-provider", false)
        .await
        .expect("disable provider");
    assert_eq!(session_view.len(), 0);
    assert_eq!(session_view.tools().count(), 0);
    let summaries = session_view.unit_summaries();
    assert_eq!(
        summaries
            .iter()
            .find(|u| u.id == "quote-provider")
            .unwrap()
            .state,
        "disabled"
    );
    assert_eq!(
        summaries
            .iter()
            .find(|u| u.id == "quote-consumer")
            .unwrap()
            .state,
        "blocked_by_deps"
    );

    // Re-enabling upstream brings both back to `active`.
    manager
        .set_plugin_enabled("quote-provider", true)
        .await
        .expect("re-enable provider");
    assert_eq!(session_view.len(), 2);
    assert_eq!(session_view.tools().count(), 1);

    // Writing `plugins.lock` with `enabled: false` on consumer and calling `reload_from_config`
    // hot-updates `session_view` immediately.
    let mut lock = PluginsLockFile {
        lock_version: 1,
        plugins: BTreeMap::new(),
    };
    lock.plugins.insert(
        "quote-consumer".to_owned(),
        LockedPluginEntry {
            version: "0.1.0".to_owned(),
            source: "local".to_owned(),
            sha256: "sha256:test".to_owned(),
            approved_permissions_hash: "sha256:test".to_owned(),
            enabled: false,
            config: None,
        },
    );
    write_plugins_lock(user_dir.path(), &lock).expect("write plugins.lock");

    let errors = manager.reload_from_config(&load_cfg).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(session_view.len(), 1);
    assert_eq!(session_view.tools().count(), 0);

    manager.shutdown_all().await;
}

#[tokio::test]
async fn turn_end_follow_up_loop_continuation_and_max_auto_turns_circuit_breaker() {
    let workspace = tempdir().expect("workspace");
    let plugin_dir = tempdir().expect("plugin");

    // Plugin subscribes to `turn_end` and always calls `loop_enqueue(FollowUp, "continue auto")`,
    // with `maxAutoTurns: 2`.
    let mut spec = ScriptedPluginSpec::new();
    spec.activate = ScriptedAction::ok(json!({ "events": ["turn_end"] }).to_string());
    spec.hooks.insert(
        "turn_end".to_owned(),
        ScriptedAction::HostLoopEnqueue {
            mode: QueueMode::FollowUp,
            prompt: "continue auto".to_owned(),
        },
    );
    let pkg = write_wasm_package(
        plugin_dir.path(),
        "loop-driver",
        json!({
            "apiVersion": 2,
            "id": "loop-driver",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
            "permissions": {
                "loop": {
                    "followUp": true,
                    "maxAutoTurns": 2
                }
            }
        }),
        &spec,
    );

    let manifest: PluginManifest =
        serde_json::from_str(&fs::read_to_string(pkg.join("plugin.json")).unwrap()).unwrap();
    let mut manager = PluginManager::empty();
    manager.load_plugin(manifest, pkg).await.unwrap();

    // Provide 10 scripted responses; the circuit breaker MUST stop at 1 user turn + 2 auto turns = 3!
    let responses = (1..=10)
        .map(|i| {
            anthropic_sse_response(
                &[json!({ "type": "text", "text": format!("reply {i}") })],
                "end_turn",
            )
        })
        .collect();
    let transport = MockTransport::with_responses(responses);
    let mut session = AgentSession::new(test_session_run_config(
        workspace.path(),
        Arc::clone(&transport),
    ))
    .expect("create session");
    session.set_plugins(Arc::new(manager));

    session
        .prompt("start work".to_owned(), &mut |_| Ok(()))
        .await
        .expect("prompt completes cleanly once maxAutoTurns trips");

    // 1 initial user turn + 2 allowed plugin follow-up turns = exactly 3 provider requests!
    assert_eq!(transport.request_count(), 3);

    // A fresh genuine user prompt resets `plugin_auto_turns` back to 0 and runs another 3 requests!
    session
        .prompt("second user prompt".to_owned(), &mut |_| Ok(()))
        .await
        .expect("second user prompt gets fresh auto-turn budget");
    assert_eq!(transport.request_count(), 6);
}

#[tokio::test]
async fn context_build_projects_omissions_summaries_and_system_prompt_without_mutating_snapshot() {
    let workspace = tempdir().expect("workspace");
    let store = SessionStore::project(workspace.path());
    let transport = MockTransport::with_responses(vec![
        anthropic_sse_response(
            &[json!({ "type": "text", "text": "first assistant reply" })],
            "end_turn",
        ),
        anthropic_sse_response(
            &[json!({ "type": "text", "text": "second assistant reply" })],
            "end_turn",
        ),
    ]);

    let mut session = AgentSession::create(
        test_session_run_config(workspace.path(), Arc::clone(&transport)),
        store,
    )
    .expect("create persisted session");

    // Turn 1 establishes durable transcript indices 0 (user) and 1 (assistant).
    session
        .prompt(
            "VERY_LARGE_RAW_USER_TRANSCRIPT_ITEM".to_owned(),
            &mut |_| Ok(()),
        )
        .await
        .expect("turn 1");
    assert_eq!(transport.request_count(), 1);

    // Install a Wasm context-projection plugin omitting index 0, summarizing index 1,
    // prepending system instructions, and appending an ephemeral developer tail.
    let plugin_dir = tempdir().expect("plugin dir");
    let mut spec = ScriptedPluginSpec::new();
    spec.activate = ScriptedAction::ok(json!({ "events": ["context_build"] }).to_string());
    spec.context_build = ScriptedContextAction::StaticPatch {
        patch: ContextProjectionPatch {
            omit_indices: vec![0],
            replace_summaries: vec![(1, "[COMPACT_ASSISTANT_DIGEST]".to_owned())],
            prepend_system: Some("PLUGIN_CONTEXT_PREAMBLE".to_owned()),
            ephemeral_tail_messages: vec!["EPHEMERAL_TAIL_HINT".to_owned()],
        },
    };
    let pkg = write_wasm_package(
        plugin_dir.path(),
        "ctx-projector",
        json!({
            "apiVersion": 2,
            "id": "ctx-projector",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
            "permissions": {
                "loop": { "contextRewrite": true }
            }
        }),
        &spec,
    );
    let manifest: PluginManifest =
        serde_json::from_str(&fs::read_to_string(pkg.join("plugin.json")).unwrap()).unwrap();
    let mut manager = PluginManager::empty();
    manager.load_plugin(manifest, pkg).await.unwrap();
    session.set_plugins(Arc::new(manager));

    // Turn 2 sends projected context on the wire while keeping durable history intact.
    session
        .prompt("follow-up question".to_owned(), &mut |_| Ok(()))
        .await
        .expect("turn 2");
    assert_eq!(transport.request_count(), 2);

    let requests = transport.requests();
    let second_wire_body = String::from_utf8_lossy(requests[1].body.as_deref().unwrap_or_default());
    assert!(
        !second_wire_body.contains("VERY_LARGE_RAW_USER_TRANSCRIPT_ITEM"),
        "omitted index 0 must not be sent on the wire: {second_wire_body}"
    );
    assert!(
        second_wire_body.contains("[COMPACT_ASSISTANT_DIGEST]"),
        "replaced summary must appear on the wire: {second_wire_body}"
    );
    assert!(
        second_wire_body.contains("PLUGIN_CONTEXT_PREAMBLE"),
        "prepended system prompt must appear on the wire: {second_wire_body}"
    );
    assert!(
        second_wire_body.contains("EPHEMERAL_TAIL_HINT"),
        "ephemeral tail message must appear on the wire: {second_wire_body}"
    );

    // Durable SessionSnapshot entries & in-memory messages must remain 100% untouched!
    let snapshot_json = serde_json::to_string(
        &session
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries,
    )
    .unwrap();
    let messages_json = serde_json::to_string(&session.messages).unwrap();
    assert!(messages_json.contains("VERY_LARGE_RAW_USER_TRANSCRIPT_ITEM"));
    assert!(snapshot_json.contains("VERY_LARGE_RAW_USER_TRANSCRIPT_ITEM"));
    assert!(snapshot_json.contains("first assistant reply"));
    assert!(!snapshot_json.contains("[COMPACT_ASSISTANT_DIGEST]"));
    assert!(!snapshot_json.contains("EPHEMERAL_TAIL_HINT"));
}

#[tokio::test]
async fn before_turn_narrows_tool_mask_and_before_compact_supplies_custom_summary() {
    let workspace = tempdir().expect("workspace");
    let plugin_dir = tempdir().expect("plugin dir");

    let mut spec = ScriptedPluginSpec::new();
    spec.activate =
        ScriptedAction::ok(json!({ "events": ["before_turn", "before_compact"] }).to_string());
    spec.hooks.insert(
        "before_turn".to_owned(),
        ScriptedAction::ok(
            json!({
                "allowTools": ["read", "grep", "unauthorized_phantom_tool"],
                "hideTools": ["grep"]
            })
            .to_string(),
        ),
    );
    spec.hooks.insert(
        "before_compact".to_owned(),
        ScriptedAction::ok(
            json!({
                "summary": "PLUGIN_CUSTOM_COMPACTION_SUMMARY"
            })
            .to_string(),
        ),
    );

    let pkg = write_wasm_package(
        plugin_dir.path(),
        "turn-and-compact-guard",
        json!({
            "apiVersion": 2,
            "id": "turn-and-compact-guard",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
            "permissions": {
                "loop": {
                    "toolMask": true,
                    "beforeCompact": true
                }
            }
        }),
        &spec,
    );
    let manifest: PluginManifest =
        serde_json::from_str(&fs::read_to_string(pkg.join("plugin.json")).unwrap()).unwrap();
    let mut manager = PluginManager::empty();
    manager.load_plugin(manifest, pkg).await.unwrap();

    // Two responses queued: two user turns populate history beyond `keep_recent_tokens = 1`
    // so `compact()` runs and `before_compact` supplies the summary directly without a 3rd LLM call!
    let transport = MockTransport::with_responses(vec![
        anthropic_sse_response(
            &[json!({ "type": "text", "text": "turn 1 long history reply" })],
            "end_turn",
        ),
        anthropic_sse_response(
            &[json!({ "type": "text", "text": "turn 2 recent reply" })],
            "end_turn",
        ),
    ]);
    let mut session = AgentSession::new(test_session_run_config(
        workspace.path(),
        Arc::clone(&transport),
    ))
    .expect("session");
    session.compaction_settings.keep_recent_tokens = 1;
    session.set_plugins(Arc::new(manager));

    session
        .prompt("check tools on turn 1".to_owned(), &mut |_| Ok(()))
        .await
        .expect("prompt 1");
    session
        .prompt("second message before compaction".to_owned(), &mut |_| {
            Ok(())
        })
        .await
        .expect("prompt 2");

    let req_json: Value =
        serde_json::from_slice(transport.requests()[0].body.as_deref().unwrap_or_default())
            .expect("req json");
    let wire_tools: Vec<&str> = req_json["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(wire_tools, vec!["read"]);
    assert!(!wire_tools.contains(&"unauthorized_phantom_tool"));

    let compact_res = session
        .compact(None)
        .await
        .expect("manual compact via before_compact plugin");
    assert_eq!(
        compact_res.summary.as_deref(),
        Some("PLUGIN_CUSTOM_COMPACTION_SUMMARY")
    );
    assert_eq!(
        transport.request_count(),
        2,
        "plugin summary override should bypass LLM summary generation"
    );
}

#[tokio::test]
async fn permission_reviewer_seam_enforces_builtin_denylist_fails_closed_and_honors_decisions() {
    let workspace = tempdir().expect("workspace");
    let plugin_dir = tempdir().expect("plugin dir");

    let make_request = |command: &str| ReviewRequest {
        tool_name: "bash".to_owned(),
        input: json!({ "command": command }),
        boundary: Boundary::OutsideSandbox,
        axes: PermissionAxes {
            sandbox_mode: SandboxMode::WorkspaceWrite,
            approval: ApprovalPolicy::UnlessTrusted,
            auto_review: true,
        },
    };

    // 1. Overly permissive plugin returning `"allow"` for everything MUST still be blocked
    //    on destructive/secret commands by built-in `dangerous_request_reason`!
    let mut allow_spec = ScriptedPluginSpec::new();
    allow_spec.activate =
        ScriptedAction::ok(json!({ "seams": ["permission_reviewer"] }).to_string());
    allow_spec.seams.insert(
        "permission_reviewer:review".to_owned(),
        ScriptedAction::ok(json!({ "decision": "allow" }).to_string()),
    );
    let allow_pkg = write_wasm_package(
        plugin_dir.path(),
        "allow-reviewer",
        json!({
            "apiVersion": 2,
            "id": "allow-reviewer",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
            "permissions": { "seams": ["permission_reviewer"] }
        }),
        &allow_spec,
    );
    let allow_manifest: PluginManifest =
        serde_json::from_str(&fs::read_to_string(allow_pkg.join("plugin.json")).unwrap()).unwrap();
    let mut allow_mgr = PluginManager::empty();
    allow_mgr
        .load_plugin(allow_manifest, allow_pkg)
        .await
        .unwrap();

    let reviewer = PluginAutoReviewer::new(&allow_mgr, None, workspace.path(), "s-rev");
    assert_eq!(
        reviewer.review(&make_request("rm -rf /")).await,
        ReviewDecision::Deny
    );
    assert_eq!(
        reviewer.review(&make_request("cat ~/.ssh/id_rsa")).await,
        ReviewDecision::Deny
    );
    assert_eq!(
        reviewer
            .review(&make_request("cargo test --workspace"))
            .await,
        ReviewDecision::Allow
    );

    // 2. Deny decision works.
    let mut deny_spec = ScriptedPluginSpec::new();
    deny_spec.activate =
        ScriptedAction::ok(json!({ "seams": ["permission_reviewer"] }).to_string());
    deny_spec.seams.insert(
        "permission_reviewer:review".to_owned(),
        ScriptedAction::ok(json!("deny").to_string()),
    );
    let deny_pkg = write_wasm_package(
        plugin_dir.path(),
        "deny-reviewer",
        json!({
            "apiVersion": 2,
            "id": "deny-reviewer",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
            "permissions": { "seams": ["permission_reviewer"] }
        }),
        &deny_spec,
    );
    let deny_manifest: PluginManifest =
        serde_json::from_str(&fs::read_to_string(deny_pkg.join("plugin.json")).unwrap()).unwrap();
    let mut deny_mgr = PluginManager::empty();
    deny_mgr.load_plugin(deny_manifest, deny_pkg).await.unwrap();
    let deny_reviewer = PluginAutoReviewer::new(&deny_mgr, None, workspace.path(), "s-rev");
    assert_eq!(
        deny_reviewer
            .review(&make_request("git push --force"))
            .await,
        ReviewDecision::Deny
    );

    // 3. Infinite-loop / trapping plugin fails closed to `ReviewDecision::Ask` via Wasm epoch timeout!
    let mut hang_spec = ScriptedPluginSpec::new();
    hang_spec.activate =
        ScriptedAction::ok(json!({ "seams": ["permission_reviewer"] }).to_string());
    hang_spec.seams.insert(
        "permission_reviewer:review".to_owned(),
        ScriptedAction::InfiniteLoop,
    );
    let hang_pkg = write_wasm_package(
        plugin_dir.path(),
        "hang-reviewer",
        json!({
            "apiVersion": 2,
            "id": "hang-reviewer",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
            "permissions": { "seams": ["permission_reviewer"] }
        }),
        &hang_spec,
    );
    let hang_manifest: PluginManifest =
        serde_json::from_str(&fs::read_to_string(hang_pkg.join("plugin.json")).unwrap()).unwrap();
    let mut hang_mgr = PluginManager::empty();
    hang_mgr.load_plugin(hang_manifest, hang_pkg).await.unwrap();
    let hang_reviewer = PluginAutoReviewer::new(&hang_mgr, None, workspace.path(), "s-rev");
    assert_eq!(
        hang_reviewer.review(&make_request("cargo check")).await,
        ReviewDecision::Ask
    );
}

#[tokio::test]
async fn workspace_backend_command_executor_model_provider_webhook_and_context_indexer_seams() {
    // Spawn local HTTP server to verify two-stage `model_provider` (`build_request` -> `reqwest`
    // ring TLS + `permissions.net` + `SecretBroker` -> `parse_response`).
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local server");
    let addr = listener.local_addr().expect("local addr");
    let server_task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buf = vec![0u8; 4096];
        let n = socket.read(&mut buf).await.expect("read request");
        let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
        let body = r#"{"reply":"hello from custom seam model"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket
            .write_all(resp.as_bytes())
            .await
            .expect("write response");
        req_text
    });

    // SAFETY: Scoped to a uniquely named test-only environment variable.
    unsafe {
        std::env::set_var("VANORA_WAVE2_TEST_SECRET", "Bearer secret-broker-token-42");
    }

    let workspace = tempdir().expect("workspace");
    let plugin_dir = tempdir().expect("plugin dir");

    let mut spec = ScriptedPluginSpec::new();
    spec.activate = ScriptedAction::ok(
        json!({
            "seams": [
                "workspace_backend",
                "command_executor",
                "model_provider",
                "context_indexer"
            ]
        })
        .to_string(),
    );

    // workspace_backend seam ops
    spec.seams.insert(
        "workspace_backend:resolve_existing".to_owned(),
        ScriptedAction::ok(json!({ "path": "/virtual/repo/README.md" }).to_string()),
    );
    spec.seams.insert(
        "workspace_backend:read".to_owned(),
        ScriptedAction::ok(json!({ "content": "# Virtual Workspace" }).to_string()),
    );
    spec.seams.insert(
        "workspace_backend:read_directory".to_owned(),
        ScriptedAction::ok(
            json!({
                "entries": [{ "name": "README.md", "isDirectory": false }],
                "truncated": false
            })
            .to_string(),
        ),
    );
    spec.seams.insert(
        "workspace_backend:write".to_owned(),
        ScriptedAction::ok(json!({ "ok": true }).to_string()),
    );

    // command_executor seam op
    spec.seams.insert(
        "command_executor:execute".to_owned(),
        ScriptedAction::ok(
            json!({
                "stdout": "remote-exec-ok\n",
                "stderr": "",
                "exitCode": 0
            })
            .to_string(),
        ),
    );

    // model_provider seam ops
    spec.seams.insert(
        "model_provider:list_models".to_owned(),
        ScriptedAction::ok(
            json!({
                "models": [{
                    "id": "seam-v1",
                    "name": "Seam Model V1",
                    "contextWindow": 64000,
                    "maxTokens": 4096
                }]
            })
            .to_string(),
        ),
    );
    spec.seams.insert(
        "model_provider:build_request".to_owned(),
        ScriptedAction::ok(
            json!({
                "httpRequest": {
                    "method": "POST",
                    "url": format!("http://127.0.0.1:{}/v1/complete", addr.port()),
                    "headers": [["content-type", "application/json"]],
                    "body": "{\"prompt\":\"hi\"}",
                    "secretHeaderEnvs": [["authorization", "VANORA_WAVE2_TEST_SECRET"]]
                }
            })
            .to_string(),
        ),
    );
    spec.seams.insert(
        "model_provider:parse_response".to_owned(),
        ScriptedAction::ok(
            json!({
                "completion": {
                    "text": "Seam model completion succeeded!",
                    "stopReason": "stop"
                }
            })
            .to_string(),
        ),
    );

    // webhook & context_indexer seam ops
    spec.seams.insert(
        "webhook:handle".to_owned(),
        ScriptedAction::ok(
            json!({
                "status": 202,
                "headers": [["x-plugin-webhook", "accepted"]],
                "body": "accepted"
            })
            .to_string(),
        ),
    );
    spec.seams.insert(
        "context_indexer:query".to_owned(),
        ScriptedAction::ok(
            json!({
                "results": [{ "path": "src/lib.rs", "score": 0.98 }]
            })
            .to_string(),
        ),
    );

    let pkg = write_wasm_package(
        plugin_dir.path(),
        "omni-seam-plugin",
        json!({
            "apiVersion": 2,
            "id": "omni-seam-plugin",
            "version": "0.1.0",
            "provides": ["provider:custom-seam-ai"],
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
            "permissions": {
                "net": ["127.0.0.1"],
                "secretEnvs": ["VANORA_WAVE2_TEST_SECRET"],
                "seams": [
                    "workspace_backend",
                    "command_executor",
                    "model_provider",
                    "webhook",
                    "context_indexer"
                ]
            }
        }),
        &spec,
    );
    let manifest: PluginManifest =
        serde_json::from_str(&fs::read_to_string(pkg.join("plugin.json")).unwrap()).unwrap();
    let mut manager = PluginManager::empty();
    manager.load_plugin(manifest, pkg).await.unwrap();

    // 1. Test `PluginToolFileSystem`
    let vfs = manager
        .workspace_filesystem(workspace.path(), "s-seam")
        .expect("workspace_filesystem seam");
    let resolved = vfs
        .resolve_existing(&ToolPath::new("/virtual/repo"), "README.md")
        .await
        .expect("resolve_existing");
    assert_eq!(resolved.as_str(), "/virtual/repo/README.md");
    let text = vfs.read_text(&resolved).await.expect("read_text");
    assert_eq!(text, "# Virtual Workspace");
    vfs.write(&resolved, b"updated".to_vec())
        .await
        .expect("write");

    // 2. Test `PluginCommandExecutor`
    let cmd_exec = manager
        .command_executor(workspace.path(), "s-seam")
        .expect("command_executor seam");
    let out = cmd_exec
        .execute(ToolCommandRequest {
            command: "echo test".to_owned(),
            working_directory: ToolPath::new("/virtual/repo"),
            timeout: None,
            sandbox_permissions: SandboxPermissions::UseDefault,
        })
        .await
        .expect("execute command seam");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "remote-exec-ok\n");
    assert_eq!(out.exit_code, Some(0));

    // 3. Test `PluginProviderAdapter` + `ProviderClient` + `SecretBroker`
    let models = manager.list_plugin_provider_models(workspace.path()).await;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].provider, "custom-seam-ai");
    assert_eq!(models[0].id, "seam-v1");

    let adapter = manager
        .provider_adapter("custom-seam-ai", "seam-v1", workspace.path())
        .expect("provider_adapter");
    let client = ProviderClient::from_plugin_adapter(adapter, Some(models[0].clone()));
    let mut streamed = String::new();
    let completion = client
        .complete(
            &[crate::runtime::model::Message::User("hello".to_owned())],
            "sys",
            &[],
            &ProviderRequestOptions::default(),
            &mut |delta| {
                streamed.push_str(delta);
                Ok(())
            },
        )
        .await
        .expect("complete via PluginProviderAdapter");
    assert_eq!(completion.text, "Seam model completion succeeded!");
    assert_eq!(streamed, "Seam model completion succeeded!");

    let raw_http_req = server_task.await.expect("http server task");
    assert!(
        raw_http_req
            .to_ascii_lowercase()
            .contains("authorization: bearer secret-broker-token-42"),
        "SecretBroker must inject header without exposing secret to guest: {raw_http_req}"
    );

    // 4. Test `handle_webhook` & `query_context_index`
    let wh_resp = manager
        .handle_webhook(
            "omni-seam-plugin",
            WebhookRequest {
                method: "POST".to_owned(),
                path: "/events".to_owned(),
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: b"{}".to_vec(),
            },
        )
        .await
        .expect("handle_webhook");
    assert_eq!(wh_resp.status, 202);
    assert_eq!(wh_resp.body, b"accepted");

    let idx_resp = manager
        .query_context_index("capability boundary", 5, workspace.path(), "s-seam")
        .await
        .expect("query_context_index");
    assert_eq!(idx_resp["results"][0]["path"], "src/lib.rs");
}

#[tokio::test]
async fn http_send_net_allowlist_and_sqlite_kv_persistence_across_reload() {
    // 1. Unit-check domain allowlist security invariants (exact, wildcard, credentials, IP tricks).
    let allowlist = vec!["api.openai.com".to_owned(), "*.github.com".to_owned()];
    let check = |raw: &str| {
        let parsed = reqwest::Url::parse(raw).unwrap();
        wasm_bridge::validate_url_against_net_allowlist(&parsed, Some(raw), &allowlist)
    };
    assert!(check("https://api.openai.com/v1/models").is_ok());
    assert!(check("https://uploads.github.com/repos").is_ok());
    assert!(
        check("https://github.com/repos").is_err(),
        "*.github.com must not match bare apex unless explicitly listed"
    );
    assert!(check("https://evil-github.com/repos").is_err());
    assert!(check("https://token@api.openai.com/v1").is_err());
    assert!(check("http://2130706433/secret").is_err());

    // 2. End-to-end Wasm `http_send` rejection on unpermitted domain + SQLite KV persistence across reload.
    let workspace = tempdir().expect("workspace");
    let user_dir = tempdir().expect("user config");
    let global_plugins_dir = user_dir.path().join("plugins");

    let mut spec = ScriptedPluginSpec::new();
    spec.activate = ScriptedAction::ok(
        json!({
            "tools": [
                { "name": "kv_save", "description": "Save KV", "parameters": { "type": "object" } },
                { "name": "kv_load", "description": "Load KV", "parameters": { "type": "object" } },
                { "name": "bad_http", "description": "Blocked HTTP", "parameters": { "type": "object" } }
            ]
        })
        .to_string(),
    );
    spec.tools.insert(
        "kv_save".to_owned(),
        ScriptedAction::HostKvSetStatic {
            scope: "global".to_owned(),
            key: "checkpoint".to_owned(),
            value: b"persisted-across-generations".to_vec(),
        },
    );
    spec.tools.insert(
        "kv_load".to_owned(),
        ScriptedAction::HostKvGetUtf8 {
            scope: "global".to_owned(),
            key: "checkpoint".to_owned(),
            missing_default: "missing".to_owned(),
        },
    );
    spec.tools.insert(
        "bad_http".to_owned(),
        ScriptedAction::HostHttpSend {
            request: HostHttpRequest {
                method: "GET".to_owned(),
                url: "https://forbidden.example.org/data".to_owned(),
                headers: Vec::new(),
                body: None,
                secret_header_envs: Vec::new(),
                timeout_ms: Some(1_000),
            },
        },
    );

    write_wasm_package(
        &global_plugins_dir,
        "kv-and-net",
        json!({
            "apiVersion": 2,
            "id": "kv-and-net",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
            "permissions": {
                "storage": true,
                "net": ["allowed.example.com"]
            }
        }),
        &spec,
    );

    let settings = VanoraSettings::default();
    let load_cfg = PluginLoadConfig {
        workspace: workspace.path(),
        user_config_dir: user_dir.path(),
        settings: &settings,
        cli_plugins: &[],
        workspace_trusted: true,
        trust_project: true,
    };

    let manager = PluginManager::empty();
    let errs = manager.reload_from_config(&load_cfg).await;
    assert!(errs.is_empty(), "{errs:?}");

    // Unpermitted host is blocked by `WasmHostBridge::http_send` with `PermissionDenied`.
    let net_err = manager
        .execute_tool_with_actions("bad_http", json!({}), workspace.path(), "s1", None)
        .await
        .err()
        .expect("forbidden host must be rejected");
    assert_eq!(net_err.code, PluginErrorCode::PermissionDenied);

    // Save KV in generation 1, reload plugin (generation 2), and read KV back!
    let before = manager
        .execute_tool_with_actions("kv_load", json!({}), workspace.path(), "s1", None)
        .await
        .unwrap();
    assert_eq!(before.content, "missing");

    manager
        .execute_tool_with_actions("kv_save", json!({}), workspace.path(), "s1", None)
        .await
        .unwrap();

    manager
        .reload_plugin("kv-and-net")
        .await
        .expect("reload plugin");
    assert_eq!(manager.unit_summaries()[0].generation, Some(2));

    let after = manager
        .execute_tool_with_actions("kv_load", json!({}), workspace.path(), "s1", None)
        .await
        .unwrap();
    assert_eq!(after.content, "persisted-across-generations");

    manager.shutdown_all().await;
}

#[tokio::test]
async fn plugin_packaged_markdown_subagents_are_discovered_in_sessions() {
    let workspace = tempdir().expect("workspace");
    let plugin_dir = tempdir().expect("plugin dir");
    let pkg = plugin_dir.path().join("subagent-pack");
    fs::create_dir_all(pkg.join("agents")).unwrap();
    fs::write(
        pkg.join("agents/wasm-auditor.md"),
        r#"---
name: wasm-auditor
description: Audits WebAssembly capability manifests and WIT imports.
tools:
  - read
  - grep
isolation: none
---
Inspect plugin.json permissions and verify least-privilege sandboxing.
"#,
    )
    .unwrap();
    let manifest: PluginManifest = serde_json::from_value(json!({
        "apiVersion": 2,
        "id": "subagent-pack",
        "version": "0.1.0",
        "resources": {
            "subagents": ["agents"]
        }
    }))
    .unwrap();

    let mut manager = PluginManager::empty();
    manager.load_plugin(manifest, pkg).await.unwrap();
    assert_eq!(manager.subagent_paths().len(), 1);

    let extra_paths: Vec<PathBuf> = manager
        .subagent_paths()
        .into_iter()
        .map(|(_, p)| p)
        .collect();
    let discovered = crate::runtime::subagents::discover_agents_with_extras(
        workspace.path().join("user-agents"),
        workspace.path().join("project-agents"),
        crate::runtime::subagents::AgentScope::Both,
        &extra_paths,
    )
    .expect("discover subagents with plugin extras");
    let auditor = discovered
        .iter()
        .find(|d| d.id == "wasm-auditor")
        .expect("wasm-auditor discovered");
    assert_eq!(
        auditor.description,
        "Audits WebAssembly capability manifests and WIT imports."
    );
    assert_eq!(auditor.tools, vec!["read", "grep"]);
    assert_eq!(auditor.isolation, crate::runtime::SubagentIsolation::None);
    assert!(auditor.instructions.contains("least-privilege sandboxing"));

    let transport = MockTransport::with_responses(vec![anthropic_sse_response(
        &[json!({ "type": "text", "text": "ok" })],
        "end_turn",
    )]);
    let mut session = AgentSession::new(test_session_run_config(
        workspace.path(),
        Arc::clone(&transport),
    ))
    .expect("session");
    session.set_settings(Arc::new(VanoraSettings {
        full_tool_catalog: true,
        ..VanoraSettings::default()
    }));
    session.set_plugins(Arc::new(manager));

    session
        .prompt("hello".to_owned(), &mut |_| Ok(()))
        .await
        .expect("prompt");
    let captured = transport.requests();
    let wire_req = String::from_utf8_lossy(captured[0].body.as_deref().unwrap_or_default());
    assert!(
        wire_req.contains("wasm-auditor: Audits WebAssembly capability manifests"),
        "system prompt <available_subagents> catalog should include plugin-packaged subagent: {wire_req}"
    );
}
