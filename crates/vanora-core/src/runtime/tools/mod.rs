//! Fixed built-in tool set used by the headless agent runtime.

mod agent_workspaces;
mod apply_patch;
mod ask;
mod authorization;
mod bash;
mod edit;
mod find;
mod grep;
pub(crate) mod host_coordination;
mod image_generate;
mod ls;
mod ps;
mod read;
mod registry;
mod schema_coerce;
mod session_search;
mod subagent_dispatch;
mod subagent_follow_up;
mod subagent_recovery;
mod web;

use authorization::valid_action_review_target;
pub(crate) use authorization::{
    authorize, authorize_direct_bash, authorize_without_wait, ensure_target_not_protected,
    ensure_write_target_not_protected,
};

use self::subagent_dispatch::dispatch_subagent_work;
mod write;
mod write_stdin;

pub(crate) use registry::{
    DEFERRED_TOOL_HINTS, PARENT_ONLY_TOOL_NAMES, bash_description, definitions, definitions_for,
    definitions_for_with_plugins, is_reserved_builtin_tool_name, normalize_tool_names,
    send_message_spec,
};
pub(crate) use subagent_follow_up::{FollowUp, FollowUpContext, list_open_changes};
pub(crate) use subagent_recovery::SubagentRecovery;
pub(crate) use web::{SearchSession, search_disabled_by_env};

