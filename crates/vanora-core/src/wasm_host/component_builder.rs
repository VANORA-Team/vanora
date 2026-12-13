//! Pure-Rust Wasm Component Model packaging and scripted guest fixture generator.
//!
//! Uses `wat`, `wasm-encoder`, `wit-parser`, and `wit-component` so valid
//! `vanora:plugin@2.0.0` components can be assembled on any OS or architecture
//! without requiring an external `clang` or `wasm32-wasip2` toolchain.

use std::fmt::Write as _;

use anyhow::{Context as _, Result};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use wit_component::{ComponentEncoder, StringEncoding, embed_component_metadata};
use wit_parser::Resolve;

use crate::wasm_host::callbacks::{
    ContextProjectionPatch, HostHttpRequest, QueueMode, WasmErrorCode,
};

/// Canonical world definition from the plugin SDK, embedded at compile time.
pub const VANORA_WIT_SOURCE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../vanora-plugin-sdk/wit/vanora.wit"
));

/// Canonical WIT world name implemented by Vanora Wasm plugins.
pub const VANORA_WIT_WORLD: &str = "vanora-plugin";

/// Embeds `vanora:plugin@2.0.0` WIT world metadata into a core WebAssembly binary
/// and encodes it into a validated WebAssembly Component Model `.wasm` binary.
pub fn encode_core_wasm_to_component(core_wasm: &[u8]) -> Result<Vec<u8>> {
    let mut resolve = Resolve::default();
    let package_id = resolve
        .push_str("vanora.wit", VANORA_WIT_SOURCE)
        .context("failed to parse the plugin SDK's embedded vanora.wit")?;
    let world_id = resolve
        .select_world(&[package_id], Some(VANORA_WIT_WORLD))
        .context("failed to select vanora-plugin world")?;

    let mut annotated_core = core_wasm.to_vec();
    embed_component_metadata(
        &mut annotated_core,
        &resolve,
        world_id,
        StringEncoding::UTF8,
        false,
    )
    .context("failed to embed WIT component metadata into core Wasm module")?;

    ComponentEncoder::default()
        .validate(true)
        .module(&annotated_core)
        .context("failed to load core Wasm module into ComponentEncoder")?
        .encode()
        .context("failed to encode vanora-plugin Wasm component")
}

/// Parses core WebAssembly text (`core_wat`) and packages it into a full
/// `vanora-plugin` WebAssembly Component binary.
pub fn compile_wat_component(core_wat: &str) -> Result<Vec<u8>> {
    let core_wasm = wat::parse_str(core_wat).context("failed to parse core WAT source")?;
    encode_core_wasm_to_component(&core_wasm)
}

/// Declarative behavior for a string-returning guest export in [`ScriptedPluginSpec`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ScriptedAction {
    /// Returns `Ok(value)`.
    StaticOk { value: String },
    /// Returns `Err(plugin-error { code, message })`.
    StaticErr {
        code: WasmErrorCode,
        message: String,
    },
    /// Returns the primary payload/input/args string passed to the export.
    EchoPayload,
    /// Returns a JSON summary echoing the export's primary arguments and `session-ctx`.
    EchoCallSummary,
    /// Enters `(loop (br 0))` to exercise preemptive epoch interruption.
    InfiniteLoop,
    /// Attempts `memory.grow(pages)` (trapping if denied) to exercise `ResourceLimiter`.
    GrowMemory { pages: u32 },
    /// Executes WebAssembly `unreachable` to exercise runtime trap handling.
    Unreachable,
    /// Calls `host.get-config-json()` and returns the resulting string.
    HostGetConfigJson,
    /// Calls `host.log(level, message)` and returns `Ok("logged")`.
    HostLog { level: String, message: String },
    /// Calls `host.fs-read(path)` and returns the file bytes interpreted as UTF-8.
    HostFsReadUtf8 { path: String },
    /// Calls `host.fs-write(path, content)` and returns the host's result string.
    HostFsWriteStatic { path: String, content: Vec<u8> },
    /// Calls `host.fs-write(path, payload_bytes)` using the export's payload argument.
    HostFsWritePayload { path: String },
    /// Calls `host.kv-get(scope, key)` and returns UTF-8 bytes or `missing_default` if `None`.
    HostKvGetUtf8 {
        scope: String,
        key: String,
        missing_default: String,
    },
    /// Calls `host.kv-set(scope, key, value)` and returns `Ok("ok")`.
    HostKvSetStatic {
        scope: String,
        key: String,
        value: Vec<u8>,
    },
    /// Calls `host.kv-set(scope, key, payload_bytes)` using the export's payload argument.
    HostKvSetPayload { scope: String, key: String },
    /// Calls `host.kv-delete(scope, key)` and returns `Ok("deleted")`.
    HostKvDelete { scope: String, key: String },
    /// Calls `host.http-send(request)` and returns the response body as UTF-8.
    HostHttpSend { request: HostHttpRequest },
    /// Calls `host.ask-user(questions_json)` and returns the user's answer JSON.
    HostAskUser { questions_json: String },
    /// Calls `host.loop-enqueue(mode, prompt)` and returns `Ok("enqueued")`.
    HostLoopEnqueue { mode: QueueMode, prompt: String },
    /// Calls `host.call-service(service, method, payload_json)` and returns its response.
    HostCallService {
        service: String,
        method: String,
        payload_json: String,
    },
    /// Calls `host.call-tool(name, input_json)` and returns its response.
    HostCallTool { name: String, input_json: String },
    /// Executes each action in order, short-circuiting on `Err`, and returns the final `Ok`.
    Sequence { steps: Vec<ScriptedAction> },
}

impl Default for ScriptedAction {
    fn default() -> Self {
        Self::StaticOk {
            value: "{}".to_owned(),
        }
    }
}

impl ScriptedAction {
    pub fn ok(value: impl Into<String>) -> Self {
        Self::StaticOk {
            value: value.into(),
        }
    }

    pub fn err(code: WasmErrorCode, message: impl Into<String>) -> Self {
        Self::StaticErr {
            code,
            message: message.into(),
        }
    }
}

/// Behavior for `on-config-change` (`result<_, plugin-error>`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ScriptedUnitAction {
    #[default]
    Ok,
    Err {
        code: WasmErrorCode,
        message: String,
    },
    LogConfig {
        level: String,
    },
    InfiniteLoop,
}

