//! Durable agent workflow backed by Vanora's ordinary coding-agent runtime.
//!
//! The Durable Harness owns the step loop: one generation phase per model
//! request and one persisted child task per emitted tool call. This module
//! supplies the two backends that loop needs — a provider request and a tool
//! dispatcher — from the same runtime pieces an ordinary [`crate::AgentSession`]
//! uses: [`provider::ProviderClient`], [`tools::execute`], the MCP manager, the
//! subagent configuration, and the CodeMode store. The interactive prompt loop
//! in `agent.rs` is unchanged and remains the only loop for non-Durable
//! sessions.
//!
//! Transcript entries written by this workflow use the ordinary Vanora message
//! JSON in the entry's model-facing field. The Durable journal stores them in
//! its own SQLite database; ordinary session JSONL files are never read or
//! written here.
//!
//! Replay boundaries:
//!
//! * A generation step is memoized before its transcript entry and task state
//!   commit, so a restart after that commit does not repeat the provider call.
//!   A crash between the upstream response and the memo write repeats it.
//! * A tool result is memoized before its transcript entry commits, so a
//!   restart after that commit returns the stored result. A crash between the
//!   external effect and the memo write repeats the call. Only read-only tools
//!   declare [`ToolReplayPolicy::ReplaySafe`]; every other tool is at-least-once
//!   and no tool claims exactly-once.
//! * Goal, TODO, and CodeMode store mutations live in the per-conversation
//!   runtime state. Their tool results are durable; the accumulated state is
//!   not restored after a restart.
//! * Background subagents are in-process only and are rejected here rather than
//!   silently lost on restart.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use serde_json::json;
use tokio::sync::{Mutex, watch};
use vanora_durable::{
    ConversationId, DurableToolCall, DurableToolContext, DurableToolExecutor, DurableToolFuture,
    DurableToolResult, EntryDraft, EntryHead, EntryRecord, GenerationEngine, GenerationFuture,
    GenerationRequest, GenerationStep, ToolReplayPolicy,
};

use crate::{
    AgentEvent, CancellationToken, GoalState, LocalToolCommandExecutor, PermissionMode,
    ProviderRequestOptions, RunConfig, SubagentConfig, TodoState, ToolCommandExecutor,
    ToolWorkspace, agent, codemode, context_files, mcp, model,
    permissions::{DecisionAction, PermissionRules, PlanState, SessionPermissions},
    provider, tools,
};

/// Entry kind holding one ordinary Vanora agent message.
pub const AGENT_MESSAGE_ENTRY_KIND: &str = "message";
/// Entry kind holding one tool result produced by a Durable tool task.
pub const AGENT_TOOL_RESULT_ENTRY_KIND: &str = "tool_result";

/// Build the user transcript entry for one Durable agent submission.
///
/// The draft is deterministic for a given prompt so a repeated request ID with
/// the same input replays the original entry instead of conflicting.
pub fn user_entry(prompt: &str) -> Result<EntryDraft> {
    if prompt.trim().is_empty() {
        bail!("Durable agent prompt must not be empty");
    }
    let message = model::Message::User(prompt.to_owned());
    Ok(EntryDraft {
        kind: AGENT_MESSAGE_ENTRY_KIND.to_owned(),
        model: Some(vec![serde_json::to_value(&message)?]),
        data: None,
        head: Some(EntryHead::SelfEntry),
        edits: Vec::new(),
    })
}

/// Provider and tool backends for the Durable agent workflow.
///
/// One backend serves every Durable conversation in a server process. Provider
/// clients, MCP connections, and session-scoped tool state are created lazily
/// per conversation and reused across that conversation's task phases.
pub struct DurableAgentBackend {
    runtime: Arc<Runtime>,
}

struct Runtime {
    tool_dir: PathBuf,
    tool_workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    system_prompt: String,
    permission_mode: PermissionMode,
    permission: SessionPermissions,
    request_options: ProviderRequestOptions,
    subagent_config: SubagentConfig,
    mcp_config: mcp::McpConfig,
    image_resize: Option<crate::ModelImageResizeOptions>,
    conversations: Mutex<HashMap<ConversationId, Arc<Mutex<ConversationState>>>>,
}

