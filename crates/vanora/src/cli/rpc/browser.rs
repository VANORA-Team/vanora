//! Managed browser controls for the stdio frontend.

use std::sync::Arc;

use crate::protocol::{BrowserControlRequest, RpcResponse};
use crate::runtime::{BrowserControl, BrowserStatus};
use anyhow::Result;
use serde_json::json;

use super::stdio::{Output, write_response};

fn browser_status_json(status: BrowserStatus) -> serde_json::Value {
    json!({
        "running": status.running,
        "engine": status.engine.map(crate::protocol::browser_use::Engine::as_str),
        "headless": status.headless,
        "version": status.version,
    })
}

pub(super) fn handle_browser_request(
    control: &BrowserControl,
    request: BrowserControlRequest,
    output: &Output,
) -> Result<()> {
    let id = request.id().map(str::to_owned);
    let command = request.command_name();
    let control = control.clone();
    let output = Arc::clone(output);
    tokio::spawn(async move {
        let response = match request {
            BrowserControlRequest::Start {
                engine,
                headless,
                browser_path,
                driver_path,
                ..
            } => {
                let options = crate::protocol::browser_use::LaunchOptions {
                    engine: engine.unwrap_or(crate::protocol::browser_use::Engine::Chromium),
                    headless,
                    browser_path: browser_path
                        .filter(|path| !path.trim().is_empty())
                        .map(Into::into),
                    driver_path: driver_path
                        .filter(|path| !path.trim().is_empty())
                        .map(Into::into),
                };
                match control.start(options).await {
                    Ok(status) => {
                        RpcResponse::success(id, command, Some(browser_status_json(status)))
                    }
                    Err(error) => RpcResponse::failure(id, command, error.message),
                }
            }
            BrowserControlRequest::Status { .. } => {
                let status = control.status().await;
                RpcResponse::success(id, command, Some(browser_status_json(status)))
            }
            BrowserControlRequest::Stop { .. } => match control.stop().await {
                Ok(()) => RpcResponse::success(id, command, Some(json!({ "stopped": true }))),
                Err(error) => RpcResponse::failure(id, command, error.message),
            },
        };
        let _ = write_response(&output, response);
    });
    Ok(())
}