/// Behavior for `on-context-build` (`result<context-projection-patch, plugin-error>`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ScriptedContextAction {
    /// Returns a static `ContextProjectionPatch`.
    StaticPatch { patch: ContextProjectionPatch },
    /// Dynamically omits any `context-item-meta` whose `approx_tokens >= min_tokens`,
    /// while optionally prepending a system prompt.
    OmitOverTokenLimit {
        min_tokens: u32,
        prepend_system: Option<String>,
    },
    /// Returns `Err(plugin-error)`.
    StaticErr {
        code: WasmErrorCode,
        message: String,
    },
    /// Enters an infinite CPU loop.
    InfiniteLoop,
}

impl Default for ScriptedContextAction {
    fn default() -> Self {
        Self::StaticPatch {
            patch: ContextProjectionPatch::default(),
        }
    }
}

/// High-level declarative specification compiled into a genuine `vanora:plugin@2.0.0`
/// WebAssembly Component binary by [`build_json_scripted_component`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScriptedPluginSpec {
    pub activate: ScriptedAction,
    pub on_config_change: ScriptedUnitAction,
    pub shutdown_log: Option<(String, String)>,
    pub tools: IndexMap<String, ScriptedAction>,
    pub default_tool: Option<ScriptedAction>,
    pub commands: IndexMap<String, ScriptedAction>,
    pub default_command: Option<ScriptedAction>,
    pub hooks: IndexMap<String, ScriptedAction>,
    pub default_hook: Option<ScriptedAction>,
    pub context_build: ScriptedContextAction,
    /// Keyed by `"<service>:<method>"`.
    pub services: IndexMap<String, ScriptedAction>,
    pub default_service: Option<ScriptedAction>,
    /// Keyed by `"<seam>:<op>"`.
    pub seams: IndexMap<String, ScriptedAction>,
    pub default_seam: Option<ScriptedAction>,
    pub tui_init: IndexMap<String, ScriptedAction>,
    pub default_tui_init: Option<ScriptedAction>,
    pub tui_update: IndexMap<String, ScriptedAction>,
    pub default_tui_update: Option<ScriptedAction>,
}

impl ScriptedPluginSpec {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Compiles [`ScriptedPluginSpec`] into a valid Canonical-ABI `vanora-plugin` `.wasm` component.
pub fn build_json_scripted_component(spec: &ScriptedPluginSpec) -> Result<Vec<u8>> {
    let wat_source = render_scripted_wat(spec);
    compile_wat_component(&wat_source)
}

const RET_AREA_OFFSET: u32 = 64;
const IMPORT_RET_OFFSET: u32 = 160;
const STATIC_DATA_START: u32 = 512;

struct DataPool {
    bytes: Vec<u8>,
}

impl DataPool {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn align4(&mut self) {
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
    }

    fn intern_bytes(&mut self, slice: &[u8]) -> (u32, u32) {
        if slice.is_empty() {
            return (STATIC_DATA_START, 0);
        }
        let offset =
            STATIC_DATA_START + u32::try_from(self.bytes.len()).expect("static data overflow");
        let len = u32::try_from(slice.len()).expect("slice length overflow");
        self.bytes.extend_from_slice(slice);
        (offset, len)
    }

    fn intern_str(&mut self, s: &str) -> (u32, u32) {
        self.intern_bytes(s.as_bytes())
    }

    fn intern_u32_list(&mut self, items: &[u32]) -> (u32, u32) {
        if items.is_empty() {
            return (STATIC_DATA_START, 0);
        }
        self.align4();
        let offset =
            STATIC_DATA_START + u32::try_from(self.bytes.len()).expect("static data overflow");
        for &val in items {
            self.bytes.extend_from_slice(&val.to_le_bytes());
        }
        (
            offset,
            u32::try_from(items.len()).expect("list len overflow"),
        )
    }

    fn intern_string_list(&mut self, items: &[String]) -> (u32, u32) {
        if items.is_empty() {
            return (STATIC_DATA_START, 0);
        }
        let pairs: Vec<(u32, u32)> = items.iter().map(|s| self.intern_str(s)).collect();
        self.align4();
        let offset =
            STATIC_DATA_START + u32::try_from(self.bytes.len()).expect("static data overflow");
        for (ptr, len) in pairs {
            self.bytes.extend_from_slice(&ptr.to_le_bytes());
            self.bytes.extend_from_slice(&len.to_le_bytes());
        }
        (
            offset,
            u32::try_from(items.len()).expect("list len overflow"),
        )
    }

    fn intern_u32_string_tuples(&mut self, items: &[(u32, String)]) -> (u32, u32) {
        if items.is_empty() {
            return (STATIC_DATA_START, 0);
        }
        let entries: Vec<(u32, u32, u32)> = items
            .iter()
            .map(|(idx, text)| {
                let (p, l) = self.intern_str(text);
                (*idx, p, l)
            })
            .collect();
        self.align4();
        let offset =
            STATIC_DATA_START + u32::try_from(self.bytes.len()).expect("static data overflow");
        for (idx, ptr, len) in entries {
            self.bytes.extend_from_slice(&idx.to_le_bytes());
            self.bytes.extend_from_slice(&ptr.to_le_bytes());
            self.bytes.extend_from_slice(&len.to_le_bytes());
        }
        (
            offset,
            u32::try_from(items.len()).expect("list len overflow"),
        )
    }

    fn intern_kv_pairs(&mut self, pairs: &[(String, String)]) -> (u32, u32) {
        if pairs.is_empty() {
            return (STATIC_DATA_START, 0);
        }
        let raw_pairs: Vec<(u32, u32, u32, u32)> = pairs
            .iter()
            .map(|(k, v)| {
                let (kp, kl) = self.intern_str(k);
                let (vp, vl) = self.intern_str(v);
                (kp, kl, vp, vl)
            })
            .collect();
        self.align4();
        let offset =
            STATIC_DATA_START + u32::try_from(self.bytes.len()).expect("static data overflow");
        for (kp, kl, vp, vl) in raw_pairs {
            self.bytes.extend_from_slice(&kp.to_le_bytes());
            self.bytes.extend_from_slice(&kl.to_le_bytes());
            self.bytes.extend_from_slice(&vp.to_le_bytes());
            self.bytes.extend_from_slice(&vl.to_le_bytes());
        }
        (
            offset,
            u32::try_from(pairs.len()).expect("pairs len overflow"),
        )
    }

    fn heap_base(&self) -> u32 {
        let end =
            STATIC_DATA_START + u32::try_from(self.bytes.len()).expect("static data overflow");
        (end + 65535).max(65536) & !65535
    }
}

#[derive(Clone, Copy)]
struct CallEnv<'a> {
    key_ptr: &'a str,
    key_len: &'a str,
    payload_ptr: &'a str,
    payload_len: &'a str,
    sess_ptr: Option<&'a str>,
    sess_len: Option<&'a str>,
    cwd_ptr: Option<&'a str>,
    cwd_len: Option<&'a str>,
}

