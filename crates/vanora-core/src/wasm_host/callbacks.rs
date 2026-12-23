//! Host callback traits and Rust types mirroring the plugin SDK's `wit/vanora.wit`.

use std::{fmt, future::Future, pin::Pin};

use serde::{Deserialize, Serialize};

/// Boxed `Send` future returned by asynchronous [`HostBridge`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Result alias for Wasm host and guest operations.
pub type WasmResult<T> = Result<T, WasmError>;

/// Canonical error codes mirroring `vanora:plugin/types.error-code`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WasmErrorCode {
    InvalidParams,
    PermissionDenied,
    Timeout,
    Cancelled,
    ResourceLimit,
    Unsupported,
    IoError,
    RuntimeError,
}

impl WasmErrorCode {
    /// Stable kebab-case identifier matching `wit/vanora.wit`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidParams => "invalid-params",
            Self::PermissionDenied => "permission-denied",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::ResourceLimit => "resource-limit",
            Self::Unsupported => "unsupported",
            Self::IoError => "io-error",
            Self::RuntimeError => "runtime-error",
        }
    }

    /// Canonical ABI discriminant (`0..=7`) matching declaration order in `wit/vanora.wit`.
    pub const fn discriminant(self) -> u8 {
        match self {
            Self::InvalidParams => 0,
            Self::PermissionDenied => 1,
            Self::Timeout => 2,
            Self::Cancelled => 3,
            Self::ResourceLimit => 4,
            Self::Unsupported => 5,
            Self::IoError => 6,
            Self::RuntimeError => 7,
        }
    }
}

impl fmt::Display for WasmErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Structured error returned by a Wasm plugin export, host import, or Wasm trap.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct WasmError {
    pub code: WasmErrorCode,
    pub message: String,
    /// Set to `true` when this error originated from a WebAssembly trap
    /// (such as epoch timeout, memory limit denial, or `unreachable`) rather
    /// than a normal `Err(plugin-error)` return value.
    #[serde(default)]
    pub trapped: bool,
}

impl WasmError {
    pub fn new(code: WasmErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            trapped: false,
        }
    }

    pub fn trap(code: WasmErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            trapped: true,
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(WasmErrorCode::InvalidParams, message)
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(WasmErrorCode::PermissionDenied, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(WasmErrorCode::Timeout, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(WasmErrorCode::Cancelled, message)
    }

    pub fn resource_limit(message: impl Into<String>) -> Self {
        Self::new(WasmErrorCode::ResourceLimit, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(WasmErrorCode::Unsupported, message)
    }

    pub fn io_error(message: impl Into<String>) -> Self {
        Self::new(WasmErrorCode::IoError, message)
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self::new(WasmErrorCode::RuntimeError, message)
    }
}

pub use WasmError as WasmHostError;
pub use WasmErrorCode as WasmHostErrorCode;

/// Session execution context passed to guest exports (`vanora:plugin/types.session-ctx`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCtx {
    pub session_id: String,
    pub cwd: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub view_only: bool,
}

impl SessionCtx {
    pub fn new(session_id: impl Into<String>, cwd: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            cwd: cwd.into(),
            host_id: None,
            view_only: false,
        }
    }

    pub fn with_host_id(mut self, host_id: impl Into<String>) -> Self {
        self.host_id = Some(host_id.into());
        self
    }

    pub fn with_view_only(mut self, view_only: bool) -> Self {
        self.view_only = view_only;
        self
    }
}

/// Prompt enqueue mode (`vanora:plugin/types.queue-mode`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueMode {
    Steer,
    FollowUp,
}

/// Metadata summary of a transcript entry passed to `on-context-build`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextItemMeta {
    pub transcript_index: u32,
    pub role: String,
    pub approx_tokens: u32,
    #[serde(default)]
    pub tool_names: Vec<String>,
    #[serde(default)]
    pub has_images: bool,
    #[serde(default)]
    pub preview_text: String,
}

/// Projection patch returned by `on-context-build`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextProjectionPatch {
    #[serde(default)]
    pub omit_indices: Vec<u32>,
    #[serde(default)]
    pub replace_summaries: Vec<(u32, String)>,
    #[serde(default)]
    pub prepend_system: Option<String>,
    #[serde(default)]
    pub ephemeral_tail_messages: Vec<String>,
}

/// Outgoing HTTP request initiated by a Wasm plugin (`vanora:plugin/types.http-request`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostHttpRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: Option<Vec<u8>>,
    #[serde(default)]
    pub secret_header_envs: Vec<(String, String)>,
    #[serde(default)]
    pub timeout_ms: Option<u32>,
}