/// Mutable session state shared by every phase of one Durable conversation.
struct ConversationState {
    provider: provider::ProviderClient,
    mcp: mcp::McpClientManager,
    goal: GoalState,
    todos: TodoState,
    codemode_store: codemode::CodeModeStore,
    codemode_cells: codemode::CellRegistry,
    session_allowed_tools: HashSet<String>,
    permission: SessionPermissions,
}

impl DurableAgentBackend {
    /// Build the backends from the server's ordinary run configuration.
    pub fn new(config: &RunConfig) -> Result<Self> {
        let mut config = config.clone();
        let configured_reasoning = config.request_options.reasoning;
        crate::apply_thinking_selection(
            &mut config.request_options,
            config.thinking_selection,
            configured_reasoning,
        );
        let tool_dir = config.tool_dir.canonicalize().with_context(|| {
            format!(
                "tool directory does not exist: {}",
                config.tool_dir.display()
            )
        })?;
        let tool_workspace = ToolWorkspace::local(&tool_dir)?;
        let command_executor: Arc<dyn ToolCommandExecutor> =
            Arc::new(LocalToolCommandExecutor::default());
        let context_files = if config.no_context_files {
            Vec::new()
        } else {
            let agent_dir = config
                .agent_user_dir
                .parent()
                .unwrap_or(&config.agent_user_dir);
            context_files::load_project_context_files(&tool_dir, agent_dir)
        };
        let system_prompt = agent::build_system_prompt(
            config.system_prompt.as_deref(),
            &config.append_system_prompt,
            &context_files,
        );
        let mut subagent_config = SubagentConfig::from_run_config(&config);
        subagent_config.system_prompt = system_prompt.clone();
        let image_resize = subagent_config
            .provider_client(None)?
            .model_image_resize()
            .cloned();
        // The durable runtime always runs commands through the local executor,
        // so `sandbox_active` stays false: the axes describe intent, not a
        // confinement that is actually in force. The file tools still honor the
        // axes the caller asked for.
        let permission = SessionPermissions::from_axes(
            crate::permission_axes_for_config(&config),
            PermissionRules::load_project(&tool_dir)?,
            false,
        );
        let access = permission.file_access();
        tool_workspace.set_file_access(access.read_outside, access.write_outside);
        Ok(Self {
            runtime: Arc::new(Runtime {
                tool_dir,
                tool_workspace,
                command_executor,
                system_prompt,
                permission_mode: config.permission_mode,
                permission,
                request_options: config.request_options,
                subagent_config,
                mcp_config: config.mcp,
                image_resize,
                conversations: Mutex::new(HashMap::new()),
            }),
        })
    }

    /// The permission mode every Durable agent tool call is authorized with.
    pub fn permission_mode(&self) -> PermissionMode {
        self.runtime.permission_mode
    }

    pub fn generation_engine(&self) -> Arc<dyn GenerationEngine> {
        Arc::new(Engine {
            runtime: Arc::clone(&self.runtime),
        })
    }

    pub fn tool_executor(&self) -> Arc<dyn DurableToolExecutor> {
        Arc::new(Tools {
            runtime: Arc::clone(&self.runtime),
        })
    }
}

impl Runtime {
    async fn conversation(&self, id: ConversationId) -> Result<Arc<Mutex<ConversationState>>> {
        if let Some(state) = self.conversations.lock().await.get(&id) {
            return Ok(Arc::clone(state));
        }
        let state = Arc::new(Mutex::new(ConversationState {
            provider: self.subagent_config.provider_client(None)?,
            mcp: mcp::McpClientManager::new(self.mcp_config.clone(), self.tool_dir.clone()),
            goal: GoalState::default(),
            todos: TodoState::default(),
            codemode_store: codemode::CodeModeStore::default(),
            codemode_cells: codemode::CellRegistry::default(),
            session_allowed_tools: HashSet::new(),
            permission: self.permission.clone(),
        }));
        let mut conversations = self.conversations.lock().await;
        Ok(Arc::clone(conversations.entry(id).or_insert(state)))
    }