/// Renders the core WebAssembly text (`.wat`) for [`ScriptedPluginSpec`] prior to
/// wrapping it into a Component Model `.wasm` binary.
pub fn render_scripted_wat(spec: &ScriptedPluginSpec) -> String {
    let mut pool = DataPool::new();
    let mut funcs = String::new();

    // Helper functions emitted below after all static strings are interned.
    let activate_body = emit_action(
        &mut pool,
        &spec.activate,
        CallEnv {
            key_ptr: "$cfg_ptr",
            key_len: "$cfg_len",
            payload_ptr: "$cfg_ptr",
            payload_len: "$cfg_len",
            sess_ptr: None,
            sess_len: None,
            cwd_ptr: None,
            cwd_len: None,
        },
    );
    let _ = writeln!(
        funcs,
        "  (func (export \"activate\") (param $cfg_ptr i32) (param $cfg_len i32) (result i32)\n\
         {activate_body}    (i32.const {RET_AREA_OFFSET}))"
    );

    let on_cfg_body = emit_unit_action(&mut pool, &spec.on_config_change);
    let _ = writeln!(
        funcs,
        "  (func (export \"on-config-change\") (param $cfg_ptr i32) (param $cfg_len i32) (result i32)\n\
         {on_cfg_body}    (i32.const {RET_AREA_OFFSET}))"
    );

    if let Some((level, msg)) = &spec.shutdown_log {
        let (lp, ll) = pool.intern_str(level);
        let (mp, ml) = pool.intern_str(msg);
        let _ = writeln!(
            funcs,
            "  (func (export \"shutdown\")\n\
             \x20   (call $host_log (i32.const {lp}) (i32.const {ll}) (i32.const {mp}) (i32.const {ml})))"
        );
    } else {
        let _ = writeln!(funcs, "  (func (export \"shutdown\"))");
    }

    let tool_default = spec.default_tool.clone().unwrap_or_else(|| {
        ScriptedAction::err(WasmErrorCode::InvalidParams, "unknown scripted tool")
    });
    emit_single_key_ctx_export(
        &mut pool,
        &mut funcs,
        "execute-tool",
        &spec.tools,
        &tool_default,
    );

    let cmd_default = spec.default_command.clone().unwrap_or_else(|| {
        ScriptedAction::err(WasmErrorCode::InvalidParams, "unknown scripted command")
    });
    emit_single_key_ctx_export(
        &mut pool,
        &mut funcs,
        "execute-command",
        &spec.commands,
        &cmd_default,
    );

    let hook_default = spec
        .default_hook
        .clone()
        .unwrap_or_else(|| ScriptedAction::ok("{}"));
    emit_single_key_ctx_export(&mut pool, &mut funcs, "on-hook", &spec.hooks, &hook_default);

    emit_context_build_export(&mut pool, &mut funcs, &spec.context_build);

    let svc_default = spec.default_service.clone().unwrap_or_else(|| {
        ScriptedAction::err(WasmErrorCode::Unsupported, "unknown scripted service")
    });
    emit_pair_key_export(
        &mut pool,
        &mut funcs,
        "handle-service",
        false,
        &spec.services,
        &svc_default,
    );

    let seam_default = spec.default_seam.clone().unwrap_or_else(|| {
        ScriptedAction::err(WasmErrorCode::Unsupported, "unknown scripted seam")
    });
    emit_pair_key_export(
        &mut pool,
        &mut funcs,
        "invoke-seam",
        true,
        &spec.seams,
        &seam_default,
    );

    let tui_init_default = spec
        .default_tui_init
        .clone()
        .unwrap_or_else(|| ScriptedAction::ok("{}"));
    emit_single_key_ctx_export(
        &mut pool,
        &mut funcs,
        "tui-init",
        &spec.tui_init,
        &tui_init_default,
    );

    let tui_update_default = spec
        .default_tui_update
        .clone()
        .unwrap_or_else(|| ScriptedAction::ok("{}"));
    emit_tui_update_export(&mut pool, &mut funcs, &spec.tui_update, &tui_update_default);

    // JSON formatting literals used by `$echo_summary`
    let (lit_prefix_p, lit_prefix_l) = pool.intern_str("{\"key\":\"");
    let (lit_mid1_p, lit_mid1_l) = pool.intern_str("\",\"sessionId\":\"");
    let (lit_mid2_p, lit_mid2_l) = pool.intern_str("\",\"cwd\":\"");
    let (lit_mid3_p, lit_mid3_l) = pool.intern_str("\",\"payload\":");
    let (lit_suffix_p, lit_suffix_l) = pool.intern_str("}");
    let (lit_empty_json_p, lit_empty_json_l) = pool.intern_str("null");

    let heap_base = pool.heap_base();
    let initial_pages = heap_base / 65536 + 1;
    let escaped_data = encode_wat_bytes(&pool.bytes);

    format!(
        "(module\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"log\" (func $host_log (param i32 i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"get-config-json\" (func $host_get_config (param i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"fs-read\" (func $host_fs_read (param i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"fs-write\" (func $host_fs_write (param i32 i32 i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"http-send\" (func $host_http_send (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"call-tool\" (func $host_call_tool (param i32 i32 i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"kv-get\" (func $host_kv_get (param i32 i32 i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"kv-set\" (func $host_kv_set (param i32 i32 i32 i32 i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"kv-delete\" (func $host_kv_delete (param i32 i32 i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"ask-user\" (func $host_ask_user (param i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"loop-enqueue\" (func $host_loop_enqueue (param i32 i32 i32 i32)))\n\
         \x20 (import \"vanora:plugin/host@2.0.0\" \"call-service\" (func $host_call_service (param i32 i32 i32 i32 i32 i32 i32)))\n\
         \x20 (memory (export \"memory\") {initial_pages})\n\
         \x20 (global $heap_ptr (mut i32) (i32.const {heap_base}))\n\
         \x20 (data (i32.const {STATIC_DATA_START}) \"{escaped_data}\")\n\
         \n\
         \x20 (func $cabi_realloc (export \"cabi_realloc\") (param $old_ptr i32) (param $old_size i32) (param $align i32) (param $new_size i32) (result i32)\n\
         \x20   (local $aligned i32)\n\
         \x20   (local $new_end i32)\n\
         \x20   (local $mem_bytes i32)\n\
         \x20   (local $grow_pages i32)\n\
         \x20   (local $copy_len i32)\n\
         \x20   (local.set $aligned\n\
         \x20     (i32.and\n\
         \x20       (i32.add (global.get $heap_ptr) (i32.sub (local.get $align) (i32.const 1)))\n\
         \x20       (i32.xor (i32.sub (local.get $align) (i32.const 1)) (i32.const -1))))\n\
         \x20   (if (i32.eqz (local.get $new_size))\n\
         \x20     (then (return (local.get $align))))\n\
         \x20   (local.set $new_end (i32.add (local.get $aligned) (local.get $new_size)))\n\
         \x20   (if (i32.lt_u (local.get $new_end) (local.get $aligned))\n\
         \x20     (then (unreachable)))\n\
         \x20   (local.set $mem_bytes (i32.shl (memory.size) (i32.const 16)))\n\
         \x20   (if (i32.gt_u (local.get $new_end) (local.get $mem_bytes))\n\
         \x20     (then\n\
         \x20       (local.set $grow_pages\n\
         \x20         (i32.shr_u\n\
         \x20           (i32.add (i32.sub (local.get $new_end) (local.get $mem_bytes)) (i32.const 65535))\n\
         \x20           (i32.const 16)))\n\
         \x20       (if (i32.eq (memory.grow (local.get $grow_pages)) (i32.const -1))\n\
         \x20         (then (unreachable)))))\n\
         \x20   (if (i32.and (local.get $old_ptr) (local.get $old_size))\n\
         \x20     (then\n\
         \x20       (local.set $copy_len\n\
         \x20         (select (local.get $old_size) (local.get $new_size) (i32.lt_u (local.get $old_size) (local.get $new_size))))\n\
         \x20       (memory.copy (local.get $aligned) (local.get $old_ptr) (local.get $copy_len))))\n\
         \x20   (global.set $heap_ptr (local.get $new_end))\n\
         \x20   (local.get $aligned))\n\
         \n\
         \x20 (func $streq (param $p1 i32) (param $l1 i32) (param $p2 i32) (param $l2 i32) (result i32)\n\
         \x20   (local $i i32)\n\
         \x20   (if (i32.ne (local.get $l1) (local.get $l2))\n\
         \x20     (then (return (i32.const 0))))\n\
         \x20   (block $done\n\
         \x20     (loop $check\n\
         \x20       (br_if $done (i32.ge_u (local.get $i) (local.get $l1)))\n\
         \x20       (if (i32.ne\n\
         \x20             (i32.load8_u (i32.add (local.get $p1) (local.get $i)))\n\
         \x20             (i32.load8_u (i32.add (local.get $p2) (local.get $i))))\n\
         \x20         (then (return (i32.const 0))))\n\
         \x20       (local.set $i (i32.add (local.get $i) (i32.const 1)))\n\
         \x20       (br $check)))\n\
         \x20   (i32.const 1))\n\
         \n\
         \x20 (func $write_ok (param $ptr i32) (param $len i32)\n\
         \x20   (i32.store8 (i32.const {RET_AREA_OFFSET}) (i32.const 0))\n\
         \x20   (i32.store (i32.const {}) (local.get $ptr))\n\
         \x20   (i32.store (i32.const {}) (local.get $len)))\n\
         \n\
         \x20 (func $write_err (param $code i32) (param $ptr i32) (param $len i32)\n\
         \x20   (i32.store8 (i32.const {RET_AREA_OFFSET}) (i32.const 1))\n\
         \x20   (i32.store8 (i32.const {}) (local.get $code))\n\
         \x20   (i32.store (i32.const {}) (local.get $ptr))\n\
         \x20   (i32.store (i32.const {}) (local.get $len)))\n\
         \n\
         \x20 (func $propagate_import_err\n\
         \x20   (call $write_err\n\
         \x20     (i32.load8_u (i32.const {}))\n\
         \x20     (i32.load (i32.const {}))\n\
         \x20     (i32.load (i32.const {}))))\n\
         \n\
         \x20 (func $echo_summary (param $kp i32) (param $kl i32) (param $sp i32) (param $sl i32) (param $cp i32) (param $cl i32) (param $pp i32) (param $pl i32)\n\
         \x20   (local $pay_p i32)\n\
         \x20   (local $pay_l i32)\n\
         \x20   (local $total i32)\n\
         \x20   (local $buf i32)\n\
         \x20   (local $cur i32)\n\
         \x20   (if (i32.eqz (local.get $pl))\n\
         \x20     (then\n\
         \x20       (local.set $pay_p (i32.const {lit_empty_json_p}))\n\
         \x20       (local.set $pay_l (i32.const {lit_empty_json_l})))\n\
         \x20     (else\n\
         \x20       (local.set $pay_p (local.get $pp))\n\
         \x20       (local.set $pay_l (local.get $pl))))\n\
         \x20   (local.set $total\n\
         \x20     (i32.add\n\
         \x20       (i32.const {fixed_len})\n\
         \x20       (i32.add\n\
         \x20         (i32.add (local.get $kl) (local.get $sl))\n\
         \x20         (i32.add (local.get $cl) (local.get $pay_l)))))\n\
         \x20   (local.set $buf (call $cabi_realloc (i32.const 0) (i32.const 0) (i32.const 1) (local.get $total)))\n\
         \x20   (local.set $cur (local.get $buf))\n\
         \x20   (memory.copy (local.get $cur) (i32.const {lit_prefix_p}) (i32.const {lit_prefix_l}))\n\
         \x20   (local.set $cur (i32.add (local.get $cur) (i32.const {lit_prefix_l})))\n\
         \x20   (memory.copy (local.get $cur) (local.get $kp) (local.get $kl))\n\
         \x20   (local.set $cur (i32.add (local.get $cur) (local.get $kl)))\n\
         \x20   (memory.copy (local.get $cur) (i32.const {lit_mid1_p}) (i32.const {lit_mid1_l}))\n\
         \x20   (local.set $cur (i32.add (local.get $cur) (i32.const {lit_mid1_l})))\n\
         \x20   (memory.copy (local.get $cur) (local.get $sp) (local.get $sl))\n\
         \x20   (local.set $cur (i32.add (local.get $cur) (local.get $sl)))\n\
         \x20   (memory.copy (local.get $cur) (i32.const {lit_mid2_p}) (i32.const {lit_mid2_l}))\n\
         \x20   (local.set $cur (i32.add (local.get $cur) (i32.const {lit_mid2_l})))\n\
         \x20   (memory.copy (local.get $cur) (local.get $cp) (local.get $cl))\n\
         \x20   (local.set $cur (i32.add (local.get $cur) (local.get $cl)))\n\
         \x20   (memory.copy (local.get $cur) (i32.const {lit_mid3_p}) (i32.const {lit_mid3_l}))\n\
         \x20   (local.set $cur (i32.add (local.get $cur) (i32.const {lit_mid3_l})))\n\
         \x20   (memory.copy (local.get $cur) (local.get $pay_p) (local.get $pay_l))\n\
         \x20   (local.set $cur (i32.add (local.get $cur) (local.get $pay_l)))\n\
         \x20   (memory.copy (local.get $cur) (i32.const {lit_suffix_p}) (i32.const {lit_suffix_l}))\n\
         \x20   (call $write_ok (local.get $buf) (local.get $total)))\n\
         \n\
         {funcs})\n",
        RET_AREA_OFFSET + 4,
        RET_AREA_OFFSET + 8,
        RET_AREA_OFFSET + 4,
        RET_AREA_OFFSET + 8,
        RET_AREA_OFFSET + 12,
        IMPORT_RET_OFFSET + 4,
        IMPORT_RET_OFFSET + 8,
        IMPORT_RET_OFFSET + 12,
        fixed_len = lit_prefix_l + lit_mid1_l + lit_mid2_l + lit_mid3_l + lit_suffix_l,
    )
}

