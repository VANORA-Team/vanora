//! End-to-end integration tests for the `vanora_core::wasm_host` runtime.

use std::{
    collections::HashMap,
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use vanora_core::wasm_host::{
    BoxFuture, CacheStatus, ContextItemMeta, ContextProjectionPatch, HostBridge, HostHttpRequest,
    HostHttpResponse, NoopHostBridge, PluginKvConfig, PluginKvStore, QueueMode, ScriptedAction,
    ScriptedContextAction, ScriptedPluginSpec, ScriptedUnitAction, SecretBroker, SessionCtx,
    WasmCallTimeouts, WasmEngine, WasmError, WasmErrorCode, WasmPluginHost, WasmPluginHostConfig,
    WasmResourceLimits, WasmResult, build_json_scripted_component,
};

#[derive(Default)]
struct RecordingBridge {
    logs: Mutex<Vec<(String, String)>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    enqueued: Mutex<Vec<(QueueMode, String)>>,
    service_calls: Mutex<Vec<(String, String, String)>>,
    http_requests_seen: Mutex<Vec<HostHttpRequest>>,
    secret_broker: SecretBroker,
    secrets: HashMap<String, String>,
    env_lookup_attempts: AtomicUsize,
    ask_user_delay: Duration,
    ask_user_reply: String,
}

impl RecordingBridge {
    fn new() -> Self {
        let mut secrets = HashMap::new();
        secrets.insert(
            "API_TOKEN".to_owned(),
            "sk-live-super-secret-999".to_owned(),
        );
        secrets.insert("ORG_ID".to_owned(), "org-vanora".to_owned());
        secrets.insert("API_TOKEN_SUFFIX".to_owned(), "suffix".to_owned());

        Self {
            logs: Mutex::new(Vec::new()),
            files: Mutex::new(HashMap::new()),
            enqueued: Mutex::new(Vec::new()),
            service_calls: Mutex::new(Vec::new()),
            http_requests_seen: Mutex::new(Vec::new()),
            secret_broker: SecretBroker::new(["API_TOKEN", "ORG_ID", "API_TOKEN_SUFFIX"]),
            secrets,
            env_lookup_attempts: AtomicUsize::new(0),
            ask_user_delay: Duration::ZERO,
            ask_user_reply: "{\"approved\":true}".to_owned(),
        }
    }
}

impl HostBridge for RecordingBridge {
    fn log(&self, level: &str, message: &str) {
        self.logs
            .lock()
            .unwrap()
            .push((level.to_owned(), message.to_owned()));
    }

    fn fs_read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, WasmResult<Vec<u8>>> {
        Box::pin(async move {
            self.files
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .ok_or_else(|| WasmError::io_error(format!("missing virtual file: {path}")))
        })
    }

    fn fs_write<'a>(
        &'a self,
        path: &'a str,
        content: Vec<u8>,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            let bytes = content.len();
            self.files.lock().unwrap().insert(path.to_owned(), content);
            Ok(format!("wrote {bytes} bytes to {path}"))
        })
    }

    fn http_send<'a>(
        &'a self,
        req: HostHttpRequest,
    ) -> BoxFuture<'a, WasmResult<HostHttpResponse>> {
        Box::pin(async move {
            let applied = self.secret_broker.apply_to_request(&req, |var| {
                self.env_lookup_attempts.fetch_add(1, Ordering::SeqCst);
                self.secrets.get(var).cloned()
            })?;
            self.http_requests_seen
                .lock()
                .unwrap()
                .push(applied.clone());
            let summary = serde_json::json!({
                "method": applied.method,
                "url": applied.url,
                "headerCount": applied.headers.len(),
                "bodyLen": applied.body.as_ref().map_or(0, Vec::len),
            });
            Ok(HostHttpResponse {
                status: 200,
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: summary.to_string().into_bytes(),
            })
        })
    }

    fn ask_user<'a>(&'a self, _questions_json: &'a str) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            if !self.ask_user_delay.is_zero() {
                tokio::time::sleep(self.ask_user_delay).await;
            }
            Ok(self.ask_user_reply.clone())
        })
    }

    fn loop_enqueue<'a>(
        &'a self,
        mode: QueueMode,
        prompt: &'a str,
    ) -> BoxFuture<'a, WasmResult<()>> {
        Box::pin(async move {
            self.enqueued
                .lock()
                .unwrap()
                .push((mode, prompt.to_owned()));
            Ok(())
        })
    }

    fn call_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        payload_json: &'a str,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            self.service_calls.lock().unwrap().push((
                service.to_owned(),
                method.to_owned(),
                payload_json.to_owned(),
            ));
            Ok(format!(
                "{{\"service\":\"{service}\",\"method\":\"{method}\",\"echo\":{payload_json}}}"
            ))
        })
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        input_json: &'a str,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move { Ok(format!("{{\"tool\":\"{name}\",\"in\":{input_json}}}")) })
    }
}