    async fn generate(&self, request: GenerationRequest) -> Result<GenerationStep> {
        let conversation = self
            .conversation(request.submission.conversation_id)
            .await?;
        let mut state = conversation.lock().await;
        let messages = transcript_messages(&request.transcript)?;
        // MCP definitions are only known after the connection attempt, so the
        // tool loadout is computed afterwards, matching the interactive loop.
        let state = &mut *state;
        state.mcp.connect(&state.permission, None).await;
        let tool_specs = agent::current_model_tool_specs(
            &messages,
            &state.mcp,
            None,
            None,
            crate::CodeModeMode::On,
            None,
            false,
        )?;

        let mut cancellation = request.cancellation.clone();
        let started = Instant::now();
        let mut streamed_text = String::new();
        let mut aborted = false;
        let completion = {
            let mut on_text = |text: &str| {
                streamed_text.push_str(text);
                Ok(())
            };
            let completion = state.provider.complete(
                &messages,
                &self.system_prompt,
                &tool_specs,
                &self.request_options,
                &mut on_text,
            );
            tokio::pin!(completion);
            tokio::select! {
                biased;
                _ = wait_for_cancel(&mut cancellation) => {
                    aborted = true;
                    None
                }
                result = &mut completion => Some(result),
            }
        };
        if aborted {
            return Ok(GenerationStep::Aborted {
                reason: Some("generation aborted".to_owned()),
            });
        }
        let completion = completion
            .context("Durable generation produced no provider response")?
            .context("Durable provider request failed")?;
        if completion.stop_reason.as_deref() == Some("aborted") {
            return Ok(GenerationStep::Aborted {
                reason: Some("provider request aborted".to_owned()),
            });
        }
        if completion.stop_reason.as_deref() == Some("error") {
            bail!(
                "provider request failed: {}",
                completion
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "the provider reported an error".to_owned())
            );
        }
        if completion.stop_reason.as_deref() == Some("length") && !completion.tool_calls.is_empty()
        {
            bail!(
                "generation stopped at the output token limit, so its tool calls may be truncated and were not executed"
            );
        }