fn emit_single_key_ctx_export(
    pool: &mut DataPool,
    out: &mut String,
    export_name: &str,
    routes: &IndexMap<String, ScriptedAction>,
    default_action: &ScriptedAction,
) {
    let env = CallEnv {
        key_ptr: "$k_ptr",
        key_len: "$k_len",
        payload_ptr: "$p_ptr",
        payload_len: "$p_len",
        sess_ptr: Some("$sess_ptr"),
        sess_len: Some("$sess_len"),
        cwd_ptr: Some("$cwd_ptr"),
        cwd_len: Some("$cwd_len"),
    };

    let _ = writeln!(
        out,
        "  (func (export \"{export_name}\") \
         (param $k_ptr i32) (param $k_len i32) \
         (param $p_ptr i32) (param $p_len i32) \
         (param $sess_ptr i32) (param $sess_len i32) \
         (param $cwd_ptr i32) (param $cwd_len i32) \
         (param $host_some i32) (param $host_ptr i32) (param $host_len i32) \
         (param $view_only i32) \
         (result i32)"
    );

    let _ = writeln!(out, "    (block $dispatch_done");
    for (route_key, action) in routes {
        let (rk_ptr, rk_len) = pool.intern_str(route_key);
        let body = emit_action(pool, action, env);
        let _ = writeln!(
            out,
            "      (if (call $streq (local.get $k_ptr) (local.get $k_len) (i32.const {rk_ptr}) (i32.const {rk_len}))\n\
             \x20       (then\n\
             {body}          (br $dispatch_done)))"
        );
    }
    let fallback = emit_action(pool, default_action, env);
    let _ = write!(out, "{fallback}");
    let _ = writeln!(out, "    )\n    (i32.const {RET_AREA_OFFSET}))");
}