#[tokio::test]
async fn all_world_exports_round_trip_cleanly() {
    let mut spec = ScriptedPluginSpec::new();
    spec.activate = ScriptedAction::ok(r#"{"tools":["echo_tool"],"commands":["hello"]}"#);
    spec.on_config_change = ScriptedUnitAction::LogConfig {
        level: "info".to_owned(),
    };
    spec.shutdown_log = Some(("info".to_owned(), "plugin-shutdown-clean".to_owned()));

    spec.tools
        .insert("echo_tool".to_owned(), ScriptedAction::EchoCallSummary);
    spec.tools
        .insert("read_cfg".to_owned(), ScriptedAction::HostGetConfigJson);
    spec.commands
        .insert("hello".to_owned(), ScriptedAction::EchoPayload);
    spec.hooks.insert(
        "before_agent_start".to_owned(),
        ScriptedAction::ok(r#"{"decision":"allow"}"#),
    );
    spec.context_build = ScriptedContextAction::StaticPatch {
        patch: ContextProjectionPatch {
            omit_indices: vec![1, 4],
            replace_summaries: vec![(2, "condensed tool output".to_owned())],
            prepend_system: Some("Extra policy line".to_owned()),
            ephemeral_tail_messages: vec!["Remember active lint rules.".to_owned()],
        },
    };
    spec.services
        .insert("indexer:query".to_owned(), ScriptedAction::EchoPayload);
    spec.seams.insert(
        "compactor:summarize".to_owned(),
        ScriptedAction::EchoCallSummary,
    );
    spec.tui_init.insert(
        "status-panel".to_owned(),
        ScriptedAction::ok(r#"{"title":"Status","controls":[]}"#),
    );
    spec.tui_update
        .insert("status-panel".to_owned(), ScriptedAction::EchoPayload);

    let wasm_bytes = build_json_scripted_component(&spec).expect("build scripted component");
    let bridge = Arc::new(RecordingBridge::new());
    let cfg = WasmPluginHostConfig::new("all-exports-plugin")
        .with_bridge(Arc::clone(&bridge) as Arc<dyn HostBridge>);

    let mut host = WasmPluginHost::load(&wasm_bytes, None, cfg).expect("load wasm plugin");

    let reg = host.activate(r#"{"mode":"initial"}"#).await.unwrap();
    assert_eq!(reg, r#"{"tools":["echo_tool"],"commands":["hello"]}"#);

    host.on_config_change(r#"{"mode":"updated"}"#)
        .await
        .unwrap();
    assert_eq!(
        bridge.logs.lock().unwrap().as_slice(),
        &[("info".to_owned(), r#"{"mode":"updated"}"#.to_owned())]
    );

    let ctx = SessionCtx::new("sess-42", "/workspace/demo")
        .with_host_id("host-local")
        .with_view_only(false);

    let tool_out = host
        .execute_tool("echo_tool", r#"{"x":7}"#, &ctx)
        .await
        .unwrap();
    let parsed_tool: serde_json::Value = serde_json::from_str(&tool_out).unwrap();
    assert_eq!(parsed_tool["key"], "echo_tool");
    assert_eq!(parsed_tool["sessionId"], "sess-42");
    assert_eq!(parsed_tool["cwd"], "/workspace/demo");
    assert_eq!(parsed_tool["payload"]["x"], 7);

    let cfg_seen = host.execute_tool("read_cfg", "{}", &ctx).await.unwrap();
    assert_eq!(cfg_seen, r#"{"mode":"updated"}"#);

    let cmd_out = host
        .execute_command("hello", "--verbose world", &ctx)
        .await
        .unwrap();
    assert_eq!(cmd_out, "--verbose world");

    let hook_out = host
        .on_hook("before_agent_start", r#"{"turn":1}"#, &ctx)
        .await
        .unwrap();
    assert_eq!(hook_out, r#"{"decision":"allow"}"#);

    let items = vec![
        ContextItemMeta {
            transcript_index: 0,
            role: "user".to_owned(),
            approx_tokens: 40,
            tool_names: vec![],
            has_images: false,
            preview_text: "hi".to_owned(),
        },
        ContextItemMeta {
            transcript_index: 1,
            role: "assistant".to_owned(),
            approx_tokens: 900,
            tool_names: vec!["bash".to_owned()],
            has_images: false,
            preview_text: "long output".to_owned(),
        },
    ];
    let patch = host.on_context_build(&items, &ctx).await.unwrap();
    assert_eq!(patch.omit_indices, vec![1, 4]);
    assert_eq!(
        patch.replace_summaries,
        vec![(2, "condensed tool output".to_owned())]
    );
    assert_eq!(patch.prepend_system.as_deref(), Some("Extra policy line"));
    assert_eq!(
        patch.ephemeral_tail_messages,
        vec!["Remember active lint rules.".to_owned()]
    );

    let svc_out = host
        .handle_service("indexer", "query", r#"{"symbol":"WasmEngine"}"#)
        .await
        .unwrap();
    assert_eq!(svc_out, r#"{"symbol":"WasmEngine"}"#);

    let seam_out = host
        .invoke_seam("compactor", "summarize", r#"{"tokens":1200}"#, &ctx)
        .await
        .unwrap();
    let parsed_seam: serde_json::Value = serde_json::from_str(&seam_out).unwrap();
    assert_eq!(parsed_seam["key"], "compactor");
    assert_eq!(parsed_seam["payload"]["tokens"], 1200);

    // Exercise synchronous TUI methods directly from inside `#[tokio::test]` to guarantee
    // `vanora-tui` never hits "Cannot block the current thread from within a runtime".
    let init_out = host
        .tui_init_sync("status-panel", "--compact", &ctx)
        .unwrap();
    assert_eq!(init_out, r#"{"title":"Status","controls":[]}"#);

    let upd_out = host
        .tui_update_sync("status-panel", r#"{"key":"Enter"}"#, r#"{"step":1}"#, &ctx)
        .unwrap();
    assert_eq!(upd_out, r#"{"key":"Enter"}"#);

    let unknown_err = host
        .execute_tool("nonexistent", "{}", &ctx)
        .await
        .expect_err("unknown tool should return guest error");
    assert_eq!(unknown_err.code, WasmErrorCode::InvalidParams);
    assert!(!unknown_err.trapped);

    host.shutdown().await.unwrap();
    let logs = bridge.logs.lock().unwrap();
    assert!(
        logs.iter()
            .any(|(lvl, msg)| lvl == "info" && msg == "plugin-shutdown-clean")
    );
}

#[tokio::test]
async fn dynamic_context_build_reads_context_item_records() {
    let mut spec = ScriptedPluginSpec::new();
    spec.context_build = ScriptedContextAction::OmitOverTokenLimit {
        min_tokens: 500,
        prepend_system: Some("Pruned heavy items".to_owned()),
    };

    let wasm_bytes = build_json_scripted_component(&spec).unwrap();
    let host = WasmPluginHost::load(
        &wasm_bytes,
        None,
        WasmPluginHostConfig::new("ctx-filter-plugin"),
    )
    .unwrap();

    let ctx = SessionCtx::new("sess-ctx", "/tmp");
    let items = vec![
        ContextItemMeta {
            transcript_index: 10,
            role: "user".to_owned(),
            approx_tokens: 120,
            tool_names: vec![],
            has_images: false,
            preview_text: "short".to_owned(),
        },
        ContextItemMeta {
            transcript_index: 11,
            role: "tool".to_owned(),
            approx_tokens: 750,
            tool_names: vec!["read".to_owned(), "grep".to_owned()],
            has_images: true,
            preview_text: "large".to_owned(),
        },
        ContextItemMeta {
            transcript_index: 15,
            role: "assistant".to_owned(),
            approx_tokens: 500,
            tool_names: vec![],
            has_images: false,
            preview_text: "boundary".to_owned(),
        },
    ];

    let patch = host.on_context_build(&items, &ctx).await.unwrap();
    assert_eq!(patch.omit_indices, vec![11, 15]);
    assert_eq!(patch.prepend_system.as_deref(), Some("Pruned heavy items"));
}

#[tokio::test]
async fn host_imports_fs_http_secrets_loop_service_and_kv_round_trip() {
    let temp = TempDir::new().unwrap();
    let user_cfg_dir = temp.path().join("user-config");
    let workspace_dir = temp.path().join("workspace");

    let mut spec = ScriptedPluginSpec::new();
    spec.tools.insert(
        "write_note".to_owned(),
        ScriptedAction::HostFsWritePayload {
            path: "notes/todo.txt".to_owned(),
        },
    );
    spec.tools.insert(
        "read_note".to_owned(),
        ScriptedAction::HostFsReadUtf8 {
            path: "notes/todo.txt".to_owned(),
        },
    );
    spec.tools.insert(
        "read_missing".to_owned(),
        ScriptedAction::HostFsReadUtf8 {
            path: "notes/does-not-exist.txt".to_owned(),
        },
    );
    spec.tools.insert(
        "http_authed".to_owned(),
        ScriptedAction::HostHttpSend {
            request: HostHttpRequest {
                method: "POST".to_owned(),
                url: "https://api.example.test/v1/check".to_owned(),
                headers: vec![
                    ("x-client".to_owned(), "vanora-wasm".to_owned()),
                    ("authorization".to_owned(), "placeholder".to_owned()),
                ],
                body: Some(b"{\"ping\":1}".to_vec()),
                secret_header_envs: vec![
                    ("Authorization".to_owned(), "Bearer ${API_TOKEN}".to_owned()),
                    ("X-Org-Id".to_owned(), "ORG_ID".to_owned()),
                    (
                        "X-Combined".to_owned(),
                        "Basic ${API_TOKEN}:${API_TOKEN_SUFFIX}".to_owned(),
                    ),
                ],
                timeout_ms: Some(5_000),
            },
        },
    );
    spec.tools.insert(
        "http_forbidden_secret".to_owned(),
        ScriptedAction::HostHttpSend {
            request: HostHttpRequest {
                method: "GET".to_owned(),
                url: "https://api.example.test/v1/forbidden".to_owned(),
                headers: vec![],
                body: None,
                secret_header_envs: vec![("X-Aws".to_owned(), "AWS_SECRET_ACCESS_KEY".to_owned())],
                timeout_ms: None,
            },
        },
    );
    spec.tools.insert(
        "enqueue_steer".to_owned(),
        ScriptedAction::HostLoopEnqueue {
            mode: QueueMode::Steer,
            prompt: "Focus on failing unit tests first.".to_owned(),
        },
    );
    spec.tools.insert(
        "rpc_peer".to_owned(),
        ScriptedAction::HostCallService {
            service: "memory-index".to_owned(),
            method: "lookup".to_owned(),
            payload_json: r#"{"q":"kv"}"#.to_owned(),
        },
    );
    spec.tools.insert(
        "kv_put".to_owned(),
        ScriptedAction::HostKvSetPayload {
            scope: "workspace".to_owned(),
            key: "cursor".to_owned(),
        },
    );
    spec.tools.insert(
        "kv_fetch".to_owned(),
        ScriptedAction::HostKvGetUtf8 {
            scope: "workspace".to_owned(),
            key: "cursor".to_owned(),
            missing_default: "<none>".to_owned(),
        },
    );
    spec.tools.insert(
        "kv_del".to_owned(),
        ScriptedAction::HostKvDelete {
            scope: "workspace".to_owned(),
            key: "cursor".to_owned(),
        },
    );

    let wasm_bytes = build_json_scripted_component(&spec).unwrap();
    let bridge = Arc::new(RecordingBridge::new());
    let kv_store = Arc::new(
        PluginKvStore::new(PluginKvConfig::new(
            "capabilities-plugin",
            &user_cfg_dir,
            Some(workspace_dir.clone()),
        ))
        .unwrap(),
    );

    let ctx = SessionCtx::new("sess-cap", workspace_dir.to_string_lossy().into_owned());

    {
        let mut host = WasmPluginHost::load(
            &wasm_bytes,
            None,
            WasmPluginHostConfig::new("capabilities-plugin")
                .with_bridge(Arc::clone(&bridge) as Arc<dyn HostBridge>)
                .with_kv_store(Arc::clone(&kv_store)),
        )
        .unwrap();

        // FS write + read + error propagation
        let write_msg = host
            .execute_tool("write_note", "ship wasm host", &ctx)
            .await
            .unwrap();
        assert_eq!(write_msg, "wrote 14 bytes to notes/todo.txt");
        let content = host.execute_tool("read_note", "", &ctx).await.unwrap();
        assert_eq!(content, "ship wasm host");

        let missing_err = host
            .execute_tool("read_missing", "", &ctx)
            .await
            .unwrap_err();
        assert_eq!(missing_err.code, WasmErrorCode::IoError);
        assert!(missing_err.message.contains("missing virtual file"));

        // HTTP + Secret Broker header injection without exposing secrets to Wasm
        let http_resp = host.execute_tool("http_authed", "", &ctx).await.unwrap();
        assert!(!http_resp.contains("sk-live-super-secret-999"));
        {
            let seen = bridge.http_requests_seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert!(seen[0].secret_header_envs.is_empty());
            let headers = &seen[0].headers;
            assert!(headers.contains(&("x-client".to_owned(), "vanora-wasm".to_owned())));
            assert!(headers.contains(&(
                "Authorization".to_owned(),
                "Bearer sk-live-super-secret-999".to_owned()
            )));
            assert!(headers.contains(&("X-Org-Id".to_owned(), "org-vanora".to_owned())));
            assert!(headers.contains(&(
                "X-Combined".to_owned(),
                "Basic sk-live-super-secret-999:suffix".to_owned()
            )));
        }

        // Forbidden secret env var is rejected before invoking lookup closure
        let lookups_before = bridge.env_lookup_attempts.load(Ordering::SeqCst);
        let secret_err = host
            .execute_tool("http_forbidden_secret", "", &ctx)
            .await
            .unwrap_err();
        assert_eq!(secret_err.code, WasmErrorCode::PermissionDenied);
        assert_eq!(
            bridge.env_lookup_attempts.load(Ordering::SeqCst),
            lookups_before
        );

        // Loop enqueue + peer service call
        assert_eq!(
            host.execute_tool("enqueue_steer", "", &ctx).await.unwrap(),
            "enqueued"
        );
        assert_eq!(
            bridge.enqueued.lock().unwrap().as_slice(),
            &[(
                QueueMode::Steer,
                "Focus on failing unit tests first.".to_owned()
            )]
        );

        let svc_reply = host.execute_tool("rpc_peer", "", &ctx).await.unwrap();
        assert_eq!(
            svc_reply,
            r#"{"service":"memory-index","method":"lookup","echo":{"q":"kv"}}"#
        );

        // KV round-trip + persistence across host restart
        assert_eq!(
            host.execute_tool("kv_fetch", "", &ctx).await.unwrap(),
            "<none>"
        );
        assert_eq!(
            host.execute_tool("kv_put", "offset:9001", &ctx)
                .await
                .unwrap(),
            "ok"
        );
        assert_eq!(
            host.execute_tool("kv_fetch", "", &ctx).await.unwrap(),
            "offset:9001"
        );

        host.shutdown().await.unwrap();
    }

    // Reopen a brand-new KV store & WasmPluginHost pointing at the same directories
    // to verify SQLite durability across host restarts.
    let reopened_kv = Arc::new(
        PluginKvStore::new(PluginKvConfig::new(
            "capabilities-plugin",
            &user_cfg_dir,
            Some(workspace_dir),
        ))
        .unwrap(),
    );
    let mut restarted_host = WasmPluginHost::load(
        &wasm_bytes,
        None,
        WasmPluginHostConfig::new("capabilities-plugin").with_kv_store(reopened_kv),
    )
    .unwrap();

    assert_eq!(
        restarted_host
            .execute_tool("kv_fetch", "", &ctx)
            .await
            .unwrap(),
        "offset:9001"
    );
    assert_eq!(
        restarted_host
            .execute_tool("kv_del", "", &ctx)
            .await
            .unwrap(),
        "deleted"
    );
    assert_eq!(
        restarted_host
            .execute_tool("kv_fetch", "", &ctx)
            .await
            .unwrap(),
        "<none>"
    );
    restarted_host.shutdown().await.unwrap();
}

#[tokio::test]
async fn aot_disk_cache_hits_and_heals_corrupted_cwasm() {
    let temp = TempDir::new().unwrap();
    let cache_dir = temp.path().join("aot-cache");

    let mut spec = ScriptedPluginSpec::new();
    spec.activate = ScriptedAction::ok(r#"{"cached":true}"#);
    let wasm_bytes = build_json_scripted_component(&spec).unwrap();
    let engine = WasmEngine::global();

    // This is the persisted cache filename for the same component under Wasmtime 51.0.1.
    let previous_key = Sha256::new()
        .chain_update(format!(
            "vanora-wasm-aot-v1\0wasmtime-51.0.1\0{}\0{}\0",
            std::env::consts::ARCH,
            std::env::consts::OS,
        ))
        .chain_update((wasm_bytes.len() as u64).to_le_bytes())
        .chain_update(&wasm_bytes)
        .finalize();
    let previous_key = data_encoding::HEXLOWER.encode(&previous_key);
    fs::create_dir(&cache_dir).unwrap();
    let previous_path = cache_dir.join(format!("{previous_key}.cwasm"));
    let previous_artifact = b"bytes from the previous Wasmtime cache";
    fs::write(&previous_path, previous_artifact).unwrap();

    // 1. Cold compile -> CacheStatus::Miss, writes `<sha256>.cwasm`.
    let first = engine
        .load_component(&wasm_bytes, Some(&cache_dir))
        .unwrap();
    assert_eq!(
        first.cache_status,
        CacheStatus::Miss,
        "previous Wasmtime cache entry was used"
    );
    assert_eq!(fs::read(&previous_path).unwrap(), previous_artifact);
    let cwasm_path = first.cache_path.clone().expect("cwasm path");
    assert!(cwasm_path.is_file());

    // 2. A warm load hits the persisted cache and produces a usable component.
    let cached = engine
        .load_component(&wasm_bytes, Some(&cache_dir))
        .unwrap();
    assert_eq!(cached.cache_status, CacheStatus::Hit);

    let mut host =
        WasmPluginHost::from_compiled(engine, cached, WasmPluginHostConfig::new("cached-plugin"))
            .unwrap();
    assert_eq!(host.activate("{}").await.unwrap(), r#"{"cached":true}"#);
    host.shutdown().await.unwrap();
    drop(host);
    drop(first);

    // 3a. Corrupt `<sha256>.cwasm` without `.sha256` sidecar so `Component::deserialize_file`
    // directly rejects the invalid artifact, falls back cleanly (`Healed`), and repairs cache.
    let sha_path = cache_dir.join(format!("{}.cwasm.sha256", second_key(&wasm_bytes)));
    let _ = fs::remove_file(&sha_path);
    fs::remove_file(&cwasm_path).unwrap();
    fs::write(&cwasm_path, b"corrupted-not-a-valid-cwasm-artifact").unwrap();
    let healed = engine
        .load_component(&wasm_bytes, Some(&cache_dir))
        .unwrap();
    assert_eq!(healed.cache_status, CacheStatus::Healed);
    drop(healed);

    // 3b. Flip a byte inside `<sha256>.cwasm` while keeping `.sha256` -> checksum guard catches
    // bit-rot, recompiles (`Healed`), and restores valid cache.
    let mut bytes = fs::read(&cwasm_path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    fs::remove_file(&cwasm_path).unwrap();
    fs::write(&cwasm_path, &bytes).unwrap();
    let healed_bitrot = engine
        .load_component(&wasm_bytes, Some(&cache_dir))
        .unwrap();
    assert_eq!(healed_bitrot.cache_status, CacheStatus::Healed);
    drop(healed_bitrot);

    // 4. Subsequent load hits the healed cache artifact again!
    let fourth = engine
        .load_component(&wasm_bytes, Some(&cache_dir))
        .unwrap();
    assert_eq!(fourth.cache_status, CacheStatus::Hit);
}

fn second_key(wasm_bytes: &[u8]) -> String {
    WasmEngine::cache_key_for(wasm_bytes)
}

#[tokio::test]
async fn timed_out_service_retains_the_worker_reservation_until_the_callback_exits() {
    #[derive(Default)]
    struct Gate {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        calls: AtomicUsize,
    }
    impl HostBridge for Gate {
        fn ask_user<'a>(&'a self, _: &'a str) -> BoxFuture<'a, WasmResult<String>> {
            Box::pin(async {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.started.notify_one();
                tokio::time::timeout(Duration::from_secs(4), self.release.notified())
                    .await
                    .map_err(|_| WasmError::timeout("test gate did not close"))?;
                Ok("answered".to_owned())
            })
        }
    }

    let mut spec = ScriptedPluginSpec::new();
    spec.services.insert(
        "demo:hold".to_owned(),
        ScriptedAction::HostAskUser {
            questions_json: "{}".to_owned(),
        },
    );
    spec.services
        .insert("demo:quick".to_owned(), ScriptedAction::ok("quick"));
    let host = WasmPluginHost::load(
        &build_json_scripted_component(&spec).unwrap(),
        None,
        WasmPluginHostConfig::new("service-gate"),
    )
    .unwrap();
    let gate = Arc::new(Gate::default());
    let render = host.try_handle_service(
        "demo",
        "hold",
        "{}",
        gate.clone(),
        Duration::from_millis(300),
    );
    tokio::pin!(render);
    tokio::select! {
        () = gate.started.notified() => {}
        result = &mut render => panic!("callback never started: {result:?}"),
    }
    assert_eq!(render.await.unwrap_err().code, WasmErrorCode::Timeout);
    for _ in 0..3 {
        let err = host
            .try_handle_service("demo", "hold", "{}", gate.clone(), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(err.code, WasmErrorCode::ResourceLimit);
    }
    gate.release.notify_one();
    // Ordinary work can queue normally, then a subsequent projection can use the idle slot.
    assert_eq!(
        host.handle_service("demo", "quick", "{}").await.unwrap(),
        "quick"
    );
    assert_eq!(
        host.try_handle_service(
            "demo",
            "quick",
            "{}",
            Arc::new(NoopHostBridge),
            Duration::from_secs(1)
        )
        .await
        .unwrap(),
        "quick"
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn work_started_by_a_host_callback_goes_on_after_the_guest_call() {
    // Stands for a pooled connection, which a later request may pick up.
    #[derive(Default)]
    struct Connection {
        used: Arc<tokio::sync::Notify>,
        answered: Arc<tokio::sync::Notify>,
    }
    impl HostBridge for Connection {
        fn ask_user<'a>(&'a self, _: &'a str) -> BoxFuture<'a, WasmResult<String>> {
            let (used, answered) = (Arc::clone(&self.used), Arc::clone(&self.answered));
            Box::pin(async move {
                tokio::spawn(async move {
                    used.notified().await;
                    answered.notify_one();
                });
                Ok("connected".to_owned())
            })
        }
    }

    let mut spec = ScriptedPluginSpec::new();
    spec.tools.insert(
        "connect".to_owned(),
        ScriptedAction::HostAskUser {
            questions_json: "{}".to_owned(),
        },
    );
    let connection = Arc::new(Connection::default());
    let host = WasmPluginHost::load(
        &build_json_scripted_component(&spec).unwrap(),
        None,
        WasmPluginHostConfig::new("callback-runtime").with_bridge(connection.clone()),
    )
    .unwrap();
    let ctx = SessionCtx::new("sess-callback", "/tmp");
    let reply = host.execute_tool("connect", "{}", &ctx).await.unwrap();
    assert_eq!(reply, "connected");

    connection.used.notify_one();
    tokio::time::timeout(Duration::from_secs(5), connection.answered.notified())
        .await
        .expect("the connection must still answer after the guest call has returned");
}

#[tokio::test]
async fn a_dropped_call_ends_its_callback_or_loop_and_frees_the_worker() {
    #[derive(Default)]
    struct Endless {
        started: tokio::sync::Notify,
        ended: Arc<tokio::sync::Notify>,
    }
    struct Ended(Arc<tokio::sync::Notify>);
    impl Drop for Ended {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    impl HostBridge for Endless {
        fn log(&self, _level: &str, _message: &str) {
            self.started.notify_one();
        }

        fn ask_user<'a>(&'a self, _: &'a str) -> BoxFuture<'a, WasmResult<String>> {
            Box::pin(async {
                let _ended = Ended(Arc::clone(&self.ended));
                self.started.notify_one();
                std::future::pending::<WasmResult<String>>().await
            })
        }
    }

    let mut spec = ScriptedPluginSpec::new();
    spec.tools.insert(
        "wait".to_owned(),
        ScriptedAction::HostAskUser {
            questions_json: "{}".to_owned(),
        },
    );
    spec.tools.insert(
        "spin".to_owned(),
        ScriptedAction::Sequence {
            steps: vec![
                ScriptedAction::HostLog {
                    level: "info".to_owned(),
                    message: "spinning".to_owned(),
                },
                ScriptedAction::InfiniteLoop,
            ],
        },
    );
    spec.tools
        .insert("ping".to_owned(), ScriptedAction::ok("pong"));
    let bridge = Arc::new(Endless::default());
    // The default budget of a tool is far longer than this test may take.
    let host = WasmPluginHost::load(
        &build_json_scripted_component(&spec).unwrap(),
        None,
        WasmPluginHostConfig::new("dropped-calls").with_bridge(bridge.clone()),
    )
    .unwrap();
    let ctx = SessionCtx::new("sess-dropped", "/tmp");
    let limit = Duration::from_secs(10);
    // Only the loop has to be interrupted. A guest whose callback was cancelled
    // returns by itself and keeps its instance.
    for (tool, recoveries) in [("wait", 0), ("spin", 1)] {
        tokio::select! {
            result = host.execute_tool(tool, "{}", &ctx) => panic!("{tool} ended: {result:?}"),
            () = bridge.started.notified() => {}
        }
        let next = tokio::time::timeout(limit, host.execute_tool("ping", "{}", &ctx)).await;
        let reply = next.expect("the next call must not wait for the dropped one");
        assert_eq!(reply.unwrap(), "pong");
        assert_eq!(host.recovery_count(), recoveries, "{tool}");
    }
    tokio::time::timeout(limit, bridge.ended.notified())
        .await
        .expect("the callback must end together with its call");
}

#[tokio::test]
async fn best_effort_service_bounds_guest_cpu_and_keeps_ordinary_recovery() {
    let mut spec = ScriptedPluginSpec::new();
    spec.services
        .insert("demo:loop".to_owned(), ScriptedAction::InfiniteLoop);
    spec.services
        .insert("demo:quick".to_owned(), ScriptedAction::ok("quick"));
    let host = WasmPluginHost::load(
        &build_json_scripted_component(&spec).unwrap(),
        None,
        WasmPluginHostConfig::new("bounded-service-cpu"),
    )
    .unwrap();
    let error = host
        .try_handle_service(
            "demo",
            "loop",
            "{}",
            Arc::new(NoopHostBridge),
            Duration::from_millis(100),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, WasmErrorCode::Timeout);
    let trapped = tokio::time::timeout(Duration::from_secs(3), async {
        while host.is_healthy() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    if trapped.is_err() {
        host.abort_current_call();
    }
    trapped.expect("the guest loop must trap even after its caller timed out");
    let skipped = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let result = host
                .try_handle_service(
                    "demo",
                    "quick",
                    "{}",
                    Arc::new(NoopHostBridge),
                    Duration::from_secs(1),
                )
                .await;
            if !matches!(&result, Err(error) if error.code == WasmErrorCode::ResourceLimit) {
                break result;
            }
            // An observer can see the trap before the worker drops its permit.
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the trapped worker must become idle");
    assert_eq!(skipped.unwrap_err().code, WasmErrorCode::RuntimeError);
    assert_eq!(host.recovery_count(), 0);

    let recovered = tokio::time::timeout(
        Duration::from_secs(3),
        host.handle_service("demo", "quick", "{}"),
    )
    .await;
    if recovered.is_err() {
        host.abort_current_call();
    }
    assert_eq!(
        recovered
            .expect("bounded work must release the worker")
            .unwrap(),
        "quick"
    );
    assert_eq!(host.recovery_count(), 1);
    assert_eq!(
        host.try_handle_service(
            "demo",
            "quick",
            "{}",
            Arc::new(NoopHostBridge),
            Duration::from_secs(1),
        )
        .await
        .unwrap(),
        "quick"
    );
}

#[tokio::test]
async fn infinite_loop_preempted_by_epoch_timeout_and_host_recovers() {
    let engine = WasmEngine::new(Duration::from_millis(10)).unwrap();

    let mut spec = ScriptedPluginSpec::new();
    spec.tools
        .insert("spin_forever".to_owned(), ScriptedAction::InfiniteLoop);
    spec.tools
        .insert("healthy_ping".to_owned(), ScriptedAction::ok("pong"));

    let wasm_bytes = build_json_scripted_component(&spec).unwrap();
    let timeouts = WasmCallTimeouts {
        tui: Duration::from_millis(40),
        hook: Duration::from_millis(50),
        lifecycle: Duration::from_secs(2),
        execution: Duration::from_millis(50),
    };
    let host = WasmPluginHost::load_with_engine(
        &engine,
        &wasm_bytes,
        None,
        WasmPluginHostConfig::new("timeout-plugin").with_timeouts(timeouts),
    )
    .unwrap();

    let ctx = SessionCtx::new("sess-timeout", "/tmp");
    let started = Instant::now();
    let err = host
        .execute_tool("spin_forever", "{}", &ctx)
        .await
        .expect_err("infinite loop must trap with Timeout");
    let elapsed = started.elapsed();

    assert_eq!(err.code, WasmErrorCode::Timeout);
    assert!(err.trapped);
    assert!(
        elapsed < Duration::from_millis(250),
        "expected preemptive timeout around ~50-100ms, took {elapsed:?}"
    );

    // Verify automatic Store recreation on the next call!
    let reply = host.execute_tool("healthy_ping", "{}", &ctx).await.unwrap();
    assert_eq!(reply, "pong");
    assert_eq!(host.recovery_count(), 1);
    assert!(host.is_healthy());
}

#[tokio::test]
async fn epoch_deadline_pauses_during_slow_host_io_and_resumes_after() {
    let engine = WasmEngine::new(Duration::from_millis(10)).unwrap();

    let mut spec = ScriptedPluginSpec::new();
    // Tool 1 waits on `ask_user` (220ms wall clock) and then returns Ok — must NOT timeout
    // even though the CPU execution timeout is only 60ms!
    spec.tools.insert(
        "ask_only".to_owned(),
        ScriptedAction::HostAskUser {
            questions_json: r#"[{"q":"Proceed?"}]"#.to_owned(),
        },
    );
    // Tool 2 waits on `ask_user` (220ms) and THEN spins in Wasm CPU — must STILL timeout!
    spec.tools.insert(
        "ask_then_spin".to_owned(),
        ScriptedAction::Sequence {
            steps: vec![
                ScriptedAction::HostAskUser {
                    questions_json: r#"[{"q":"Proceed?"}]"#.to_owned(),
                },
                ScriptedAction::InfiniteLoop,
            ],
        },
    );

    let wasm_bytes = build_json_scripted_component(&spec).unwrap();
    let mut bridge = RecordingBridge::new();
    bridge.ask_user_delay = Duration::from_millis(220);
    bridge.ask_user_reply = r#"{"choice":"yes"}"#.to_owned();

    let timeouts = WasmCallTimeouts {
        tui: Duration::from_millis(40),
        hook: Duration::from_millis(60),
        lifecycle: Duration::from_secs(2),
        execution: Duration::from_millis(60),
    };
    let host = WasmPluginHost::load_with_engine(
        &engine,
        &wasm_bytes,
        None,
        WasmPluginHostConfig::new("io-pause-plugin")
            .with_timeouts(timeouts)
            .with_bridge(Arc::new(bridge)),
    )
    .unwrap();

    let ctx = SessionCtx::new("sess-io", "/tmp");
    let answer = host
        .execute_tool("ask_only", "{}", &ctx)
        .await
        .expect("slow host I/O must not consume Wasm CPU epoch budget");
    assert_eq!(answer, r#"{"choice":"yes"}"#);

    let err = host
        .execute_tool("ask_then_spin", "{}", &ctx)
        .await
        .expect_err("CPU loop after host I/O must still trigger Timeout");
    assert_eq!(err.code, WasmErrorCode::Timeout);
    assert!(err.trapped);
}

#[tokio::test]
async fn memory_grow_beyond_limit_triggers_resource_limit_and_recovers() {
    let mut spec = ScriptedPluginSpec::new();
    // 512 pages * 64 KiB = 32 MiB > 16 MiB TUI limit!
    spec.tools.insert(
        "allocate_32mib".to_owned(),
        ScriptedAction::GrowMemory { pages: 512 },
    );
    // 4 pages * 64 KiB = 256 KiB < 16 MiB TUI limit!
    spec.tools.insert(
        "allocate_small".to_owned(),
        ScriptedAction::GrowMemory { pages: 4 },
    );

    let wasm_bytes = build_json_scripted_component(&spec).unwrap();
    let host = WasmPluginHost::load(
        &wasm_bytes,
        None,
        WasmPluginHostConfig::for_tui("memory-limit-plugin")
            .with_limits(WasmResourceLimits::tui_default()),
    )
    .unwrap();

    let ctx = SessionCtx::new("sess-mem", "/tmp");
    let oom_err = host
        .execute_tool("allocate_32mib", "{}", &ctx)
        .await
        .expect_err("32 MiB grow must exceed 16 MiB TUI limit");
    assert_eq!(oom_err.code, WasmErrorCode::ResourceLimit);
    assert!(oom_err.trapped);

    // Host remains alive and recovers cleanly on subsequent small allocation!
    let small_ok = host
        .execute_tool("allocate_small", "{}", &ctx)
        .await
        .unwrap();
    assert_eq!(small_ok, "grown");
    assert_eq!(host.recovery_count(), 1);
}
