//! Builds the grill-me guest outside the source tree and verifies it inside real `wasmtime`
//! against the plugin SDK's WIT contract (`vanora:plugin@2.0.0`).
//!
//! Two entry points build the guest on demand: the SDK's Rust guest through
//! `VANORA_GRILL_ME_CORE_WASM` (the same convention the Vanora host smoke test uses) and the
//! optional hand-written C ABI fixture in `tests/guest.c` through `clang`. Both tests are
//! ignored by default so that the ordinary example suite needs neither the
//! `wasm32-unknown-unknown` target nor a C toolchain.

use std::{
    collections::BTreeMap,
    fs,
    path::{Component as PathComponent, Path, PathBuf},
    process::Command,
};

use serde_json::{Value, json};
use wasmtime::{
    Config, Engine, Store,
    component::{Component, Linker},
};
use wit_component::{ComponentEncoder, StringEncoding};
use wit_parser::Resolve;

wasmtime::component::bindgen!({
    path: "../../../crates/vanora-plugin-sdk/wit",
    world: "vanora-plugin",
});

use vanora::plugin::{
    host::Host as WitHost,
    types::{ErrorCode, HttpRequest, HttpResponse, QueueMode},
};

#[derive(Default)]
struct WasmTestHost {
    logs: Vec<(String, String)>,
    files: BTreeMap<String, Vec<u8>>,
}

impl vanora::plugin::types::Host for WasmTestHost {}

impl WitHost for WasmTestHost {
    fn log(&mut self, level: String, message: String) {
        self.logs.push((level, message));
    }

    fn get_config_json(&mut self) -> String {
        "{}".to_owned()
    }

    fn is_aborted(&mut self) -> bool {
        false
    }

    fn fs_read(&mut self, path: String) -> Result<Vec<u8>, PluginError> {
        self.files.get(&path).cloned().ok_or_else(|| PluginError {
            code: ErrorCode::IoError,
            message: format!("not found: {path}"),
        })
    }

    fn fs_write(&mut self, path: String, content: Vec<u8>) -> Result<String, PluginError> {
        let parsed = Path::new(&path);
        if parsed.is_absolute()
            || parsed
                .components()
                .any(|part| matches!(part, PathComponent::ParentDir))
        {
            return Err(PluginError {
                code: ErrorCode::PermissionDenied,
                message: "host blocked path traversal".to_owned(),
            });
        }
        self.files.insert(path.clone(), content);
        Ok(path)
    }

    fn fs_list(&mut self, _path: String) -> Result<Vec<String>, PluginError> {
        Ok(self.files.keys().cloned().collect())
    }

    fn http_send(&mut self, _req: HttpRequest) -> Result<HttpResponse, PluginError> {
        Err(PluginError {
            code: ErrorCode::PermissionDenied,
            message: "http disabled".to_owned(),
        })
    }

    fn exec_command(
        &mut self,
        _program: String,
        _args: Vec<String>,
        _cwd: Option<String>,
        _timeout_ms: Option<u32>,
    ) -> Result<String, PluginError> {
        Err(PluginError {
            code: ErrorCode::PermissionDenied,
            message: "exec disabled".to_owned(),
        })
    }

    fn call_tool(&mut self, _name: String, _input_json: String) -> Result<String, PluginError> {
        Err(PluginError {
            code: ErrorCode::PermissionDenied,
            message: "tools disabled".to_owned(),
        })
    }

    fn list_tools(&mut self) -> Result<String, PluginError> {
        Ok("[]".to_owned())
    }

    fn session_read(&mut self, _op: String, _params_json: String) -> Result<String, PluginError> {
        Ok("{}".to_owned())
    }

    fn model_info(&mut self) -> Result<String, PluginError> {
        Ok("{}".to_owned())
    }

    fn settings_get(&mut self, _key: String) -> Result<String, PluginError> {
        Ok("null".to_owned())
    }

