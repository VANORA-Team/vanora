//! Execution and result ordering for independent calls in a tool batch.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde_json::Value;

use crate::runtime::{
    AgentEvent, AgentQueueHandle, CancellationToken, InteractionClient, ToolCommandExecutor,
    ToolWorkspace,
    mcp::McpClientManager,
    model::{Message, ToolCall, ToolSpec},
    permissions::{AutoReviewer, SessionPermissions},
    plugins::{PluginActions, PluginManager},
    queue::SteeringSignal,
    tools,
};

use super::{
    PollGuard, append_tool_result_message, redact_tool_result_secrets, settles_before_cancel,
    tool_result_message_with_blocks_and_details,
};

enum PreparedParallelCall {
    Error {
        message: String,
        details: Option<Value>,
        run_tool_result_hook: bool,
    },
    ShortCircuited(Box<tools::ToolResult>),
    Ready(Box<tools::AuthorizedCall>),
    NeedsApproval,
}

/// Execute independent tools as they clear authorization and forward streaming
/// output as it arrives. Append results in provider call order. MCP transport
/// calls serialize on their server's client lock.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_parallel_tool_batch<P, F>(
    calls: &[ToolCall],
    request_tool_names: &HashSet<String>,
    request_specs: &[&ToolSpec],
    rejections: HashMap<usize, Value>,
    tool_dir: &Path,
    tool_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    mcp: &McpClientManager,
    permissions: &mut SessionPermissions,
    reviewer: Option<&dyn AutoReviewer>,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    steering: &SteeringSignal,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    plugins: Option<&PluginManager>,
    session_id: &str,
    plugin_actions: Option<&Arc<PluginActions>>,
    redactor: Option<&crate::runtime::privacy::SecretRedactor>,
    messages: &mut Vec<Message>,
    tool_result_values: &mut Vec<Value>,
    persist: &mut P,
    sink: &mut F,
) -> Result<(bool, u64)>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    let mut poll_guard = PollGuard::default();
    execute_parallel_tool_batch_with_poll_guard(
        calls,
        request_tool_names,
        request_specs,
        rejections,
        tool_dir,
        tool_workspace,
        command_executor,
        mcp,
        permissions,
        reviewer,
        interaction,
        queue,
        steering,
        session_allowed_tools,
        cancellation,
        model_image_resize,
        plugins,
        session_id,
        plugin_actions,
        redactor,
        &mut poll_guard,
        messages,
        tool_result_values,
        persist,
        sink,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_parallel_tool_batch_with_poll_guard<P, F>(
    calls: &[ToolCall],
    request_tool_names: &HashSet<String>,
    request_specs: &[&ToolSpec],
    rejections: HashMap<usize, Value>,
    tool_dir: &Path,
    tool_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    mcp: &McpClientManager,
    permissions: &mut SessionPermissions,
    reviewer: Option<&dyn AutoReviewer>,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    steering: &SteeringSignal,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    plugins: Option<&PluginManager>,
    session_id: &str,
    plugin_actions: Option<&Arc<PluginActions>>,
    redactor: Option<&crate::runtime::privacy::SecretRedactor>,
    poll_guard: &mut PollGuard,
    messages: &mut Vec<Message>,
    tool_result_values: &mut Vec<Value>,
    persist: &mut P,
    sink: &mut F,
) -> Result<(bool, u64)>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    let calls = calls
        .iter()
        .cloned()
        .map(|mut call| {
            if !request_specs.iter().any(|spec| spec.name == call.name) {
                tools::coerce_call_for_known_tool(&mut call, mcp, None);
            }
            call
        })
        .collect::<Vec<_>>();
    let mut effective_calls = Vec::with_capacity(calls.len());
    let mut prepared = Vec::with_capacity(calls.len());
    for (index, call) in calls.iter().enumerate() {
        sink(AgentEvent::ToolCallStart {
            id: call.id.clone(),
            name: call.name.clone(),
            input: call.input.clone(),
            arguments_error: call.arguments_error.clone(),
        })?;
        let error = if !request_tool_names.contains(&call.name) {
            Some(format!("Tool \"{}\" not found", call.name))
        } else {
            call.arguments_error_message()
        };
        if let Some(error) = error {
            effective_calls.push(call.clone());
            prepared.push(PreparedParallelCall::Error {
                message: error,
                details: rejections.get(&index).cloned(),
                run_tool_result_hook: false,
            });
            continue;
        }
        let mut effective_call = call.clone();
        if let Some(plugins) = plugins {
            let mut payload = serde_json::json!({
                "toolCallId": effective_call.id,
                "toolName": effective_call.name,
                "input": effective_call.input,
            });
            match plugins
                .bus_with_actions(plugin_actions.cloned())
                .tool_call(&mut payload, tool_dir, session_id)
                .await
            {
                Ok(decision) => {
                    if decision.block {
                        effective_calls.push(effective_call);
                        prepared.push(PreparedParallelCall::Error {
                            message: format!(
                                "tool call blocked: {}",
                                decision
                                    .reason
                                    .unwrap_or_else(|| "blocked by plugin".to_owned())
                            ),
                            details: None,
                            run_tool_result_hook: true,
                        });
                        continue;
                    }
                    if let Some(input) = decision.input {
                        effective_call.input = input;
                        if let Some(spec) = request_specs.iter().find(|spec| spec.name == call.name)
                        {
                            if let Err(error) = tools::prepare_call_with_schema(
                                &mut effective_call,
                                &spec.input_schema,
                            ) {
                                let result =
                                    tools::argument_validation_result(&effective_call.name, error);
                                effective_calls.push(effective_call);
                                prepared.push(PreparedParallelCall::Error {
                                    message: result.content,
                                    details: result.details,
                                    run_tool_result_hook: true,
                                });
                                continue;
                            }
                        } else {
                            tools::coerce_call_for_known_tool(
                                &mut effective_call,
                                mcp,
                                Some(plugins),
                            );
                        }
                    }
                }
                Err(error) => {
                    effective_calls.push(effective_call);
                    prepared.push(PreparedParallelCall::Error {
                        message: format!("tool call blocked: {error:#}"),
                        details: None,
                        run_tool_result_hook: true,
                    });
                    continue;
                }
            }
        }
        if let Some(result) = poll_guard.check_shell(&effective_call, command_executor.as_ref()) {
            effective_calls.push(effective_call);
            prepared.push(PreparedParallelCall::ShortCircuited(Box::new(result)));
            continue;
        }
        let state = match tools::authorize_without_wait(
            &effective_call,
            tool_dir,
            permissions,
            session_allowed_tools,
        ) {
            Ok(Some(authorized)) => PreparedParallelCall::Ready(Box::new(authorized)),
            Ok(None) => PreparedParallelCall::NeedsApproval,
            Err(error) => PreparedParallelCall::Error {
                message: format!("tool permission error: {error:#}"),
                details: None,
                run_tool_result_hook: true,
            },
        };
        effective_calls.push(effective_call);
        prepared.push(state);
    }

    // Calls still waiting for authorization take turns so each sees any session
    // or prefix grants from earlier approvals. Ready calls skip this lock.
    let pending_approvals = tokio::sync::Mutex::new((permissions, session_allowed_tools));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut running = FuturesUnordered::new();
    for (index, (call, prepared)) in effective_calls.iter().zip(prepared).enumerate() {
        let event_tx = event_tx.clone();
        let pending_approvals = &pending_approvals;
        running.push(async move {
            let authorization = match prepared {
                PreparedParallelCall::Error {
                    message,
                    details,
                    run_tool_result_hook,
                } => {
                    let mut result = tools::ToolResult::text(message, true);
                    result.details = details;
                    let result = tools::finalize_tool_result(result);
                    return (index, result, None, run_tool_result_hook);
                }
                PreparedParallelCall::ShortCircuited(result) => {
                    let result = tools::finalize_tool_result(*result);
                    return (index, result, Some(0), false);
                }
                PreparedParallelCall::Ready(authorized) => {
                    if cancellation.is_cancelled() {
                        Err(("Operation aborted".to_owned(), false))
                    } else {
                        Ok(*authorized)
                    }
                }
                PreparedParallelCall::NeedsApproval => tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        Err(("Operation aborted".to_owned(), false))
                    }
                    result = async {
                        let mut state = pending_approvals.lock().await;
                        let (permissions, grants) = &mut *state;
                        tools::authorize(
                            call,
                            tool_dir,
                            permissions,
                            interaction,
                            grants,
                            cancellation,
                            reviewer,
                        )
                        .await
                        .map_err(|error| (format!("tool permission error: {error:#}"), true))
                    } => result,
                },
            };
            let authorized = match authorization {
                Ok(authorized) => authorized,
                Err((error, run_tool_result_hook)) => {
                    let result = tools::finalize_tool_result(tools::ToolResult::text(error, true));
                    return (index, result, None, run_tool_result_hook);
                }
            };

            let started_at = Instant::now();
            let mut emit_event = |event| {
                event_tx
                    .send(event)
                    .map_err(|_| anyhow::anyhow!("agent event receiver closed"))
            };
            let (result, run_tool_result_hook) = tokio::select! {
                biased;
                _ = cancellation.cancelled(), if !settles_before_cancel(call) => (
                    tools::finalize_tool_result(tools::ToolResult::text(
                        "tool execution interrupted by cancellation; side effects may have completed".to_owned(),
                        true,
                    )),
                    false,
                ),
                result = tools::execute_parallel_tool(
                    authorized.with_output_steering(steering),
                    tool_dir,
                    tool_workspace,
                    command_executor,
                    interaction,
                    queue,
                    mcp,
                    cancellation,
                    model_image_resize,
                    &mut emit_event,
                ) => (result, true),
            };
            let duration_ms = started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            (index, result, Some(duration_ms), run_tool_result_hook)
        });
    }
    drop(event_tx);

    let mut outcomes = (0..calls.len()).map(|_| None).collect::<Vec<_>>();
    let mut event_channel_open = true;
    while !running.is_empty() {
        tokio::select! {
            event = event_rx.recv(), if event_channel_open => match event {
                Some(event) => sink(event)?,
                None => event_channel_open = false,
            },
            completed = running.next() => {
                if let Some((index, mut result, duration_ms, run_tool_result_hook)) = completed {
                    while let Ok(event) = event_rx.try_recv() {
                        sink(event)?;
                    }
                    let call = &calls[index];
                    let effective_call = &effective_calls[index];
                    if run_tool_result_hook && let Some(plugins) = plugins {
                        let mut payload = serde_json::json!({
                            "toolCallId": effective_call.id,
                            "toolName": effective_call.name,
                            "input": effective_call.input,
                            "content": result.content,
                            "details": result.details,
                            "isError": result.is_error,
                        });
                        if let Err(error) = plugins
                            .bus_with_actions(plugin_actions.cloned())
                            .tool_result(&mut payload, tool_dir, session_id)
                            .await
                        {
                            log::warn!("vanora: plugin tool_result failed: {error:#}");
                        } else {
                            result.details = payload
                                .get("details")
                                .cloned()
                                .filter(|details| !details.is_null());
                            result.is_error = payload
                                .get("isError")
                                .and_then(Value::as_bool)
                                .unwrap_or(result.is_error);
                            if let Some(content) = payload.get("content").and_then(Value::as_str)
                                && content != result.content
                            {
                                result.content = content.to_owned();
                                result = tools::finalize_tool_result(result);
                            }
                        }
                    }
                    if let Some(redactor) = redactor {
                        redact_tool_result_secrets(&mut result, redactor);
                    }
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: result.content.clone(),
                        is_error: result.is_error,
                        details: result.details.clone(),
                        duration_ms,
                    })?;
                    outcomes[index] = Some((result, duration_ms));
                }
            }
        }
    }
    while let Ok(event) = event_rx.try_recv() {
        sink(event)?;
    }

    let cancelled = cancellation.is_cancelled();
    let mut total_tool_tokens = 0_u64;
    for (call, outcome) in calls.iter().zip(outcomes) {
        let (result, duration_ms) = outcome.context("parallel tool call has no outcome")?;
        if let Some(usage) = result.usage.as_ref() {
            total_tool_tokens = total_tool_tokens.saturating_add(usage.goal_tokens());
        }
        let value = append_tool_result_message(
            messages,
            tool_result_message_with_blocks_and_details(
                call,
                result.content,
                result.is_error,
                duration_ms,
                result.content_blocks,
                result.ordered_content,
                result.details,
                result.usage,
            ),
            persist,
            sink,
        )?;
        tool_result_values.push(value);
    }

    Ok((cancelled, total_tool_tokens))
}

#[cfg(test)]
mod tests;