fn emit_pair_key_export(
    pool: &mut DataPool,
    out: &mut String,
    export_name: &str,
    has_ctx: bool,
    routes: &IndexMap<String, ScriptedAction>,
    default_action: &ScriptedAction,
) {
    let env = if has_ctx {
        CallEnv {
            key_ptr: "$k1_ptr",
            key_len: "$k1_len",
            payload_ptr: "$p_ptr",
            payload_len: "$p_len",
            sess_ptr: Some("$sess_ptr"),
            sess_len: Some("$sess_len"),
            cwd_ptr: Some("$cwd_ptr"),
            cwd_len: Some("$cwd_len"),
        }
    } else {
        CallEnv {
            key_ptr: "$k1_ptr",
            key_len: "$k1_len",
            payload_ptr: "$p_ptr",
            payload_len: "$p_len",
            sess_ptr: None,
            sess_len: None,
            cwd_ptr: None,
            cwd_len: None,
        }
    };

    if has_ctx {
        let _ = writeln!(
            out,
            "  (func (export \"{export_name}\") \
             (param $k1_ptr i32) (param $k1_len i32) \
             (param $k2_ptr i32) (param $k2_len i32) \
             (param $p_ptr i32) (param $p_len i32) \
             (param $sess_ptr i32) (param $sess_len i32) \
             (param $cwd_ptr i32) (param $cwd_len i32) \
             (param $host_some i32) (param $host_ptr i32) (param $host_len i32) \
             (param $view_only i32) \
             (result i32)"
        );
    } else {
        let _ = writeln!(
            out,
            "  (func (export \"{export_name}\") \
             (param $k1_ptr i32) (param $k1_len i32) \
             (param $k2_ptr i32) (param $k2_len i32) \
             (param $p_ptr i32) (param $p_len i32) \
             (result i32)"
        );
    }

    let _ = writeln!(out, "    (block $dispatch_done");
    for (composite, action) in routes {
        let (part1, part2) = composite
            .split_once(':')
            .unwrap_or((composite.as_str(), ""));
        let (p1_ptr, p1_len) = pool.intern_str(part1);
        let (p2_ptr, p2_len) = pool.intern_str(part2);
        let body = emit_action(pool, action, env);
        let _ = writeln!(
            out,
            "      (if (i32.and\n\
             \x20           (call $streq (local.get $k1_ptr) (local.get $k1_len) (i32.const {p1_ptr}) (i32.const {p1_len}))\n\
             \x20           (call $streq (local.get $k2_ptr) (local.get $k2_len) (i32.const {p2_ptr}) (i32.const {p2_len})))\n\
             \x20       (then\n\
             {body}          (br $dispatch_done)))"
        );
    }
    let fallback = emit_action(pool, default_action, env);
    let _ = write!(out, "{fallback}");
    let _ = writeln!(out, "    )\n    (i32.const {RET_AREA_OFFSET}))");
}