        let (provider_id, api, model_id) = state.provider.history_identity();
        let thinking_level = self
            .request_options
            .reasoning
            .map(|level| format!("{level:?}").to_ascii_lowercase());
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let (message, tool_calls) = agent::assistant_message_from_completion(
            &completion,
            provider_id,
            api,
            model_id,
            thinking_level,
            &streamed_text,
            unix_timestamp_ms(),
            Some(duration_ms),
        );
        let entry = EntryDraft {
            kind: AGENT_MESSAGE_ENTRY_KIND.to_owned(),
            model: Some(vec![serde_json::to_value(&message)?]),
            data: None,
            head: Some(EntryHead::SelfEntry),
            edits: Vec::new(),
        };
        if tool_calls.is_empty() {
            return Ok(GenerationStep::Answer {
                entry,
                result: json!({
                    "text": completion.text,
                    "stopReason": completion.stop_reason,
                    "responseId": completion.response_id,
                    "usage": completion.usage,
                    "durationMs": duration_ms,
                }),
            });
        }
        Ok(GenerationStep::ToolCalls {
            entry,
            calls: tool_calls
                .into_iter()
                .map(|call| DurableToolCall {
                    id: call.id,
                    name: call.name,
                    input: call.input,
                    arguments_error: call.arguments_error,
                })
                .collect(),
        })
    }

    async fn execute_tool(
        &self,
        call: DurableToolCall,
        context: DurableToolContext,
    ) -> Result<DurableToolResult> {
        let conversation = self.conversation(context.conversation_id).await?;
        let mut state = conversation.lock().await;
        // A restart can resume directly on a tool task, so MCP definitions must
        // be available before dispatch rather than only after a generation pass.
        let state = &mut *state;
        state.mcp.connect(&state.permission, None).await;
        let tool_call = model::ToolCall {
            id: call.id,
            name: call.name,
            input: call.input,
            arguments_error: call.arguments_error,
        };
        let image_resize = self.image_resize.clone();
        let cancellation = CancellationToken::new();
        let mut abort = context.cancellation.clone();
        // No frontend is attached to a Durable task, and this dispatch has no
        // reviewer, so anything the policy does not allow outright fails closed
        // instead of being auto-approved.
        let boundary = crate::tools::permission_boundary(&tool_call, &state.permission);
        let permission_call =
            crate::permissions::PermissionCall::new(&tool_call.name, &tool_call.input);
        let decision =
            crate::permissions::decide(&permission_call, &state.permission.context(boundary));
        if !decision.is_allowed() {
            let reason = match decision.action {
                DecisionAction::Deny => format!(
                    "permission policy refused tool {:?}: {}",
                    tool_call.name, decision.reason
                ),
                DecisionAction::Allow => unreachable!("an allowed decision is handled above"),
                DecisionAction::Ask | DecisionAction::Review => format!(
                    "tool {:?} requires permission ({}), but a Durable task has no frontend to ask",
                    tool_call.name, decision.reason
                ),
            };
            let message = agent::tool_result_message_with_blocks_and_details(
                &tool_call,
                reason,
                true,
                None,
                Vec::new(),
                None,
                None,
                None,
            );
            return Ok(DurableToolResult {
                output: json!({ "details": null, "durationMs": null, "aborted": false }),
                is_error: true,
                model: vec![serde_json::to_value(&message)?],
            });
        }
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut persist_plan = |_plan: &PlanState| Ok(());
        let mut persist_codemode_store = |_writes: &codemode::StoreWrites| Ok(());
        let mut execution_started_at = None;
        let (result, aborted) = {
            let execution = tools::execute(tools::ToolExecuteContext {
                call: &tool_call,
                root: &self.tool_dir,
                workspace: &self.tool_workspace,
                command_executor: &self.command_executor,
                permissions: &mut state.permission,
                reviewer: None,
                interaction: None,
                session_allowed_tools: &mut state.session_allowed_tools,
                mcp: &mut state.mcp,
                goal: &mut state.goal,
                todos: &mut state.todos,
                persist_goal: &mut persist_goal,
                persist_todos: &mut persist_todos,
                persist_plan: &mut persist_plan,
                emit_event: &mut emit_event,
                codemode_store: &mut state.codemode_store,
                codemode_cells: &mut state.codemode_cells,
                persist_codemode_store: &mut persist_codemode_store,
                subagent_config: &self.subagent_config,
                background_subagents: None,
                cancellation: &cancellation,
                allowed_tools: None,
                model_image_resize: image_resize.as_ref(),
                execution_started_at: &mut execution_started_at,
                plugins: None,
                session_id: "",
                session_search: None,
                plugin_actions: None,
            });
            tokio::pin!(execution);
            let mut aborted = false;
            let outcome = tokio::select! {
                biased;
                _ = wait_for_cancel(&mut abort) => {
                    aborted = true;
                    None
                }
                result = &mut execution => Some(result),
            };
            let result = match outcome {
                Some(result) => result,
                // Ask the tool to stop at its own safe boundary, then let it
                // settle so file locks and child processes are released before
                // the phase returns to the Harness.
                None => {
                    cancellation.cancel();
                    execution.await
                }
            };
            (result, aborted)
        };
        let duration_ms = execution_started_at
            .map(|started| started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
        let message = agent::tool_result_message_with_blocks_and_details(
            &tool_call,
            result.content,
            result.is_error,
            duration_ms,
            result.content_blocks,
            result.ordered_content,
            result.details.clone(),
            result.usage,
        );
        Ok(DurableToolResult {
            output: json!({
                "details": result.details,
                "durationMs": duration_ms,
                "aborted": aborted,
            }),
            is_error: result.is_error,
            model: vec![serde_json::to_value(&message)?],
        })
    }
}

struct Engine {
    runtime: Arc<Runtime>,
}

impl GenerationEngine for Engine {
    fn generate<'a>(&'a self, request: GenerationRequest) -> GenerationFuture<'a> {
        Box::pin(async move { self.runtime.generate(request).await })
    }
}

