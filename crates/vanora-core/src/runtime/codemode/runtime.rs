//! Inline CodeMode script execution: tool composition, session store, and model calls.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Instant as StdInstant,
};

use anyhow::{Context, Result, bail};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant as TokioInstant, sleep},
};

use super::{
    CodeModeStore, MAX_STORE_TOTAL_CHARS, MAX_STORE_VALUE_CHARS, StoreWrites, apply_store_writes,
    declarations::{ToolManifestEntry, ToolSearchEntry, encode_discovery_response, mcp_namespace},
    error_result,
    models::{
        CodeModeModelRuntime, ModelCallFuture, ModelCallOutcome, merge_provider_usage,
        model_args_preview,
    },
    validate_store,
};
use crate::runtime::{
    AgentEvent, AgentQueueHandle, CancellationToken, GoalState, InteractionClient, InteractionKind,
    InteractionResponse, PermissionDecision, ProviderUsage, SubagentConfig, TodoState,
    ToolCommandExecutor, ToolWorkspace,
    js_sandbox::{
        MAX_OUTPUT_CHARS, MAX_OUTPUT_ITEMS, MAX_TOOL_QUEUE, STALLED_CHECK_INTERVAL,
        STALLED_IDLE_GRACE,
        engine::{
            DiscoveryHandler, ModelCall, NestedCallFuture, NestedToolCall, ScriptFailure,
            ScriptRuntimeInput, StopRuntimeOnDrop, render_prelude, run_script, stop_runtime,
        },
        output::{
            BridgeReply, ScriptNestedCall, ScriptOutputItem, finish_nested_result,
            finish_script_result, preview_json, response_output_items, truncate_chars,
            worker_admission_result,
        },
        parse_source,
        pool::{SCRIPT_WORKER_WAIT, ScriptWorkerPool, WorkerAdmissionError},
        until_deadline,
    },
    mcp::McpClientManager,
    model::{ToolCall, ToolSpec},
    permissions::{
        AutoReviewer, Boundary, DecisionAction, PermissionCall, ReviewDecision, ReviewRequest,
        SandboxMode, SessionPermissions, decide,
    },
    sandbox::resources::AccessReview,
    tools::{self, ToolOutputEventEmitter, ToolResult},
};

const CODEMODE_STORE_PERMISSION_KEY: &str = "codemode_store";
const PRELUDE_SOURCE: &str = include_str!("../codemode_prelude.js");

static CODEMODE_WORKER_POOL: ScriptWorkerPool = ScriptWorkerPool::new("VANORA_CODEMODE_WORKERS");

/// Apply the process-wide CodeMode worker limit from settings.
pub(crate) fn set_codemode_worker_limit(workers: usize) {
    CODEMODE_WORKER_POOL.set_limit(workers);
}

fn render_codemode_source(
    manifest_json_literal: &str,
    pending_json: &str,
    store_json_literal: &str,
    code_literal: &str,
) -> String {
    let max_store_value_chars = MAX_STORE_VALUE_CHARS.to_string();
    let max_store_total_chars = MAX_STORE_TOTAL_CHARS.to_string();
    let max_output_chars = MAX_OUTPUT_CHARS.to_string();
    let max_output_items = MAX_OUTPUT_ITEMS.to_string();
    render_prelude(
        PRELUDE_SOURCE,
        &[
            ("__VANORA_MANIFEST__", manifest_json_literal),
            ("__VANORA_PENDING__", pending_json),
            ("__VANORA_STORE__", store_json_literal),
            ("__VANORA_CODE__", code_literal),
            ("__VANORA_MAX_STORE_VALUE_CHARS__", &max_store_value_chars),
            ("__VANORA_MAX_STORE_TOTAL_CHARS__", &max_store_total_chars),
            ("__VANORA_MAX_OUTPUT_CHARS__", &max_output_chars),
            ("__VANORA_MAX_OUTPUT_ITEMS__", &max_output_items),
        ],
    )
}