fn emit_tui_update_export(
    pool: &mut DataPool,
    out: &mut String,
    routes: &IndexMap<String, ScriptedAction>,
    default_action: &ScriptedAction,
) {
    let env = CallEnv {
        key_ptr: "$panel_ptr",
        key_len: "$panel_len",
        payload_ptr: "$ev_ptr",
        payload_len: "$ev_len",
        sess_ptr: Some("$sess_ptr"),
        sess_len: Some("$sess_len"),
        cwd_ptr: Some("$cwd_ptr"),
        cwd_len: Some("$cwd_len"),
    };

    let _ = writeln!(
        out,
        "  (func (export \"tui-update\") \
         (param $panel_ptr i32) (param $panel_len i32) \
         (param $ev_ptr i32) (param $ev_len i32) \
         (param $state_ptr i32) (param $state_len i32) \
         (param $sess_ptr i32) (param $sess_len i32) \
         (param $cwd_ptr i32) (param $cwd_len i32) \
         (param $host_some i32) (param $host_ptr i32) (param $host_len i32) \
         (param $view_only i32) \
         (result i32)"
    );

    let _ = writeln!(out, "    (block $dispatch_done");
    for (panel_id, action) in routes {
        let (rk_ptr, rk_len) = pool.intern_str(panel_id);
        let body = emit_action(pool, action, env);
        let _ = writeln!(
            out,
            "      (if (call $streq (local.get $panel_ptr) (local.get $panel_len) (i32.const {rk_ptr}) (i32.const {rk_len}))\n\
             \x20       (then\n\
             {body}          (br $dispatch_done)))"
        );
    }
    let fallback = emit_action(pool, default_action, env);
    let _ = write!(out, "{fallback}");
    let _ = writeln!(out, "    )\n    (i32.const {RET_AREA_OFFSET}))");
}

fn emit_context_build_export(
    pool: &mut DataPool,
    out: &mut String,
    action: &ScriptedContextAction,
) {
    let _ = writeln!(
        out,
        "  (func (export \"on-context-build\") \
         (param $items_ptr i32) (param $items_len i32) \
         (param $sess_ptr i32) (param $sess_len i32) \
         (param $cwd_ptr i32) (param $cwd_len i32) \
         (param $host_some i32) (param $host_ptr i32) (param $host_len i32) \
         (param $view_only i32) \
         (result i32)\n\
         \x20   (local $i i32)\n\
         \x20   (local $elem_ptr i32)\n\
         \x20   (local $out_ptr i32)\n\
         \x20   (local $out_count i32)"
    );

    match action {
        ScriptedContextAction::StaticPatch { patch } => {
            let (omit_p, omit_l) = pool.intern_u32_list(&patch.omit_indices);
            let (rep_p, rep_l) = pool.intern_u32_string_tuples(&patch.replace_summaries);
            let (prep_some, prep_p, prep_l) = match &patch.prepend_system {
                Some(sys) => {
                    let (p, l) = pool.intern_str(sys);
                    (1u32, p, l)
                }
                None => (0u32, 0u32, 0u32),
            };
            let (tail_p, tail_l) = pool.intern_string_list(&patch.ephemeral_tail_messages);

            let _ = writeln!(
                out,
                "    (i32.store8 (i32.const {RET_AREA_OFFSET}) (i32.const 0))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {omit_p}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {omit_l}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {rep_p}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {rep_l}))\n\
                 \x20   (i32.store8 (i32.const {}) (i32.const {prep_some}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {prep_p}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {prep_l}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {tail_p}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {tail_l}))",
                RET_AREA_OFFSET + 4,
                RET_AREA_OFFSET + 8,
                RET_AREA_OFFSET + 12,
                RET_AREA_OFFSET + 16,
                RET_AREA_OFFSET + 20,
                RET_AREA_OFFSET + 24,
                RET_AREA_OFFSET + 28,
                RET_AREA_OFFSET + 32,
                RET_AREA_OFFSET + 36,
            );
        }
        ScriptedContextAction::OmitOverTokenLimit {
            min_tokens,
            prepend_system,
        } => {
            let (prep_some, prep_p, prep_l) = match prepend_system {
                Some(sys) => {
                    let (p, l) = pool.intern_str(sys);
                    (1u32, p, l)
                }
                None => (0u32, 0u32, 0u32),
            };
            // Each `context-item-meta` has stride 36 bytes:
            //   +0: transcript_index (u32)
            //  +12: approx_tokens (u32)
            let _ = writeln!(
                out,
                "    (local.set $out_ptr\n\
                 \x20     (call $cabi_realloc (i32.const 0) (i32.const 0) (i32.const 4) (i32.shl (local.get $items_len) (i32.const 2))))\n\
                 \x20   (block $scan_done\n\
                 \x20     (loop $scan\n\
                 \x20       (br_if $scan_done (i32.ge_u (local.get $i) (local.get $items_len)))\n\
                 \x20       (local.set $elem_ptr (i32.add (local.get $items_ptr) (i32.mul (local.get $i) (i32.const 36))))\n\
                 \x20       (if (i32.ge_u (i32.load (i32.add (local.get $elem_ptr) (i32.const 12))) (i32.const {min_tokens}))\n\
                 \x20         (then\n\
                 \x20           (i32.store\n\
                 \x20             (i32.add (local.get $out_ptr) (i32.shl (local.get $out_count) (i32.const 2)))\n\
                 \x20             (i32.load (local.get $elem_ptr)))\n\
                 \x20           (local.set $out_count (i32.add (local.get $out_count) (i32.const 1)))))\n\
                 \x20       (local.set $i (i32.add (local.get $i) (i32.const 1)))\n\
                 \x20       (br $scan)))\n\
                 \x20   (i32.store8 (i32.const {RET_AREA_OFFSET}) (i32.const 0))\n\
                 \x20   (i32.store (i32.const {}) (local.get $out_ptr))\n\
                 \x20   (i32.store (i32.const {}) (local.get $out_count))\n\
                 \x20   (i32.store (i32.const {}) (i32.const 0))\n\
                 \x20   (i32.store (i32.const {}) (i32.const 0))\n\
                 \x20   (i32.store8 (i32.const {}) (i32.const {prep_some}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {prep_p}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const {prep_l}))\n\
                 \x20   (i32.store (i32.const {}) (i32.const 0))\n\
                 \x20   (i32.store (i32.const {}) (i32.const 0))",
                RET_AREA_OFFSET + 4,
                RET_AREA_OFFSET + 8,
                RET_AREA_OFFSET + 12,
                RET_AREA_OFFSET + 16,
                RET_AREA_OFFSET + 20,
                RET_AREA_OFFSET + 24,
                RET_AREA_OFFSET + 28,
                RET_AREA_OFFSET + 32,
                RET_AREA_OFFSET + 36,
            );
        }
        ScriptedContextAction::StaticErr { code, message } => {
            let disc = code.discriminant();
            let (mp, ml) = pool.intern_str(message);
            let _ = writeln!(
                out,
                "    (call $write_err (i32.const {disc}) (i32.const {mp}) (i32.const {ml}))"
            );
        }
        ScriptedContextAction::InfiniteLoop => {
            let _ = writeln!(out, "    (loop $spin (br $spin))");
        }
    }

    let _ = writeln!(out, "    (i32.const {RET_AREA_OFFSET}))");
}