struct Tools {
    runtime: Arc<Runtime>,
}

impl DurableToolExecutor for Tools {
    fn replay_policy(&self, tool_name: &str) -> ToolReplayPolicy {
        // Only inspection tools are safe to repeat. Every other tool can change
        // something outside the journal, and none of them receives a key the
        // external system would deduplicate, so none may claim idempotency.
        match tool_name {
            "read" | "grep" | "find" | "ls" | "glob" | "tool_search" | "todo" | "goal" => {
                ToolReplayPolicy::ReplaySafe
            }
            _ => ToolReplayPolicy::AtLeastOnce,
        }
    }

    fn execute<'a>(
        &'a self,
        call: DurableToolCall,
        context: DurableToolContext,
    ) -> DurableToolFuture<'a> {
        Box::pin(async move { self.runtime.execute_tool(call, context).await })
    }
}

/// Rebuild the provider transcript from committed Durable entries.
fn transcript_messages(entries: &[EntryRecord]) -> Result<Vec<model::Message>> {
    let mut messages = Vec::new();
    for entry in entries {
        if entry.kind != AGENT_MESSAGE_ENTRY_KIND && entry.kind != AGENT_TOOL_RESULT_ENTRY_KIND {
            continue;
        }
        let values = entry.model.as_ref().with_context(|| {
            format!(
                "Durable entry {} of kind {:?} has no model-facing message",
                entry.id, entry.kind
            )
        })?;
        for value in values {
            messages.push(serde_json::from_value(value.clone()).with_context(|| {
                format!(
                    "Durable entry {} of kind {:?} is not an agent message",
                    entry.id, entry.kind
                )
            })?);
        }
    }
    Ok(messages)
}

async fn wait_for_cancel(cancellation: &mut watch::Receiver<bool>) {
    loop {
        if *cancellation.borrow_and_update() {
            return;
        }
        if cancellation.changed().await.is_err() {
            return;
        }
    }
}

fn unix_timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn entry(id: i64, kind: &str, model: Option<Vec<Value>>) -> EntryRecord {
        EntryRecord {
            id: serde_json::from_value(json!(id)).unwrap(),
            conversation_id: serde_json::from_value(json!(1)).unwrap(),
            kind: kind.to_owned(),
            model,
            data: None,
            head: None,
            edits: Vec::new(),
            by_task_id: None,
        }
    }

    #[test]
    fn transcript_keeps_agent_messages_in_commit_order() {
        let user = serde_json::to_value(model::Message::User("hello".to_owned())).unwrap();
        let assistant = serde_json::to_value(model::Message::Assistant {
            text: "hi".to_owned(),
            tool_calls: Vec::new(),
            usage: None,
            stop_reason: Some("stop".to_owned()),
            response_id: None,
            replay: None,
        })
        .unwrap();
        let entries = vec![
            entry(1, AGENT_MESSAGE_ENTRY_KIND, Some(vec![user])),
            entry(2, "signal_received", None),
            entry(3, AGENT_MESSAGE_ENTRY_KIND, Some(vec![assistant])),
        ];
        let messages = transcript_messages(&entries).unwrap();
        assert_eq!(messages.len(), 2);
        assert!(matches!(&messages[0], model::Message::User(text) if text == "hello"));
        assert!(matches!(&messages[1], model::Message::Assistant { text, .. } if text == "hi"));
    }

    #[test]
    fn transcript_rejects_a_message_entry_without_model_content() {
        let entries = vec![entry(1, AGENT_MESSAGE_ENTRY_KIND, None)];
        let error = transcript_messages(&entries).unwrap_err().to_string();
        assert!(error.contains("no model-facing message"), "{error}");
    }

    #[test]
    fn user_entry_is_deterministic_for_one_prompt() {
        let first = user_entry("fix the build").unwrap();
        let second = user_entry("fix the build").unwrap();
        assert_eq!(first, second);
        assert_eq!(first.kind, AGENT_MESSAGE_ENTRY_KIND);
        assert!(user_entry("  ").is_err());
    }
}
