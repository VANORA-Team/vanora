//! `wasm32` WIT bindings and `Guest` adapter for `vanora:plugin@2.0.0`.

use std::sync::OnceLock;

use crate::{
    Plugin, dispatch_activate, dispatch_command, dispatch_config_change, dispatch_context_build,
    dispatch_hook, dispatch_seam, dispatch_service, dispatch_tool, dispatch_tui_init,
    dispatch_tui_update,
    types::{
        ContextItemMeta, ContextProjectionPatch, ErrorCode, HttpRequest, HttpResponse, PluginError,
        QueueMode, SessionCtx,
    },
};

#[allow(missing_docs)]
pub mod wit {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "vanora-plugin",
        pub_export_macro: true,
        export_macro_name: "export_wit_plugin",
    });
}

use wit::vanora::plugin::types as wit_types;

pub(crate) fn to_wit_error_code(code: ErrorCode) -> wit_types::ErrorCode {
    match code {
        ErrorCode::InvalidParams => wit_types::ErrorCode::InvalidParams,
        ErrorCode::PermissionDenied => wit_types::ErrorCode::PermissionDenied,
        ErrorCode::Timeout => wit_types::ErrorCode::Timeout,
        ErrorCode::Cancelled => wit_types::ErrorCode::Cancelled,
        ErrorCode::ResourceLimit => wit_types::ErrorCode::ResourceLimit,
        ErrorCode::Unsupported => wit_types::ErrorCode::Unsupported,
        ErrorCode::IoError => wit_types::ErrorCode::IoError,
        ErrorCode::RuntimeError => wit_types::ErrorCode::RuntimeError,
    }
}

pub(crate) fn from_wit_error_code(code: wit_types::ErrorCode) -> ErrorCode {
    match code {
        wit_types::ErrorCode::InvalidParams => ErrorCode::InvalidParams,
        wit_types::ErrorCode::PermissionDenied => ErrorCode::PermissionDenied,
        wit_types::ErrorCode::Timeout => ErrorCode::Timeout,
        wit_types::ErrorCode::Cancelled => ErrorCode::Cancelled,
        wit_types::ErrorCode::ResourceLimit => ErrorCode::ResourceLimit,
        wit_types::ErrorCode::Unsupported => ErrorCode::Unsupported,
        wit_types::ErrorCode::IoError => ErrorCode::IoError,
        wit_types::ErrorCode::RuntimeError => ErrorCode::RuntimeError,
    }
}

pub fn to_wit_error(error: PluginError) -> wit_types::PluginError {
    wit_types::PluginError {
        code: to_wit_error_code(error.code),
        message: error.message,
    }
}

pub(crate) fn from_wit_error(error: wit_types::PluginError) -> PluginError {
    PluginError {
        code: from_wit_error_code(error.code),
        message: error.message,
    }
}

pub(crate) fn to_wit_queue_mode(mode: QueueMode) -> wit_types::QueueMode {
    match mode {
        QueueMode::Steer => wit_types::QueueMode::Steer,
        QueueMode::FollowUp => wit_types::QueueMode::FollowUp,
    }
}

pub(crate) fn from_wit_session_ctx(ctx: wit_types::SessionCtx) -> SessionCtx {
    SessionCtx {
        session_id: ctx.session_id,
        cwd: ctx.cwd,
        host_id: ctx.host_id,
        view_only: ctx.view_only,
    }
}

pub(crate) fn from_wit_context_item(item: wit_types::ContextItemMeta) -> ContextItemMeta {
    ContextItemMeta {
        transcript_index: item.transcript_index,
        role: item.role,
        approx_tokens: item.approx_tokens,
        tool_names: item.tool_names,
        has_images: item.has_images,
        preview_text: item.preview_text,
    }
}

pub(crate) fn to_wit_context_patch(
    patch: ContextProjectionPatch,
) -> wit_types::ContextProjectionPatch {
    wit_types::ContextProjectionPatch {
        omit_indices: patch.omit_indices,
        replace_summaries: patch.replace_summaries,
        prepend_system: patch.prepend_system,
        ephemeral_tail_messages: patch.ephemeral_tail_messages,
    }
}

pub(crate) fn to_wit_http_request(req: HttpRequest) -> wit_types::HttpRequest {
    wit_types::HttpRequest {
        method: req.method,
        url: req.url,
        headers: req.headers,
        body: req.body,
        secret_header_envs: req.secret_header_envs,
        timeout_ms: req.timeout_ms,
    }
}

