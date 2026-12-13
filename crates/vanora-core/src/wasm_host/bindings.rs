//! Generated Wasmtime Component Model bindings for the plugin SDK contract, plus type conversions.

use crate::wasm_host::callbacks::{
    ContextItemMeta, ContextProjectionPatch, HostHttpRequest, HostHttpResponse, QueueMode,
    SessionCtx, WasmError, WasmErrorCode,
};

#[allow(missing_docs)]
pub mod raw {
    wasmtime::component::bindgen!({
        path: "../vanora-plugin-sdk/wit",
        world: "vanora-plugin",
    });
}

pub use raw::{
    VanoraPlugin, vanora,
    vanora::plugin::types::{
        ContextItemMeta as WitContextItemMeta, ContextProjectionPatch as WitContextProjectionPatch,
        ErrorCode as WitErrorCode, HttpRequest as WitHttpRequest, HttpResponse as WitHttpResponse,
        PluginError as WitPluginError, QueueMode as WitQueueMode, SessionCtx as WitSessionCtx,
    },
};

impl From<WasmErrorCode> for WitErrorCode {
    fn from(code: WasmErrorCode) -> Self {
        match code {
            WasmErrorCode::InvalidParams => Self::InvalidParams,
            WasmErrorCode::PermissionDenied => Self::PermissionDenied,
            WasmErrorCode::Timeout => Self::Timeout,
            WasmErrorCode::Cancelled => Self::Cancelled,
            WasmErrorCode::ResourceLimit => Self::ResourceLimit,
            WasmErrorCode::Unsupported => Self::Unsupported,
            WasmErrorCode::IoError => Self::IoError,
            WasmErrorCode::RuntimeError => Self::RuntimeError,
        }
    }
}

impl From<WitErrorCode> for WasmErrorCode {
    fn from(code: WitErrorCode) -> Self {
        match code {
            WitErrorCode::InvalidParams => Self::InvalidParams,
            WitErrorCode::PermissionDenied => Self::PermissionDenied,
            WitErrorCode::Timeout => Self::Timeout,
            WitErrorCode::Cancelled => Self::Cancelled,
            WitErrorCode::ResourceLimit => Self::ResourceLimit,
            WitErrorCode::Unsupported => Self::Unsupported,
            WitErrorCode::IoError => Self::IoError,
            WitErrorCode::RuntimeError => Self::RuntimeError,
        }
    }
}

impl From<WasmError> for WitPluginError {
    fn from(err: WasmError) -> Self {
        Self {
            code: err.code.into(),
            message: err.message,
        }
    }
}

impl From<WitPluginError> for WasmError {
    fn from(err: WitPluginError) -> Self {
        Self::new(err.code.into(), err.message)
    }
}

impl From<&SessionCtx> for WitSessionCtx {
    fn from(ctx: &SessionCtx) -> Self {
        Self {
            session_id: ctx.session_id.clone(),
            cwd: ctx.cwd.clone(),
            host_id: ctx.host_id.clone(),
            view_only: ctx.view_only,
        }
    }
}

impl From<WitQueueMode> for QueueMode {
    fn from(mode: WitQueueMode) -> Self {
        match mode {
            WitQueueMode::Steer => Self::Steer,
            WitQueueMode::FollowUp => Self::FollowUp,
        }
    }
}

impl From<QueueMode> for WitQueueMode {
    fn from(mode: QueueMode) -> Self {
        match mode {
            QueueMode::Steer => Self::Steer,
            QueueMode::FollowUp => Self::FollowUp,
        }
    }
}

impl From<&ContextItemMeta> for WitContextItemMeta {
    fn from(item: &ContextItemMeta) -> Self {
        Self {
            transcript_index: item.transcript_index,
            role: item.role.clone(),
            approx_tokens: item.approx_tokens,
            tool_names: item.tool_names.clone(),
            has_images: item.has_images,
            preview_text: item.preview_text.clone(),
        }
    }
}

impl From<WitContextProjectionPatch> for ContextProjectionPatch {
    fn from(patch: WitContextProjectionPatch) -> Self {
        Self {
            omit_indices: patch.omit_indices,
            replace_summaries: patch.replace_summaries,
            prepend_system: patch.prepend_system,
            ephemeral_tail_messages: patch.ephemeral_tail_messages,
        }
    }
}

impl From<WitHttpRequest> for HostHttpRequest {
    fn from(req: WitHttpRequest) -> Self {
        Self {
            method: req.method,
            url: req.url,
            headers: req.headers,
            body: req.body,
            secret_header_envs: req.secret_header_envs,
            timeout_ms: req.timeout_ms,
        }
    }
}

impl From<HostHttpResponse> for WitHttpResponse {
    fn from(resp: HostHttpResponse) -> Self {
        Self {
            status: resp.status,
            headers: resp.headers,
            body: resp.body,
        }
    }
}