    fn kv_get(&mut self, _scope: String, _key: String) -> Result<Option<Vec<u8>>, PluginError> {
        Ok(None)
    }

    fn kv_set(&mut self, _scope: String, _key: String, _value: Vec<u8>) -> Result<(), PluginError> {
        Ok(())
    }

    fn kv_delete(&mut self, _scope: String, _key: String) -> Result<(), PluginError> {
        Ok(())
    }

    fn ask_user(&mut self, _questions_json: String) -> Result<String, PluginError> {
        Err(PluginError {
            code: ErrorCode::Unsupported,
            message: "ask disabled".to_owned(),
        })
    }

    fn notify_user(&mut self, _level: String, _message: String) {}

    fn loop_enqueue(&mut self, _mode: QueueMode, _prompt: String) -> Result<(), PluginError> {
        Ok(())
    }

    fn loop_abort(&mut self, _reason: String) -> Result<(), PluginError> {
        Ok(())
    }

    fn llm_sample(&mut self, _request_json: String) -> Result<String, PluginError> {
        Err(PluginError {
            code: ErrorCode::Unsupported,
            message: "llm disabled".to_owned(),
        })
    }

    fn spawn_subagent(&mut self, _request_json: String) -> Result<String, PluginError> {
        Err(PluginError {
            code: ErrorCode::Unsupported,
            message: "subagent disabled".to_owned(),
        })
    }

    fn call_service(
        &mut self,
        _service: String,
        _method: String,
        _payload_json: String,
    ) -> Result<String, PluginError> {
        Err(PluginError {
            code: ErrorCode::Unsupported,
            message: "service disabled".to_owned(),
        })
    }
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn wit_dir() -> PathBuf {
    manifest_dir().join("../../../crates/vanora-plugin-sdk/wit")
}

/// Encodes a core module into a component, embedding the WIT world first when asked to.
///
/// The SDK's Rust guest carries its own world metadata, so it is encoded without help; a guest
/// built against a stale SDK fails here instead of loading a mismatched component. A
/// freestanding `clang --target=wasm32` module has no metadata, so the C fixture gets the WIT
/// embedded by the test.
fn encode_component(core_wasm: &[u8], embed_wit: bool) -> Vec<u8> {
    let mut core_wasm = core_wasm.to_vec();
    if embed_wit {
        let mut resolve = Resolve::default();
        let (pkg_id, _) = resolve
            .push_dir(wit_dir())
            .expect("parse wit/vanora.wit directory");
        let world_id = resolve
            .select_world(&[pkg_id], Some("vanora-plugin"))
            .expect("select world vanora-plugin");

        wit_component::embed_component_metadata(
            &mut core_wasm,
            &resolve,
            world_id,
            StringEncoding::UTF8,
            false,
        )
        .expect("embed WIT component metadata");
    }

    ComponentEncoder::default()
        .module(&core_wasm)
        .expect("load core module into ComponentEncoder")
        .validate(true)
        .encode()
        .expect("encode validated Wasm Component")
}

/// Encodes the guest built from the Rust sources of this package.
///
/// `VANORA_GRILL_ME_CORE_WASM` must point at the `wasm32-unknown-unknown` core module that
/// `cargo build --release --manifest-path examples/Cargo.toml -p vanora-plugin-grill-me
/// --target wasm32-unknown-unknown` produces. The module must be a core module, not an
/// already encoded component; its own metadata determines the component's world.
fn build_component_from_rust_guest() -> Vec<u8> {
    let path = PathBuf::from(std::env::var_os("VANORA_GRILL_ME_CORE_WASM").expect(
        "set VANORA_GRILL_ME_CORE_WASM to the guest built with --target wasm32-unknown-unknown; \
         see README.md for the exact command",
    ));
    let core_wasm = fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "cannot read VANORA_GRILL_ME_CORE_WASM {}: {err}",
            path.display()
        )
    });
    assert!(
        core_wasm.starts_with(b"\0asm\x01\0\0\0"),
        "expected a core module built for wasm32-unknown-unknown"
    );
    encode_component(&core_wasm, false)
}