#[allow(clippy::too_many_arguments)]
async fn authorize_action(
    permission_key: &str,
    tool_name: &str,
    input: Value,
    root: &std::path::Path,
    permissions: &SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reviewer: Option<&dyn AutoReviewer>,
) -> Result<()> {
    if permissions.approval_lifetime.is_cancelled() {
        bail!("the session's permission settings changed");
    }
    if permissions.effective_sandbox_mode() == SandboxMode::ReadOnly {
        bail!("the read-only session denies {tool_name}");
    }
    // Store updates persist beyond the script and model calls reach a provider.
    // Both require authorization outside the script's sandbox.
    let boundary = Boundary::OutsideSandbox;
    let permission_call = PermissionCall::new(tool_name, &input);
    let decision = decide(&permission_call, &permissions.context(boundary));
    match decision.action {
        DecisionAction::Allow => return Ok(()),
        DecisionAction::Deny => bail!("{}", decision.reason),
        DecisionAction::Ask | DecisionAction::Review => {}
    }
    let once_only = permissions.rules.ask_match(&permission_call).is_some();
    if !once_only && session_allowed_tools.contains(permission_key) {
        return Ok(());
    }
    if decision.action == DecisionAction::Review
        && let Some(reviewer) = reviewer
    {
        let request = ReviewRequest::new(&permission_call, boundary, permissions.effective_axes())
            .with_workspace(root)
            .with_task(permissions.review_task.clone());
        let review = tokio::select! {
            biased;
            _ = permissions.approval_lifetime.cancelled() => {
                bail!("the session's permission settings changed");
            }
            review = reviewer.review(&request) => review,
        };
        match review {
            ReviewDecision::Allow => return Ok(()),
            ReviewDecision::Ask => {}
            ReviewDecision::Deny => bail!("automatic review denied the tool call"),
        }
    }
    let interaction = interaction.ok_or_else(|| {
        anyhow::anyhow!(
            "{tool_name} requires permission ({}), but no interaction frontend is connected",
            decision.reason
        )
    })?;
    let response = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        _ = permissions.approval_lifetime.cancelled() => {
            bail!("the session's permission settings changed");
        }
        response = interaction.request(InteractionKind::Permission {
            tool_name: tool_name.to_owned(),
            input,
            reason: Some(decision.reason),
            prefix_rule: None,
            once_only,
            requested_by: None,
            owner_only: false,
        }) => response,
    }
    .context("permission request failed; refusing to run the action")?;
    match response {
        InteractionResponse::Permission(PermissionDecision::AllowOnce) => Ok(()),
        InteractionResponse::Permission(PermissionDecision::AllowSession) => {
            if once_only {
                bail!("this action requires one-time approval");
            }
            session_allowed_tools.insert(permission_key.to_owned());
            Ok(())
        }
        InteractionResponse::Permission(
            PermissionDecision::AllowPrefix
            | PermissionDecision::AllowScopedOnce
            | PermissionDecision::AllowTurn
            | PermissionDecision::AllowResourcesSession,
        ) => {
            bail!("this action does not accept a shell-specific grant")
        }
        InteractionResponse::Permission(PermissionDecision::Deny) => {
            bail!("user denied permission to run {tool_name}")
        }
        InteractionResponse::Answer(_) | InteractionResponse::Answers(_) => {
            bail!("{tool_name} permission request received an answer")
        }
        InteractionResponse::Plan(_) => {
            bail!("{tool_name} permission request received a plan decision")
        }
        InteractionResponse::HostCoordination(_) => {
            bail!("{tool_name} permission request received a Host coordination response")
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn authorize_model_call(
    operation: &str,
    arguments: &Value,
    root: &std::path::Path,
    permissions: &SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reviewer: Option<&dyn AutoReviewer>,
) -> Result<()> {
    let model = arguments
        .as_array()
        .and_then(|arguments| arguments.first())
        .and_then(|model| {
            let provider = model.get("provider").and_then(Value::as_str)?;
            let id = model.get("id").and_then(Value::as_str)?;
            Some(format!("{provider}/{id}"))
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let input = serde_json::json!({
        "operation": operation,
        "model": model,
    });
    let tool = format!("models.{operation}");
    let key = tools::grant_key(
        "exact",
        &tool,
        root,
        permissions,
        Boundary::OutsideSandbox,
        arguments,
    );
    authorize_action(
        &key,
        &tool,
        input,
        root,
        permissions,
        interaction,
        session_allowed_tools,
        cancellation,
        reviewer,
    )
    .await
}

async fn authorize_store_writes(
    writes: &StoreWrites,
    root: &std::path::Path,
    permissions: &SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> Result<()> {
    let input = serde_json::json!({
        "action": "update_session_store",
        "set_keys": writes.set.keys().collect::<Vec<_>>(),
        "delete_keys": writes.deleted,
    });
    authorize_action(
        CODEMODE_STORE_PERMISSION_KEY,
        "CodeMode store",
        input,
        root,
        permissions,
        interaction,
        session_allowed_tools,
        cancellation,
        // Only the user can approve a pending store update.
        None,
    )
    .await
}

fn manifest_entry(tool: &ToolSpec, mcp: &McpClientManager) -> ToolManifestEntry {
    let namespace = mcp_namespace(&tool.name);
    ToolManifestEntry::from_spec_with_namespace(
        tool,
        namespace
            .and_then(|name| mcp.namespace_description(name))
            .map(str::to_owned),
        namespace
            .and_then(|name| mcp.namespace_instructions(name))
            .map(str::to_owned),
        mcp.output_schema(&tool.name),
    )
}

/// Execute an inline CodeMode JavaScript snippet to completion, servicing each
/// nested tool or model call through the session's permission and workspace gates.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute(
    call_id: &str,
    input: &Value,
    root: &std::path::Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permissions: &mut SessionPermissions,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    _persist_plan: &mut impl FnMut(&crate::runtime::permissions::PlanState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
    subagent_config: &SubagentConfig,
    cancellation: &CancellationToken,
    allowed_tools: Option<&HashSet<String>>,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    reviewer: Option<&dyn AutoReviewer>,
) -> ToolResult {
    let Some(source) = input.get("code").and_then(Value::as_str) else {
        return error_result("codemode requires a string field `code`");
    };
    let parsed = match parse_source(source) {
        Ok(source) => source,
        Err(error) => return error_result(format!("{error:#}")),
    };

    let mut definitions = match tools::definitions_for(allowed_tools) {
        Ok(definitions) => definitions,
        Err(error) => return error_result(format!("codemode tool setup failed: {error:#}")),
    };
    // describeTool and searchTools must see the same resources as the model.
    let review = AccessReview::new(
        interaction,
        reviewer.is_some() && permissions.effective_axes().auto_review,
    );
    permissions.apply_sandbox_tools(&mut definitions, review);
    if !permissions.web_search.enabled() {
        definitions.retain(|tool| tool.name != "web_search");
    }
    if !permissions.action_review.enabled() {
        definitions.retain(|tool| tool.name != crate::runtime::action_review::TOOL_NAME);
    }
    let permitted = |tool: &&ToolSpec| {
        tools::is_codemode_tool(&tool.name)
            && allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name))
    };
    let mut manifest = definitions
        .iter()
        .chain(mcp.definitions())
        .filter(permitted)
        .map(|tool| manifest_entry(tool, mcp))
        .collect::<Vec<_>>();
    let initial_tool_count = manifest.len();
    let mut manifest_indices = manifest
        .iter()
        .enumerate()
        .map(|(index, tool)| (tool.name.clone(), index))
        .collect::<HashMap<_, _>>();
    let codemode_store_json = match serde_json::to_string(codemode_store) {
        Ok(json) => json,
        Err(error) => return error_result(format!("could not encode CodeMode store: {error}")),
    };

    let started_at = StdInstant::now();
    let deadline = parsed.timeout.map(|timeout| TokioInstant::now() + timeout);
    let worker = match CODEMODE_WORKER_POOL.acquire(deadline, cancellation).await {
        Ok(worker) => worker,
        Err(WorkerAdmissionError::Aborted) => {
            return worker_admission_result(
                started_at,
                "Script aborted: Execution aborted".to_owned(),
            );
        }
        Err(WorkerAdmissionError::TimedOut) => {
            let message = match parsed.timeout {
                Some(timeout) if timeout <= SCRIPT_WORKER_WAIT => format!(
                    "Script timed out: Execution timed out after {} ms while waiting for a free codemode worker",
                    timeout.as_millis()
                ),
                _ => format!(
                    "No codemode worker became free within {} seconds. All {} codemode workers in this process are busy. Capacity becomes available as runs finish.",
                    SCRIPT_WORKER_WAIT.as_secs(),
                    CODEMODE_WORKER_POOL.limit()
                ),
            };
            return worker_admission_result(started_at, message);
        }
    };

    let discovery_entries = Arc::new(RwLock::new(
        manifest
            .iter()
            .map(ToolSearchEntry::from)
            .collect::<Vec<_>>(),
    ));
    let entries = Arc::clone(&discovery_entries);
    let discovery: DiscoveryHandler = Arc::new(move |operation, arguments_json| {
        let entries = entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        encode_discovery_response(operation, arguments_json, &entries)
    });
    // Parse the manifest as JSON in QuickJS so schema keys such as __proto__
    // retain their meaning as data properties.
    let manifest_json_literal =
        match serde_json::to_string(&manifest).and_then(|json| serde_json::to_string(&json)) {
            Ok(json) => json,
            Err(error) => return error_result(format!("serialize built-in tool list: {error}")),
        };
    let store_json_literal = match serde_json::to_string(&codemode_store_json) {
        Ok(json) => json,
        Err(error) => {
            return error_result(format!("serialize CodeMode store for JavaScript: {error}"));
        }
    };
    let code_literal = match serde_json::to_string(&parsed.code) {
        Ok(json) => json,
        Err(error) => return error_result(format!("serialize CodeMode source: {error}")),
    };
    let pending = mcp.pending_namespaces(allowed_tools);
    let rendered_source = render_codemode_source(
        &manifest_json_literal,
        &serde_json::json!(pending).to_string(),
        &store_json_literal,
        &code_literal,
    );

    let (sender, mut receiver) = mpsc::channel::<NestedToolCall>(MAX_TOOL_QUEUE);
    let (model_sender, mut model_receiver) = mpsc::channel::<ModelCall>(MAX_TOOL_QUEUE);
    let (output_sender, mut output_receiver) = mpsc::unbounded_channel::<String>();
    let pending_calls = Arc::new(AtomicUsize::new(0));
    let call_ids = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(AtomicBool::new(false));
    let last_activity = Arc::new(AtomicU64::new(0));
    let activity_epoch = StdInstant::now();
    let runtime_stopped = Arc::new(AtomicBool::new(false));
    let (stop_sender, stop_receiver) = oneshot::channel();
    let _stop_on_drop = StopRuntimeOnDrop(Arc::clone(&runtime_stopped));
    let runtime_input = ScriptRuntimeInput {
        source: rendered_source,
        call_id_prefix: "codemode",
        sender,
        model_sender: Some(model_sender),
        discovery: Some(discovery),
        output_sender,
        pending_calls: Arc::clone(&pending_calls),
        call_ids: Arc::clone(&call_ids),
        started: Arc::clone(&started),
        last_activity: Arc::clone(&last_activity),
        activity_epoch,
        cancellation: cancellation.clone(),
        deadline,
        runtime_stopped: Arc::clone(&runtime_stopped),
        stop_receiver,
    };

    // Run QuickJS on a dedicated OS thread with its own single-threaded Tokio
    // runtime so synchronous bytecode evaluation (such as tight loops) can
    // never starve the caller's Tokio worker threads.
    let (script_tx, script) = oneshot::channel();
    let spawn_result = std::thread::Builder::new()
        .name("vanora-codemode-js".to_owned())
        .spawn(move || {
            let _worker = worker;
            let outcome = match tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
            {
                Ok(runtime) => runtime.block_on(run_script(runtime_input)),
                Err(error) => Err(ScriptFailure::Sandbox(format!(
                    "create isolated script runtime: {error}"
                ))),
            };
            let _ = script_tx.send(outcome);
        });
    if let Err(error) = spawn_result {
        return error_result(format!("could not spawn CodeMode worker thread: {error}"));
    }
    tokio::pin!(script);
    let mut stop_sender = Some(stop_sender);
    let mut output_events = ToolOutputEventEmitter::new(call_id);
    let mut output_receiver_open = true;
    let mut streamed_output = String::new();
    let mut calls: Vec<ScriptNestedCall> = Vec::new();
    let mut mcp_snapshot = Arc::new(mcp.clone());
    let mut namespace_waits =
        FuturesUnordered::<futures_util::future::BoxFuture<'_, NestedToolCall>>::new();
    let (nested_event_sender, mut nested_event_receiver) = mpsc::unbounded_channel::<AgentEvent>();
    let mut nested_event_receiver_open = true;
    let mut running: FuturesUnordered<NestedCallFuture<'_>> = FuturesUnordered::new();
    // Scope script-local cancellation (such as permission changes) away from the
    // caller's turn-wide CancellationToken so revoking CodeMode does not abort
    // the entire agent run.
    let script_cancellation = CancellationToken::new();
    let model_runtime = Arc::new(CodeModeModelRuntime::new(
        &script_cancellation,
        subagent_config,
    ));
    let mut model_running: FuturesUnordered<ModelCallFuture<'_>> = FuturesUnordered::new();
    let mut model_receiver_open = true;
    let mut tool_receiver_open = true;
    let mut model_call_count = 0usize;
    let mut model_usage: Option<ProviderUsage> = None;
    let approval_lifetime = permissions.approval_lifetime.clone();
    let initial_goal = goal.clone();
    let initial_todos = todos.clone();
    let mut local_goal = goal.clone();
    let mut local_todos = todos.clone();
    let mut local_grants = session_allowed_tools.clone();

    let response = loop {
        tokio::select! {
            biased;
            _ = approval_lifetime.cancelled() => {
                script_cancellation.cancel();
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Sandbox("the session's permission settings changed".to_owned()));
            }
            output = output_receiver.recv(), if output_receiver_open => {
                match output {
                    Some(output) => {
                        streamed_output.push_str(&output);
                        if let Err(error) = output_events.push(&output, emit_event) {
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(ScriptFailure::Sandbox(format!(
                                "could not emit CodeMode output: {error:#}"
                            )));
                        }
                    }
                    None => output_receiver_open = false,
                }
            }
            result = &mut script => {
                break match result {
                    Ok(result) => result,
                    Err(error) => Err(ScriptFailure::Sandbox(format!(
                        "isolated script task failed: {error}"
                    ))),
                };
            }
            event = nested_event_receiver.recv(), if nested_event_receiver_open => {
                match event {
                    Some(event) => {
                        if let Err(error) = emit_event(event) {
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(ScriptFailure::Sandbox(format!(
                                "could not emit CodeMode output: {error:#}"
                            )));
                        }
                    }
                    None => nested_event_receiver_open = false,
                }
            }
            completed = running.next(), if !running.is_empty() => {
                if let Some((record_index, reply_sender, result, nested_started_at)) = completed {
                    let reply = finish_nested_result(
                        &mut calls[record_index],
                        result,
                        nested_started_at,
                        cancellation.is_cancelled(),
                    );
                    let _ = reply_sender.send(reply);
                }
            }
            model = model_receiver.recv(), if model_receiver_open => {
                let Some(model) = model else {
                    model_receiver_open = false;
                    continue;
                };
                let record_index = if matches!(model.operation.as_str(), "classify" | "generateImages") {
                    let name = format!("models.{}", model.operation);
                    let model_started_at = StdInstant::now();
                    let index = calls.len();
                    calls.push(ScriptNestedCall {
                        id: format!("{call_id}/{name}/{model_call_count}"),
                        name,
                        args: model_args_preview(&model.arguments),
                        status: "running".to_owned(),
                        duration_ms: None,
                        error: None,
                        cost: None,
                        started_at: model_started_at,
                    });
                    model_call_count += 1;
                    if let Err(error) = authorize_model_call(
                        &model.operation,
                        &model.arguments,
                        root,
                        permissions,
                        interaction,
                        &mut local_grants,
                        cancellation,
                        reviewer,
                    )
                    .await
                    {
                        let result = ToolResult::text(
                            format!("model permission error: {error:#}"),
                            true,
                        );
                        let reply = finish_nested_result(
                            &mut calls[index],
                            result,
                            model_started_at,
                            cancellation.is_cancelled(),
                        );
                        let _ = model.reply.send(reply);
                        continue;
                    }
                    Some(index)
                } else {
                    None
                };
                let runtime = Arc::clone(&model_runtime);
                model_running.push(Box::pin(async move {
                    let outcome = runtime
                        .handle(&model.operation, &model.arguments)
                        .await
                        .unwrap_or_else(ModelCallOutcome::error);
                    (record_index, model.reply, outcome)
                }));
            }
            model_completed = model_running.next(), if !model_running.is_empty() => {
                if let Some((record_index, reply_sender, outcome)) = model_completed {
                    if let Some(index) = record_index {
                        let record = &mut calls[index];
                        record.duration_ms = Some(
                            record
                                .started_at
                                .elapsed()
                                .as_millis()
                                .min(u128::from(u64::MAX)) as u64,
                        );
                        record.status = outcome.status.to_owned();
                        record.error = outcome.error.map(|error| truncate_chars(&error, 500));
                        record.cost = outcome.cost;
                    }
                    if let Some(usage) = outcome.usage {
                        model_usage = Some(merge_provider_usage(model_usage, usage));
                    }
                    let _ = reply_sender.send(outcome.reply);
                }
            }
            Some(lookup) = namespace_waits.next(), if !namespace_waits.is_empty() => {
                // Polls and named waits can resolve out of order. Return all
                // additions since the requesting script's last snapshot.
                let offset = lookup.input["offset"].as_u64().unwrap_or(0) as usize;
                if mcp.finish_background_servers().await {
                    // Keep existing calls on their original snapshot. New
                    // calls use the updated routes and the same allowlist.
                    mcp_snapshot = Arc::new(mcp.clone());
                    let first = manifest.len();
                    for tool in mcp.definitions().iter().filter(permitted) {
                        if let Entry::Vacant(slot) = manifest_indices.entry(tool.name.clone()) {
                            slot.insert(manifest.len());
                            manifest.push(manifest_entry(tool, mcp));
                        }
                    }
                    let entries = manifest[first..].iter().map(ToolSearchEntry::from).collect::<Vec<_>>();
                    discovery_entries.write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend(entries);
                }
                let _ = lookup.reply.send(BridgeReply {
                    ok: true,
                    value: Some(serde_json::json!({
                        "pending": mcp.pending_namespaces(allowed_tools),
                        "tools": manifest[initial_tool_count..].get(offset..).unwrap_or_default(),
                    })),
                    error: None,
                });
            }
            nested = receiver.recv(), if tool_receiver_open => {
                let Some(nested) = nested else {
                    tool_receiver_open = false;
                    continue;
                };
                if nested.name == "__vanora_namespace"
                    && let Some(namespace) = nested.input["namespace"].as_str()
                    && (namespace.is_empty() || pending.iter().any(|name| name == namespace))
                {
                    let ready = mcp.wait_for_namespace(namespace);
                    namespace_waits.push(Box::pin(async move {
                        ready.await;
                        nested
                    }));
                    continue;
                }
                let Some(&tool_index) = manifest_indices.get(&nested.name) else {
                    let _ = nested.reply.send(BridgeReply {
                        ok: false,
                        value: None,
                        error: Some(format!(
                            "tool {:?} is not available inside codemode",
                            nested.name
                        )),
                    });
                    continue;
                };

                let record_index = calls.len();
                let nested_started_at = StdInstant::now();
                calls.push(ScriptNestedCall {
                    id: nested.id.clone(),
                    name: nested.name.clone(),
                    args: preview_json(&nested.input),
                    status: "running".to_owned(),
                    duration_ms: None,
                    error: None,
                    cost: None,
                    started_at: nested_started_at,
                });
                let mut nested_call = ToolCall {
                    id: nested.id,
                    name: nested.name,
                    input: nested.input,
                    arguments_error: None,
                };
                let authorized = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Aborted);
                    }
                    _ = until_deadline(deadline) => {
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Timeout);
                    }
                    result = async {
                        tools::prepare_call_with_schema(&mut nested_call, &manifest[tool_index].input_schema)
                            .map_err(|error| format!("tool argument error: {error:#}"))?;
                        tools::authorize(
                            &nested_call,
                            root,
                            permissions,
                            interaction,
                            &mut local_grants,
                            cancellation,
                            reviewer,
                        ).await.map_err(|error| format!("tool permission error: {error:#}"))
                    } => result,
                };
                let authorized = match authorized {
                    Ok(authorized) => authorized,
                    Err(error) => {
                        let result = ToolResult::text(error, true);
                        let reply = finish_nested_result(
                            &mut calls[record_index],
                            result,
                            nested_started_at,
                            cancellation.is_cancelled(),
                        );
                        let _ = nested.reply.send(reply);
                        continue;
                    }
                };
                if tools::is_stateless_tool(&nested_call.name) {
                    let event_sender = nested_event_sender.clone();
                    let mcp_snapshot = Arc::clone(&mcp_snapshot);
                    let reply_sender = nested.reply;
                    let root = root.to_path_buf();
                    let workspace = workspace.clone();
                    let command_executor = Arc::clone(command_executor);
                    let interaction = interaction.cloned();
                    let queue = queue.cloned();
                    let cancellation = script_cancellation.clone();
                    let model_image_resize = model_image_resize.cloned();
                    running.push(Box::pin(async move {
                        let mut nested_emit_event = |event| {
                            event_sender.send(event).map_err(|_| {
                                anyhow::anyhow!("CodeMode event receiver closed")
                            })
                        };
                        let result = tools::execute_parallel_tool(
                            authorized.with_action_review_origin(crate::runtime::action_review::Origin::CodeMode),
                            &root,
                            &workspace,
                            &command_executor,
                            interaction.as_ref(),
                            queue.as_ref(),
                            mcp_snapshot.as_ref(),
                            &cancellation,
                            model_image_resize.as_ref(),
                            &mut nested_emit_event,
                        )
                        .await;
                        (record_index, reply_sender, result, nested_started_at)
                    }));
                    continue;
                }

                let call = authorized.call();
                let result = match call.name.as_str() {
                    "goal" => match tools::execute_goal_action(&mut local_goal, &call.input) {
                        Ok(content) => ToolResult::text(content, false),
                        Err(error) => error_result(format!("tool error: {error:#}")),
                    },
                    "todo" => match local_todos.execute(&call.input) {
                        Ok(content) => ToolResult::text(content, false),
                        Err(error) => error_result(format!("tool error: {error:#}")),
                    },
                    name => error_result(format!("tool error: unknown tool: {name}")),
                };
                let reply = finish_nested_result(
                    &mut calls[record_index],
                    result,
                    nested_started_at,
                    cancellation.is_cancelled(),
                );
                let _ = nested.reply.send(reply);
            }
            _ = cancellation.cancelled() => {
                script_cancellation.cancel();
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Aborted);
            }
            _ = until_deadline(deadline) => {
                script_cancellation.cancel();
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Timeout);
            }
            _ = sleep(STALLED_CHECK_INTERVAL), if pending_calls.load(Ordering::Acquire) == 0 => {
                if started.load(Ordering::Acquire) {
                    let idle = activity_epoch
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64;
                    let last = last_activity.load(Ordering::Acquire);
                    if idle.saturating_sub(last) >= STALLED_IDLE_GRACE.as_millis() as u64 {
                        script_cancellation.cancel();
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Script(
                            "The script is waiting on a promise that can never settle: no tool call is pending, and timers do not exist here.".to_owned(),
                        ));
                    }
                }
            }
        }
    };

    // Cancel any unawaited nested tool or model calls still running when the
    // script exits, then drop them cleanly after signalling cancellation.
    script_cancellation.cancel();
    drop(running);
    drop(model_running);

    for call in &mut calls {
        if call.status == "running" {
            call.status = "cancelled".to_owned();
            call.duration_ms = Some(
                call.started_at
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            );
        }
    }

    let wall_time = started_at.elapsed().as_secs_f64();
    let mut succeeded = false;
    let mut output_items = Vec::new();
    let mut store_writes = StoreWrites::default();
    let error;

    match response {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(response) => {
                succeeded = response.get("ok").and_then(Value::as_bool) == Some(true);
                output_items = match response_output_items(&response, "codemode") {
                    Ok(items) => items,
                    Err(message) => return error_result(message),
                };
                error = response
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if succeeded && let Some(value) = response.get("value") {
                    let rendered = match value {
                        Value::String(text) => text.clone(),
                        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
                    };
                    output_items.push(ScriptOutputItem::Text {
                        text: rendered.clone(),
                        console: false,
                    });
                    if let Err(error) = output_events.push(&format!("{rendered}\n"), emit_event) {
                        return error_result(format!("could not emit CodeMode output: {error:#}"));
                    }
                }
                if succeeded && let Some(raw_writes) = response.get("storeWrites") {
                    let writes = match serde_json::from_value::<StoreWrites>(raw_writes.clone()) {
                        Ok(writes) => writes,
                        Err(error) => {
                            return error_result(format!(
                                "codemode returned invalid store updates: {error}"
                            ));
                        }
                    };
                    if !writes.is_empty() {
                        store_writes = writes;
                    }
                }
            }
            Err(error) => {
                return error_result(format!(
                    "codemode returned an invalid runtime result: {error}"
                ));
            }
        },
        Err(ScriptFailure::Script(message)) => {
            error = Some(message);
        }
        Err(ScriptFailure::Timeout) => {
            error = Some(match parsed.timeout {
                Some(timeout) => format!(
                    "Script timed out: Execution timed out after {} ms",
                    timeout.as_millis()
                ),
                None => "Script timed out: Execution timed out".to_owned(),
            });
        }
        Err(ScriptFailure::Aborted) => {
            error = Some("Script aborted: Execution aborted".to_owned());
        }
        Err(ScriptFailure::Sandbox(message)) => {
            error = Some(format!("Script sandbox failed: {message}"));
        }
    }

    if !succeeded && output_items.is_empty() && !streamed_output.is_empty() {
        output_items.push(ScriptOutputItem::Text {
            text: streamed_output,
            console: false,
        });
    }

    if let Err(error) = output_events.finish(emit_event) {
        return error_result(format!("could not emit CodeMode output: {error:#}"));
    }

    let result = finish_script_result(
        succeeded,
        wall_time,
        output_items,
        error,
        model_usage,
        &calls,
        parsed.max_output_tokens,
    );

    if approval_lifetime.is_cancelled() {
        return result;
    }
    session_allowed_tools.extend(local_grants);

    let mut persisted_state_changed = false;
    if local_goal != initial_goal {
        let next_goal = match goal.reconcile_script_update(&initial_goal, local_goal) {
            Ok(updated) => updated,
            Err(error) => {
                return error_result(format!(
                    "Script finished, but its Goal/TODO updates were discarded: {error:#}."
                ));
            }
        };
        if let Err(error) = persist_goal(&next_goal) {
            return error_result(format!(
                "tool error: could not persist goal state: {error:#}"
            ));
        }
        *goal = next_goal;
        persisted_state_changed = true;
    }
    if local_todos != initial_todos {
        if initial_todos != *todos {
            return error_result(
                "Script finished, but its Goal/TODO updates were discarded because the checklist changed.",
            );
        }
        if let Err(error) = persist_todos(&local_todos) {
            return error_result(format!(
                "tool error: could not persist TODO state: {error:#}"
            ));
        }
        *todos = local_todos;
        persisted_state_changed = true;
    }
    if persisted_state_changed
        && let Err(error) = emit_event(AgentEvent::GoalTodoStateChanged {
            goal: goal.clone(),
            todos: todos.clone(),
        })
    {
        return error_result(format!("could not emit goal/TODO state change: {error:#}"));
    }

    if !store_writes.is_empty() {
        let mut updated_store = codemode_store.clone();
        apply_store_writes(&mut updated_store, &store_writes);
        if let Err(error) = validate_store(&updated_store) {
            return error_result(format!("codemode store update was rejected: {error:#}"));
        }
        if let Err(error) = authorize_store_writes(
            &store_writes,
            root,
            permissions,
            interaction,
            session_allowed_tools,
            cancellation,
        )
        .await
        {
            return error_result(format!(
                "codemode store update was not authorized: {error:#}"
            ));
        }
        if let Err(error) = persist_codemode_store(&store_writes) {
            return error_result(format!("could not persist CodeMode store: {error:#}"));
        }
        *codemode_store = updated_store;
    }

    result
}