/// HTTP response returned to a Wasm plugin (`vanora:plugin/types.http-response`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostHttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: Vec<u8>,
}

/// Host capability callbacks exposed to `vanora-plugin` guests (`vanora:plugin/host`).
///
/// Every capability defaults to `Unsupported` (or a safe read-only default for
/// `log`, `notify_user`, `get_config_json`, and `is_aborted`), allowing restricted
/// front ends such as `vanora-tui` to implement only the callbacks they permit.
///
/// Callbacks that wait for the network, a timer, or another task run on the Tokio
/// runtime of the caller, and are dropped when the guest call is cancelled. The
/// others run on the plugin's own thread.
pub trait HostBridge: Send + Sync + 'static {
    fn log(&self, _level: &str, _message: &str) {}

    fn get_config_json(&self) -> String {
        "{}".to_owned()
    }

    fn is_aborted(&self) -> bool {
        false
    }

    fn fs_read<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, WasmResult<Vec<u8>>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "fs-read is not supported on this host",
            ))
        })
    }

    fn fs_write<'a>(
        &'a self,
        _path: &'a str,
        _content: Vec<u8>,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "fs-write is not supported on this host",
            ))
        })
    }

    fn fs_list<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, WasmResult<Vec<String>>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "fs-list is not supported on this host",
            ))
        })
    }

    fn http_send<'a>(
        &'a self,
        _req: HostHttpRequest,
    ) -> BoxFuture<'a, WasmResult<HostHttpResponse>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "http-send is not supported on this host",
            ))
        })
    }

    fn exec_command<'a>(
        &'a self,
        _program: &'a str,
        _args: Vec<String>,
        _cwd: Option<String>,
        _timeout_ms: Option<u32>,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "exec-command is not supported on this host",
            ))
        })
    }

    fn call_tool<'a>(
        &'a self,
        _name: &'a str,
        _input_json: &'a str,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "call-tool is not supported on this host",
            ))
        })
    }

    fn list_tools<'a>(&'a self) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "list-tools is not supported on this host",
            ))
        })
    }

    fn session_read<'a>(
        &'a self,
        _op: &'a str,
        _params_json: &'a str,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "session-read is not supported on this host",
            ))
        })
    }

    fn model_info<'a>(&'a self) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "model-info is not supported on this host",
            ))
        })
    }

    fn settings_get<'a>(&'a self, _key: &'a str) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "settings-get is not supported on this host",
            ))
        })
    }

    fn kv_get<'a>(
        &'a self,
        _scope: &'a str,
        _key: &'a str,
    ) -> BoxFuture<'a, WasmResult<Option<Vec<u8>>>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "kv-get is not supported on this host",
            ))
        })
    }

    fn kv_set<'a>(
        &'a self,
        _scope: &'a str,
        _key: &'a str,
        _value: Vec<u8>,
    ) -> BoxFuture<'a, WasmResult<()>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "kv-set is not supported on this host",
            ))
        })
    }

    fn kv_delete<'a>(&'a self, _scope: &'a str, _key: &'a str) -> BoxFuture<'a, WasmResult<()>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "kv-delete is not supported on this host",
            ))
        })
    }

    fn ask_user<'a>(&'a self, _questions_json: &'a str) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "ask-user is not supported on this host",
            ))
        })
    }

    fn notify_user(&self, _level: &str, _message: &str) {}

    fn loop_enqueue<'a>(
        &'a self,
        _mode: QueueMode,
        _prompt: &'a str,
    ) -> BoxFuture<'a, WasmResult<()>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "loop-enqueue is not supported on this host",
            ))
        })
    }

    fn loop_abort<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, WasmResult<()>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "loop-abort is not supported on this host",
            ))
        })
    }

    fn llm_sample<'a>(&'a self, _request_json: &'a str) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "llm-sample is not supported on this host",
            ))
        })
    }

    fn spawn_subagent<'a>(&'a self, _request_json: &'a str) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "spawn-subagent is not supported on this host",
            ))
        })
    }

    fn call_service<'a>(
        &'a self,
        _service: &'a str,
        _method: &'a str,
        _payload_json: &'a str,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async {
            Err(WasmError::unsupported(
                "call-service is not supported on this host",
            ))
        })
    }
}

pub use HostBridge as WasmHostCallbacks;

/// Minimal [`HostBridge`] implementation that denies all host capabilities.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopHostBridge;

impl HostBridge for NoopHostBridge {}