fn build_component_from_c_guest() -> Vec<u8> {
    let temp = tempfile::tempdir().expect("tempdir");
    let core_wasm_path = temp.path().join("core.wasm");
    let guest_c = manifest_dir().join("tests/guest.c");

    let output = Command::new("clang")
        .args([
            "--target=wasm32",
            "-O2",
            "-ffreestanding",
            "-fno-builtin",
            "-nostdlib",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wl,--no-entry",
            "-o",
        ])
        .arg(&core_wasm_path)
        .arg(&guest_c)
        .output()
        .expect("invoke clang --target=wasm32");
    assert!(
        output.status.success(),
        "clang failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let core_wasm = fs::read(&core_wasm_path).expect("read core.wasm");

    // Sanity-check that `wat` can also parse WAT round-trip utilities in the workspace.
    let empty_wat = wat::parse_str("(module)").expect("wat sanity parse");
    assert!(!empty_wat.is_empty());

    encode_component(&core_wasm, true)
}

fn make_ctx(session_id: &str) -> SessionCtx {
    SessionCtx {
        session_id: session_id.to_owned(),
        cwd: "/workspace".to_owned(),
        host_id: None,
        view_only: false,
    }
}

fn instantiate_guest(wasm_bytes: &[u8]) -> (Store<WasmTestHost>, VanoraPlugin) {
    assert!(
        wasm_bytes.len() > 8 && &wasm_bytes[0..4] == b"\0asm",
        "the guest must start with the Wasm magic header"
    );

    let mut config = Config::new();
    config.wasm_component_model(true);
    let engine = Engine::new(&config).expect("create wasmtime Engine");
    let component =
        Component::from_binary(&engine, wasm_bytes).expect("compile the guest component");

    let mut linker = Linker::<WasmTestHost>::new(&engine);
    VanoraPlugin::add_to_linker::<_, wasmtime::component::HasSelf<_>>(&mut linker, |state| state)
        .expect("link vanora:plugin/host imports");

    let mut store = Store::new(&engine, WasmTestHost::default());
    let instance = VanoraPlugin::instantiate(&mut store, &component, &linker)
        .expect("instantiate grill-me component");
    (store, instance)
}

/// Runs the complete grill-me workflow against an encoded component.
fn assert_full_grill_me_workflow(wasm_bytes: &[u8]) {
    let (mut store, instance) = instantiate_guest(wasm_bytes);

    // 1. Activate & verify registrations.
    let reg_raw = instance
        .call_activate(&mut store, "{}")
        .expect("wasm trap")
        .expect("activate ok");
    let reg: Value = serde_json::from_str(&reg_raw).expect("parse registration JSON");
    assert_eq!(reg["commands"][0]["name"], "grill-me");
    assert_eq!(reg["tools"][0]["name"], "grill_record_turns");
    assert_eq!(reg["tools"][1]["name"], "grill_save_results");
    assert_eq!(reg["events"], json!(["session_start", "session_shutdown"]));

    // 2. Run `/grill-me` command for primary session.
    let ctx_main = make_ctx("grill-session");
    let cmd_raw = instance
        .call_execute_command(&mut store, "grill-me", "add offline sync", &ctx_main)
        .expect("wasm trap")
        .expect("command ok");
    let cmd_val: Value = serde_json::from_str(&cmd_raw).unwrap();
    assert!(
        cmd_val["prompt"]
            .as_str()
            .is_some_and(|p| p.contains("add offline sync") && p.contains("Protocol:"))
    );

    // 3. Verify `resolved` turn missing `userAnswer` rejects the ENTIRE batch.
    let bad_batch = serde_json::to_string(&json!({
        "turns": [
            {
                "question": "Valid first question?",
                "recommendedAnswer": "Yes",
                "userAnswer": "Yes",
                "decisionStatus": "resolved"
            },
            {
                "question": "Invalid second question?",
                "recommendedAnswer": "No",
                "decisionStatus": "resolved"
            }
        ]
    }))
    .unwrap();
    let batch_err = instance
        .call_execute_tool(&mut store, "grill_record_turns", &bad_batch, &ctx_main)
        .expect("wasm trap")
        .expect_err("resolved without userAnswer must fail");
    assert_eq!(batch_err.code, ErrorCode::InvalidParams);

    // 4. Record valid turns (including quotes/newlines to exercise JSON escaping).
    let good_batch = serde_json::to_string(&json!({
        "turns": [
            {
                "question": "Which side wins conflicts?",
                "recommendedAnswer": "Server",
                "userAnswer": "Server",
                "decisionStatus": "resolved",
                "notes": "Tie-break on \"hlc\" timestamp"
            },
            {
                "question": "Offline queue cap?",
                "recommendedAnswer": "500 items",
                "decisionStatus": "open"
            }
        ]
    }))
    .unwrap();
    let rec_raw = instance
        .call_execute_tool(&mut store, "grill_record_turns", &good_batch, &ctx_main)
        .expect("wasm trap")
        .expect("record turns ok");
    let rec_val: Value = serde_json::from_str(&rec_raw).unwrap();
    assert_eq!(rec_val["details"]["recorded"], 2);
    assert_eq!(rec_val["details"]["total"], 2);

    // 5. Reject `../escape.md` and absolute paths.
    for bad_path in ["../escape.md", "sub/../../escape.md", "/etc/passwd"] {
        let save_bad = serde_json::to_string(&json!({ "path": bad_path })).unwrap();
        let err = instance
            .call_execute_tool(&mut store, "grill_save_results", &save_bad, &ctx_main)
            .expect("wasm trap")
            .expect_err("traversal path must fail");
        assert_eq!(err.code, ErrorCode::InvalidParams);
    }

    // 6. Save Markdown to default `GRILL-ME.md` via `host.fs-write`.
    let save_input = serde_json::to_string(&json!({
        "summary": "Server authority.",
        "agreedDecisions": ["Server wins"],
        "openRisks": ["Conflict UI"],
        "nextDecisionNeeded": "Retry limit"
    }))
    .unwrap();
    let saved_raw = instance
        .call_execute_tool(&mut store, "grill_save_results", &save_input, &ctx_main)
        .expect("wasm trap")
        .expect("save results ok");
    let saved_val: Value = serde_json::from_str(&saved_raw).unwrap();
    assert_eq!(saved_val["details"]["path"], "GRILL-ME.md");
    assert_eq!(saved_val["details"]["turns"], 2);

    let md_bytes = store
        .data()
        .files
        .get("GRILL-ME.md")
        .expect("host received GRILL-ME.md write");
    let md = String::from_utf8(md_bytes.clone()).unwrap();
    assert!(md.contains("# Grill Me Results"));
    assert!(md.contains("## Plan\n\nadd offline sync"));
    assert!(md.contains("## Shared Understanding\n\nServer authority."));
    assert!(md.contains("### 1. Which side wins conflicts?"));
    assert!(md.contains("**Notes:** Tie-break on \"hlc\" timestamp"));
    assert!(md.contains("### 2. Offline queue cap?"));
    assert!(md.contains("## Agreed Decisions\n\n- Server wins"));
    assert!(md.contains("## Open Risks\n\n- Conflict UI"));
    assert!(md.contains("## Next Decision Needed\n\nRetry limit"));

    // 7. Parallel multi-session isolation + `session_shutdown` cleanup.
    let ctx_other = make_ctx("other-session");
    instance
        .call_on_hook(&mut store, "session_start", "{}", &ctx_other)
        .expect("wasm trap")
        .expect("hook ok");
    instance
        .call_execute_command(&mut store, "grill-me", "Other isolated plan", &ctx_other)
        .expect("wasm trap")
        .expect("command ok");
    instance
        .call_execute_tool(
            &mut store,
            "grill_save_results",
            r#"{"path":"other.md"}"#,
            &ctx_other,
        )
        .expect("wasm trap")
        .expect("save other ok");

    let other_md = String::from_utf8(store.data().files.get("other.md").unwrap().clone()).unwrap();
    assert!(other_md.contains("Other isolated plan"));
    assert!(other_md.contains("_(No turns recorded.)_"));
    assert!(!other_md.contains("Which side wins conflicts?"));

    instance
        .call_on_hook(&mut store, "session_shutdown", "{}", &ctx_other)
        .expect("wasm trap")
        .expect("shutdown hook ok");
    instance
        .call_execute_tool(
            &mut store,
            "grill_save_results",
            r#"{"path":"other-after.md"}"#,
            &ctx_other,
        )
        .expect("wasm trap")
        .expect("save after shutdown ok");
    let reset_md =
        String::from_utf8(store.data().files.get("other-after.md").unwrap().clone()).unwrap();
    assert!(reset_md.contains("_(none recorded)_"));

    // 8. Verify remaining world exports (`on-config-change`, `on-context-build`, `shutdown`).
    instance
        .call_on_config_change(&mut store, "{}")
        .expect("wasm trap")
        .expect("config change ok");
    let patch = instance
        .call_on_context_build(
            &mut store,
            &[ContextItemMeta {
                transcript_index: 0,
                role: "user".to_owned(),
                approx_tokens: 10,
                tool_names: vec![],
                has_images: false,
                preview_text: "hi".to_owned(),
            }],
            &ctx_main,
        )
        .expect("wasm trap")
        .expect("context build ok");
    assert!(patch.omit_indices.is_empty());
    assert!(patch.prepend_system.is_none());

    instance.call_shutdown(&mut store).expect("shutdown ok");
    assert!(!store.data().logs.is_empty());
}

/// Compares the Wasm guest with the SDK's native runner step by step.
fn assert_rust_sdk_parity(wasm_bytes: &[u8]) {
    let (mut store, instance) = instantiate_guest(wasm_bytes);
    let mock = vanora_plugin_sdk::MockHost::new();
    let runner = vanora_plugin_grill_me::plugin_runner();

    let wasm_reg: Value =
        serde_json::from_str(&instance.call_activate(&mut store, "{}").unwrap().unwrap()).unwrap();
    let rust_reg: Value = serde_json::from_str(&runner.activate_raw("{}").unwrap()).unwrap();
    assert_eq!(wasm_reg, rust_reg);

    let wasm_ctx = make_ctx("parity-session");
    let rust_ctx = vanora_plugin_sdk::SessionCtx::new("parity-session", "/workspace");

    let wasm_cmd: Value = serde_json::from_str(
        &instance
            .call_execute_command(&mut store, "grill-me", "Design distributed lock", &wasm_ctx)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let rust_cmd: Value = vanora_plugin_sdk::MockHost::scope(&mock, || {
        serde_json::from_str(
            &runner
                .execute_command_raw("grill-me", "Design distributed lock", &rust_ctx)
                .unwrap(),
        )
        .unwrap()
    });
    assert_eq!(wasm_cmd, rust_cmd);

    let turns_json = serde_json::to_string(&json!({
        "turns": [{
            "question": "Fencing tokens?",
            "recommendedAnswer": "Monotonic epoch counter",
            "userAnswer": "Monotonic epoch counter",
            "decisionStatus": "resolved",
            "notes": "Checked storage layer"
        }]
    }))
    .unwrap();

    let wasm_rec: Value = serde_json::from_str(
        &instance
            .call_execute_tool(&mut store, "grill_record_turns", &turns_json, &wasm_ctx)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let rust_rec: Value = vanora_plugin_sdk::MockHost::scope(&mock, || {
        serde_json::from_str(
            &runner
                .execute_tool_raw("grill_record_turns", &turns_json, &rust_ctx)
                .unwrap(),
        )
        .unwrap()
    });
    assert_eq!(wasm_rec, rust_rec);

    let save_json = serde_json::to_string(&json!({
        "summary": "Epoch-fenced leases.",
        "agreedDecisions": ["Use monotonic fencing tokens"],
        "openRisks": ["Clock skew on lease renewal"],
        "nextDecisionNeeded": "Lease TTL"
    }))
    .unwrap();

    let wasm_save: Value = serde_json::from_str(
        &instance
            .call_execute_tool(&mut store, "grill_save_results", &save_json, &wasm_ctx)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let rust_save: Value = vanora_plugin_sdk::MockHost::scope(&mock, || {
        serde_json::from_str(
            &runner
                .execute_tool_raw("grill_save_results", &save_json, &rust_ctx)
                .unwrap(),
        )
        .unwrap()
    });
    assert_eq!(wasm_save, rust_save);

    let wasm_md =
        String::from_utf8(store.data().files.get("GRILL-ME.md").unwrap().clone()).unwrap();
    let rust_md = mock.read_written_string("GRILL-ME.md").unwrap();
    assert_eq!(wasm_md, rust_md);
}

/// Exercises the guest built from this package's Rust sources, the same bytes the Rust SDK ships.
#[test]
#[ignore = "needs a source-built guest in VANORA_GRILL_ME_CORE_WASM (Linux CI runs it with --ignored)"]
fn source_built_rust_guest_executes_full_grill_me_workflow() {
    assert_full_grill_me_workflow(&build_component_from_rust_guest());
}

/// Repeats the full workflow for the freestanding C ABI fixture in `tests/guest.c`.
///
/// This is an optional portability check: it needs `clang` with the `wasm32` target and is
/// ignored by default, so neither CI nor contributors need a C toolchain for the ordinary
/// suite. The Rust guest above is the authoritative source check.
#[test]
#[ignore = "optional C ABI fixture; needs clang --target=wasm32"]
fn c_abi_guest_executes_full_grill_me_workflow() {
    assert_full_grill_me_workflow(&build_component_from_c_guest());
}

/// Compares the Rust guest with the SDK's native runner step by step, so a Wasm-only regression
/// cannot hide behind matching host output.
#[test]
#[ignore = "needs a source-built guest in VANORA_GRILL_ME_CORE_WASM (Linux CI runs it with --ignored)"]
fn source_built_rust_guest_matches_rust_sdk_output() {
    assert_rust_sdk_parity(&build_component_from_rust_guest());
}

#[test]
fn v2_manifests_for_grill_me_and_im_channels_are_valid() {
    let grill_manifest: Value =
        serde_json::from_str(&fs::read_to_string(manifest_dir().join("plugin.json")).unwrap())
            .expect("parse grill-me/plugin.json");
    assert_eq!(grill_manifest["apiVersion"], 2);
    assert_eq!(grill_manifest["id"], "grill-me");
    assert_eq!(grill_manifest["runtime"]["kind"], "wasm");
    assert_eq!(grill_manifest["runtime"]["entry"], "plugin.wasm");
    assert_eq!(grill_manifest["permissions"]["fs"], true);
    assert_eq!(grill_manifest["permissions"]["session"], "read");

    let im_root = manifest_dir().join("../im");
    for (dir, expected_bin) in [
        ("telegram", "vanora-channel-telegram"),
        ("discord", "vanora-channel-discord"),
        ("feishu", "vanora-channel-feishu"),
        ("wecom", "vanora-channel-wecom"),
    ] {
        let path = im_root.join(dir).join("plugin.json");
        let manifest: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|err| panic!("invalid JSON in {}: {err}", path.display()));
        assert_eq!(manifest["apiVersion"], 2);
        assert_eq!(manifest["runtime"]["kind"], "process");
        assert_eq!(manifest["runtime"]["command"], json!([expected_bin]));
        assert_eq!(manifest["permissions"]["seams"], json!(["im_channel"]));
    }
}