pub(crate) fn from_wit_http_response(resp: wit_types::HttpResponse) -> HttpResponse {
    HttpResponse {
        status: resp.status,
        headers: resp.headers,
        body: resp.body,
    }
}

/// Bridge routines invoked by [`crate::export_plugin!`] on `wasm32`.
#[doc(hidden)]
pub mod runtime {
    use super::*;

    fn instance<P: Plugin>(cell: &OnceLock<P>) -> &P {
        cell.get_or_init(P::default)
    }

    pub fn activate<P: Plugin>(
        cell: &OnceLock<P>,
        config_json: String,
    ) -> Result<String, wit_types::PluginError> {
        dispatch_activate(instance(cell), &config_json).map_err(to_wit_error)
    }

    pub fn on_config_change<P: Plugin>(
        cell: &OnceLock<P>,
        config_json: String,
    ) -> Result<(), wit_types::PluginError> {
        dispatch_config_change(instance(cell), &config_json).map_err(to_wit_error)
    }

    pub fn shutdown<P: Plugin>(cell: &OnceLock<P>) {
        if let Some(plugin) = cell.get() {
            plugin.shutdown();
        }
    }

    pub fn execute_tool<P: Plugin>(
        cell: &OnceLock<P>,
        name: String,
        input_json: String,
        ctx: wit_types::SessionCtx,
    ) -> Result<String, wit_types::PluginError> {
        let sdk_ctx = from_wit_session_ctx(ctx);
        dispatch_tool(instance(cell), &name, &input_json, &sdk_ctx).map_err(to_wit_error)
    }

    pub fn execute_command<P: Plugin>(
        cell: &OnceLock<P>,
        name: String,
        args: String,
        ctx: wit_types::SessionCtx,
    ) -> Result<String, wit_types::PluginError> {
        let sdk_ctx = from_wit_session_ctx(ctx);
        dispatch_command(instance(cell), &name, &args, &sdk_ctx).map_err(to_wit_error)
    }

    pub fn on_hook<P: Plugin>(
        cell: &OnceLock<P>,
        event: String,
        payload_json: String,
        ctx: wit_types::SessionCtx,
    ) -> Result<String, wit_types::PluginError> {
        let sdk_ctx = from_wit_session_ctx(ctx);
        dispatch_hook(instance(cell), &event, &payload_json, &sdk_ctx).map_err(to_wit_error)
    }

    pub fn on_context_build<P: Plugin>(
        cell: &OnceLock<P>,
        items: Vec<wit_types::ContextItemMeta>,
        ctx: wit_types::SessionCtx,
    ) -> Result<wit_types::ContextProjectionPatch, wit_types::PluginError> {
        let sdk_items: Vec<ContextItemMeta> =
            items.into_iter().map(from_wit_context_item).collect();
        let sdk_ctx = from_wit_session_ctx(ctx);
        dispatch_context_build(instance(cell), &sdk_items, &sdk_ctx)
            .map(to_wit_context_patch)
            .map_err(to_wit_error)
    }

    pub fn handle_service<P: Plugin>(
        cell: &OnceLock<P>,
        service: String,
        method: String,
        payload_json: String,
    ) -> Result<String, wit_types::PluginError> {
        dispatch_service(instance(cell), &service, &method, &payload_json).map_err(to_wit_error)
    }

    pub fn invoke_seam<P: Plugin>(
        cell: &OnceLock<P>,
        seam: String,
        op: String,
        payload_json: String,
        ctx: wit_types::SessionCtx,
    ) -> Result<String, wit_types::PluginError> {
        let sdk_ctx = from_wit_session_ctx(ctx);
        dispatch_seam(instance(cell), &seam, &op, &payload_json, &sdk_ctx).map_err(to_wit_error)
    }

    pub fn tui_init<P: Plugin>(
        cell: &OnceLock<P>,
        panel_id: String,
        args: String,
        ctx: wit_types::SessionCtx,
    ) -> Result<String, wit_types::PluginError> {
        let sdk_ctx = from_wit_session_ctx(ctx);
        dispatch_tui_init(instance(cell), &panel_id, &args, &sdk_ctx).map_err(to_wit_error)
    }

    pub fn tui_update<P: Plugin>(
        cell: &OnceLock<P>,
        panel_id: String,
        event_json: String,
        state_json: String,
        ctx: wit_types::SessionCtx,
    ) -> Result<String, wit_types::PluginError> {
        let sdk_ctx = from_wit_session_ctx(ctx);
        dispatch_tui_update(
            instance(cell),
            &panel_id,
            &event_json,
            &state_json,
            &sdk_ctx,
        )
        .map_err(to_wit_error)
    }
}