#[cfg(test)]
use self::bash::run_shell;
use self::{
    apply_patch::{ApplyPatchOutput, WriteTargetPolicy, apply_patch_tool},
    edit::edit_file,
    find::find_files,
    grep::grep_files,
    ls::list_directory,
    ps::run_ps,
    read::read_file,
    write::write_file,
    write_stdin::run_write_stdin,
};
#[cfg(test)]
use crate::runtime::subagents::discover_agent_catalog;
use crate::runtime::{
    AgentEvent, AgentQueueHandle, AgentScope, BackgroundInput, CancellationToken, GoalState,
    InteractionClient, InteractionKind, InteractionResponse, PermissionDecision, PermissionMode,
    PromptBehavior, SubagentConfig, TodoState,
    action_review::{ActionReview, Origin, PendingRead},
    agent::RunPromptOutcome,
    html_preview::{self, PreviewPublisher},
    js_sandbox::hooks::ScriptHooks,
    mcp::McpClientManager,
    model::{PiInputContent, ToolCall},
    permissions::{
        AutoReviewer, Boundary, Decision, DecisionAction, PermissionCall, PermissionRules,
        PlanState, ReviewDecision, ReviewRequest, SessionPermissions, ToolCapability,
        classify_tool, decide, is_protected_path,
    },
    plugins::{PluginActions, PluginManager},
    provider::ThinkingLevel,
    queue::SteeringSignal,
    sandbox::resources::{AccessReview, AdditionalPermissions, REQUEST_PERMISSIONS, SCOPED},
    subagent_request::{SubagentInvocation, SubagentTask, parse_subagent_invocation},
    subagent_runtime::{
        BackgroundSubagentKind, BackgroundSubagentManager, BackgroundSubagentMessageOutcome,
        BackgroundSubagentResult, BackgroundSubagentSnapshot, BackgroundSubagentStart,
        BackgroundSubagentStatus, MISSING_SUBAGENT_RESULT, RunHandle, StepProgress,
        SubagentDeliveryState, execute_selected_subagent_invocation, subagent_target,
    },
    subagent_workspace::{CheckoutRetention, IsolatedSubagentWorkspace, WorktreeDelivery},
    subagents::{SubagentDefinition, discover_agent_catalog_with_extras, strip_subagent_catalog},
    tool_command::{FailureNote, ToolCommandCompletion, ToolCommandExecutor},
    tool_fs::{ToolWorkspace, task_path_within_checkout, workspace_relative_absolute_path},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::Builder as TempFileBuilder;

pub(crate) use self::agent_workspaces::INTEGRATE_APPROVAL_NAME;
pub(crate) use self::bash::{bash_desktop_session_id, run_rpc_bash};
pub(crate) use self::schema_coerce::coerce_tool_arguments;
pub(crate) use self::session_search::SESSION_SEARCH_TOOL_NAME;

/// The native Codex-compatible multi-file patch tool.
pub const APPLY_PATCH_TOOL_NAME: &str = "apply_patch";

/// Prepare the execution projection using the contract exposed to the caller.
/// Coercion is shared with direct invocation, and validation must finish before
/// authorization, plugin dispatch or any external request can act on the input.
pub(crate) fn prepare_call_with_schema(call: &mut ToolCall, schema: &Value) -> Result<()> {
    let mut input = call.input.clone();
    // Older workflow invocations used `code`. Keep the saved call shape usable
    // through the canonical `script` contract, while rejecting ambiguous pairs.
    if call.name == "workflow"
        && let Some(fields) = input.as_object_mut()
        && !fields.contains_key("script")
        && let Some(code) = fields.remove("code")
    {
        fields.insert("script".into(), code);
    }
    // Permission-dependent declarations also guide the model away from
    // unavailable resources. The policy checks still own decisions about
    // well-formed requests for these resources, including their error codes.
    let validation_schema = match call.name.as_str() {
        "bash" | REQUEST_PERMISSIONS => {
            if call.name == "bash" {
                schema_coerce::omit_empty_sandbox_options(&mut input);
            }
            std::borrow::Cow::Owned(crate::runtime::sandbox::resources::validation_schema(
                &call.name, schema,
            ))
        }
        crate::runtime::computer_use::TOOL_NAME => {
            std::borrow::Cow::Owned(crate::runtime::computer_use::validation_schema())
        }
        _ => std::borrow::Cow::Borrowed(schema),
    };
    call.input = prepare_tool_arguments(&validation_schema, &input)?;
    Ok(())
}

pub(crate) fn prepare_tool_arguments(schema: &Value, input: &Value) -> Result<Value> {
    let coerced = coerce_tool_arguments(schema, input);
    match crate::runtime::schema::validate(&coerced, schema, "arguments") {
        Ok(()) => Ok(coerced),
        Err(_)
            if coerced != *input
                && crate::runtime::schema::validate(input, schema, "arguments").is_ok() =>
        {
            Ok(input.clone())
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn argument_validation_details(name: &str) -> Value {
    json!({"errorCode":"schema_mismatch", "execution":"not_started", "target":name, "stage":"validation"})
}

pub(crate) fn argument_validation_result(name: &str, error: anyhow::Error) -> ToolResult {
    let mut result = ToolResult::text(
        format!("Invalid arguments for {name}: {error}. Target not executed."),
        true,
    );
    result.details = Some(argument_validation_details(name));
    result
}

/// Tool calls from plugin actions have no model request catalog. Use the same
/// registry and permission-dependent shell declaration that a model would see.
pub(crate) fn prepare_plugin_call(
    call: &mut ToolCall,
    mcp: &McpClientManager,
    permissions: &SessionPermissions,
    review: AccessReview,
) -> Result<()> {
    let mut spec = definitions()
        .into_iter()
        .chain(mcp.definitions().iter().cloned())
        .find(|spec| spec.name == call.name)
        .with_context(|| format!("tool {:?} has no declared input schema", call.name))?;
    permissions.apply_sandbox_tools(std::slice::from_mut(&mut spec), review);
    prepare_call_with_schema(call, &spec.input_schema)
}

pub(crate) fn coerce_call_for_known_tool(
    call: &mut ToolCall,
    mcp: &McpClientManager,
    plugins: Option<&PluginManager>,
) {
    if call.arguments_error.is_some() {
        return;
    }
    if call.name == "bash" {
        schema_coerce::omit_empty_sandbox_options(&mut call.input);
    }
    if let Some(schema) = registered_input_schema(&call.name, mcp, plugins) {
        call.input = coerce_tool_arguments(&schema, &call.input);
    }
}

/// Find the contract for an invocation without a request-specific tool list.
pub(crate) fn registered_input_schema(
    name: &str,
    mcp: &McpClientManager,
    plugins: Option<&PluginManager>,
) -> Option<Value> {
    if name == SESSION_SEARCH_TOOL_NAME {
        Some(session_search::definition().input_schema)
    } else if name == html_preview::TOOL_NAME {
        Some(html_preview::tool_spec().input_schema)
    } else if name == host_coordination::TOOL_NAME {
        Some(host_coordination::definition().input_schema)
    } else {
        definitions()
            .into_iter()
            .find(|tool| tool.name == name)
            .map(|tool| tool.input_schema)
            .or_else(|| {
                mcp.definitions()
                    .iter()
                    .find(|tool| tool.name == name)
                    .map(|tool| tool.input_schema.clone())
            })
            .or_else(|| {
                plugins.and_then(|plugins| {
                    plugins
                        .tools()
                        .find(|tool| tool.name == name)
                        .map(|tool| tool.parameters.clone())
                })
            })
    }
}

const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

pub(crate) const BACKGROUND_COMPLETION_GUIDANCE: &str = "Continue with any independent work while it runs. The result will be delivered to this session on completion and can start a new turn after this one ends. If nothing else can advance without it, end the turn.";

const TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES: usize = 8 * 1024;

const TOOL_OUTPUT_EVENT_INTERVAL: Duration = Duration::from_millis(100);

const MAX_SEARCH_OUTPUT_BYTES: usize = 50 * 1024;

const MAX_SEARCH_WALK_ENTRIES: usize = 100_000;

const MAX_BACKGROUND_SUBAGENT_WAIT: Duration = Duration::from_secs(30);

const PROJECT_SUBAGENT_GRANT_PREFIX: &str = "project-subagent:";

/// Result returned to the model after a built-in tool call.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct ToolResult {
    pub content: String,
    pub is_error: bool,
    /// Extra structured blocks appended after the legacy text projection.
    pub content_blocks: Vec<PiInputContent>,
    pub details: Option<Value>,
    /// Usage reported by model calls made by this tool, when any.
    pub usage: Option<crate::runtime::ProviderUsage>,
    /// Ordered model-visible content, when the legacy text projection loses order.
    pub ordered_content: Option<Vec<PiInputContent>>,
    /// Structured value exposed only to CodeMode nested calls.
    pub codemode_value: Option<Value>,
}

impl ToolResult {
    pub(crate) fn text(content: String, is_error: bool) -> Self {
        Self {
            content,
            is_error,
            content_blocks: Vec::new(),
            details: None,
            usage: None,
            ordered_content: None,
            codemode_value: None,
        }
    }
}

pub(crate) fn finalize_tool_result(mut result: ToolResult) -> ToolResult {
    let (content, truncation) = limit_output_with_details(result.content);
    result.content = content;
    result.details = merge_tool_details(result.details, truncation);
    result
}

fn merge_tool_details(base: Option<Value>, extra: Option<Value>) -> Option<Value> {
    match (base, extra) {
        (None, details) | (details, None) => details,
        (Some(mut base), Some(extra)) => {
            if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
                for (key, value) in extra {
                    base.insert(key.clone(), value.clone());
                }
            } else {
                return Some(extra);
            }
            Some(base)
        }
    }
}

pub(crate) fn truncation_details(
    omitted_bytes: usize,
    omitted_lines: Option<usize>,
    reason: &str,
) -> Option<Value> {
    if omitted_bytes == 0 && omitted_lines.unwrap_or_default() == 0 {
        return None;
    }
    let mut details = json!({
        "truncation": {
            "truncated": true,
            "omittedBytes": omitted_bytes,
            "fullOutput": {
                "available": false,
                "reason": reason,
            }
        }
    });
    if let Some(omitted_lines) = omitted_lines {
        details["truncation"]["omittedLines"] = json!(omitted_lines);
    }
    Some(details)
}

fn limit_output_with_details(output: String) -> (String, Option<Value>) {
    if output.len() <= MAX_TOOL_OUTPUT_BYTES {
        return (output, None);
    }
    let original_len = output.len();
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    let omitted_bytes = original_len.saturating_sub(end);
    let omitted_lines = output[end..].lines().count();
    (
        format!("{}\n[tool output truncated]", &output[..end]),
        truncation_details(
            omitted_bytes,
            Some(omitted_lines),
            "The tool result exceeded its output limit; the full output was not saved.",
        ),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) struct ToolExecuteContext<'a, 'publisher, PG, PT, PP, EE, PC> {
    pub call: &'a ToolCall,
    /// The schema that was visible in the model request (or discovery result).
    pub input_schema: Option<&'a Value>,
    pub root: &'a Path,
    pub workspace: &'a ToolWorkspace,
    pub command_executor: &'a Arc<dyn ToolCommandExecutor>,
    pub desktop: Option<&'a crate::runtime::computer_use::DesktopTool>,
    pub codex_clock: bool,
    pub permissions: &'a mut SessionPermissions,
    /// Foreground automatic reviewer; `None` falls back to human approval.
    pub reviewer: Option<&'a dyn AutoReviewer>,
    pub interaction: Option<&'a InteractionClient>,
    pub queue: Option<&'a AgentQueueHandle>,
    pub steering: &'a SteeringSignal,
    pub session_allowed_tools: &'a mut HashSet<String>,
    pub mcp: &'a mut McpClientManager,
    pub goal: &'a mut GoalState,
    pub todos: &'a mut TodoState,
    pub persist_goal: &'a mut PG,
    pub persist_todos: &'a mut PT,
    pub publish_preview: Option<&'a mut PreviewPublisher<'publisher>>,
    pub persist_plan: &'a mut PP,
    pub emit_event: &'a mut EE,
    pub codemode_store: &'a mut crate::runtime::codemode::CodeModeStore,
    pub workflows: &'a mut crate::runtime::workflow::WorkflowRegistry,
    pub persist_codemode_store: &'a mut PC,
    pub subagent_config: &'a SubagentConfig,
    pub background_subagents: Option<&'a BackgroundSubagentManager>,
    pub cancellation: &'a CancellationToken,
    pub allowed_tools: Option<&'a HashSet<String>>,
    pub model_image_resize: Option<&'a crate::runtime::ModelImageResizeOptions>,
    pub execution_started_at: &'a mut Option<Instant>,
    pub plugins: Option<&'a PluginManager>,
    pub session_id: &'a str,
    pub session_search: Option<(&'a crate::runtime::SessionStore, crate::runtime::SessionId)>,
    pub plugin_actions: Option<Arc<PluginActions>>,
    pub multi_user_mode: crate::runtime::multi_user::SuperAgentTurnMode,
}

pub(crate) async fn execute<PG, PT, PP, EE, PC>(
    context: ToolExecuteContext<'_, '_, PG, PT, PP, EE, PC>,
) -> ToolResult
where
    PG: FnMut(&GoalState) -> Result<()>,
    PT: FnMut(&TodoState) -> Result<()>,
    PP: FnMut(&PlanState) -> Result<()>,
    EE: FnMut(AgentEvent) -> Result<()>,
    PC: FnMut(&crate::runtime::codemode::StoreWrites) -> Result<()>,
{
    let ToolExecuteContext {
        call,
        input_schema,
        root,
        workspace,
        command_executor,
        desktop,
        codex_clock,
        permissions,
        reviewer,
        interaction,
        queue,
        steering,
        session_allowed_tools,
        mcp,
        goal,
        todos,
        persist_goal,
        persist_todos,
        publish_preview,
        persist_plan,
        emit_event,
        codemode_store,
        workflows,
        persist_codemode_store,
        subagent_config,
        background_subagents,
        cancellation,
        allowed_tools,
        model_image_resize,
        execution_started_at,
        plugins,
        session_id,
        session_search,
        plugin_actions,
        multi_user_mode,
    } = context;

    let interaction = interaction.map(|client| client.for_tool_call(&call.id));
    let interaction = interaction.as_ref();
    *execution_started_at = None;
    if let Some(message) = call.arguments_error_message() {
        return error_result(message);
    }

    let request_permissions_allowed = call.name == REQUEST_PERMISSIONS
        && permissions.resources.enabled
        && permissions.sandbox_authority.is_some()
        && allowed_tools.is_none_or(|tools| tools.contains("bash"));
    if let Some(allowed_tools) = allowed_tools
        && !allowed_tools.contains(&call.name)
        && !request_permissions_allowed
    {
        return error_result(format!(
            "tool error: subagent definition does not allow tool {:?}",
            call.name
        ));
    }

    let mut call = call.clone();
    if let Some(schema) = input_schema {
        if let Err(error) = prepare_call_with_schema(&mut call, schema) {
            return argument_validation_result(&call.name, error);
        }
    } else {
        coerce_call_for_known_tool(&mut call, mcp, plugins);
    }

    let is_known_tool = (codex_clock && call.name == crate::runtime::agent::persistent::CLOCK_TOOL)
        || (call.name == host_coordination::TOOL_NAME
            && interaction.is_some_and(InteractionClient::host_coordination_available))
        || (call.name == REQUEST_PERMISSIONS
            && (allowed_tools.is_none() || request_permissions_allowed)
            && permissions.resources.enabled)
        || (call.name == SESSION_SEARCH_TOOL_NAME && session_search.is_some())
        || definitions()
            .iter()
            .any(|tool| tool.name.as_str() == call.name)
        || mcp
            .definitions()
            .iter()
            .any(|tool| tool.name.as_str() == call.name)
        || plugins.is_some_and(|plugins| {
            plugins.tools().any(|tool| {
                !is_reserved_builtin_tool_name(&tool.name) && tool.name.as_str() == call.name
            })
        });
    if !is_known_tool {
        return error_result(format!("tool error: unknown tool: {}", call.name));
    }

    if let Some(plugins) = plugins {
        let mut payload = json!({
            "toolCallId": call.id,
            "toolName": call.name,
            "input": call.input,
        });
        match plugins
            .bus_with_actions(plugin_actions.clone())
            .tool_call(&mut payload, root, session_id)
            .await
        {
            Ok(decision) => {
                if decision.block {
                    return error_result(format!(
                        "tool call blocked: {}",
                        decision
                            .reason
                            .unwrap_or_else(|| "blocked by plugin".to_owned())
                    ));
                }
                if let Some(input) = decision.input {
                    call.input = input;
                    if let Some(schema) = input_schema {
                        if let Err(error) = prepare_call_with_schema(&mut call, schema) {
                            return argument_validation_result(&call.name, error);
                        }
                    } else {
                        coerce_call_for_known_tool(&mut call, mcp, Some(plugins));
                    }
                }
            }
            Err(error) => {
                return error_result(format!("tool call blocked: {error:#}"));
            }
        }
    }

    let authorized = match authorize(
        &call,
        root,
        permissions,
        interaction,
        session_allowed_tools,
        cancellation,
        reviewer,
    )
    .await
    {
        Ok(authorized) => authorized.with_output_steering(steering),
        Err(error) => return error_result(format!("tool permission error: {error:#}")),
    };
    let call = authorized.call();
    let review = match authorized
        .review_action(workspace, background_subagents, cancellation)
        .await
    {
        Ok(review) => review,
        Err(result) => return *result,
    };
    *execution_started_at = Some(Instant::now());

    if call.name == "bash"
        && let Ok(Some(desktop_session)) = bash_desktop_session_id(&call.input)
    {
        // Keep the desktop transport and launch state off the shared tool dispatch future.
        return Box::pin(async {
            let desktop_launch = match desktop {
                Some(desktop) => desktop.process_launch(desktop_session, cancellation).await,
                None => None,
            };
            match bash::run_authorized_shell(
                &call.input,
                None,
                root,
                command_executor.as_ref(),
                desktop_launch,
                cancellation,
                &authorized.output_steering,
                &call.id,
                emit_event,
            )
            .await
            {
                Ok(result) => {
                    authorized
                        .finish_shell_start(result, command_executor.as_ref(), queue)
                        .await
                }
                Err(error) => error_result(format!("tool error: {error:#}")),
            }
        })
        .await;
    }

    if let Some(result) = dispatch_stateless(
        &authorized,
        root,
        workspace,
        command_executor,
        interaction,
        queue,
        mcp,
        cancellation,
        model_image_resize,
        emit_event,
    )
    .await
    {
        if let Some(read) = review.filter(|_| !result.is_error) {
            read.complete().await;
        }
        return result;
    }

    let result = match call.name.as_str() {
        REQUEST_PERMISSIONS => {
            return match Box::pin(authorization::request_resources(
                &call.input,
                root,
                permissions,
                interaction,
                cancellation,
            ))
            .await
            {
                Ok(summary) => {
                    let mut result = ToolResult::text(summary.to_string(), false);
                    result.details = Some(summary);
                    finalize_tool_result(result)
                }
                Err(error) => error_result(format!("tool permission error: {error:#}")),
            };
        }
        host_coordination::TOOL_NAME => {
            return host_coordination::execute(
                &call.input,
                interaction,
                !permissions.plan.is_active()
                    && permissions.effective_sandbox_mode()
                        != crate::runtime::permissions::SandboxMode::ReadOnly,
            )
            .await;
        }
        SESSION_SEARCH_TOOL_NAME => {
            let Some((store, current_session)) = session_search else {
                return error_result(
                    "tool error: session_search is unavailable in this session".to_owned(),
                );
            };
            session_search::execute(&call.input, store, current_session).await
        }
        html_preview::TOOL_NAME => {
            return match html_preview::publish(&call.input, publish_preview) {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        crate::runtime::agent::persistent::CLOCK_TOOL if codex_clock => {
            Ok(crate::runtime::agent::persistent::read_clock())
        }
        "goal" => execute_goal_action(goal, &call.input),
        "todo" => todos.execute(&call.input),
        "workflow" => {
            let action = call
                .input
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("start");
            match action {
                "start" => {
                    let Some(script) = call.input.get("script").and_then(Value::as_str) else {
                        return error_result(
                            "workflow start requires a string field `script`".to_owned(),
                        );
                    };
                    let args = call.input.get("args").cloned().unwrap_or_else(|| json!({}));
                    let mut input = json!({"script": script, "args": args, "yield_time_ms": 0});
                    if let Some(title) = call.input.get("title") {
                        input["title"] = title.clone();
                    }
                    if let Some(yield_time) = call.input.get("yield_time_ms") {
                        input["yield_time_ms"] = yield_time.clone();
                    }
                    let workflow_subagent_config = subagent_config_with_mcp(subagent_config, mcp);
                    return Box::pin(crate::runtime::workflow::start(
                        workflows,
                        &call.id,
                        &input,
                        root,
                        workspace,
                        command_executor,
                        permissions,
                        interaction,
                        queue,
                        session_allowed_tools,
                        mcp,
                        emit_event,
                        workflow_subagent_config.as_ref(),
                        background_subagents,
                        cancellation,
                        allowed_tools,
                        model_image_resize,
                        reviewer,
                        &ScriptHooks::new(plugins, plugin_actions.as_ref(), session_id),
                    ))
                    .await;
                }
                "status" => return crate::runtime::workflow::status(workflows, &call.input),
                "result" => {
                    return Box::pin(crate::runtime::workflow::result(
                        workflows,
                        &call.input,
                        session_allowed_tools,
                        emit_event,
                    ))
                    .await;
                }
                "cancel" => {
                    return Box::pin(crate::runtime::workflow::cancel(
                        workflows,
                        &call.input,
                        session_allowed_tools,
                        emit_event,
                    ))
                    .await;
                }
                "resume" => {
                    let workflow_subagent_config = subagent_config_with_mcp(subagent_config, mcp);
                    return Box::pin(crate::runtime::workflow::resume(
                        workflows,
                        &call.id,
                        &call.input,
                        root,
                        workspace,
                        command_executor,
                        permissions,
                        interaction,
                        queue,
                        session_allowed_tools,
                        mcp,
                        emit_event,
                        workflow_subagent_config.as_ref(),
                        background_subagents,
                        cancellation,
                        allowed_tools,
                        model_image_resize,
                        reviewer,
                        &ScriptHooks::new(plugins, plugin_actions.as_ref(), session_id),
                    ))
                    .await;
                }
                other => return error_result(format!("unknown workflow action {other:?}")),
            }
        }
        "codemode" => {
            return Box::pin(crate::runtime::codemode::execute(
                &call.id,
                &call.input,
                root,
                workspace,
                command_executor,
                permissions,
                interaction,
                queue,
                session_allowed_tools,
                mcp,
                goal,
                todos,
                persist_goal,
                persist_todos,
                persist_plan,
                emit_event,
                codemode_store,
                persist_codemode_store,
                subagent_config,
                cancellation,
                allowed_tools,
                model_image_resize,
                reviewer,
                &ScriptHooks::new(plugins, plugin_actions.as_ref(), session_id),
            ))
            .await;
        }
        "image_generate" => {
            return match Box::pin(image_generate::run(
                &authorized,
                root,
                workspace,
                subagent_config,
                cancellation,
            ))
            .await
            {
                Ok(result) => finalize_tool_result(result),
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "agent" => {
            let agent_subagent_config = subagent_config_with_mcp(subagent_config, mcp);
            return match Box::pin(run_task_tool(
                "dispatch",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit_for_mode(permissions, multi_user_mode),
                interaction,
                session_allowed_tools,
                agent_subagent_config.as_ref(),
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "task_get" => {
            return match Box::pin(run_task_tool(
                "result",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit(permissions),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "task_stop" => {
            return match Box::pin(run_task_tool(
                "cancel",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit(permissions),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "send_message" => {
            if let Some(target) = call.input.get("session").and_then(Value::as_str) {
                if session_id.is_empty() {
                    return error_result(
                        "Team messaging requires an identified session.".to_owned(),
                    );
                }
                // Messaging another session makes this one a member of the team, so the reply
                // has somewhere to arrive.
                let root = match subagent_config.team.ensure_joined(session_id) {
                    Ok(root) => root,
                    Err(error) => return error_result(format!("team message failed: {error:#}")),
                };
                if call.input.get("taskId").is_some() {
                    return error_result(
                        "send_message accepts either taskId or session.".to_owned(),
                    );
                }
                let Some(message) = call
                    .input
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|message| !message.trim().is_empty())
                else {
                    return error_result("send_message requires a non-empty message".to_owned());
                };
                let mode = match background_message_behavior(&call.input) {
                    Ok(PromptBehavior::Steer) => "steer",
                    Ok(PromptBehavior::FollowUp) => "follow_up",
                    Err(error) => return error_result(format!("team message failed: {error:#}")),
                };
                return match crate::runtime::team::send(&root, session_id, target, message, mode) {
                    Ok(()) => finalize_tool_result(ToolResult::text(
                        format!("Queued a message for team session {target}."),
                        false,
                    )),
                    Err(error) => error_result(format!("team message failed: {error:#}")),
                };
            }
            return match Box::pin(run_task_tool(
                "message",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit(permissions),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "list_agents" => {
            return match Box::pin(run_task_tool(
                "list",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit(permissions),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "agent_workspaces" => {
            let active_workflows = crate::runtime::workflow::workflow_runs(workflows)
                .into_iter()
                .filter(|run| run.is_active())
                .map(|run| run.id)
                .collect();
            return match Box::pin(agent_workspaces::run(
                &call.input,
                agent_workspaces::SettleContext {
                    call_id: &call.id,
                    root,
                    workspace,
                    permissions,
                    interaction,
                    session_allowed_tools,
                    reviewer,
                    config: subagent_config,
                    background_subagents,
                    active_workflows,
                    cancellation,
                },
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "team_session_list" => {
            // Listing joins nothing: a session in no team reads the workspace's team.
            let Some(root) = subagent_config
                .team
                .current(session_id)
                .map(|(_, root)| root)
                .or_else(|| subagent_config.team.workspace_root())
            else {
                return error_result("team messaging has no data directory".to_owned());
            };
            crate::runtime::team::list(&root).map(|sessions| {
                let others = sessions
                    .into_iter()
                    .filter(|session| session.id != session_id)
                    .collect::<Vec<_>>();
                let mut output = format!("Team sessions ({})", others.len());
                for session in others {
                    output.push_str(&format!(
                        "\n- {}  {}  {}",
                        session.id,
                        session.label(),
                        session.state()
                    ));
                    if let Some(workspace) = session.workspace.as_deref() {
                        output.push_str(&format!("  workspace={workspace}"));
                    }
                }
                output
            })
        }
        "team_session_create" => {
            // A child agent runs under no session ID and creates nothing: only a session's own
            // loop opens teammates.
            if session_id.is_empty() {
                return error_result(
                    "Creating a teammate requires an identified session.".to_owned(),
                );
            }
            let creator = match subagent_config
                .team
                .creator()
                .and_then(|creator| creator.upgrade())
            {
                Some(creator) => creator,
                None => {
                    return error_result(
                        "Creating a teammate needs the Core this session runs in.".to_owned(),
                    );
                }
            };
            let field = |name: &str| {
                call.input
                    .get(name)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            };
            // The teammate joins the team this session is in, so this one is in one first, as
            // messaging a teammate does.
            let root = match subagent_config.team.ensure_joined(session_id) {
                Ok(root) => root,
                Err(error) => {
                    return error_result(format!("team member creation failed: {error:#}"));
                }
            };
            let request = crate::runtime::team::TeamMemberRequest {
                creator: session_id.to_owned(),
                workspace: field("workspace").map(PathBuf::from),
                name: field("name").map(str::to_owned),
            };
            let member = match creator.create_member(request).await {
                Ok(member) => member,
                Err(error) => {
                    return error_result(format!("team member creation failed: {error:#}"));
                }
            };
            let task = field("task");
            if let Some(task) = task
                && let Err(error) =
                    crate::runtime::team::send(&root, session_id, &member, task, "follow_up")
            {
                return error_result(format!(
                    "Created teammate {member}, but its task could not be sent: {error:#}"
                ));
            }
            Ok(format!(
                "Created teammate {member}. It is a member of the team now, its session is saved, and it {}. Nobody answers its approvals until a person opens it.",
                if task.is_some() {
                    "has this session's task as its first message"
                } else {
                    "waits for work"
                }
            ))
        }
        "team_task_create" | "team_task_update" | "team_task_claim" | "team_task_list" => {
            return match run_team_task_tool(
                call,
                &subagent_config.team,
                background_subagents,
                session_id,
            ) {
                Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
                Err(error) => error_result(format!("team task failed: {error:#}")),
            };
        }
        "task_list" => {
            return match list_subagent_runs(
                background_subagents,
                subagent_config.request_options.session_id.as_deref(),
            )
            .await
            {
                Ok((content, is_error)) => {
                    finalize_tool_result(ToolResult::text(content, is_error))
                }
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        name => {
            if !is_reserved_builtin_tool_name(name)
                && let Some(plugins) = plugins
                && plugins.tools().any(|tool| tool.name.as_str() == name)
            {
                return match plugins
                    .execute_tool_with_actions(
                        name,
                        call.input.clone(),
                        root,
                        session_id,
                        plugin_actions.clone(),
                    )
                    .await
                {
                    Ok(result) => finalize_tool_result(result),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                };
            }
            Err(anyhow::anyhow!("unknown tool: {name}"))
        }
    };
    match result {
        Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
        Err(error) => error_result(format!("tool error: {error:#}")),
    }
}

/// Whether a tool can run through [`execute_parallel_tool`] without borrowing
/// mutable agent-session state.
pub(crate) fn is_stateless_tool(name: &str) -> bool {
    is_mcp_resource_tool(name)
        || name.starts_with("mcp__")
        || matches!(
            name,
            "read"
                | "grep"
                | "find"
                | "ls"
                | "write"
                | "edit"
                | "bash"
                | "ps"
                | "write_stdin"
                | "ask"
                | "lsp"
                | "lsp_diagnostics"
                | "web_fetch"
                | "web_search"
                | crate::runtime::action_review::TOOL_NAME
        )
}

/// Tools that CodeMode JavaScript snippets can dispatch.
pub(crate) fn is_codemode_tool(name: &str) -> bool {
    is_stateless_tool(name) || matches!(name, "goal" | "todo")
}

/// Execute an independent tool after the agent loop has completed its permission
/// check. The [`AuthorizedCall`] token makes the permission boundary explicit:
/// this entry point cannot dispatch a call that never passed [`authorize`].
/// Tools that borrow mutable agent-session state are rejected here.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_parallel_tool(
    authorized: AuthorizedCall,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    mcp: &McpClientManager,
    cancellation: &CancellationToken,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> ToolResult {
    if authorized.approval_lifetime.is_cancelled() {
        return error_result(
            "tool permission error: the session's permission settings changed".to_owned(),
        );
    }
    let call = authorized.call();
    if let Some(message) = call.arguments_error_message() {
        return error_result(message);
    }

    let interaction = interaction.map(|client| client.for_tool_call(&call.id));
    let review = match authorized
        .review_action(workspace, None, cancellation)
        .await
    {
        Ok(review) => review,
        Err(result) => return *result,
    };
    let result = dispatch_stateless(
        &authorized,
        root,
        workspace,
        command_executor,
        interaction.as_ref(),
        queue,
        mcp,
        cancellation,
        model_image_resize,
        emit_event,
    )
    .await
    .unwrap_or_else(|| {
        error_result(format!(
            "tool error: unsupported parallel tool: {}",
            call.name
        ))
    });
    if let Some(read) = review.filter(|_| !result.is_error) {
        read.complete().await;
    }
    result
}

/// Stack for the dedicated thread of a CodeMode `agent` call. It runs the
/// subagent machinery plus a whole nested agent loop, and an unoptimized
/// build already needs about 1.3 MiB for an agent loop on a Tokio worker,
/// close to the 2 MiB Rust gives a spawned thread by default. This matches
/// the 8 MiB the CLI gives its own threads.
const SUBAGENT_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Run a nested agent operation on a dedicated thread. The foreground
/// future is not Send. Background work uses the manager's session runtime.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_subagent_nested(
    action: String,
    call: ToolCall,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    permission: ChildPermission,
    interaction: Option<InteractionClient>,
    session_allowed_tools: HashSet<String>,
    config: SubagentConfig,
    background_subagents: Option<BackgroundSubagentManager>,
    queue: Option<AgentQueueHandle>,
    cancellation: CancellationToken,
) -> (ToolResult, HashSet<String>) {
    let call_cancellation = CancellationToken::new();
    let call_cancellation_for_thread = call_cancellation.clone();
    let guard = CancelOnDrop(call_cancellation.clone());
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("vanora-subagent".to_owned())
        .stack_size(SUBAGENT_THREAD_STACK_BYTES);
    let spawned = thread.spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = sender.send((
                    Err(anyhow::anyhow!("create subagent runtime: {error}")),
                    HashSet::new(),
                ));
                return;
            }
        };
        let result = runtime.block_on(async move {
            let mut allowed = session_allowed_tools;
            let result = run_task_tool(
                &action,
                &call.input,
                &root,
                &workspace,
                &command_executor,
                permission,
                interaction.as_ref(),
                &mut allowed,
                &config,
                background_subagents.as_ref(),
                queue.as_ref(),
                &call_cancellation_for_thread,
            )
            .await;
            (result, allowed)
        });
        let _ = sender.send(result);
    });
    if let Err(error) = spawned {
        return (
            error_result(format!("tool error: start subagent thread: {error}")),
            HashSet::new(),
        );
    }
    let (result, allowed) = tokio::select! {
        result = receiver => result.unwrap_or_else(|_| {
            (
                Err(anyhow::anyhow!("subagent worker stopped")),
                HashSet::new(),
            )
        }),
        _ = cancellation.cancelled() => {
            call_cancellation.cancel();
            (
                Err(anyhow::anyhow!("subagent execution cancelled")),
                HashSet::new(),
            )
        }
    };
    drop(guard);
    let result = match result {
        Ok(result) => result,
        Err(error) => error_result(format!("tool error: {error:#}")),
    };
    (result, allowed)
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn register_process_completion(
    result: &mut ToolResult,
    executor: &dyn ToolCommandExecutor,
    queue: Option<&AgentQueueHandle>,
    failure_note: FailureNote,
    expected_wait: Option<Duration>,
) {
    let Some(details) = result
        .details
        .as_mut()
        .filter(|details| details["status"] == "running")
    else {
        return;
    };
    let Some((id, target)) = details["sessionId"]
        .as_str()
        .zip(queue.and_then(AgentQueueHandle::background_sender))
    else {
        return;
    };
    let registered = executor
        .watch_session_completion(
            id,
            ToolCommandCompletion {
                target,
                failure_note,
                expected_wait,
            },
        )
        .await
        .unwrap_or(false);
    if registered {
        details["completionNotification"] = json!(true);
        result.content.push('\n');
        result.content.push_str(BACKGROUND_COMPLETION_GUIDANCE);
        // The completion notification is certain — `watch_process` reports
        // the exit whatever the caller does. A check-in exists only when the
        // caller asked for one with `expectedMs`.
        if let Some(wait) = expected_wait {
            report_process_check_in(result, wait);
        }
    }
}

fn report_process_check_in(result: &mut ToolResult, wait: Duration) {
    let ms = wait.as_millis();
    result.details.get_or_insert_with(|| json!({}))["nextCheckInMs"] = json!(ms);
    result.content.push_str(&format!(
        "\nA check-in arrives in {ms} ms only if the process is still running then. It is a progress notice, not a request to act: the exit is reported by itself. Unless you need the intermediate output, end the turn and let the completion wake you."
    ));
}

/// Execute the tools that do not borrow mutable agent-session state.
///
/// Both the direct and parallel dispatch paths call this function, so
/// permission-adjacent behavior, cancellation, output limits, and error
/// formatting cannot diverge between them. Returns `None` for tools that need
/// the direct path's mutable session state.
#[allow(clippy::too_many_arguments)]
async fn dispatch_stateless(
    authorized: &AuthorizedCall,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    mcp: &McpClientManager,
    cancellation: &CancellationToken,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Option<ToolResult> {
    let call = authorized.call();
    let workspace = &authorized.file_workspace(root, workspace);
    if is_mcp_resource_tool(&call.name) {
        return Some(finalize_tool_result(
            execute_mcp_resource_tool(
                &call.name,
                &call.input,
                mcp,
                cancellation,
                call.id.starts_with("codemode-"),
            )
            .await,
        ));
    }

    let result = match call.name.as_str() {
        crate::runtime::action_review::TOOL_NAME => {
            return Some(
                authorized
                    .explicit_action_review(workspace, cancellation)
                    .await,
            );
        }
        "read" => {
            return Some(
                match read_file(&call.input, workspace, model_image_resize, cancellation).await {
                    Ok(output) => finalize_tool_result(ToolResult {
                        content: output.content,
                        is_error: false,
                        content_blocks: output.content_blocks,
                        details: output.details,
                        usage: None,
                        ordered_content: None,
                        codemode_value: None,
                    }),
                    Err(error) => authorized.file_error(error, root, workspace).await,
                },
            );
        }
        "grep" => {
            return Some(
                match grep_files(&call.input, workspace, cancellation).await {
                    Ok((content, details)) => finalize_tool_result(ToolResult {
                        content,
                        is_error: false,
                        content_blocks: Vec::new(),
                        details,
                        usage: None,
                        ordered_content: None,
                        codemode_value: None,
                    }),
                    Err(error) => authorized.file_error(error, root, workspace).await,
                },
            );
        }
        "find" => find_files(&call.input, workspace, cancellation).await,
        "ls" => list_directory(&call.input, workspace, cancellation).await,
        "write" => {
            if authorized.boundary == Boundary::InsideSandbox
                && let Ok(path_arg) = string_arg(&call.input, "path")
                && let Ok(resolved) = workspace
                    .file_system
                    .resolve_for_write(&workspace.root, path_arg)
                    .await
                && let Err(error) = ensure_write_target_not_protected(
                    &resolved,
                    root,
                    &authorized.additional_workspace_roots,
                    authorized.host_task_checkout.as_deref(),
                    authorized.boundary,
                )
            {
                return Some(error_result(format!("tool error: {error:#}")));
            }
            return Some(
                match write_file(&call.input, workspace, cancellation).await {
                    Ok(output) => {
                        let mut result = ToolResult::text(output.content, false);
                        result.details = output.details;
                        finalize_tool_result(result)
                    }
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "edit" => {
            if authorized.boundary == Boundary::InsideSandbox
                && let Ok(path_arg) = string_arg(&call.input, "path")
                && let Ok(resolved) = workspace
                    .file_system
                    .resolve_for_write(&workspace.root, path_arg)
                    .await
                && let Err(error) = ensure_write_target_not_protected(
                    &resolved,
                    root,
                    &authorized.additional_workspace_roots,
                    authorized.host_task_checkout.as_deref(),
                    authorized.boundary,
                )
            {
                return Some(error_result(format!("tool error: {error:#}")));
            }
            return Some(
                match edit_file(&call.input, &call.id, workspace, cancellation, emit_event).await {
                    Ok(output) => finalize_tool_result(ToolResult {
                        content: output.content,
                        is_error: false,
                        content_blocks: Vec::new(),
                        details: Some(output.details),
                        usage: None,
                        ordered_content: None,
                        codemode_value: None,
                    }),
                    Err(error) => authorized.file_error(error, root, workspace).await,
                },
            );
        }
        APPLY_PATCH_TOOL_NAME => {
            let policy = WriteTargetPolicy {
                root,
                boundary: authorized.boundary,
                additional_roots: &authorized.additional_workspace_roots,
                host_task_checkout: authorized.host_task_checkout.as_deref(),
            };
            return Some(
                match apply_patch_tool(
                    &call.input,
                    &call.id,
                    workspace,
                    policy,
                    cancellation,
                    emit_event,
                )
                .await
                {
                    Ok(ApplyPatchOutput { content, details }) => {
                        let mut result = ToolResult::text(content, false);
                        result.details = Some(details);
                        finalize_tool_result(result)
                    }
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "bash" => {
            return Some(
                match bash::run_authorized_shell(
                    &call.input,
                    authorized.scoped_grant.clone(),
                    root,
                    command_executor.as_ref(),
                    None,
                    cancellation,
                    &authorized.output_steering,
                    &call.id,
                    emit_event,
                )
                .await
                {
                    Ok(mut result) => {
                        if let Some(grant) = &authorized.scoped_grant {
                            let details = result.details.get_or_insert_with(|| json!({}));
                            details["effectiveAdditionalPermissions"] =
                                grant.scope.additional_permissions();
                        }
                        authorized
                            .finish_shell_start(result, command_executor.as_ref(), queue)
                            .await
                    }
                    Err(error) => {
                        let mut result = error_result(format!("tool error: {error:#}"));
                        if error.is::<crate::runtime::sandbox::SandboxStartError>()
                            && let Some(note) =
                                authorized.sandbox_note(command_executor.as_ref()).take()
                        {
                            bash::attach_note(&mut result, note);
                        }
                        result
                    }
                },
            );
        }
        "ps" => {
            return Some(match run_ps(&call.input, command_executor.as_ref()) {
                Ok(result) => finalize_tool_result(result),
                Err(error) => error_result(format!("tool error: {error:#}")),
            });
        }
        "write_stdin" => {
            return Some(
                match run_write_stdin(
                    &call.input,
                    command_executor.as_ref(),
                    queue,
                    cancellation,
                    &authorized.output_steering,
                    &call.id,
                    emit_event,
                )
                .await
                {
                    Ok(mut result) => {
                        if let Some(session) = call.input["sessionId"]
                            .as_str()
                            .and_then(|id| authorized.shell_sessions.get(id))
                        {
                            bash::explain_exit(&mut result, &session.failure_note);
                        }
                        finalize_tool_result(result)
                    }
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "web_fetch" => Box::pin(web::fetch(&call.input, cancellation)).await,
        "web_search" => match authorized.web_search.as_ref() {
            Some(session) => Box::pin(web::search(&call.input, cancellation, session)).await,
            None => Err(anyhow::anyhow!(
                "web_search needs a session permission context"
            )),
        },
        "lsp" | "lsp_diagnostics" => {
            let Some(permissions) = authorized.language_server_permissions.as_deref() else {
                return Some(error_result(
                    "tool error: the language server tools need the permissions they were authorized under"
                        .to_owned(),
                ));
            };
            let gate = crate::runtime::lsp::StartGate::new(permissions, interaction);
            let result = if call.name == "lsp" {
                crate::runtime::lsp::execute_navigation(&call.input, workspace, cancellation, &gate)
                    .await
            } else {
                crate::runtime::lsp::execute_diagnostics(
                    &call.input,
                    workspace,
                    cancellation,
                    &gate,
                )
                .await
            };
            return Some(match result {
                Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
                Err(error) => authorized.file_error(error, root, workspace).await,
            });
        }
        "ask" => {
            return Some(
                match ask::run(
                    &call.input,
                    interaction,
                    authorized.host_task_checkout.is_some(),
                )
                .await
                {
                    Ok(result) => finalize_tool_result(result),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        name if name.starts_with("mcp__") => {
            return Some(finalize_tool_result(
                mcp.call_tool(name, &call.input, cancellation).await,
            ));
        }
        _ => return None,
    };
    Some(match result {
        Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
        Err(error) => authorized.file_error(error, root, workspace).await,
    })
}

/// Proof that a tool call passed the permission boundary.
///
/// Both dispatch entry points require this token before any tool can run.
pub(crate) struct AuthorizedCall {
    call: ToolCall,
    output_steering: SteeringSignal,
    boundary: Boundary,
    approval_lifetime: CancellationToken,
    host_task_checkout: Option<PathBuf>,
    additional_workspace_roots: Arc<[PathBuf]>,
    shell_sessions: crate::runtime::permissions::ShellSessionTracker,
    bash_sandbox_mode: crate::runtime::permissions::SandboxMode,
    bash_escalated: bool,
    scoped_grant: Option<Arc<crate::runtime::sandbox::resources::ScopedGrant>>,
    /// The permissions an `lsp` call was authorized under. The call itself
    /// only reads, but a language server it starts runs outside the shell
    /// sandbox, so starting one is decided where the server is chosen.
    language_server_permissions: Option<Box<SessionPermissions>>,
    /// The permissions a file tool was authorized under. They decide which
    /// other paths the error for a missing one may name, and whether the file
    /// that a path leads to may be used.
    file_permissions: Option<Box<SessionPermissions>>,
    web_search: Option<SearchSession>,
    action_review: ActionReview,
    proposal_permissions: Option<Box<SessionPermissions>>,
}

impl AuthorizedCall {
    fn new(call: &ToolCall, permissions: &SessionPermissions, boundary: Boundary) -> Self {
        let bash_escalated = !permissions.sandbox_active
            || sandbox_permissions(&call.input) == Some("require_escalated");
        Self {
            call: call.clone(),
            output_steering: SteeringSignal::default(),
            boundary,
            approval_lifetime: permissions.approval_lifetime.clone(),
            host_task_checkout: permissions.host_task_checkout.clone(),
            additional_workspace_roots: Arc::clone(&permissions.additional_workspace_roots),
            shell_sessions: permissions.shell_sessions.clone(),
            bash_sandbox_mode: permissions.effective_sandbox_mode(),
            bash_escalated,
            scoped_grant: None,
            language_server_permissions: matches!(call.name.as_str(), "lsp" | "lsp_diagnostics")
                .then(|| Box::new(permissions.clone())),
            file_permissions: matches!(
                call.name.as_str(),
                "read"
                    | "write"
                    | "edit"
                    | "ls"
                    | "grep"
                    | "find"
                    | "lsp"
                    | "lsp_diagnostics"
                    | "image_generate"
                    | APPLY_PATCH_TOOL_NAME
                    | INTEGRATE_APPROVAL_NAME
            )
            .then(|| Box::new(permissions.clone())),
            web_search: (call.name == "web_search").then(|| permissions.web_search.clone()),
            action_review: permissions.action_review.clone(),
            proposal_permissions: (call.name == crate::runtime::action_review::TOOL_NAME)
                .then(|| Box::new(permissions.clone())),
        }
    }

    /// Let direct shell calls end an output wait by handing off the running session.
    pub(crate) fn with_output_steering(mut self, steering: &SteeringSignal) -> Self {
        self.output_steering = steering.clone();
        self
    }

    pub(crate) fn with_action_review_origin(mut self, origin: Origin) -> Self {
        self.action_review = self.action_review.with_origin(origin);
        self
    }

    pub(crate) async fn observe_action(&self, cancellation: &CancellationToken) {
        self.action_review
            .preflight(&self.call, None, false, cancellation)
            .await;
    }

    async fn review_action(
        &self,
        workspace: &ToolWorkspace,
        background_subagents: Option<&BackgroundSubagentManager>,
        cancellation: &CancellationToken,
    ) -> std::result::Result<Option<PendingRead>, Box<ToolResult>> {
        if !self.action_review.enabled() {
            return Ok(None);
        }
        let root = workspace.action_review_root();
        let overlapping_delegation = if self.call.name == "agent"
            && let Ok(parsed) = parse_subagent_invocation(&self.call.input)
            && invocation_tasks(&parsed.invocation)
                .iter()
                .any(|task| !task.owns.is_empty())
        {
            let runs = background_subagents
                .map(BackgroundSubagentManager::runs)
                .unwrap_or_default();
            crate::runtime::subagent_request::invocation_owns_overlap_warning(
                &parsed.invocation,
                &runs,
                None,
            )
            .is_some()
        } else {
            false
        };
        let review = self
            .action_review
            .preflight(
                &self.call,
                root.as_deref(),
                overlapping_delegation,
                cancellation,
            )
            .await;
        if cancellation.is_cancelled() || self.approval_lifetime.is_cancelled() {
            return Err(Box::new(error_result(
                "Operation aborted before execution.".to_owned(),
            )));
        }
        if let Some(suggestion) = review.suggestion {
            let mut result = ToolResult::text(
                format!(
                    "Action review: {} The action was paused before execution. A repeat of this call can proceed through the normal permission checks.",
                    suggestion.reason,
                ),
                true,
            );
            result.details = Some(json!({"actionReview": suggestion}));
            return Err(Box::new(result));
        }
        Ok(review.read)
    }

    async fn explicit_action_review(
        &self,
        workspace: &ToolWorkspace,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        if !self.action_review.enabled() {
            return error_result("Action review is disabled.".to_owned());
        }
        let input = &self.call.input;
        let details = match input.get("tool") {
            None if input.get("arguments").is_none() => json!(self.action_review.recent()),
            Some(Value::String(name)) if valid_action_review_target(name) => {
                let arguments = input.get("arguments").cloned().unwrap_or_else(|| json!({}));
                if !arguments.is_object() {
                    return error_result("Action review arguments must be an object.".to_owned());
                }
                let proposal = ToolCall {
                    id: self.call.id.clone(),
                    name: name.clone(),
                    input: arguments,
                    arguments_error: None,
                };
                // Reviewing a proposal can identify a useful snapshot only if the
                // proposed tool would already have access without another approval.
                let root = workspace.action_review_root().filter(|root| {
                    self.proposal_permissions
                        .as_ref()
                        .is_some_and(|permissions| {
                            matches!(
                                authorize_without_wait(
                                    &proposal,
                                    root,
                                    permissions,
                                    &HashSet::new()
                                ),
                                Ok(Some(_))
                            )
                        })
                });
                let Some(record) = self
                    .action_review
                    .explicit(&proposal, root.as_deref(), cancellation)
                    .await
                else {
                    return error_result("Action review is busy or was cancelled.".to_owned());
                };
                json!(record)
            }
            _ => {
                return error_result(
                    "Supply a valid tool name and its proposed arguments.".to_owned(),
                );
            }
        };
        let mut result = ToolResult::text(details.to_string(), false);
        result.details = Some(json!({"actionReview": details}));
        finalize_tool_result(result)
    }

    /// How this call's command is confined, to explain a failure.
    fn sandbox_note(&self, executor: &dyn ToolCommandExecutor) -> FailureNote {
        if self.bash_escalated {
            return FailureNote::default();
        }
        FailureNote::new(crate::runtime::agent::sandbox_note(
            executor,
            self.scoped_grant.as_deref(),
        ))
    }

    /// Complete the result of a `bash` call whose command ran. A command that
    /// is still running keeps its confinement and its note for later reports.
    async fn finish_shell_start(
        &self,
        mut result: ToolResult,
        executor: &dyn ToolCommandExecutor,
        queue: Option<&AgentQueueHandle>,
    ) -> ToolResult {
        let failure_note = self.sandbox_note(executor);
        bash::explain_exit(&mut result, &failure_note);
        self.record_bash_session(&result, &failure_note);
        let expected_wait = bash::expected_wait(&self.call.input).ok().flatten();
        register_process_completion(&mut result, executor, queue, failure_note, expected_wait)
            .await;
        finalize_tool_result(result)
    }

    fn record_bash_session(&self, result: &ToolResult, failure_note: &FailureNote) {
        let Some(details) = result.details.as_ref() else {
            return;
        };
        if details["status"] != "running" {
            return;
        }
        let Some(session_id) = details["sessionId"].as_str() else {
            return;
        };
        self.shell_sessions.record(
            session_id,
            crate::runtime::permissions::ShellSessionConfinement {
                escalated: self.bash_escalated,
                sandbox_mode: self.bash_sandbox_mode,
                failure_note: failure_note.clone(),
            },
        );
    }

    pub(crate) fn call(&self) -> &ToolCall {
        &self.call
    }

    pub(crate) fn into_call(self) -> ToolCall {
        self.call
    }
}

fn sandbox_permissions(input: &Value) -> Option<&str> {
    input.get("sandboxPermissions").and_then(Value::as_str)
}

pub(crate) fn permission_mode_for(permissions: &SessionPermissions) -> PermissionMode {
    match permissions.effective_sandbox_mode() {
        crate::runtime::permissions::SandboxMode::ReadOnly => PermissionMode::ReadOnly,
        crate::runtime::permissions::SandboxMode::DangerFullAccess => PermissionMode::Allow,
        crate::runtime::permissions::SandboxMode::WorkspaceWrite => PermissionMode::Ask,
    }
}

fn session_permission_key(
    call: &ToolCall,
    root: &Path,
    permissions: &SessionPermissions,
    boundary: Boundary,
) -> String {
    let mut input = call.input.clone();
    if call.name == "workflow_directory"
        && let Some(args) = input.as_object_mut()
    {
        args.remove("agent");
    }
    if call.name == "bash"
        && let Some(args) = input.as_object_mut()
    {
        // These fields describe the requested approval but do not affect execution.
        args.remove("justification");
        args.remove("prefixRule");
        for field in [
            "desktopSessionId",
            "timeout",
            "yieldMs",
            "expectedMs",
            "tty",
        ] {
            if args.get(field).is_some_and(Value::is_null) {
                args.remove(field);
            }
        }
        if args
            .get("sandboxPermissions")
            .is_some_and(|value| value.is_null() || value == "use_default")
        {
            args.remove("sandboxPermissions");
        }
    }
    input.sort_all_objects();
    let grant_name = if crate::protocol::browser_use::canonical_tool_name(&call.name)
        == crate::protocol::browser_use::TOOL_NAME
    {
        crate::protocol::browser_use::LEGACY_TOOL_NAME
    } else {
        &call.name
    };
    grant_key("exact", grant_name, root, permissions, boundary, &input)
}

pub(crate) fn grant_key(
    kind: &str,
    tool: &str,
    root: &Path,
    permissions: &SessionPermissions,
    boundary: Boundary,
    scope: &impl serde::Serialize,
) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    // Keep full arguments out of the in-memory cache and encode the working
    // directory losslessly, including paths that are not UTF-8.
    let encoded = serde_json::to_vec(&(
        tool,
        root.as_os_str().as_encoded_bytes(),
        permissions.effective_axes(),
        permissions.plan.is_active(),
        permissions.sandbox_active,
        boundary,
        scope,
    ))
    .expect("approval scope can be encoded as JSON");
    let mut key = format!("{kind}:");
    for byte in Sha256::digest(encoded).iter() {
        write!(key, "{byte:02x}").expect("write approval key");
    }
    key
}

fn is_mcp_resource_tool(name: &str) -> bool {
    matches!(
        name,
        "list_mcp_resources" | "list_mcp_resource_templates" | "read_mcp_resource"
    )
}

async fn execute_mcp_resource_tool(
    name: &str,
    input: &Value,
    mcp: &McpClientManager,
    cancellation: &CancellationToken,
    include_structured_result: bool,
) -> ToolResult {
    let result = match name {
        "list_mcp_resources" => {
            let server = match optional_string_arg(input, "server") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            let cursor = match optional_string_arg(input, "cursor") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            mcp.list_resources(server, cursor, cancellation).await
        }
        "list_mcp_resource_templates" => {
            let server = match optional_string_arg(input, "server") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            let cursor = match optional_string_arg(input, "cursor") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            mcp.list_resource_templates(server, cursor, cancellation)
                .await
        }
        "read_mcp_resource" => {
            let server = match string_arg(input, "server") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            let uri = match string_arg(input, "uri") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            match mcp.read_resource(server, uri, cancellation).await {
                Ok(result) => {
                    return mcp_resource_read_result(
                        server,
                        uri,
                        result,
                        include_structured_result,
                    )
                    .await;
                }
                Err(error) => Err(error),
            }
        }
        _ => return error_result(format!("tool error: unknown MCP resource tool {name:?}")),
    };

    match result {
        Ok(value) => {
            let content =
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            ToolResult {
                content,
                is_error: false,
                content_blocks: Vec::new(),
                details: include_structured_result.then(|| json!({"mcpResourceResult": value})),
                usage: None,
                ordered_content: None,
                codemode_value: None,
            }
        }
        Err(error) => error_result(format!("MCP resource request failed: {error:#}")),
    }
}

async fn mcp_resource_read_result(
    server: &str,
    uri: &str,
    result: Value,
    include_structured_result: bool,
) -> ToolResult {
    let Some(contents) = result.get("contents").and_then(Value::as_array) else {
        return error_result("MCP resources/read result has no contents array".to_owned());
    };

    let mut blocks = Vec::with_capacity(contents.len());
    for resource in contents {
        if resource.get("text").is_some() {
            blocks.push(json!({"type": "resource", "resource": resource}));
            continue;
        }
        let mime_type = resource
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream");
        if mime_type.starts_with("image/") || crate::runtime::mcp::mcp_is_text_mime_type(mime_type)
        {
            blocks.push(json!({"type": "resource", "resource": resource}));
            continue;
        }

        let Some(encoded) = resource.get("blob").and_then(Value::as_str) else {
            blocks.push(json!({"type": "resource", "resource": resource}));
            continue;
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let bytes = match STANDARD.decode(encoded) {
            Ok(bytes) => bytes,
            Err(error) => {
                return error_result(format!(
                    "MCP resource {uri:?} from server {server:?} contains invalid base64 data: {error}"
                ));
            }
        };
        let mut file = match TempFileBuilder::new()
            .prefix("vanora-mcp-resource-")
            .tempfile()
        {
            Ok(file) => file,
            Err(error) => {
                return error_result(format!("could not save MCP binary resource: {error}"));
            }
        };
        if let Err(error) = file.as_file_mut().write_all(&bytes) {
            return error_result(format!("could not save MCP binary resource: {error}"));
        }
        let path = match file.keep() {
            Ok((file, path)) => {
                drop(file);
                path
            }
            Err(error) => {
                return error_result(format!(
                    "could not retain MCP binary resource: {}",
                    error.error
                ));
            }
        };
        let resource_uri = resource.get("uri").and_then(Value::as_str).unwrap_or(uri);
        blocks.push(json!({
            "type": "text",
            "text": format!(
                "[binary resource {resource_uri} ({mime_type}) saved to {}]",
                path.display()
            )
        }));
    }

    let converted = crate::runtime::mcp::mcp_result_content(&json!({"content": blocks})).await;
    let content =
        if converted.content.is_empty() || converted.content == "MCP tool returned no content" {
            format!("Read resource {uri:?} from MCP server {server:?}.")
        } else {
            format!(
                "Read resource {uri:?} from MCP server {server:?}:\n{}",
                converted.content
            )
        };
    ToolResult {
        content,
        is_error: converted.is_error,
        content_blocks: converted.content_blocks,
        details: include_structured_result.then(|| {
            json!({
                "mcpResourceResult": {
                    "server": server,
                    "uri": uri,
                    "contents": contents
                }
            })
        }),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

fn optional_string_arg<'a>(input: &'a Value, name: &str) -> Result<Option<&'a str>> {
    match input.get(name) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => bail!("tool field {name:?} must be a string"),
    }
}

pub(crate) type SubagentStartObserver = Arc<dyn Fn(&str) + Send + Sync>;

/// What a child agent inherits from the session that starts it.
///
/// The axes travel with the rules so a child cannot end up with the parent's
/// sandbox but somebody else's policy.
#[derive(Clone)]
pub(crate) struct ChildPermission {
    axes: crate::runtime::permissions::PermissionAxes,
    rules: PermissionRules,
    mcp_origins: crate::runtime::permissions::McpOrigins,
    requestable_sandbox: Option<Arc<crate::runtime::sandbox::resources::SandboxAuthority>>,
    approval_lifetime: CancellationToken,
    web_search: SearchSession,
    action_review: ActionReview,
    multi_user_privacy: bool,
    read_only_subagents_only: bool,
    pub(crate) workflow: Option<crate::runtime::subagent_runtime::WorkflowSubagents>,
    pub(crate) on_task_started: Option<SubagentStartObserver>,
}

impl ChildPermission {
    pub(crate) fn inherit(permissions: &SessionPermissions) -> Self {
        Self::inherit_for_mode(
            permissions,
            crate::runtime::multi_user::SuperAgentTurnMode::SingleUser,
        )
    }

    pub(crate) fn inherit_for_mode(
        permissions: &SessionPermissions,
        mode: crate::runtime::multi_user::SuperAgentTurnMode,
    ) -> Self {
        let requests = permissions.requestable();
        Self {
            axes: permissions.effective_axes(),
            rules: permissions.rules.clone(),
            mcp_origins: permissions.mcp_origins.clone(),
            requestable_sandbox: permissions
                .sandbox_authority
                .clone()
                .filter(|_| requests.read_roots || requests.write_roots || requests.domains),
            approval_lifetime: permissions.approval_lifetime.clone(),
            web_search: permissions.web_search.clone(),
            action_review: permissions.action_review.with_origin(Origin::Subagent),
            multi_user_privacy: permissions.protects_host_secrets(),
            read_only_subagents_only: matches!(
                mode,
                crate::runtime::multi_user::SuperAgentTurnMode::Advise
            ),
            workflow: None,
            on_task_started: None,
        }
    }
}

fn subagent_config_with_mcp<'a>(
    config: &'a SubagentConfig,
    mcp: &McpClientManager,
) -> std::borrow::Cow<'a, SubagentConfig> {
    if config.mcp.is_none() && (!mcp.definitions().is_empty() || mcp.has_live_connections()) {
        let mut cloned = config.clone();
        cloned.mcp = Some(mcp.clone());
        std::borrow::Cow::Owned(cloned)
    } else {
        std::borrow::Cow::Borrowed(config)
    }
}

/// Saved progress used when resuming a stopped, interrupted, failed, or
/// completed subagent run under its original `task_id`.
#[derive(Clone, Debug)]
pub(super) struct SubagentResumePlan {
    pub shared_worktree_container: Option<PathBuf>,
    pub step_snapshots: Vec<crate::runtime::subagent_runtime::SubagentStepSnapshot>,
    pub steps: Vec<crate::runtime::subagent_runtime::SubagentStepCheckpoint>,
    pub follow_up_task: Option<String>,
}

impl SubagentResumePlan {
    fn from_checkpoint(
        checkpoint: crate::runtime::subagent_runtime::SubagentRunCheckpoint,
        follow_up_task: Option<String>,
    ) -> Self {
        Self {
            shared_worktree_container: checkpoint.shared_worktree_container,
            step_snapshots: checkpoint.step_snapshots,
            steps: checkpoint.steps,
            follow_up_task,
        }
    }

    pub(super) fn completed_step(&self, index: usize) -> Option<(String, Option<Value>)> {
        let step = self.step_snapshots.get(index)?;
        if step.status != crate::runtime::subagent_runtime::SubagentStepStatus::Completed {
            return None;
        }
        let saved = self.steps.get(index);
        let output = saved
            .and_then(|saved| saved.completed_output.clone())
            .or_else(|| step.output.clone())
            .unwrap_or_default();
        let value = saved
            .and_then(|saved| saved.completed_value.clone())
            .or_else(|| step.value.clone());
        Some((output, value))
    }

    pub(super) fn step_checkpoint(
        &self,
        index: usize,
    ) -> Option<&crate::runtime::subagent_runtime::SubagentStepCheckpoint> {
        self.steps.get(index)
    }

    pub(super) fn prompt_override(&self, index: usize) -> Option<String> {
        let has_messages = self
            .steps
            .get(index)
            .is_some_and(|saved| !saved.messages.is_empty());
        self.follow_up_task.clone().or_else(|| has_messages.then(|| {
            "Execution was interrupted. Continue your assigned task from your current progress and workspace state without repeating completed work.".to_owned()
        }))
    }

    /// Whether no step besides `selected` still has work to do. The steps of a
    /// chain share a checkout, so one that has not completed still needs it.
    fn other_steps_completed(&self, selected: usize) -> bool {
        self.step_snapshots.iter().enumerate().all(|(index, step)| {
            index == selected
                || step.status == crate::runtime::subagent_runtime::SubagentStepStatus::Completed
        })
    }

    pub(super) fn selection(&self, run: Option<&RunHandle>) -> Option<(usize, String)> {
        let index = run?.selected_child()?;
        let previous = index
            .checked_sub(1)
            .and_then(|previous| {
                self.completed_step(previous)
                    .map(|(output, _)| output)
                    .or_else(|| {
                        let step = self.step_snapshots.get(previous)?;
                        let error = step
                            .error
                            .as_deref()
                            .unwrap_or_else(|| step.status.as_str());
                        Some(format!("Subagent {} failed: {error}", step.agent))
                    })
            })
            .unwrap_or_default();
        Some((index, previous))
    }
}

fn parse_subagent_resume(
    input: &Value,
) -> Result<(
    String,
    Option<String>,
    crate::runtime::subagents::AgentScope,
)> {
    let object = input
        .as_object()
        .context("subagent resume invocation must be a JSON object")?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "resume" | "task" | "background" | "agentScope"
        ) {
            bail!("field {key:?} cannot be combined with `resume`");
        }
    }
    let task_id = object
        .get("resume")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .context("`resume` must be a non-empty subagent or dispatch reference")?
        .to_owned();
    let follow_up_task = match object.get("task") {
        None => None,
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        Some(_) => bail!("optional `task` on resume must be a non-empty string"),
    };
    let agent_scope = match object.get("agentScope") {
        None => crate::runtime::subagents::AgentScope::Both,
        Some(Value::String(scope)) => match scope.as_str() {
            "user" => crate::runtime::subagents::AgentScope::User,
            "project" => crate::runtime::subagents::AgentScope::Project,
            "both" => crate::runtime::subagents::AgentScope::Both,
            other => bail!("unsupported agentScope {other:?}"),
        },
        Some(_) => bail!("`agentScope` must be a string"),
    };
    Ok((task_id, follow_up_task, agent_scope))
}

/// A child's permissions: the parent's axes and rules, with `sandbox_active`
/// taken from the executor that will actually run the child's commands.
fn child_session_permissions(
    permission: &ChildPermission,
    command_executor: &dyn ToolCommandExecutor,
) -> SessionPermissions {
    let mut child = SessionPermissions::from_axes(
        permission.axes,
        permission.rules.clone(),
        command_executor.confinement().is_sandboxed(),
    );
    child.sandbox_refusal = command_executor.sandbox_refusal().map(str::to_owned);
    child.mcp_origins = permission.mcp_origins.clone();
    child.approval_lifetime = permission.approval_lifetime.clone();
    child.web_search = permission.web_search.child();
    child.action_review = permission.action_review.clone();
    child.multi_user_privacy = permission.multi_user_privacy;
    child
}

#[derive(Default)]
struct SubagentToolMetadata {
    task_id: Option<String>,
    completion_notification: bool,
    value: Option<Value>,
    snapshot: Option<BackgroundSubagentSnapshot>,
}

#[allow(clippy::too_many_arguments)]
async fn run_subagents(
    input: &Value,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permission: ChildPermission,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    queue: Option<&AgentQueueHandle>,
    cancellation: &CancellationToken,
    metadata: &mut SubagentToolMetadata,
) -> Result<(String, bool)> {
    if permission.approval_lifetime.is_cancelled() {
        bail!("the session's permission settings changed");
    }
    let action = input.get("action").and_then(Value::as_str);
    match action {
        Some("list") => return list_subagents(input, config),
        Some("workspaces") => {
            let managed_root = config
                .worktree_directory()
                .context("subagent isolation requires a configured Vanora data directory")?;
            let listing = tokio::task::spawn_blocking(move || {
                crate::runtime::subagent_workspace::list_managed_workspaces(&managed_root)
            })
            .await?;
            return Ok((listing, false));
        }
        Some("status") => {
            validate_background_control_input(input, "status")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let task_id = background_task_id(input)?;
            let snapshot = manager.snapshot(task_id)?;
            ensure_subagent_belongs_to_session(
                task_id,
                snapshot.parent_session_id.as_deref(),
                config.request_options.session_id.as_deref(),
            )?;
            return Ok((format_background_snapshot(&snapshot, false), false));
        }
        Some("cancel") => {
            validate_background_control_input(input, "cancel")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let task_id = background_task_id(input)?;
            let existing = manager.snapshot(task_id)?;
            ensure_subagent_belongs_to_session(
                task_id,
                existing.parent_session_id.as_deref(),
                config.request_options.session_id.as_deref(),
            )?;
            let snapshot = manager.cancel(task_id)?;
            let content = if snapshot.status == BackgroundSubagentStatus::Cancelling {
                format!(
                    "Cancellation requested for background subagent task {}.",
                    snapshot.task_id
                )
            } else {
                format_background_snapshot(&snapshot, false)
            };
            return Ok((content, false));
        }
        Some("message") => {
            validate_background_control_input(input, "message")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let task_id = background_task_id(input)?;
            let existing = manager.snapshot(task_id)?;
            ensure_subagent_belongs_to_session(
                task_id,
                existing.parent_session_id.as_deref(),
                config.request_options.session_id.as_deref(),
            )?;
            let message = input
                .get("message")
                .and_then(Value::as_str)
                .context("subagent message action requires a non-empty message")?;
            let behavior = background_message_behavior(input)?;
            let outcome = manager.message(task_id, message, behavior)?;
            return Ok((
                format_background_message_outcome(task_id, behavior, outcome),
                outcome != BackgroundSubagentMessageOutcome::Accepted,
            ));
        }
        Some("wait") => bail!("Explicit waiting for a subagent is disabled"),
        Some("result") => {
            validate_background_control_input(input, "result")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let task_id = background_task_id(input)?;
            let existing = manager.snapshot(task_id)?;
            ensure_subagent_belongs_to_session(
                task_id,
                existing.parent_session_id.as_deref(),
                config.request_options.session_id.as_deref(),
            )?;
            let timeout_ms = input
                .get("timeoutMs")
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|timeout| {
                            *timeout <= MAX_BACKGROUND_SUBAGENT_WAIT.as_millis() as u64
                        })
                        .context("subagent wait timeoutMs must be an integer from 0 to 30000")
                })
                .transpose()?
                .unwrap_or_default()
                .min(1_000);
            let snapshot = if timeout_ms == 0 {
                existing
            } else {
                match manager
                    .wait(
                        task_id,
                        cancellation,
                        Some(Duration::from_millis(timeout_ms)),
                    )
                    .await?
                {
                    Some(snapshot) => snapshot,
                    None => manager.snapshot(task_id)?,
                }
            };
            let is_error = matches!(
                snapshot.status,
                BackgroundSubagentStatus::Failed
                    | BackgroundSubagentStatus::Cancelled
                    | BackgroundSubagentStatus::Interrupted
            );
            let content = format_background_snapshot(&snapshot, true);
            metadata.task_id = Some(snapshot.task_id.clone());
            metadata.snapshot = Some(snapshot);
            return Ok((content, is_error));
        }
        Some("dispatch" | "start" | "recover") | None => {}
        Some(other) => bail!("unknown subagent action {other:?}"),
    }

    let model_override = match input.get("model") {
        None | Some(Value::Null) => None,
        Some(Value::String(model)) if !model.trim().is_empty() => Some(model.trim().to_owned()),
        Some(Value::String(_)) => bail!("subagent model must not be empty"),
        Some(_) => bail!("subagent model must be a string"),
    };
    let mut invocation_input = input.clone();
    let fields = invocation_input
        .as_object_mut()
        .context("subagent invocation must be a JSON object")?;
    fields.remove("action");
    // The selector applies to one launch and is not part of the saved invocation shape.
    fields.remove("model");
    let mut resume_saved_models: Option<Vec<(Option<String>, Option<String>)>> = None;
    let (mut parsed, resume_request) = if invocation_input.get("resume").is_some() {
        if model_override.is_some() {
            bail!("a resumed subagent keeps its saved model");
        }
        let (resume_task_id, follow_up_task, agent_scope) =
            parse_subagent_resume(&invocation_input)?;
        let manager =
            background_subagents.context("subagent resume requires an active subagent manager")?;
        let (prior_snapshot, checkpoint) = manager.inspect_for_resume(
            &resume_task_id,
            config.request_options.session_id.as_deref(),
        )?;
        if prior_snapshot.status == BackgroundSubagentStatus::Completed && follow_up_task.is_none()
        {
            bail!(
                "subagent {resume_task_id:?} already completed; provide a new task to continue it"
            );
        }
        let reopen_completed = prior_snapshot.status == BackgroundSubagentStatus::Completed;
        resume_saved_models = Some(
            checkpoint
                .tasks
                .iter()
                .map(|task| (task.model.clone(), task.model_source.clone()))
                .collect(),
        );
        let parsed = crate::runtime::subagent_request::ParsedSubagentInvocation {
            invocation: checkpoint.invocation(),
            agent_scope,
        };
        (
            parsed,
            Some((resume_task_id, follow_up_task, reopen_completed)),
        )
    } else {
        (parse_subagent_invocation(&invocation_input)?, None)
    };
    let (definitions, project_agent_names) = discover_agent_catalog_with_extras(
        &config.agent_user_dir,
        &config.agent_project_dir,
        parsed.agent_scope,
        &config.plugin_subagent_paths,
    )?;
    // Revoking workspace trust empties the project directory in the session
    // configuration. Drop project-role grants so restoring trust later cannot
    // silently reuse an old approval. When project roles are in scope, also
    // drop grants for definitions that changed or disappeared.
    if config.agent_project_dir.as_os_str().is_empty() {
        session_allowed_tools.retain(|grant| !grant.starts_with(PROJECT_SUBAGENT_GRANT_PREFIX));
    } else if matches!(
        parsed.agent_scope,
        crate::runtime::AgentScope::Project | crate::runtime::AgentScope::Both
    ) {
        let valid_grants = project_agent_names
            .iter()
            .filter_map(|id| definitions.get(id))
            .map(project_subagent_grant_key)
            .collect::<HashSet<_>>();
        session_allowed_tools.retain(|grant| {
            !grant.starts_with(PROJECT_SUBAGENT_GRANT_PREFIX) || valid_grants.contains(grant)
        });
    }
    let target = resume_request
        .as_ref()
        .map(|(reference, _, _)| subagent_target(reference))
        .transpose()?;
    let selected = target.and_then(|(_, child)| child);
    // Apply one-shot launch or resumed saved models to each task rather than mutating
    // the shared role map, so sibling tasks sharing a role (such as `general`) can
    // target distinct models without clobbering each other.
    {
        let mut all_tasks = invocation_tasks_mut(&mut parsed.invocation);
        let executable_mut: &mut [&mut SubagentTask] = if let Some(index) = selected {
            let task = all_tasks
                .get_mut(index)
                .context("saved dispatch has no matching subagent")?;
            std::slice::from_mut(task)
        } else {
            all_tasks.as_mut_slice()
        };
        if let Some(model) = &model_override {
            for task in executable_mut.iter_mut() {
                if task.model.is_none() {
                    task.model = Some(model.clone());
                }
            }
        }
        if let Some(saved_models) = &resume_saved_models {
            // A resumed run keeps the model recorded for each saved task, including
            // a one-shot launch override that is not part of the saved invocation.
            for (position, task) in executable_mut.iter_mut().enumerate() {
                let index = selected.unwrap_or(position);
                let Some((Some(model), _source)) = saved_models.get(index) else {
                    continue;
                };
                task.model = Some(model.clone());
            }
        }
    }
    let tasks = invocation_tasks(&parsed.invocation);
    let executable = if let Some(index) = selected {
        std::slice::from_ref(
            tasks
                .get(index)
                .context("saved dispatch has no matching subagent")?,
        )
    } else {
        &tasks
    };
    for task in executable {
        if !definitions.contains_key(&task.agent) {
            if parsed.agent_scope == crate::runtime::AgentScope::User
                && !config.agent_project_dir.as_os_str().is_empty()
                && let Ok((project_definitions, _)) = discover_agent_catalog_with_extras(
                    &config.agent_user_dir,
                    &config.agent_project_dir,
                    crate::runtime::AgentScope::Project,
                    &config.plugin_subagent_paths,
                )
                && project_definitions.contains_key(&task.agent)
            {
                bail!(
                    "subagent {:?} was not found in the selected {:?} agent scope (it is defined in the project scope; pass `agentScope: \"both\"` or `\"project\"`)",
                    task.agent,
                    parsed.agent_scope
                );
            }
            bail!(
                "subagent {:?} was not found in the selected {:?} agent scope",
                task.agent,
                parsed.agent_scope
            );
        }
    }
    for task in executable {
        let definition =
            resolve_task_definition(&definitions, task).expect("task definitions were validated");
        let resolved = config.resolve_subagent_model(&definition);
        config.validate_subagent_model(&resolved).with_context(|| {
            format!(
                "subagent {:?} model {:?} ({}) is unavailable",
                task.agent,
                resolved.model,
                resolved.source.label()
            )
        })?;
    }

    for task in executable {
        if let Some(definition) = resolve_task_definition(&definitions, task) {
            crate::runtime::subagents::validate_definition_for_dispatch(&definition)?;
            if let Some(required_isolation) = definition.isolation {
                let expected = match required_isolation {
                    crate::runtime::SubagentIsolation::None => {
                        crate::runtime::SubagentExecutionMode::Direct
                    }
                    crate::runtime::SubagentIsolation::Worktree => {
                        crate::runtime::SubagentExecutionMode::Worktree
                    }
                };
                if task.isolation != expected {
                    let expected_label = match expected {
                        crate::runtime::SubagentExecutionMode::Direct => "direct",
                        crate::runtime::SubagentExecutionMode::Worktree => "worktree",
                    };
                    let actual_label = match task.isolation {
                        crate::runtime::SubagentExecutionMode::Direct => "direct",
                        crate::runtime::SubagentExecutionMode::Worktree => "worktree",
                    };
                    bail!(
                        "subagent {:?} requires isolation {:?}, but task requested {:?}",
                        task.agent,
                        expected_label,
                        actual_label
                    );
                }
            }
        }
    }
    let requested_project_agents = executable
        .iter()
        .filter(|task| project_agent_names.contains(&task.agent))
        .map(|task| task.agent.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let recovering = action == Some("recover");
    if !requested_project_agents.is_empty() {
        if recovering {
            bail!("project role requires confirmation");
        }
        confirm_project_agents(
            &requested_project_agents,
            &definitions,
            input,
            &permission,
            interaction,
            session_allowed_tools,
            cancellation,
        )
        .await?;
    }

    if cancellation.is_cancelled() {
        bail!("subagent invocation was cancelled before launch");
    }
    let running_runs = background_subagents
        .map(BackgroundSubagentManager::runs)
        .unwrap_or_default();
    let excluded_task_id = target.map(|(dispatch, _)| dispatch);
    let owns_warning = crate::runtime::subagent_request::invocation_owns_overlap_warning(
        &parsed.invocation,
        &running_runs,
        excluded_task_id,
    );
    let task_count = executable.len();
    if recovering && owns_warning.is_some() {
        bail!("check overlapping paths");
    }
    // A parent turn releases its tool call at registration. Nested starts can
    // wait for a result within their workflow or plugin operation.
    let detached = match action {
        Some("dispatch" | "recover") => true,
        Some("start") => input["background"].as_bool().unwrap_or(true),
        _ => false,
    };
    if detached {
        let manager = background_subagents
            .context("background subagent lifecycle is unavailable in this agent")?;
        // Read the private origin before the client moves into the dispatch
        // closures. Only an isolated prompt stamps one, from its envelope.
        let completion_origin = interaction
            .and_then(InteractionClient::submission_ref)
            .map(str::to_owned);
        let interaction = interaction.map(InteractionClient::for_background);
        let sender = queue.and_then(AgentQueueHandle::background_sender);
        // The session has to tell the parent how the run ended, even if it
        // closes first. A completion that belongs to one participant's prompt
        // is not repeated to the whole room, and a workflow collects its own.
        let report_due = if sender.is_some() {
            completion_origin.is_none()
        } else {
            permission.workflow.is_none() && manager.completion_wait().is_some()
        };
        let child_permissions = child_session_permissions(&permission, command_executor.as_ref());
        let exclusive = recovering
            && executable.iter().any(|task| {
                task.isolation == crate::runtime::subagent_request::SubagentExecutionMode::Direct
                    && !subagent_is_read_only(
                        &definitions[&task.agent],
                        &child_permissions,
                        command_executor.as_ref(),
                    )
                    .unwrap_or(false)
            });
        let invocation = parsed.invocation;
        let config_for_job = config.clone();
        let root = root.to_path_buf();
        let workspace = workspace.clone();
        let command_executor = Arc::clone(command_executor);
        let child_manager = manager.clone();
        let mut grants = session_allowed_tools.clone();
        let workflow = permission.workflow.clone();
        let on_task_started = permission.on_task_started.clone();
        let (task_id, verb) =
            if let Some((resume_task_id, follow_up_task, reopen_completed)) = resume_request {
                let task_id = manager.resume_owned(
                    &resume_task_id,
                    reopen_completed,
                    exclusive,
                    workflow.as_ref(),
                    move |context, checkpoint| async move {
                        let (task_cancellation, inbox, run) = context.into_parts();
                        let resume_plan =
                            SubagentResumePlan::from_checkpoint(checkpoint, follow_up_task);
                        let (output, is_error, _) = Box::pin(dispatch_subagent_work(
                            invocation,
                            definitions,
                            root,
                            workspace,
                            command_executor,
                            config_for_job,
                            permission,
                            interaction,
                            &mut grants,
                            task_cancellation,
                            Some(&inbox),
                            Some(&child_manager),
                            Some(run),
                            Some(&resume_plan),
                        ))
                        .await?;
                        Ok(BackgroundSubagentResult {
                            output: limit_output(output),
                            is_error,
                        })
                    },
                )?;
                if report_due {
                    manager.expect_report(&task_id);
                }
                (task_id, "Resumed")
            } else {
                let mut start = subagent_start(
                    &invocation,
                    &invocation_tasks(&invocation),
                    &definitions,
                    config,
                );
                start.report_due = report_due;
                let task_id =
                    manager.start_owned(start, workflow.as_ref(), move |context| async move {
                        let (task_cancellation, inbox, run) = context.into_parts();
                        let (output, is_error, _) = Box::pin(dispatch_subagent_work(
                            invocation,
                            definitions,
                            root,
                            workspace,
                            command_executor,
                            config_for_job,
                            permission,
                            interaction,
                            &mut grants,
                            task_cancellation,
                            Some(&inbox),
                            Some(&child_manager),
                            Some(run),
                            None,
                        ))
                        .await?;
                        Ok(BackgroundSubagentResult {
                            output: limit_output(output),
                            is_error,
                        })
                    })?;
                (task_id, "Started")
            };
        if let Some(observer) = &on_task_started {
            observer(&task_id);
        }
        metadata.task_id = Some(task_id.clone());
        let watch_state = if let Some(target) = sender {
            if completion_origin.is_none()
                && let Some(limit) = config.lifecycle.stall_notice()
            {
                let notice =
                    subagent_follow_up::stall_notice(manager.subscribe(), task_id.clone(), limit);
                target
                    .clone()
                    .watch(async move { notice.await.map(BackgroundInput::Notification) });
            }
            let completion = subagent_completion(manager.subscribe(), task_id.clone());
            Some(target.watch(async move {
                let text = completion.await?;
                Some(match completion_origin {
                    Some(submission_ref) => BackgroundInput::SubagentCompleted {
                        text,
                        submission_ref,
                    },
                    None => BackgroundInput::Notification(text),
                })
            }))
        } else {
            None
        };
        let mut content = if watch_state == Some(true) {
            metadata.completion_notification = true;
            format!(
                "{verb} background subagent task {task_id} ({task_count} task(s)). Use send_message for input or task_stop to cancel. {BACKGROUND_COMPLETION_GUIDANCE}"
            )
        } else {
            let mut content = format!(
                "{verb} background subagent task {task_id} ({task_count} task(s)). The taskId identifies this run for task_get (progress and result), send_message (input) and task_stop (cancellation)."
            );
            if watch_state.is_none() && report_due {
                content.push_str(
                    " This run waits for it before it ends, and then reports the result.",
                );
            }
            content
        };
        if let Some(warning) = &owns_warning {
            content.push_str("\n\n");
            content.push_str(warning);
        }
        return Ok((content, false));
    }

    // A foreground run is registered too, so frontends can follow, steer and
    // stop it while the turn waits on it. Its cancellation follows the turn's,
    // and stopping it from a frontend ends only the run.
    let (registration, resume_plan) =
        if let Some((resume_task_id, follow_up_task, reopen_completed)) = resume_request {
            let manager = background_subagents
                .context("subagent resume requires an active subagent manager")?;
            let mut captured_checkpoint = None;
            let mut begin = || {
                let (registration, checkpoint) = manager.begin_resumed_foreground_run(
                    &resume_task_id,
                    reopen_completed,
                    cancellation,
                )?;
                captured_checkpoint = Some(checkpoint);
                Ok(registration)
            };
            let registration = match &permission.workflow {
                Some(workflow) => workflow.register(begin)?,
                None => begin()?,
            };
            let checkpoint = captured_checkpoint.expect("resumed foreground checkpoint");
            (
                Some(registration),
                Some(SubagentResumePlan::from_checkpoint(
                    checkpoint,
                    follow_up_task,
                )),
            )
        } else {
            let registration = background_subagents
                .map(|manager| {
                    let start = subagent_start(&parsed.invocation, &tasks, &definitions, config);
                    let begin = || manager.begin_foreground_run(start, cancellation);
                    match &permission.workflow {
                        Some(workflow) => workflow.register(begin),
                        None => begin(),
                    }
                })
                .transpose()?;
            (registration, None)
        };
    let registration = if let Some(mut registration) = registration {
        Some(
            tokio::task::spawn_blocking(move || {
                registration.persist_start();
                registration
            })
            .await?,
        )
    } else {
        None
    };
    let run_cancellation = registration.as_ref().map_or_else(
        || cancellation.clone(),
        |registration| registration.cancellation.clone(),
    );
    let run = registration
        .as_ref()
        .map(|registration| registration.run.clone());
    let inbox = registration
        .as_ref()
        .map(|registration| registration.inbox.clone());
    metadata.task_id = run.as_ref().map(RunHandle::reference);
    if let (Some(observer), Some(task_id)) =
        (&permission.on_task_started, metadata.task_id.as_deref())
    {
        observer(task_id);
    }
    // Poll a foreground child on its own task, so its agent loop never nests
    // inside the parent's polling stack. Dropping the parent aborts the job.
    let root = root.to_path_buf();
    let workspace = workspace.clone();
    let command_executor = Arc::clone(command_executor);
    let config = config.clone();
    let interaction = interaction.cloned();
    let mut grants = session_allowed_tools.clone();
    let cancellation = run_cancellation.clone();
    let manager = background_subagents.cloned();
    let mut job = tokio::task::JoinSet::new();
    job.spawn(async move {
        let result = dispatch_subagent_work(
            parsed.invocation,
            definitions,
            root,
            workspace,
            command_executor,
            config,
            permission,
            interaction,
            &mut grants,
            cancellation,
            inbox.as_ref(),
            manager.as_ref(),
            run,
            resume_plan.as_ref(),
        )
        .await;
        (result, grants)
    });
    let result = match job.join_next().await.expect("one foreground dispatch") {
        Ok((result, grants)) => {
            *session_allowed_tools = grants;
            result
        }
        Err(error) => Err(error.into()),
    };
    let (settled, was_cancelled) = if let Some(registration) = &registration {
        let run = registration.run.clone();
        let cancellation = run_cancellation.clone();
        let (status, output, error) = match &result {
            Ok((output, any_error, _)) => (
                if *any_error {
                    BackgroundSubagentStatus::Failed
                } else {
                    BackgroundSubagentStatus::Completed
                },
                Some(output.clone()),
                if *any_error {
                    Some("one or more subagent tasks failed".to_owned())
                } else {
                    None
                },
            ),
            Err(error) => (
                BackgroundSubagentStatus::Failed,
                None,
                Some(format!("{error:#}")),
            ),
        };
        let (snapshot, cancelled) = tokio::task::spawn_blocking(move || {
            let cancelled = cancellation.is_cancelled();
            let status = if cancelled {
                BackgroundSubagentStatus::Cancelled
            } else {
                status
            };
            (run.settle(status, output, error), cancelled)
        })
        .await?;
        // The run is over; this also ends the task that forwarded the turn's
        // cancellation to it.
        run_cancellation.cancel();
        (Some(snapshot), cancelled)
    } else {
        (None, false)
    };
    if was_cancelled && let Some(snapshot) = &settled {
        let task_id = snapshot.task_id.clone();
        metadata.task_id = Some(task_id.clone());
        metadata.snapshot = Some(snapshot.clone());
        return Ok((
            format!(
                "Subagent task {task_id} was cancelled before completion. The agent tool accepts `resume: \"{task_id}\"` for its saved conversation and worktree.\n\n{}",
                format_background_snapshot(snapshot, true)
            ),
            true,
        ));
    }
    let (mut output, any_error, value) = result?;
    if let Some(snapshot) = &settled
        && snapshot.kind != BackgroundSubagentKind::Single
    {
        output = format_background_snapshot(snapshot, true);
    }
    metadata.snapshot = settled;
    metadata.value = value;
    if let Some(warning) = &owns_warning {
        output.push_str("\n\n");
        output.push_str(warning);
    }
    Ok((output, any_error))
}

#[allow(clippy::too_many_arguments)]
async fn run_task_tool(
    action: &str,
    input: &Value,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permission: ChildPermission,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    queue: Option<&AgentQueueHandle>,
    cancellation: &CancellationToken,
) -> Result<ToolResult> {
    let mut input = input.clone();
    if let Some(object) = input.as_object_mut() {
        object.insert("action".to_owned(), json!(action));
    }
    let mut metadata = SubagentToolMetadata::default();
    let (content, is_error) = run_subagents(
        &input,
        root,
        workspace,
        command_executor,
        permission,
        interaction,
        session_allowed_tools,
        config,
        background_subagents,
        queue,
        cancellation,
        &mut metadata,
    )
    .await?;
    let mut result = ToolResult::text(content, is_error);
    result.codemode_value = metadata.value;
    if let Some(task_id) = metadata.task_id {
        result.details = Some(json!({"taskId": task_id}));
    }
    if metadata.completion_notification {
        result.details.get_or_insert_with(|| json!({}))["completionNotification"] = json!(true);
    }
    if let Some(snapshot) = metadata.snapshot {
        let details = result.details.get_or_insert_with(|| json!({}));
        details["status"] = json!(snapshot.status);
        details["steps"] = json!(
            snapshot
                .steps
                .iter()
                .enumerate()
                .map(|(index, step)| {
                    let mut value = json!(step);
                    value["agentRef"] = if snapshot.kind == BackgroundSubagentKind::Single {
                        json!(snapshot.task_id)
                    } else {
                        json!(snapshot.subagent_ref(index))
                    };
                    value
                })
                .collect::<Vec<_>>()
        );
    }
    Ok(finalize_tool_result(result))
}

fn run_team_task_tool(
    call: &ToolCall,
    team: &crate::runtime::team::TeamMembership,
    subagents: Option<&BackgroundSubagentManager>,
    session_id: &str,
) -> Result<String> {
    use crate::runtime::team;
    use std::fmt::Write as _;

    let member = team.current(session_id);
    let root = if call.name == "team_task_list" {
        member
            .as_ref()
            .map(|(_, root)| root.clone())
            .or_else(|| team.workspace_root())
            .context("team tasks have no data directory")?
    } else {
        if session_id.is_empty() {
            bail!("team tasks require an identified session");
        }
        team.ensure_joined(session_id)?
    };
    let field = |name: &str| call.input.get(name).and_then(Value::as_str);
    match call.name.as_str() {
        "team_task_create" => {
            let title = field("title").context("team_task_create requires a title")?;
            let details = field("details").unwrap_or("");
            let depends_on = call
                .input
                .get("depends_on")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let task = team::create_task(&root, session_id, title, details, &depends_on)?;
            Ok(format!(
                "Created {}: {} (pending, unowned). team_task_claim establishes ownership for this session once dependencies are complete.",
                task.id, task.title
            ))
        }
        "team_task_update" => {
            let id = field("id").context("team_task_update requires an id")?;
            let status = field("status");
            let dispatch = call
                .input
                .get("dispatch")
                .map(|input| {
                    let reference = input
                        .as_str()
                        .map(str::trim)
                        .filter(|r| !r.is_empty())
                        .context("dispatch must be a subagent or dispatch reference")?;
                    subagents
                        .context("this session has no subagent registry")?
                        .team_dispatch(reference, session_id)
                })
                .transpose()
                .context("dispatch is optional and only accepts a saved run or child reference from this session. task_get shows these references")?;
            let task = team::update_task(
                &root,
                id,
                status,
                field("owner"),
                field("title"),
                field("details"),
                dispatch,
            )?;
            if status == Some("completed") && task.created_by != session_id {
                let _ = team::send(
                    &root,
                    session_id,
                    &task.created_by,
                    &format!("Team task {} ({}) is complete.", task.id, task.title),
                    "follow_up",
                );
            }
            Ok(format!(
                "Updated {}: {} ({})",
                task.id, task.title, task.status
            ))
        }
        "team_task_claim" => {
            let id = field("id").context("team_task_claim requires an id")?;
            let task = team::claim_task(&root, id, session_id)?;
            Ok(format!("Claimed {}: {}", task.id, task.title))
        }
        "team_task_list" => {
            let tasks = team::list_tasks(&root)?;
            let mut output = format!("Team tasks ({})", tasks.len());
            for task in tasks {
                let _ = write!(
                    output,
                    "\n- {}  {}  {}  owner={}  depends={}",
                    task.id,
                    task.status,
                    task.title,
                    task.owner.as_deref().unwrap_or("-"),
                    if task.depends_on.is_empty() {
                        "-".to_owned()
                    } else {
                        task.depends_on.join(",")
                    }
                );
                if member.is_some() {
                    for dispatch in &task.dispatches {
                        match crate::runtime::subagent_runtime::team_dispatch_snapshot(dispatch) {
                            Ok(mut snapshot) => {
                                if snapshot.kind != BackgroundSubagentKind::Single {
                                    snapshot.output = None;
                                }
                                for line in format_background_snapshot(&snapshot, true).lines() {
                                    let _ = write!(output, "\n    {line}");
                                }
                            }
                            Err(error) => {
                                let _ = write!(output, "\n    {}: {error:#}", dispatch.reference);
                            }
                        }
                    }
                }
            }
            Ok(output)
        }
        _ => bail!("unknown team task tool {:?}", call.name),
    }
}

async fn subagent_completion(
    mut runs: tokio::sync::watch::Receiver<Vec<BackgroundSubagentSnapshot>>,
    task_id: String,
) -> Option<String> {
    let (dispatch, child) = subagent_target(&task_id).ok()?;
    loop {
        {
            let snapshots = runs.borrow_and_update();
            let snapshot = snapshots.iter().find(|run| run.task_id == dispatch)?;
            let status = match child {
                Some(index) => snapshot.steps.get(index)?.status.run_status(),
                None => snapshot.status,
            };
            if status.is_terminal() {
                let snapshot = snapshot.clone().into_subagent(child).ok()?;
                // The queue route decides how this text is delivered: as an
                // ordinary notification, or attributed to the isolated prompt
                // that started the subagent.
                return Some(limit_output(format_background_snapshot(&snapshot, true)));
            }
        }
        runs.changed().await.ok()?;
    }
}

fn subagent_belongs_to_session(owner: Option<&str>, caller: Option<&str>) -> bool {
    match (
        owner.filter(|id| !id.is_empty()),
        caller.filter(|id| !id.is_empty()),
    ) {
        (Some(owner), Some(caller)) => owner == caller,
        _ => true,
    }
}

fn ensure_subagent_belongs_to_session(
    task_id: &str,
    owner: Option<&str>,
    caller: Option<&str>,
) -> Result<()> {
    if !subagent_belongs_to_session(owner, caller) {
        bail!("subagent task {task_id:?} belongs to another session");
    }
    Ok(())
}

async fn list_subagent_runs(
    background_subagents: Option<&BackgroundSubagentManager>,
    caller_session_id: Option<&str>,
) -> Result<(String, bool)> {
    let manager = background_subagents
        .context("background subagent lifecycle is unavailable in this agent")?;
    // The store is shared, so it can list runs whose process died since.
    let store = manager.clone();
    tokio::task::spawn_blocking(move || store.reconcile_store()).await?;
    let runs: Vec<_> = manager
        .runs()
        .into_iter()
        .filter(|run| {
            subagent_belongs_to_session(run.parent_session_id.as_deref(), caller_session_id)
        })
        .collect();
    let mut output = format!("Subagent runs ({}):", runs.len());
    for run in runs {
        let status = match run.status {
            BackgroundSubagentStatus::Running => "running",
            BackgroundSubagentStatus::Cancelling => "cancelling",
            BackgroundSubagentStatus::Completed => "completed",
            BackgroundSubagentStatus::Failed => "failed",
            BackgroundSubagentStatus::Cancelled => "cancelled",
            BackgroundSubagentStatus::Interrupted => "interrupted",
        };
        let agent = run
            .steps
            .first()
            .map(|step| step.agent.as_str())
            .unwrap_or("-");
        output.push_str(&format!(
            "\n- {}  {}  {}  {}/{} done",
            run.task_id,
            status,
            agent,
            run.steps
                .iter()
                .filter(|step| step.status.is_terminal())
                .count(),
            run.steps.len()
        ));
        for state in run.steps.iter().filter_map(|step| step.delivery) {
            output.push_str(&format!("  changes {}", state.as_str()));
        }
    }
    Ok((output, false))
}

fn validate_background_control_input(input: &Value, action: &str) -> Result<()> {
    let object = input
        .as_object()
        .context("subagent lifecycle input must be a JSON object")?;
    let allowed_fields: &[&str] = match action {
        "result" => &["action", "taskId", "timeoutMs"],
        "message" => &["action", "taskId", "message", "mode"],
        _ => &["action", "taskId"],
    };
    if let Some(field) = object
        .keys()
        .find(|field| !allowed_fields.contains(&field.as_str()))
    {
        bail!("unknown subagent {action} field {field:?}");
    }
    if object.get("action").and_then(Value::as_str) != Some(action) {
        bail!("subagent lifecycle action must be {action:?}");
    }
    background_task_id(input)?;
    if action == "message" {
        if object
            .get("message")
            .and_then(Value::as_str)
            .is_none_or(|message| message.trim().is_empty())
        {
            bail!("subagent message action requires a non-empty message");
        }
        background_message_behavior(input)?;
    }
    Ok(())
}

fn background_message_behavior(input: &Value) -> Result<PromptBehavior> {
    match input.get("mode") {
        None => Ok(PromptBehavior::Steer),
        Some(Value::String(mode)) => match mode.as_str() {
            "steer" => Ok(PromptBehavior::Steer),
            "follow_up" => Ok(PromptBehavior::FollowUp),
            _ => bail!("subagent message mode must be `steer` or `follow_up`"),
        },
        Some(_) => bail!("subagent message mode must be a string"),
    }
}

fn format_background_message_outcome(
    task_id: &str,
    behavior: PromptBehavior,
    outcome: BackgroundSubagentMessageOutcome,
) -> String {
    match outcome {
        BackgroundSubagentMessageOutcome::Accepted => match behavior {
            PromptBehavior::Steer => format!(
                "Message accepted for background subagent task {task_id}; it will be delivered after the current assistant/tool turn and before the next model request."
            ),
            PromptBehavior::FollowUp => format!(
                "Follow-up accepted for background subagent task {task_id}; it will be delivered when the task would otherwise stop, starting another turn."
            ),
        },
        BackgroundSubagentMessageOutcome::Interrupted => format!(
            "Background subagent task {task_id} is interrupted and cannot receive messages; execution was not resumed after restart. The agent tool accepts `resume: \"{task_id}\"` to resume it."
        ),
        BackgroundSubagentMessageOutcome::NotRunning(status) => format!(
            "Background subagent task {task_id} is {} and cannot receive messages. The agent tool accepts `resume: \"{task_id}\"` to resume or continue it.",
            status.as_str()
        ),
    }
}

fn background_task_id(input: &Value) -> Result<&str> {
    input
        .get("taskId")
        .and_then(Value::as_str)
        .filter(|task_id| !task_id.trim().is_empty())
        .context("subagent lifecycle action requires a non-empty taskId")
}

pub(crate) fn format_background_snapshot(
    snapshot: &BackgroundSubagentSnapshot,
    include_output: bool,
) -> String {
    let mut output = format!(
        "Background subagent task {} is {}.",
        snapshot.task_id,
        snapshot.status.as_str()
    );
    if let Some(error) = &snapshot.error {
        output.push_str(&format!("\nError: {error}"));
    }
    for (index, step) in snapshot.steps.iter().enumerate() {
        output.push_str("\n- ");
        if snapshot.kind != BackgroundSubagentKind::Single {
            output.push_str(&snapshot.subagent_ref(index));
            output.push_str(" · ");
        }
        output.push_str(&format_subagent_step_progress(step, snapshot.status));
        if let Some(error) = step.error.as_deref().and_then(|error| error.lines().next()) {
            output.push_str("\n  Error: ");
            output.extend(error.chars().take(400));
        }
        if include_output
            && snapshot.output.is_none()
            && let Some(result) = &step.output
        {
            output.push_str("\n  Result: ");
            output.push_str(result);
        }
    }
    if include_output && let Some(result) = &snapshot.output {
        output.push_str("\n\n");
        output.push_str(result);
    }
    output
}

pub(crate) fn format_subagent_step_progress(
    step: &crate::runtime::subagent_runtime::SubagentStepSnapshot,
    run_status: BackgroundSubagentStatus,
) -> String {
    use std::fmt::Write as _;

    let status = if run_status == BackgroundSubagentStatus::Cancelling && !step.status.is_terminal()
    {
        "cancelling"
    } else {
        step.status.as_str()
    };
    let mut progress = format!(
        "{} {} ({} turns, {} tool calls)",
        step.agent, status, step.turns, step.tool_calls
    );
    let prompt = step
        .prompt
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(96)
        .collect::<String>();
    if !prompt.is_empty() {
        let _ = write!(progress, " · {prompt}");
    }
    if let Some(cwd) = &step.cwd {
        let _ = write!(progress, " · cwd {}", cwd.display());
    }
    if !step.owns.is_empty() {
        let _ = write!(progress, " · owns [{}]", step.owns.join(", "));
    }
    if let Some(activity) = &step.activity {
        let _ = write!(progress, " · {activity}");
    }
    if let Some(state) = step.delivery {
        let _ = write!(progress, " · changes {}", state.as_str());
    }
    if let Some(last) = step.log.last() {
        let _ = write!(progress, " · last event: {last}");
    }
    if let Some(at) = step
        .last_progress_at_ms
        .filter(|_| !step.status.is_terminal())
    {
        let idle = crate::runtime::subagent_runtime::now_ms().saturating_sub(at) / 1_000;
        let _ = write!(progress, " · last progress {idle}s ago");
    }
    progress
}

#[allow(clippy::too_many_arguments)]
async fn execute_subagent_work(
    invocation: SubagentInvocation,
    definitions: BTreeMap<String, SubagentDefinition>,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    config: SubagentConfig,
    permission: ChildPermission,
    interaction: Option<InteractionClient>,
    cancellation: CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    run: Option<RunHandle>,
    resume: Option<&SubagentResumePlan>,
) -> Result<(String, bool)> {
    let background_subagents = background_subagents.cloned();
    let unisolated = invocation_tasks(&invocation).iter().all(|task| {
        task.isolation == crate::runtime::subagent_request::SubagentExecutionMode::Direct
    }) && resume.is_none_or(|plan| {
        plan.shared_worktree_container.is_none()
            && run
                .as_ref()
                .and_then(RunHandle::selected_child)
                .and_then(|index| plan.step_checkpoint(index))
                .is_none_or(|saved| saved.worktree_container.is_none())
    });
    if unisolated {
        return execute_unisolated_work(
            invocation,
            definitions,
            root,
            workspace,
            command_executor,
            config,
            permission,
            interaction,
            cancellation,
            inbox,
            background_subagents.as_ref(),
            run,
            resume,
        )
        .await;
    }
    let selected = resume.and_then(|plan| plan.selection(run.as_ref()));
    let selected_index = selected.as_ref().map(|(index, _)| *index);
    let step = |index: usize| run.as_ref().map(|run| run.step(index));
    let managed_root = config
        .worktree_directory()
        .context("subagent isolation requires a configured Vanora data directory")?;
    if cancellation.is_cancelled() {
        bail!("subagent execution cancelled before workspace isolation");
    }

    let parent_read_tracking = workspace.has_read_tracking();
    match invocation {
        SubagentInvocation::Parallel(tasks) => {
            // Every parallel child creates its own branch/worktree. A failed
            // setup is a task error; it never falls back to the parent tree.
            let invocation = SubagentInvocation::Parallel(tasks);
            let results = execute_selected_subagent_invocation(
                &invocation,
                selected,
                |index, task| {
                    let completed = resume.and_then(|plan| plan.completed_step(index));
                    let step = step(index);
                    let step_resume = resume.and_then(|plan| plan.step_checkpoint(index));
                    let prompt_override = resume.and_then(|plan| plan.prompt_override(index));
                    let definition = resolve_task_definition(&definitions, &task);
                    let root = root.clone();
                    let workspace = workspace.clone();
                    let command_executor = Arc::clone(&command_executor);
                    let config = config.clone();
                    let managed_root = managed_root.clone();
                    let interaction = interaction.clone();
                    let cancellation = cancellation.clone();
                    let background_subagents = background_subagents.clone();
                    let permission = permission.clone();
                    async move {
                        if let Some((output, _)) = completed {
                            return Ok(output);
                        }
                        let execution = step.as_ref().and_then(|step| step.execution(inbox));
                        let cancellation = execution.as_ref().map_or(&cancellation, |execution| execution.cancellation());
                        let inbox = execution.as_ref().map(|execution| execution.inbox()).or(inbox);
                        let definition = definition.ok_or_else(|| {
                            anyhow::anyhow!("subagent {:?} was not found", task.agent)
                        })?;
                        let isolated = IsolatedSubagentWorkspace::reopen_or_prepare(
                            step_resume.and_then(|saved| saved.worktree_container.as_deref()),
                            &root,
                            &workspace,
                            &command_executor,
                            &managed_root,
                        )
                        .await
                        .and_then(|isolated| {
                            if let Some(step) = &step {
                                isolated.set_owner(&step.delivery_owner())?;
                            }
                            Ok(isolated)
                        })
                        .with_context(|| {
                            format!(
                                "subagent {:?} was not started because an isolated Git worktree could not be created",
                                task.agent
                            )
                        });
                        let isolated = match isolated {
                            Ok(isolated) => isolated,
                            Err(error) => {
                                // The step never started its agent; say why on the step.
                                if let Some(step) = &step {
                                    step.finished(&Err(format!("{error:#}")), cancellation.is_cancelled());
                                }
                                return Err(error);
                            }
                        };
                        if let Some(step) = &step {
                            step.set_worktree(isolated.container_path().to_path_buf());
                        }
                        let result = run_isolated_subagent_task(
                            task,
                            definition,
                            &isolated,
                            parent_read_tracking,
                            &config,
                            &permission,
                            interaction.as_ref(),
                            cancellation,
                            inbox,
                            background_subagents.as_ref(),
                            step.clone(),
                            step_resume.map(|saved| saved.messages.as_slice()),
                            prompt_override,
                        )
                        .await;
                        let delivery = match deliver_isolated_work(
                            isolated,
                            &permission,
                            &config,
                            result.is_ok(),
                            |state| {
                                if let Some(step) = &step {
                                    step.set_delivery(state);
                                }
                            },
                        )
                        .await
                        {
                            Ok(delivery) => delivery.summary,
                            Err(delivery) => {
                                let error = match result {
                                    Ok(_) => format!("{delivery:#}"),
                                    Err(error) => format!("{error:#}\n\n{delivery:#}"),
                                };
                                if let Some(step) = &step {
                                    step.finished(&Err(error.clone()), cancellation.is_cancelled());
                                }
                                return Err(anyhow::Error::msg(error));
                            }
                        };
                        match result {
                            Ok(output) => Ok(format!("{output}\n\n{delivery}")),
                            Err(error) => Err(anyhow::anyhow!("{error:#}\n\n{delivery}")),
                        }
                    }
                },
            )
            .await?;
            let (output, any_error) = format_subagent_results_for_invocation(
                results,
                &invocation,
                selected_index,
                &definitions,
                &config,
            );
            Ok((output, any_error))
        }
        invocation @ (SubagentInvocation::Single(_) | SubagentInvocation::Chain(_)) => {
            // Single and chained tasks share one isolated branch. This keeps
            // chain output visible to the next task without exposing the
            // parent's working tree.
            let isolated = IsolatedSubagentWorkspace::reopen_or_prepare(
                resume.and_then(|plan| plan.shared_worktree_container.as_deref()),
                &root,
                &workspace,
                &command_executor,
                &managed_root,
            )
            .await
            .context(
                "subagent was not started because an isolated Git worktree could not be created",
            )?;
            if let Some(run) = &run {
                run.set_shared_worktree(isolated.container_path().to_path_buf());
                isolated
                    .set_owner(&run.delivery_owner(None))
                    .context("record whose changes the isolated Git worktree holds")?;
            }
            let others_completed = match (resume, &selected) {
                (Some(plan), Some((index, _))) => plan.other_steps_completed(*index),
                _ => true,
            };
            let results =
                execute_selected_subagent_invocation(&invocation, selected, |index, task| {
                    let completed = resume.and_then(|plan| plan.completed_step(index));
                    let step = step(index);
                    let step_resume = resume.and_then(|plan| plan.step_checkpoint(index));
                    let prompt_override = resume.and_then(|plan| plan.prompt_override(index));
                    let definition = resolve_task_definition(&definitions, &task);
                    let isolated = isolated.clone();
                    let config = config.clone();
                    let interaction = interaction.clone();
                    let cancellation = cancellation.clone();
                    let background_subagents = background_subagents.clone();
                    let permission = permission.clone();
                    async move {
                        if let Some((output, _)) = completed {
                            return Ok(output);
                        }
                        let execution = step.as_ref().and_then(|step| step.execution(inbox));
                        let cancellation = execution
                            .as_ref()
                            .map_or(&cancellation, |execution| execution.cancellation());
                        let inbox = execution
                            .as_ref()
                            .map(|execution| execution.inbox())
                            .or(inbox);
                        let definition = definition.ok_or_else(|| {
                            anyhow::anyhow!("subagent {:?} was not found", task.agent)
                        })?;
                        run_isolated_subagent_task(
                            task,
                            definition,
                            &isolated,
                            parent_read_tracking,
                            &config,
                            &permission,
                            interaction.as_ref(),
                            cancellation,
                            inbox,
                            background_subagents.as_ref(),
                            step,
                            step_resume.map(|saved| saved.messages.as_slice()),
                            prompt_override,
                        )
                        .await
                    }
                })
                .await?;
            let (mut output, mut any_error) = format_subagent_results_for_invocation(
                results,
                &invocation,
                selected_index,
                &definitions,
                &config,
            );
            let completed = !any_error && others_completed;
            let delivered =
                deliver_isolated_work(isolated, &permission, &config, completed, |state| {
                    if let Some(run) = &run {
                        run.set_shared_delivery(state);
                    }
                })
                .await;
            let delivery = match delivered {
                Ok(delivery) => delivery.summary,
                Err(error) => {
                    any_error = true;
                    format!("{error:#}")
                }
            };
            output.push_str("\n\n");
            output.push_str(&delivery);
            Ok((output, any_error))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_unisolated_work(
    invocation: SubagentInvocation,
    definitions: BTreeMap<String, SubagentDefinition>,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    config: SubagentConfig,
    permission: ChildPermission,
    interaction: Option<InteractionClient>,
    cancellation: CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    run: Option<RunHandle>,
    resume: Option<&SubagentResumePlan>,
) -> Result<(String, bool)> {
    // Keep each direct child's file-access flags isolated from the parent
    // while sharing mutation locks, language servers, and skills in place.
    let workspace = workspace.with_own_access();
    let background_subagents = background_subagents.cloned();
    let selected = resume.and_then(|plan| plan.selection(run.as_ref()));
    let selected_index = selected.as_ref().map(|(index, _)| *index);
    let results = execute_selected_subagent_invocation(&invocation, selected, |index, task| {
        let completed = resume.and_then(|plan| plan.completed_step(index));
        let step = run.as_ref().map(|run| run.step(index));
        let step_resume = resume.and_then(|plan| plan.step_checkpoint(index));
        let prompt_override = resume.and_then(|plan| plan.prompt_override(index));
        let definition = resolve_task_definition(&definitions, &task);
        let root = root.clone();
        let workspace = workspace.clone();
        let command_executor = Arc::clone(&command_executor);
        let config = config.clone();
        let permission = permission.clone();
        let interaction = interaction.clone();
        let cancellation = cancellation.clone();
        let background_subagents = background_subagents.clone();
        async move {
            if let Some((output, _)) = completed {
                return Ok(output);
            }
            let execution = step.as_ref().and_then(|step| step.execution(inbox));
            let cancellation = execution
                .as_ref()
                .map_or(&cancellation, |execution| execution.cancellation());
            let inbox = execution
                .as_ref()
                .map(|execution| execution.inbox())
                .or(inbox);
            let definition = definition
                .ok_or_else(|| anyhow::anyhow!("subagent {:?} was not found", task.agent))?;
            let child_permissions =
                child_session_permissions(&permission, command_executor.as_ref());
            let read_only =
                subagent_is_read_only(&definition, &child_permissions, command_executor.as_ref())?;
            run_one_subagent(
                task,
                definition,
                &root,
                &workspace,
                &command_executor,
                SubagentLocation::Direct(read_only),
                &config,
                &permission,
                interaction.as_ref(),
                cancellation,
                inbox,
                background_subagents.as_ref(),
                step,
                step_resume.map(|saved| saved.messages.as_slice()),
                prompt_override,
            )
            .await
        }
    })
    .await?;
    Ok(format_subagent_results_for_invocation(
        results,
        &invocation,
        selected_index,
        &definitions,
        &config,
    ))
}

/// Deliver the work of an isolated child. Its checkout stays only for a later
/// step of its workflow, or to resume work that has not `completed`. `show`
/// receives what the parent can do with the changes, if there are any.
async fn deliver_isolated_work(
    isolated: IsolatedSubagentWorkspace,
    permission: &ChildPermission,
    config: &SubagentConfig,
    completed: bool,
    show: impl FnOnce(Option<SubagentDeliveryState>),
) -> Result<WorktreeDelivery> {
    let retention = match &permission.workflow {
        _ if !completed => CheckoutRetention::ForResume,
        Some(_) => CheckoutRetention::UntilWorkflowCompletes,
        None => CheckoutRetention::Remove,
    };
    let container = isolated.container_path().to_path_buf();
    let delivery = isolated.finish_delivery(retention).await;
    show(match &delivery {
        Ok(delivery) => delivery.state,
        // The checkout still has everything.
        Err(_) => Some(SubagentDeliveryState::Resumable),
    });
    request_worktree_cleanup(config);
    let delivery = delivery?;
    if retention == CheckoutRetention::UntilWorkflowCompletes
        && let Some(workflow) = &permission.workflow
    {
        workflow.hold_checkout(container);
    }
    Ok(delivery)
}

/// Have the process's cleanup thread look for what subagents left behind.
pub(crate) fn request_worktree_cleanup(config: &SubagentConfig) {
    if let Some(managed_root) = config.worktree_directory() {
        crate::runtime::subagent_workspace::reaper::request(
            managed_root,
            config.lifecycle.retention(),
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_isolated_subagent_task(
    task: SubagentTask,
    definition: SubagentDefinition,
    isolated: &IsolatedSubagentWorkspace,
    parent_read_tracking: bool,
    config: &SubagentConfig,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    step: Option<StepProgress>,
    prior_messages: Option<&[crate::runtime::model::Message]>,
    prompt_override: Option<String>,
) -> Result<String> {
    let (child_root, child_workspace) = match isolated.task_workspace(task.cwd.as_deref()).await {
        Ok((root, workspace)) => {
            let workspace = if parent_read_tracking {
                workspace.with_read_tracking()
            } else {
                workspace
            };
            (root, workspace)
        }
        Err(error) => {
            if let Some(step) = &step {
                step.finished(&Err(format!("{error:#}")), cancellation.is_cancelled());
            }
            return Err(error);
        }
    };
    run_one_subagent(
        task,
        definition,
        &child_root,
        &child_workspace,
        isolated.command_executor(),
        SubagentLocation::Worktree(isolated.worktree_root()),
        config,
        permission,
        interaction,
        cancellation,
        inbox,
        background_subagents,
        step,
        prior_messages,
        prompt_override,
    )
    .await
}

/// Model label and effective source shown to callers and saved in run records.
fn subagent_model_display(
    config: &SubagentConfig,
    definition: &SubagentDefinition,
) -> (String, String) {
    let resolved = config.resolve_subagent_model(definition);
    match config.resolved_subagent_model_display(definition) {
        Ok((model, source)) => {
            // A same-provider qualified selector (`provider/model`) whose model
            // is the parent model resolves to that same model, but the shared
            // identity helper reports a parent fallback because the provider
            // prefix was removed. Keep the display aligned with dispatch.
            if source == "parent"
                && resolved.source != crate::runtime::SubagentModelSource::Parent
                && (resolved.model == model
                    || resolved.model == format!("{}/{}", config.provider.id(), model))
            {
                (model, resolved.source.label().to_owned())
            } else {
                (model, source)
            }
        }
        Err(_) => (resolved.model, resolved.source.label().to_owned()),
    }
}

pub(super) fn resolve_task_definition(
    definitions: &BTreeMap<String, SubagentDefinition>,
    task: &SubagentTask,
) -> Option<SubagentDefinition> {
    let mut definition = definitions.get(&task.agent)?.clone();
    if let Some(model) = &task.model {
        definition.model = Some(model.clone());
    }
    Some(definition)
}

#[cfg(test)]
fn format_subagent_results(
    results: Vec<crate::runtime::subagent_runtime::SubagentExecutionResult<String>>,
    definitions: &BTreeMap<String, SubagentDefinition>,
    config: &SubagentConfig,
) -> (String, bool) {
    format_subagent_results_with_models(results, &[], definitions, config)
}

pub(super) fn format_subagent_results_for_invocation(
    results: Vec<crate::runtime::subagent_runtime::SubagentExecutionResult<String>>,
    invocation: &SubagentInvocation,
    selected: Option<usize>,
    definitions: &BTreeMap<String, SubagentDefinition>,
    config: &SubagentConfig,
) -> (String, bool) {
    let tasks = invocation_tasks(invocation);
    let task_models: Vec<Option<&str>> = if let Some(index) = selected {
        tasks
            .get(index)
            .map(|task| vec![task.model.as_deref()])
            .unwrap_or_default()
    } else {
        tasks.iter().map(|task| task.model.as_deref()).collect()
    };
    format_subagent_results_with_models(results, &task_models, definitions, config)
}

fn format_subagent_results_with_models(
    results: Vec<crate::runtime::subagent_runtime::SubagentExecutionResult<String>>,
    task_models: &[Option<&str>],
    definitions: &BTreeMap<String, SubagentDefinition>,
    config: &SubagentConfig,
) -> (String, bool) {
    let mut any_error = false;
    let mut output = format!("Subagent results ({} task(s)):\n", results.len());
    for (index, result) in results.into_iter().enumerate() {
        output.push_str(&format!("\n{}. {}", index + 1, result.agent));
        if let Some(base_definition) = definitions.get(&result.agent) {
            let mut definition = base_definition.clone();
            if let Some(model) = task_models.get(index).copied().flatten() {
                definition.model = Some(model.to_owned());
            }
            let (model, source) = subagent_model_display(config, &definition);
            output.push_str(&format!(" [model: {model} ({source})]"));
        }
        if let Some(cwd) = result.cwd {
            output.push_str(&format!(" [cwd: {}]", cwd.display()));
        }
        match result.result {
            Ok(text) => {
                output.push('\n');
                output.push_str(&text);
            }
            Err(error) => {
                any_error = true;
                output.push_str(" failed:\n");
                output.push_str(&error);
            }
        }
        output.push('\n');
    }
    (output, any_error)
}

fn list_subagents(input: &Value, config: &SubagentConfig) -> Result<(String, bool)> {
    let scope = match input.get("agentScope") {
        None => AgentScope::User,
        Some(Value::String(scope)) => match scope.as_str() {
            "user" => AgentScope::User,
            "project" => AgentScope::Project,
            "both" => AgentScope::Both,
            _ => bail!("`agentScope` must be `user`, `project`, or `both`"),
        },
        Some(_) => bail!("`agentScope` must be a string"),
    };
    if let Some(object) = input.as_object()
        && let Some(field) = object
            .keys()
            .find(|field| !["action", "agentScope"].contains(&field.as_str()))
    {
        bail!("unknown subagent listing field {field:?}");
    }

    let (definitions, origins, _) = crate::runtime::subagents::discover_agent_catalog_with_origins(
        &config.agent_user_dir,
        &config.agent_project_dir,
        scope,
        &config.plugin_subagent_paths,
    )?;
    let scope_name = match scope {
        AgentScope::User => "user",
        AgentScope::Project => "project",
        AgentScope::Both => "user and project",
    };
    let mut output = format!("Available {scope_name} subagents:");
    for (id, definition) in definitions {
        let source = origins.get(&id).map(String::as_str).unwrap_or_else(|| {
            if definition.builtin {
                "builtin"
            } else {
                "user"
            }
        });
        let (availability, reason) = if let Some(reason) =
            crate::runtime::subagents::definition_unavailable_reason(&definition)
        {
            ("unavailable", Some(reason))
        } else if source == "project" {
            ("needs_confirmation", Some("project_role_confirmation"))
        } else {
            ("available", None)
        };
        let (model, model_source) = subagent_model_display(config, &definition);
        let effective_tools = definition
            .tools
            .iter()
            .filter(|tool| !definition.disallowed_tools.contains(tool))
            .map(String::as_str)
            .collect::<Vec<_>>();
        let read_only = matches!(
            definition.permission_mode.as_deref(),
            Some("read-only" | "plan")
        ) || definition_has_only_read_only_tools(&definition);
        let access = if read_only { "read-only" } else { "writable" };
        let isolation_summary = match definition.isolation {
            None => "required per call (direct | worktree)",
            Some(crate::runtime::SubagentIsolation::None) => "direct (required per call)",
            Some(crate::runtime::SubagentIsolation::Worktree) => "worktree (required per call)",
        };
        let tools_summary = if definition.tools.is_empty() {
            if definition.disallowed_tools.is_empty() {
                "inherited".to_owned()
            } else {
                format!(
                    "inherited (except {})",
                    definition.disallowed_tools.join(", ")
                )
            }
        } else {
            effective_tools.join(", ")
        };
        output.push_str(&format!(
            "\n- `{}` ({source}): {}",
            definition.id, definition.description
        ));
        output.push_str(&format!(
            "\n  access: {access}, isolation: {isolation_summary}, tools: {tools_summary}"
        ));
        output.push_str(&format!("\n  availability: {availability}"));
        if let Some(reason) = reason {
            output.push_str(&format!(" ({reason})"));
        }
        output.push_str(&format!("\n  model: {} ({})", model, model_source));
    }
    if scope != AgentScope::User {
        output.push_str("\nProject agents will require your confirmation before they run.");
    }
    Ok((output, false))
}

fn subagent_start(
    invocation: &SubagentInvocation,
    tasks: &[&SubagentTask],
    definitions: &BTreeMap<String, SubagentDefinition>,
    config: &SubagentConfig,
) -> BackgroundSubagentStart {
    let mut start = BackgroundSubagentStart::from_invocation(
        invocation,
        config.request_options.session_id.clone(),
    );
    start.origin.clone_from(&config.origin);
    for (spec, task) in start.tasks.iter_mut().zip(tasks.iter()) {
        if let Some(definition) = resolve_task_definition(definitions, task) {
            let (model, source) = subagent_model_display(config, &definition);
            spec.model = Some(model);
            spec.model_source = Some(source);
        }
    }
    start
}

fn invocation_tasks(invocation: &SubagentInvocation) -> Vec<&SubagentTask> {
    match invocation {
        SubagentInvocation::Single(task) => vec![task],
        SubagentInvocation::Parallel(tasks) | SubagentInvocation::Chain(tasks) => {
            tasks.iter().collect()
        }
    }
}

fn invocation_tasks_mut(invocation: &mut SubagentInvocation) -> Vec<&mut SubagentTask> {
    match invocation {
        SubagentInvocation::Single(task) => vec![task],
        SubagentInvocation::Parallel(tasks) | SubagentInvocation::Chain(tasks) => {
            tasks.iter_mut().collect()
        }
    }
}

async fn confirm_project_agents(
    names: &std::collections::BTreeSet<String>,
    definitions: &BTreeMap<String, SubagentDefinition>,
    input: &Value,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> Result<()> {
    if let Some(denial) = permission
        .axes
        .approval
        .approval_denial(crate::runtime::permissions::ApprovalKind::ProjectAgents)
    {
        bail!("project-defined subagents require confirmation ({denial})");
    }
    let ungranted_names = names
        .iter()
        .filter(|name| {
            definitions.get(*name).is_none_or(|definition| {
                !session_allowed_tools.contains(&project_subagent_grant_key(definition))
            })
        })
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    if ungranted_names.is_empty() {
        return Ok(());
    }

    let interaction = interaction.ok_or_else(|| {
        anyhow::anyhow!(
            "project-defined subagents require explicit user confirmation, but no interaction frontend is connected"
        )
    })?;
    let invocation = input.clone();
    let request = interaction.request(InteractionKind::Permission {
        tool_name: "project subagent".to_owned(),
        input: json!({"agents": ungranted_names, "invocation": invocation}),
        reason: Some("Project-defined agents require approval before they can run.".to_owned()),
        prefix_rule: None,
        requested_by: None,
        owner_only: false,
        once_only: false,
    });
    let response = tokio::select! {
        biased;
        _ = permission.approval_lifetime.cancelled() => bail!("the session's permission settings changed"),
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        response = request => response,
    }
    .context("project subagent confirmation failed; refusing to run project definitions")?;

    match response {
        InteractionResponse::Permission(PermissionDecision::AllowOnce) => Ok(()),
        InteractionResponse::Permission(PermissionDecision::AllowSession) => {
            for name in &ungranted_names {
                let definition = definitions.get(name).with_context(|| {
                    format!("project subagent {name:?} disappeared before its grant was stored")
                })?;
                session_allowed_tools.insert(project_subagent_grant_key(definition));
            }
            Ok(())
        }
        InteractionResponse::Permission(
            PermissionDecision::AllowPrefix
            | PermissionDecision::AllowScopedOnce
            | PermissionDecision::AllowTurn
            | PermissionDecision::AllowResourcesSession,
        ) => {
            bail!("a shell-specific grant cannot approve project-defined agents")
        }
        InteractionResponse::Permission(PermissionDecision::Deny) => Err(anyhow::Error::msg(
            "user denied execution of project-defined subagents",
        )),
        InteractionResponse::Answer(_) | InteractionResponse::Answers(_) => {
            Err(anyhow::Error::msg(
                "project subagent confirmation received an answer instead of a permission",
            ))
        }
        InteractionResponse::Plan(_) => Err(anyhow::Error::msg(
            "project subagent confirmation received a plan decision",
        )),
        InteractionResponse::HostCoordination(_) => {
            bail!("project subagent confirmation received a Host coordination response")
        }
    }
}

fn project_subagent_grant_key(definition: &SubagentDefinition) -> String {
    let definition =
        serde_json::to_string(definition).expect("serialize project subagent definition");
    format!("{PROJECT_SUBAGENT_GRANT_PREFIX}{definition}")
}

#[allow(clippy::too_many_arguments)]
fn definition_permission_mode(
    definition: &SubagentDefinition,
    parent: PermissionMode,
) -> Result<PermissionMode> {
    match definition.permission_mode.as_deref() {
        None | Some("default") | Some("accept-edits") => Ok(parent),
        Some("read-only" | "plan") => Ok(PermissionMode::ReadOnly),
        Some(other) => bail!(
            "subagent {:?} has unsupported permission_mode {other:?}; expected default, accept-edits, plan, or read-only",
            definition.name
        ),
    }
}

fn sibling_roster(manager: &BackgroundSubagentManager, caller_session_id: Option<&str>) -> String {
    let runs: Vec<_> = manager
        .subscribe()
        .borrow()
        .iter()
        .filter(|run| {
            subagent_belongs_to_session(run.parent_session_id.as_deref(), caller_session_id)
        })
        .cloned()
        .collect();
    if runs.is_empty() {
        return String::new();
    }
    let mut roster = String::from(
        "<sibling_agents>\nOther runs in this session. send_message addresses a run by taskId. Starting or stopping runs is outside this role.\n",
    );
    for run in runs {
        let status = match run.status {
            BackgroundSubagentStatus::Running => "running",
            BackgroundSubagentStatus::Cancelling => "cancelling",
            BackgroundSubagentStatus::Completed => "completed",
            BackgroundSubagentStatus::Failed => "failed",
            BackgroundSubagentStatus::Cancelled => "cancelled",
            BackgroundSubagentStatus::Interrupted => "interrupted",
        };
        let agent = run
            .steps
            .first()
            .map(|step| step.agent.as_str())
            .unwrap_or("-");
        let owns = crate::runtime::subagent_request::collect_step_owns(&run.steps);
        if owns.is_empty() {
            roster.push_str(&format!("- {}  {agent}  {status}\n", run.task_id));
        } else {
            roster.push_str(&format!(
                "- {}  {agent}  {status}  owns=[{}]\n",
                run.task_id,
                owns.join(", ")
            ));
        }
    }
    roster.push_str("</sibling_agents>");
    roster
}

fn turn_limit_exceeded(turn: usize, max_turns: Option<u64>) -> bool {
    max_turns.is_some_and(|max| turn as u64 > max)
}

fn definition_thinking_level(definition: &SubagentDefinition) -> Result<Option<ThinkingLevel>> {
    let Some(effort) = definition.effort.as_deref() else {
        return Ok(None);
    };
    let level = match effort {
        "minimal" => ThinkingLevel::Minimal,
        "low" => ThinkingLevel::Low,
        "medium" => ThinkingLevel::Medium,
        "high" => ThinkingLevel::High,
        "xhigh" => ThinkingLevel::Xhigh,
        "max" => ThinkingLevel::Max,
        "persistent" => ThinkingLevel::Persistent,
        other => bail!(
            "subagent {:?} has unsupported model_reasoning_effort {other:?}; expected minimal, low, medium, high, xhigh, max, or persistent",
            definition.name
        ),
    };
    Ok(Some(level))
}

pub(super) fn definition_has_only_read_only_tools(definition: &SubagentDefinition) -> bool {
    !definition.tools.is_empty()
        && definition
            .tools
            .iter()
            .filter(|tool| !definition.disallowed_tools.contains(tool))
            .all(|name| classify_tool(name, &Value::Null) == ToolCapability::ReadOnly)
}

pub(super) fn subagent_is_read_only(
    definition: &SubagentDefinition,
    permissions: &SessionPermissions,
    executor: &dyn ToolCommandExecutor,
) -> Result<bool> {
    Ok(matches!(
        executor.confinement(),
        crate::runtime::tool_command::CommandConfinement::Sandbox(
            crate::runtime::permissions::SandboxMode::ReadOnly
        )
    ) || definition_permission_mode(definition, permission_mode_for(permissions))?
        == PermissionMode::ReadOnly
        || definition_has_only_read_only_tools(definition))
}

#[derive(Clone, Copy)]
enum SubagentLocation<'a> {
    Direct(bool),
    Worktree(&'a Path),
}

/// Run one child agent, reporting its progress on `step` when the run is
/// registered: the step starts here, follows the child's events, and ends
/// with the child's result.
#[allow(clippy::too_many_arguments)]
async fn run_one_subagent(
    task: SubagentTask,
    definition: SubagentDefinition,
    child_root: &Path,
    child_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    location: SubagentLocation<'_>,
    config: &SubagentConfig,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    step: Option<StepProgress>,
    prior_messages: Option<&[crate::runtime::model::Message]>,
    prompt_override: Option<String>,
) -> Result<String> {
    let structured = task.schema.is_some();
    if let Some(step) = &step {
        step.set_directory(child_root);
        step.started();
    }
    let result = run_child_agent(
        task,
        definition,
        child_root,
        child_workspace,
        command_executor,
        location,
        config,
        permission,
        interaction,
        cancellation,
        inbox,
        background_subagents,
        step.as_ref(),
        prior_messages,
        prompt_override,
    )
    .await;
    if let Some(step) = &step {
        let outcome = match &result {
            Ok(output) => Ok(output.clone()),
            Err(error) => Err(format!("{error:#}")),
        };
        let value = if structured {
            result
                .as_ref()
                .ok()
                .and_then(|output| serde_json::from_str(output).ok())
        } else {
            None
        };
        step.finished_with_value(&outcome, cancellation.is_cancelled(), value);
    }
    result
}

/// How long a cancelled child has to stop by itself. Its tools normally end
/// at once, but one that ignores the cancellation would keep the child alive.
const CHILD_STOP_WAIT: Duration = Duration::from_secs(10);
/// How long it has after its processes were killed.
const CHILD_KILL_WAIT: Duration = Duration::from_secs(20);
/// The same when the session is closing and waits for the child.
const CHILD_FORCED_KILL_WAIT: Duration = Duration::from_secs(2);

/// Run a child agent until it ends, or until it ignored its cancellation for
/// too long. Its conversation and worktree are saved either way.
#[allow(clippy::too_many_arguments)]
async fn run_child_agent(
    task: SubagentTask,
    definition: SubagentDefinition,
    child_root: &Path,
    child_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    location: SubagentLocation<'_>,
    config: &SubagentConfig,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    step: Option<&StepProgress>,
    prior_messages: Option<&[crate::runtime::model::Message]>,
    prompt_override: Option<String>,
) -> Result<String> {
    // A child that works in place shares the parent's processes.
    let owns_processes = matches!(location, SubagentLocation::Worktree(_));
    let child = Box::pin(drive_child_agent(
        task,
        definition,
        child_root,
        child_workspace,
        command_executor,
        location,
        config,
        permission,
        interaction,
        cancellation,
        inbox,
        background_subagents,
        step,
        prior_messages,
        prompt_override,
    ));
    let overdue = async {
        cancellation.cancelled().await;
        let forced = async {
            match step {
                Some(step) => step.force_stopped().await,
                None => std::future::pending().await,
            }
        };
        let kill_wait = tokio::select! {
            () = tokio::time::sleep(CHILD_STOP_WAIT) => CHILD_KILL_WAIT,
            () = forced => CHILD_FORCED_KILL_WAIT,
        };
        if owns_processes {
            command_executor.reset_sessions();
        }
        tokio::time::sleep(kill_wait).await;
    };
    tokio::select! {
        biased;
        result = child => result,
        () = overdue => {
            log::warn!("vanora: ended a subagent that did not stop after its cancellation");
            bail!("subagent execution cancelled; it did not stop in time and was ended")
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_child_agent(
    task: SubagentTask,
    definition: SubagentDefinition,
    child_root: &Path,
    child_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    location: SubagentLocation<'_>,
    config: &SubagentConfig,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    step: Option<&StepProgress>,
    prior_messages: Option<&[crate::runtime::model::Message]>,
    prompt_override: Option<String>,
) -> Result<String> {
    if cancellation.is_cancelled() {
        bail!("subagent execution cancelled before start");
    }
    let resolved = config.resolve_subagent_model(&definition);
    let (provider, child_config) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("subagent execution cancelled before start"),
        result = Box::pin(config.subagent_client(&resolved)) => result?,
    };
    if let Some(step) = step {
        step.set_context_window(provider.context_window());
    }
    let child_config = child_config.as_deref().unwrap_or(config);
    let mut child_request_options = child_config.request_options.clone();
    // Peers can share a cache route without inheriting the parent's continuation,
    // strict-tool state or identity. A resumed step keeps its own conversation ID.
    child_request_options.session_id = config
        .request_options
        .session_id
        .as_ref()
        .filter(|id| !id.is_empty())
        .map(|_| {
            step.map_or_else(
                || uuid::Uuid::new_v4().to_string(),
                StepProgress::conversation_id,
            )
        });
    child_request_options.prompt_cache_key = config
        .request_options
        .session_id
        .as_deref()
        .filter(|id| !id.is_empty() && provider.compat_flag("supportsTaskSiblingPromptCache"))
        .map(|parent| {
            use sha2::{Digest, Sha256};
            use std::fmt::Write as _;
            let route = format!("vanora:child:{parent}:{}", definition.id);
            let mut key = String::with_capacity(64);
            for byte in Sha256::digest(route.as_bytes()) {
                write!(&mut key, "{byte:02x}").expect("writing into String");
            }
            key
        });
    if let Some(level) = definition_thinking_level(&definition)? {
        child_request_options.reasoning = Some(level);
    } else {
        provider.downgrade_persistent_to_model_default(&mut child_request_options);
    }
    let max_turns = definition.max_turns;
    let mut limit_reached = false;
    let child_cancellation = CancellationToken::new();
    let cancel_forwarder = {
        let child = child_cancellation.clone();
        let parent = cancellation.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = parent.cancelled() => child.cancel(),
                _ = child.cancelled() => {}
            }
        })
    };
    let mut child_mcp = child_config
        .mcp
        .clone()
        .unwrap_or_else(|| McpClientManager::empty(child_root.to_path_buf()));
    let allowed_tools = if definition.tools.is_empty() {
        let edit_pref = crate::runtime::agent::EditToolPreference::for_model(
            provider.history_identity().2,
            provider
                .model_record()
                .and_then(|record| record.compat.as_ref()),
        );
        let mut tools = definitions()
            .into_iter()
            .filter(|tool| {
                !PARENT_ONLY_TOOL_NAMES.contains(&tool.name.as_str())
                    && (tool.name != APPLY_PATCH_TOOL_NAME
                        || edit_pref == crate::runtime::agent::EditToolPreference::ApplyPatch)
            })
            .map(|tool| tool.name)
            .collect::<HashSet<_>>();
        tools.insert(crate::runtime::computer_use::TOOL_NAME.to_owned());
        tools.extend(child_mcp.definitions().iter().map(|tool| tool.name.clone()));
        tools
    } else {
        definition.tools.iter().cloned().collect::<HashSet<_>>()
    };
    let allowed_tools = normalize_tool_names(allowed_tools);
    let disallowed = normalize_tool_names(definition.disallowed_tools.iter().cloned().collect());
    let mut allowed_tools = allowed_tools
        .difference(&disallowed)
        .cloned()
        .collect::<HashSet<_>>();
    // Validate the definition before making a provider request. This also
    // rejects orchestration tools, which are deliberately unavailable inside children.
    definitions_for(Some(&allowed_tools))?;
    if matches!(location, SubagentLocation::Direct(true)) {
        allowed_tools.retain(|name| classify_tool(name, &Value::Null) == ToolCapability::ReadOnly);
    }
    let parent_system_prompt = strip_subagent_catalog(&config.system_prompt);
    let isolation = match location {
        SubagentLocation::Worktree(worktree_root) => format!(
            "Your writable project copy is the isolated Git worktree at {} (task cwd: {}). Make project changes there. Do not access or modify the original checkout, use absolute paths outside this worktree, or merge changes into the original checkout. The parent receives the branch and diff for review. The snapshot filters known private paths but Git history remains reachable.",
            worktree_root.display(),
            child_root.display()
        ),
        SubagentLocation::Direct(true) => format!(
            "Your task working directory is {}. This assignment is read-only.",
            child_root.display()
        ),
        SubagentLocation::Direct(false) => format!(
            "Your task working directory is {}. Changes and checks here affect this directory directly.",
            child_root.display()
        ),
    };
    let system_prompt = if definition.tools.is_empty() && definition.disallowed_tools.is_empty() {
        format!(
            "{parent_system_prompt}\n\nYou are subagent {:?}. {}\nUse your available tools directly to carry out the assignment thoroughly and report concrete outcomes and evidence. Child agents cannot start subagents.",
            definition.name, definition.description,
        )
    } else {
        format!(
            "{}\n\nYou are subagent {:?}. {}\nOnly use tools from your definition's allowed tool set. Child agents cannot start subagents.",
            parent_system_prompt, definition.name, definition.description,
        )
    };
    let system_prompt = if definition.instructions.is_empty() {
        system_prompt
    } else {
        format!(
            "{system_prompt}\n\nAdditional instructions:\n{}",
            definition.instructions
        )
    };
    let system_prompt = format!("{system_prompt}\n\n{isolation}");
    // The child keeps the session's axes and rules, but its own executor
    // decides whether commands are really confined: a sandboxed parent hands
    // the child an isolated sandbox, while an unconfined parent does not.
    let mut child_permissions = child_session_permissions(permission, command_executor.as_ref());
    // A workflow may run a step in another checkout or without an owner.
    // Only a trusted step in this same workspace can ask for a fresh grant,
    // bound to the executor that will actually run the child command.
    if interaction.is_some()
        && child_workspace.workspace_trusted
        && let Some(parent) = &permission.requestable_sandbox
        && let Some(child) = command_executor.sandbox_authority()
        && child.workspace_root == parent.workspace_root
        && child.version == parent.version
        && dunce::canonicalize(child_root).is_ok_and(|path| path == child.workspace_root)
    {
        child_permissions.sandbox_authority = Some(child);
    }
    // A `read-only` definition or read-only direct assignment narrows the
    // sandbox instead of granting the parent's writes.
    let child_permission_mode =
        definition_permission_mode(&definition, permission_mode_for(&child_permissions))?;
    if permission.read_only_subagents_only
        && child_permission_mode != PermissionMode::ReadOnly
        && !definition_has_only_read_only_tools(&definition)
    {
        bail!(
            "multi-user advisory mode only permits read-only subagents (such as explorer), not {:?}",
            definition.name
        );
    }
    if child_permission_mode == PermissionMode::ReadOnly
        || matches!(location, SubagentLocation::Direct(true))
    {
        child_permissions.set_axes(crate::runtime::permissions::PermissionAxes {
            sandbox_mode: crate::runtime::permissions::SandboxMode::ReadOnly,
            ..child_permissions.axes
        });
    }
    let child_boundary = if child_permissions.sandbox_active {
        crate::runtime::permissions::Boundary::InsideSandbox
    } else {
        crate::runtime::permissions::Boundary::SandboxUnavailable
    };
    let system_prompt = format!(
        "{system_prompt}\n\n<permissions instructions>\n{}\n</permissions instructions>",
        // The child has no automatic reviewer, so only a client can approve.
        crate::runtime::permissions::render_permissions_instructions(
            &child_permissions
                .context(child_boundary)
                .with_reviewer(interaction.is_some())
        )
        .trim_end()
    );
    let schema = task.schema.clone();
    let system_prompt = match &schema {
        Some(schema) => format!(
            "{system_prompt}\n\nReturn only a JSON value matching this schema. Do not wrap it in prose or a code fence:\n{}",
            serde_json::to_string_pretty(schema)?
        ),
        None => system_prompt,
    };

    let system_prompt =
        match crate::runtime::subagent_request::format_owned_paths_prompt(&task.owns) {
            Some(owned_paths) => format!("{system_prompt}\n\n{owned_paths}"),
            None => system_prompt,
        };

    let mut messages = if let Some(saved) = prior_messages.filter(|saved| !saved.is_empty()) {
        let mut restored = saved.to_vec();
        let before = restored.len();
        crate::runtime::subagent_runtime::sanitize_checkpoint_messages(&mut restored);
        if let Some(step) = step {
            for message in restored.iter().skip(before) {
                step.record_message(message);
            }
        }
        restored
    } else if task.context == crate::runtime::SubagentContext::Fork {
        let mut forked = config.fork_messages.as_deref().unwrap_or_default().to_vec();
        // The child starts a separate task even when it sees the parent's tool history.
        for message in &mut forked {
            if let crate::runtime::model::Message::Assistant {
                replay: Some(replay),
                ..
            } = message
                && replay.thinking_level.as_deref() == Some("persistent")
            {
                replay.responses_timing.clear();
                replay.reasoning_deadline_ms = None;
                replay.provider_thinking_level = None;
                replay.thinking_level = None;
            }
        }
        if child_permissions.multi_user_privacy {
            forked.retain(|message| {
                message.room_class() != Some(crate::protocol::RoomMessageClass::Chitchat)
            });
        }
        if let Some(step) = step {
            for message in &forked {
                step.record_message(message);
            }
        }
        forked
    } else {
        Vec::new()
    };
    let needs_history_seed = !messages.is_empty();
    // Keep operational instructions in the trusted role. Some APIs render
    // developer turns as user text, so those keep the roster in the system prompt.
    let mut system_prompt = system_prompt;
    if let Some(manager) = background_subagents {
        let roster = sibling_roster(manager, config.request_options.session_id.as_deref());
        if provider.supports_inline_instructions() {
            let previous = messages.iter().rev().find_map(|message| match message {
                crate::runtime::model::Message::Developer { text, .. }
                    if text.starts_with("<sibling_agents>") =>
                {
                    Some(text.as_str())
                }
                _ => None,
            });
            let roster = if roster.is_empty() && previous.is_some() {
                "<sibling_agents>No other runs.</sibling_agents>".to_owned()
            } else {
                roster
            };
            if !roster.is_empty() && previous != Some(roster.as_str()) {
                let message = crate::runtime::model::UserInput::developer(roster)
                    .into_message_with_class(None);
                if let Some(step) = step {
                    step.record_message(&message);
                }
                messages.push(message);
            }
        } else if !roster.is_empty() {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&roster);
        }
    }
    let mut child_goal = GoalState::default();
    let mut child_todos = TodoState::default();
    let mut session_allowed_tools = HashSet::new();
    let mut child_mid_convo = crate::runtime::agent::MidConvoState::default();
    let persist_step = step.cloned();
    // A resumed child keeps the refusals of its earlier run, so it is told if
    // the session's permissions have changed since.
    let announced_permissions = Arc::clone(&child_mid_convo.announced_permissions);
    *announced_permissions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        step.and_then(crate::runtime::subagent_runtime::StepProgress::announced_permissions);
    let mut persist_child_message = move |message: &crate::runtime::model::Message| -> Result<()> {
        if let Some(step) = &persist_step {
            step.record_message(message);
            let announced = announced_permissions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            step.record_permissions(announced);
        }
        Ok(())
    };
    let mut no_persist_goal = |_goal: &GoalState| -> Result<()> { Ok(()) };
    let mut no_persist_todos = |_todos: &TodoState| -> Result<()> { Ok(()) };
    let mut sink = |event: AgentEvent| -> Result<()> {
        // Observe the child itself. Background launches have no result yet,
        // and a completed task can be read or resumed many times.
        if let Some(record) = background_subagents.and_then(|m| m.record_usage.as_ref()) {
            let usage = match &event {
                AgentEvent::TurnEnd { usage, .. } => usage.as_ref(),
                AgentEvent::CompactionEnd {
                    result: Some(result),
                    ..
                } => result.usage.as_ref(),
                _ => None,
            };
            if let Some(usage) = usage {
                let (provider, _, model) = provider.history_identity();
                if let Err(error) = record(provider, model, usage) {
                    log::warn!("vanora: could not record subagent usage: {error}");
                }
            }
        }
        if let Some(progress) = step {
            progress.observe(&event);
        }
        if let AgentEvent::TurnStart { turn } = event
            && turn_limit_exceeded(turn, max_turns)
        {
            limit_reached = true;
            child_cancellation.cancel();
        }
        Ok(())
    };
    let child_workspace = child_workspace.with_fresh_read_state(needs_history_seed);
    let child_access = child_permissions.tool_file_access();
    child_workspace.set_file_access(child_access.read_outside, child_access.write_outside);
    child_workspace.set_privacy_filter(child_permissions.multi_user_privacy);
    command_executor.set_strip_sensitive_env(child_permissions.multi_user_privacy);
    let child_interaction = interaction.map(|interaction| interaction.for_subagent(step));
    let prompt = prompt_override.unwrap_or(task.task);
    let result = crate::runtime::agent::run_prompt(
        &provider,
        &mut messages,
        child_root,
        &child_workspace,
        command_executor,
        &mut child_permissions,
        None,
        config.tool_execution_mode,
        child_interaction.as_ref(),
        &mut session_allowed_tools,
        &mut child_mcp,
        None,
        "",
        None,
        &mut child_goal,
        &mut child_todos,
        child_config,
        background_subagents,
        &mut child_mid_convo,
        prompt,
        &child_cancellation,
        inbox,
        &system_prompt,
        Some(&allowed_tools),
        &mut persist_child_message,
        &mut no_persist_goal,
        &mut no_persist_todos,
        &child_request_options,
        &mut sink,
    )
    .await;
    cancel_forwarder.abort();
    let outcome = result?;
    if matches!(outcome, RunPromptOutcome::Cancelled) || child_cancellation.is_cancelled() {
        if limit_reached {
            bail!(
                "subagent {:?} exceeded max_turns {}",
                definition.name,
                max_turns.unwrap_or_default()
            );
        }
        bail!("subagent execution cancelled");
    }

    let redact = |text: String| {
        if !child_permissions.multi_user_privacy {
            return text;
        }
        if let Some(redactor) = interaction.and_then(|client| client.redactor()) {
            redactor.redact_text(&text)
        } else {
            crate::runtime::privacy::SecretRedactor::with_host_env_secrets().redact_text(&text)
        }
    };
    let output = match outcome {
        RunPromptOutcome::Completed(output) => redact(output),
        RunPromptOutcome::Failed(error) => bail!("{}", redact(error)),
        RunPromptOutcome::NoResponse | RunPromptOutcome::Silent => bail!(MISSING_SUBAGENT_RESULT),
        RunPromptOutcome::Cancelled | RunPromptOutcome::PendingSwitch { .. } => {
            unreachable!(
                "cancelled subagents return early and do not install a model-switch handle"
            )
        }
    };
    if let Some(schema) = &schema {
        crate::runtime::subagent_request::validate_structured_output(&output, schema)?;
    }
    Ok(output)
}

fn error_result(message: String) -> ToolResult {
    finalize_tool_result(ToolResult::text(message, true))
}

/// Run a model-requested goal action under the session's goal policy.
///
/// An ephemeral session has nowhere to persist the goal, so the model cannot
/// create state that would silently disappear after the turn.
pub(crate) fn execute_goal_action(goal: &mut GoalState, input: &Value) -> Result<String> {
    if !goal.policy.persisted {
        bail!("goal actions require a persisted session; start without --no-session to set a goal");
    }
    goal.execute_model_action(input)
}

fn normalize_glob_pattern(pattern: &str) -> String {
    let pattern = if cfg!(windows) {
        pattern.replace('\\', "/")
    } else {
        pattern.to_owned()
    };
    pattern.trim_start_matches("./").to_owned()
}

/// Match Pi's `truncateHead`: keep complete output rows and never split a path or line.
fn truncate_to_complete_lines(text: &mut String, limit: usize) {
    if text.len() <= limit {
        return;
    }
    let Some(end) = text.as_bytes()[..=limit.min(text.len())]
        .iter()
        .rposition(|byte| *byte == b'\n')
    else {
        text.clear();
        return;
    };
    text.truncate(end);
}

fn append_notices(output: &mut String, notices: &[String]) {
    if !notices.is_empty() {
        output.push_str("\n\n[");
        output.push_str(&notices.join(". "));
        output.push(']');
    }
}

/// Say that a search did not cover everything below its folder.
fn unreadable_entries_notice(count: usize) -> String {
    format!("{count} file(s) or folder(s) could not be read and were skipped")
}

pub(crate) fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) struct ToolOutputEventEmitter {
    id: String,
    pending: String,
    pending_truncated: bool,
    last_emitted_at: Option<Instant>,
}

impl ToolOutputEventEmitter {
    pub(crate) fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            pending: String::new(),
            pending_truncated: false,
            last_emitted_at: None,
        }
    }

    pub(crate) fn push(
        &mut self,
        text: &str,
        emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.append_bounded(text);
        let now = Instant::now();
        if self
            .last_emitted_at
            .is_none_or(|last| now.duration_since(last) >= TOOL_OUTPUT_EVENT_INTERVAL)
        {
            self.flush(now, emit_event)?;
        }
        Ok(())
    }

    pub(crate) fn finish(
        &mut self,
        emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        self.flush(Instant::now(), emit_event)
    }

    fn append_bounded(&mut self, text: &str) {
        if text.len() > TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES {
            let mut start = text.len() - TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES;
            while !text.is_char_boundary(start) {
                start += 1;
            }
            self.pending_truncated = true;
            self.pending.clear();
            self.pending.push_str(&text[start..]);
            return;
        }

        self.pending.push_str(text);
        if self.pending.len() > TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES {
            let mut remove = self.pending.len() - TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES;
            while !self.pending.is_char_boundary(remove) {
                remove += 1;
            }
            self.pending.drain(..remove);
            self.pending_truncated = true;
        }
    }

    fn flush(
        &mut self,
        now: Instant,
        emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let delta = std::mem::take(&mut self.pending);
        let truncated = std::mem::take(&mut self.pending_truncated);
        emit_event(AgentEvent::ToolCallOutput {
            id: self.id.clone(),
            delta,
            truncated,
        })?;
        self.last_emitted_at = Some(now);
        Ok(())
    }
}

fn tty_arg(input: &Value) -> Result<bool> {
    match input.get("tty") {
        None | Some(Value::Null) => Ok(false),
        Some(value) => value
            .as_bool()
            .context("tool input field `tty` must be a boolean"),
    }
}

fn string_arg<'a>(input: &'a Value, name: &str) -> Result<&'a str> {
    input
        .get(name)
        .and_then(Value::as_str)
        .with_context(|| format!("tool input requires string field {name:?}"))
}

enum BashPermissionRequest {
    Default,
    Escalated,
    Scoped(AdditionalPermissions),
}

fn sandbox_permissions_arg(input: &Value) -> Result<BashPermissionRequest> {
    let resources = AdditionalPermissions::parse(&input["additionalPermissions"])?;
    let mode = match input.get("sandboxPermissions") {
        None | Some(Value::Null) => "use_default",
        Some(value) => value
            .as_str()
            .context("sandboxPermissions must be a string")?,
    };
    match mode {
        SCOPED => {
            for field in ["prefixRule", "desktopSessionId"] {
                if !input[field].is_null() {
                    bail!("omit {field} when requesting {SCOPED}");
                }
            }
            let resources = resources.context("with_additional_permissions requires at least one resource in additionalPermissions")?;
            Ok(BashPermissionRequest::Scoped(resources))
        }
        "use_default" | "require_escalated" if resources.is_some() => {
            bail!(
                "additionalPermissions cannot be combined with {mode}; omit it or request {SCOPED} with a justification"
            )
        }
        "use_default" => Ok(BashPermissionRequest::Default),
        "require_escalated" => Ok(BashPermissionRequest::Escalated),
        _ => bail!("unsupported sandboxPermissions; use a mode listed in the bash tool schema"),
    }
}

fn validate_escalation(input: &Value, permissions: &BashPermissionRequest) -> Result<()> {
    let justification = match input.get("justification") {
        None | Some(Value::Null) => "",
        Some(value) => value.as_str().context("justification must be a string")?,
    };
    if !matches!(permissions, BashPermissionRequest::Default) && justification.trim().is_empty() {
        bail!(
            "{} requires a non-empty justification",
            input["sandboxPermissions"]
        );
    }
    Ok(())
}

fn bash_timeout(input: &Value) -> Result<Option<Duration>> {
    if input.get("timeout").is_some_and(Value::is_null) {
        return Ok(None);
    }
    let Some(seconds) = number_arg(input, "timeout")? else {
        return Ok(None);
    };
    if seconds <= 0.0 {
        bail!("Invalid timeout: must be a finite number of seconds");
    }
    const MAX_TIMEOUT_MS: f64 = i32::MAX as f64;
    let timeout_ms = seconds * 1_000.0;
    if timeout_ms > MAX_TIMEOUT_MS {
        bail!(
            "Invalid timeout: maximum is {} seconds",
            MAX_TIMEOUT_MS / 1_000.0
        );
    }
    Ok(Some(Duration::from_secs_f64(seconds)))
}

fn number_arg(input: &Value, name: &str) -> Result<Option<f64>> {
    match input.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite())
            .map(Some)
            .with_context(|| format!("tool input field {name:?} must be a number")),
    }
}

fn limit_output(output: String) -> String {
    if output.len() <= MAX_TOOL_OUTPUT_BYTES {
        return output;
    }
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[tool output truncated]", &output[..end])
}

#[cfg(test)]
mod skill_read_tests;

#[cfg(test)]
mod tool_alignment_tests;

#[cfg(test)]
mod agent_workspaces_tests;

#[cfg(test)]
mod subagent_list_tests;

#[cfg(test)]
mod subagent_result_tests;

#[cfg(test)]
mod flat_tool_tests;

#[cfg(test)]
pub(crate) mod subagent_sync_tests;

#[cfg(test)]
mod plugin_worker_model_tests {
    use super::*;
    use crate::runtime::classifier::test_support::{MockResponse, MockTransport};
    use crate::runtime::provider::{ConfiguredProviderRuntime, ProviderKind};
    use crate::runtime::tool_command::LocalToolCommandExecutor;
    use serde_json::json;

    fn completion(text: &str) -> MockResponse {
        let chunk = json!({
            "id": "fixture",
            "object": "chat.completion.chunk",
            "model": "test-model",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]
        });
        MockResponse::new(200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    }

    fn fixture_config(root: &Path, transport: Arc<MockTransport>) -> Result<SubagentConfig> {
        let models = crate::runtime::model_catalog::parse_provider_catalog(
            "fixture",
            json!({"models": [
                {"id": "test-model", "api": "openai-completions"},
                {"id": "worker-model", "api": "openai-completions"}
            ]}),
        )?;
        let mut config = super::subagent_sync_tests::sync_test_config(root, transport);
        config.provider = ProviderKind::with_runtime(
            None,
            ConfiguredProviderRuntime {
                id: "fixture".into(),
                name: None,
                base_url: Some("https://example.test/v1".into()),
                api_key: None,
                api: None,
                headers: Default::default(),
                auth_header: false,
                models,
            },
        );
        config.api = None;
        config.model = "test-model".to_owned();
        Ok(config)
    }

    #[tokio::test]
    async fn plugin_worker_model_is_validated_and_reaches_the_child_request() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let agents = root.join("agents");
        std::fs::create_dir_all(&agents)?;
        std::fs::write(
            agents.join("worker.toml"),
            "name = \"worker\"\ndescription = \"plugin model test\"\ntools = [\"read\"]\nisolation = \"none\"\ndeveloper_instructions = \"Answer.\"\n",
        )?;
        let transport = MockTransport::with_responses(vec![
            completion("child answer"),
            completion("fallback answer"),
        ]);
        let config = fixture_config(root, transport.clone())?;
        let workspace = ToolWorkspace::local(root)?;
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let permissions = SessionPermissions::from_axes(
            crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
            PermissionRules::empty(),
            false,
        );
        let mut allowed = HashSet::new();
        let (content, failed) = super::run_subagents(
            &json!({
                "agent": "worker",
                "isolation": "direct",
                "task": "say hi",
                "background": false,
                "model": "worker-model"
            }),
            root,
            &workspace,
            &executor,
            ChildPermission::inherit(&permissions),
            None,
            &mut allowed,
            &config,
            None,
            None,
            &CancellationToken::new(),
            &mut SubagentToolMetadata::default(),
        )
        .await?;
        assert!(!failed, "{content}");
        assert_eq!(transport.request_count(), 1);
        assert_eq!(transport.request_body(0)["model"], json!("worker-model"));

        // A named model that is not in the catalog is stale external data, not a
        // launch error: the child runs with the session's current model.
        let (content, failed) = super::run_subagents(
            &json!({
                "agent": "worker",
                "isolation": "direct",
                "task": "say hi",
                "background": false,
                "model": "missing-model"
            }),
            root,
            &workspace,
            &executor,
            ChildPermission::inherit(&permissions),
            None,
            &mut allowed,
            &config,
            None,
            None,
            &CancellationToken::new(),
            &mut SubagentToolMetadata::default(),
        )
        .await?;
        assert!(!failed, "{content}");
        assert_eq!(transport.request_count(), 2);
        assert_eq!(transport.request_body(1)["model"], json!("test-model"));
        Ok(())
    }
}
