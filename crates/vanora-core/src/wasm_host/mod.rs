//! WebAssembly Component Model host runtime for Vanora plugins (`vanora:plugin@2.0.0`).
//!
//! This module isolates Wasmtime Component Model compilation, AOT `.cwasm` disk caching,
//! dedicated worker-thread execution, preemptive epoch timeouts (with host I/O pause),
//! memory/table resource limits, host-side secret header brokering, SQLite quota KV
//! storage, and pure-Rust Wasm component packaging behind clean traits decoupled from
//! `vanora-core` and `vanora-tui`.

pub mod bindings;
pub mod callbacks;
pub mod component_builder;
pub mod engine;
pub mod instance;
pub mod kv;
pub mod secrets;

pub use callbacks::{
    BoxFuture, ContextItemMeta, ContextProjectionPatch, HostBridge, HostHttpRequest,
    HostHttpResponse, NoopHostBridge, QueueMode, SessionCtx, WasmError, WasmErrorCode,
    WasmHostCallbacks, WasmHostError, WasmHostErrorCode, WasmResult,
};
pub use component_builder::{
    ScriptedAction, ScriptedContextAction, ScriptedPluginSpec, ScriptedUnitAction,
    VANORA_WIT_SOURCE, VANORA_WIT_WORLD, build_json_scripted_component, compile_wat_component,
    encode_core_wasm_to_component, render_scripted_wat,
};
pub use engine::{
    CacheStatus, CompiledPlugin, DEFAULT_EPOCH_TICK_INTERVAL, WASMTIME_CACHE_VERSION, WasmEngine,
};
pub use instance::{
    CallKind, DEFAULT_BACKEND_MAX_MEMORY_BYTES, DEFAULT_MAX_QUEUED_CALLS,
    DEFAULT_MAX_TABLE_ELEMENTS, DEFAULT_TUI_MAX_MEMORY_BYTES, WasmCallTimeouts, WasmPluginHost,
    WasmPluginHostConfig, WasmResourceLimits,
};
pub use kv::{
    DEFAULT_KV_QUOTA_BYTES, DEFAULT_MAX_KEY_BYTES, KvScope, PluginKvConfig, PluginKvStore,
    sanitize_plugin_id,
};
pub use secrets::{SecretBroker, resolve_secret_headers};