fn emit_unit_action(pool: &mut DataPool, action: &ScriptedUnitAction) -> String {
    let mut s = String::new();
    match action {
        ScriptedUnitAction::Ok => {
            let _ = writeln!(
                s,
                "    (i32.store8 (i32.const {RET_AREA_OFFSET}) (i32.const 0))"
            );
        }
        ScriptedUnitAction::Err { code, message } => {
            let disc = code.discriminant();
            let (mp, ml) = pool.intern_str(message);
            let _ = writeln!(
                s,
                "    (call $write_err (i32.const {disc}) (i32.const {mp}) (i32.const {ml}))"
            );
        }
        ScriptedUnitAction::LogConfig { level } => {
            let (lp, ll) = pool.intern_str(level);
            let _ = writeln!(
                s,
                "    (call $host_log (i32.const {lp}) (i32.const {ll}) (local.get $cfg_ptr) (local.get $cfg_len))\n\
                 \x20   (i32.store8 (i32.const {RET_AREA_OFFSET}) (i32.const 0))"
            );
        }
        ScriptedUnitAction::InfiniteLoop => {
            let _ = writeln!(s, "    (loop $spin (br $spin))");
        }
    }
    s
}

fn emit_action(pool: &mut DataPool, action: &ScriptedAction, env: CallEnv<'_>) -> String {
    let mut s = String::new();
    match action {
        ScriptedAction::StaticOk { value } => {
            let (p, l) = pool.intern_str(value);
            let _ = writeln!(
                s,
                "        (call $write_ok (i32.const {p}) (i32.const {l}))"
            );
        }
        ScriptedAction::StaticErr { code, message } => {
            let disc = code.discriminant();
            let (p, l) = pool.intern_str(message);
            let _ = writeln!(
                s,
                "        (call $write_err (i32.const {disc}) (i32.const {p}) (i32.const {l}))"
            );
        }
        ScriptedAction::EchoPayload => {
            let _ = writeln!(
                s,
                "        (call $write_ok (local.get {}) (local.get {}))",
                env.payload_ptr, env.payload_len
            );
        }
        ScriptedAction::EchoCallSummary => {
            let sp = env.sess_ptr.map_or_else(
                || "(i32.const 0)".to_owned(),
                |v| format!("(local.get {v})"),
            );
            let sl = env.sess_len.map_or_else(
                || "(i32.const 0)".to_owned(),
                |v| format!("(local.get {v})"),
            );
            let cp = env.cwd_ptr.map_or_else(
                || "(i32.const 0)".to_owned(),
                |v| format!("(local.get {v})"),
            );
            let cl = env.cwd_len.map_or_else(
                || "(i32.const 0)".to_owned(),
                |v| format!("(local.get {v})"),
            );
            let _ = writeln!(
                s,
                "        (call $echo_summary (local.get {}) (local.get {}) {sp} {sl} {cp} {cl} (local.get {}) (local.get {}))",
                env.key_ptr, env.key_len, env.payload_ptr, env.payload_len
            );
        }
        ScriptedAction::InfiniteLoop => {
            let _ = writeln!(s, "        (loop $spin (br $spin))");
        }
        ScriptedAction::GrowMemory { pages } => {
            let (ok_p, ok_l) = pool.intern_str("grown");
            let _ = writeln!(
                s,
                "        (if (i32.eq (memory.grow (i32.const {pages})) (i32.const -1))\n\
                 \x20         (then (unreachable)))\n\
                 \x20       (call $write_ok (i32.const {ok_p}) (i32.const {ok_l}))"
            );
        }
        ScriptedAction::Unreachable => {
            let _ = writeln!(s, "        (unreachable)");
        }
        ScriptedAction::HostGetConfigJson => {
            let _ = writeln!(
                s,
                "        (call $host_get_config (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (call $write_ok (i32.load (i32.const {IMPORT_RET_OFFSET})) (i32.load (i32.const {})))",
                IMPORT_RET_OFFSET + 4
            );
        }
        ScriptedAction::HostLog { level, message } => {
            let (lp, ll) = pool.intern_str(level);
            let (mp, ml) = pool.intern_str(message);
            let (ok_p, ok_l) = pool.intern_str("logged");
            let _ = writeln!(
                s,
                "        (call $host_log (i32.const {lp}) (i32.const {ll}) (i32.const {mp}) (i32.const {ml}))\n\
                 \x20       (call $write_ok (i32.const {ok_p}) (i32.const {ok_l}))"
            );
        }
        ScriptedAction::HostFsReadUtf8 { path } => {
            let (pp, pl) = pool.intern_str(path);
            let _ = writeln!(
                s,
                "        (call $host_fs_read (i32.const {pp}) (i32.const {pl}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.load (i32.const {})) (i32.load (i32.const {})))))",
                IMPORT_RET_OFFSET + 4,
                IMPORT_RET_OFFSET + 8
            );
        }
        ScriptedAction::HostFsWriteStatic { path, content } => {
            let (pp, pl) = pool.intern_str(path);
            let (cp, cl) = pool.intern_bytes(content);
            let _ = writeln!(
                s,
                "        (call $host_fs_write (i32.const {pp}) (i32.const {pl}) (i32.const {cp}) (i32.const {cl}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.load (i32.const {})) (i32.load (i32.const {})))))",
                IMPORT_RET_OFFSET + 4,
                IMPORT_RET_OFFSET + 8
            );
        }
        ScriptedAction::HostFsWritePayload { path } => {
            let (pp, pl) = pool.intern_str(path);
            let _ = writeln!(
                s,
                "        (call $host_fs_write (i32.const {pp}) (i32.const {pl}) (local.get {}) (local.get {}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.load (i32.const {})) (i32.load (i32.const {})))))",
                env.payload_ptr,
                env.payload_len,
                IMPORT_RET_OFFSET + 4,
                IMPORT_RET_OFFSET + 8
            );
        }
        ScriptedAction::HostKvGetUtf8 {
            scope,
            key,
            missing_default,
        } => {
            let (sp, sl) = pool.intern_str(scope);
            let (kp, kl) = pool.intern_str(key);
            let (dp, dl) = pool.intern_str(missing_default);
            let _ = writeln!(
                s,
                "        (call $host_kv_get (i32.const {sp}) (i32.const {sl}) (i32.const {kp}) (i32.const {kl}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else\n\
                 \x20           (if (i32.load8_u (i32.const {}))\n\
                 \x20             (then (call $write_ok (i32.load (i32.const {})) (i32.load (i32.const {}))))\n\
                 \x20             (else (call $write_ok (i32.const {dp}) (i32.const {dl}))))))",
                IMPORT_RET_OFFSET + 4,
                IMPORT_RET_OFFSET + 8,
                IMPORT_RET_OFFSET + 12
            );
        }
        ScriptedAction::HostKvSetStatic { scope, key, value } => {
            let (sp, sl) = pool.intern_str(scope);
            let (kp, kl) = pool.intern_str(key);
            let (vp, vl) = pool.intern_bytes(value);
            let (ok_p, ok_l) = pool.intern_str("ok");
            let _ = writeln!(
                s,
                "        (call $host_kv_set (i32.const {sp}) (i32.const {sl}) (i32.const {kp}) (i32.const {kl}) (i32.const {vp}) (i32.const {vl}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.const {ok_p}) (i32.const {ok_l}))))"
            );
        }
        ScriptedAction::HostKvSetPayload { scope, key } => {
            let (sp, sl) = pool.intern_str(scope);
            let (kp, kl) = pool.intern_str(key);
            let (ok_p, ok_l) = pool.intern_str("ok");
            let _ = writeln!(
                s,
                "        (call $host_kv_set (i32.const {sp}) (i32.const {sl}) (i32.const {kp}) (i32.const {kl}) (local.get {}) (local.get {}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.const {ok_p}) (i32.const {ok_l}))))",
                env.payload_ptr, env.payload_len
            );
        }
        ScriptedAction::HostKvDelete { scope, key } => {
            let (sp, sl) = pool.intern_str(scope);
            let (kp, kl) = pool.intern_str(key);
            let (ok_p, ok_l) = pool.intern_str("deleted");
            let _ = writeln!(
                s,
                "        (call $host_kv_delete (i32.const {sp}) (i32.const {sl}) (i32.const {kp}) (i32.const {kl}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.const {ok_p}) (i32.const {ok_l}))))"
            );
        }
        ScriptedAction::HostHttpSend { request } => {
            let (mp, ml) = pool.intern_str(&request.method);
            let (up, ul) = pool.intern_str(&request.url);
            let (hp, hl) = pool.intern_kv_pairs(&request.headers);
            let (body_some, bp, bl) = match &request.body {
                Some(bytes) => {
                    let (p, l) = pool.intern_bytes(bytes);
                    (1u32, p, l)
                }
                None => (0u32, 0u32, 0u32),
            };
            let (sp, sl) = pool.intern_kv_pairs(&request.secret_header_envs);
            let (timeout_some, timeout_val) = match request.timeout_ms {
                Some(ms) => (1u32, ms),
                None => (0u32, 0u32),
            };
            let _ = writeln!(
                s,
                "        (call $host_http_send \
                 (i32.const {mp}) (i32.const {ml}) \
                 (i32.const {up}) (i32.const {ul}) \
                 (i32.const {hp}) (i32.const {hl}) \
                 (i32.const {body_some}) (i32.const {bp}) (i32.const {bl}) \
                 (i32.const {sp}) (i32.const {sl}) \
                 (i32.const {timeout_some}) (i32.const {timeout_val}) \
                 (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.load (i32.const {})) (i32.load (i32.const {})))))",
                IMPORT_RET_OFFSET + 16,
                IMPORT_RET_OFFSET + 20
            );
        }
        ScriptedAction::HostAskUser { questions_json } => {
            let (qp, ql) = pool.intern_str(questions_json);
            let _ = writeln!(
                s,
                "        (call $host_ask_user (i32.const {qp}) (i32.const {ql}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.load (i32.const {})) (i32.load (i32.const {})))))",
                IMPORT_RET_OFFSET + 4,
                IMPORT_RET_OFFSET + 8
            );
        }
        ScriptedAction::HostLoopEnqueue { mode, prompt } => {
            let mode_disc = match mode {
                QueueMode::Steer => 0u32,
                QueueMode::FollowUp => 1u32,
            };
            let (pp, pl) = pool.intern_str(prompt);
            let (ok_p, ok_l) = pool.intern_str("enqueued");
            let _ = writeln!(
                s,
                "        (call $host_loop_enqueue (i32.const {mode_disc}) (i32.const {pp}) (i32.const {pl}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.const {ok_p}) (i32.const {ok_l}))))"
            );
        }
        ScriptedAction::HostCallService {
            service,
            method,
            payload_json,
        } => {
            let (svp, svl) = pool.intern_str(service);
            let (mp, ml) = pool.intern_str(method);
            let (pp, pl) = pool.intern_str(payload_json);
            let _ = writeln!(
                s,
                "        (call $host_call_service (i32.const {svp}) (i32.const {svl}) (i32.const {mp}) (i32.const {ml}) (i32.const {pp}) (i32.const {pl}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.load (i32.const {})) (i32.load (i32.const {})))))",
                IMPORT_RET_OFFSET + 4,
                IMPORT_RET_OFFSET + 8
            );
        }
        ScriptedAction::HostCallTool { name, input_json } => {
            let (np, nl) = pool.intern_str(name);
            let (ip, il) = pool.intern_str(input_json);
            let _ = writeln!(
                s,
                "        (call $host_call_tool (i32.const {np}) (i32.const {nl}) (i32.const {ip}) (i32.const {il}) (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20       (if (i32.load8_u (i32.const {IMPORT_RET_OFFSET}))\n\
                 \x20         (then (call $propagate_import_err))\n\
                 \x20         (else (call $write_ok (i32.load (i32.const {})) (i32.load (i32.const {})))))",
                IMPORT_RET_OFFSET + 4,
                IMPORT_RET_OFFSET + 8
            );
        }
        ScriptedAction::Sequence { steps } => {
            if steps.is_empty() {
                let (p, l) = pool.intern_str("{}");
                let _ = writeln!(
                    s,
                    "        (call $write_ok (i32.const {p}) (i32.const {l}))"
                );
            } else {
                let block_label = format!("$seq_abort_{}", pool.bytes.len());
                let _ = writeln!(s, "        (block {block_label}");
                for (idx, step) in steps.iter().enumerate() {
                    let step_wat = emit_action(pool, step, env);
                    let _ = write!(s, "{step_wat}");
                    if idx + 1 < steps.len() {
                        let _ = writeln!(
                            s,
                            "          (br_if {block_label} (i32.load8_u (i32.const {RET_AREA_OFFSET})))"
                        );
                    }
                }
                let _ = writeln!(s, "        )");
            }
        }
    }
    s
}

fn encode_wat_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if (0x20..=0x7e).contains(&b) && b != b'"' && b != b'\\' {
            out.push(b as char);
        } else {
            let _ = write!(&mut out, "\\{b:02x}");
        }
    }
    out
}
