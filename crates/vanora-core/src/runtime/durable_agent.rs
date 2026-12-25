//! Durable agent workflow backed by Vanora's ordinary coding-agent runtime.
//!
//! The Durable Harness owns the step loop: one generation phase per model
//! request and one persisted child task per emitted tool call. This module
//! supplies the two backends that loop needs — a provider request and a tool
//! dispatcher — from the same runtime pieces an ordinary [`crate::runtime::AgentSession`]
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
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::runtime::agent::deferred_tools::{Discovery, SearchScope, lookup_names};
use crate::runtime::storage::durable::{
    ConversationId, DurableToolCall, DurableToolContext, DurableToolExecutor, DurableToolFuture,
    DurableToolResult, EntryDraft, EntryHead, EntryRecord, GenerationEngine, GenerationFuture,
    GenerationRequest, GenerationStep, ToolReplayPolicy,
};
use anyhow::{Context, Result, bail};
use serde_json::json;
use tokio::sync::{Mutex, watch};

use crate::runtime::{
    AgentEvent, CancellationToken, GoalState, PermissionMode, ProviderRequestOptions, RunConfig,
    SubagentConfig, TodoState, VanoraSettings, agent, codemode, context_files, mcp, model,
    permissions::{AutoReviewer, PermissionAxes, PlanState, SessionPermissions},
    provider,
    sandbox::resources::AccessReview,
    session::{SessionToolRuntime, active_system_prompt},
    tools, workflow,
};

/// Entry kind holding one ordinary Vanora agent message.
pub const AGENT_MESSAGE_ENTRY_KIND: &str = "message";
/// Entry kind holding one tool result produced by a Durable tool task.
pub const AGENT_TOOL_RESULT_ENTRY_KIND: &str = "tool_result";

/// Maximum number of idle Durable conversation states kept in memory.
const MAX_CACHED_CONVERSATIONS: usize = 32;
/// Duration after which an idle Durable conversation state is evicted so MCP
/// subprocesses and CodeMode runtimes do not leak indefinitely.
const CONVERSATION_IDLE_TTL: Duration = Duration::from_secs(15 * 60);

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

struct CachedConversation {
    state: Arc<Mutex<ConversationState>>,
    last_used: Instant,
}

struct Runtime {
    tool_dir: PathBuf,
    system_prompt: String,
    permission_mode: PermissionMode,
    permission_axes: PermissionAxes,
    workspace_trusted: bool,
    web_search_enabled: bool,
    action_review: crate::runtime::ActionReviewSettings,
    request_options: ProviderRequestOptions,
    subagent_config: SubagentConfig,
    mcp_config: mcp::McpConfig,
    image_resize: Option<crate::runtime::ModelImageResizeOptions>,
    conversations: Mutex<HashMap<ConversationId, CachedConversation>>,
}

/// Mutable session state shared by every phase of one Durable conversation.
struct ConversationState {
    provider: provider::ProviderClient,
    mcp: mcp::McpClientManager,
    goal: GoalState,
    todos: TodoState,
    codemode_store: codemode::CodeModeStore,
    workflows: workflow::WorkflowRegistry,
    session_allowed_tools: HashSet<String>,
    tool_runtime: SessionToolRuntime,
    last_messages: Vec<model::Message>,
}

impl DurableAgentBackend {
    /// Build the backends using the server's already-resolved workspace settings.
    /// Only trusted workspaces may contribute a project settings layer.
    pub fn new(config: &RunConfig, settings: &VanoraSettings) -> Result<Self> {
        let mut config = config.clone();
        let configured_reasoning = config.request_options.reasoning;
        crate::runtime::apply_thinking_selection(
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
        anyhow::ensure!(
            tool_dir.is_dir(),
            "tool directory is not a directory: {}",
            tool_dir.display()
        );
        let context_files = if config.no_context_files {
            Vec::new()
        } else {
            let agent_dir = config
                .agent_user_dir
                .parent()
                .unwrap_or(&config.agent_user_dir);
            context_files::load_context_files(
                config.workspace_trusted.then_some(tool_dir.as_path()),
                agent_dir,
                None,
            )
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
        let permission_axes = crate::runtime::permission_axes_for_config(&config);
        if !config.workspace_trusted {
            config.mcp.clear_project_overlay();
        }
        Ok(Self {
            runtime: Arc::new(Runtime {
                tool_dir,
                system_prompt,
                permission_mode: config.permission_mode,
                permission_axes,
                workspace_trusted: config.workspace_trusted,
                web_search_enabled: settings.web_search_enabled,
                action_review: settings.action_review.clone(),
                request_options: config.request_options,
                subagent_config,
                mcp_config: config.mcp,
                image_resize,
                conversations: Mutex::new(HashMap::new()),
            }),
        })
    }

    /// The server's legacy startup permission mode.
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
    async fn cleanup_conversations(evicted: Vec<Arc<Mutex<ConversationState>>>) {
        for state in evicted {
            let mut guard = state.lock().await;
            guard.workflows.clear();
            guard.mcp.close_all().await;
        }
    }

    async fn evict_conversation(&self, id: ConversationId) {
        let evicted = {
            let mut conversations = self.conversations.lock().await;
            if conversations
                .get(&id)
                .is_some_and(|entry| Arc::strong_count(&entry.state) == 1)
            {
                conversations.remove(&id).map(|entry| entry.state)
            } else {
                None
            }
        };
        if let Some(state) = evicted {
            Self::cleanup_conversations(vec![state]).await;
        }
    }

    async fn prune_conversations(&self, max_entries: usize, ttl: Duration) {
        let now = Instant::now();
        let evicted = {
            let mut conversations = self.conversations.lock().await;
            let mut expired_ids = Vec::new();
            for (&id, entry) in conversations.iter() {
                if Arc::strong_count(&entry.state) == 1
                    && now.saturating_duration_since(entry.last_used) >= ttl
                {
                    expired_ids.push(id);
                }
            }
            let mut removed = Vec::new();
            for id in expired_ids {
                if let Some(entry) = conversations.remove(&id) {
                    removed.push(entry.state);
                }
            }
            while conversations.len() > max_entries {
                let oldest = conversations
                    .iter()
                    .filter(|(_, entry)| Arc::strong_count(&entry.state) == 1)
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(&id, _)| id);
                let Some(oldest) = oldest else {
                    break;
                };
                if let Some(entry) = conversations.remove(&oldest) {
                    removed.push(entry.state);
                }
            }
            removed
        };
        Self::cleanup_conversations(evicted).await;
    }

    async fn conversation(&self, id: ConversationId) -> Result<Arc<Mutex<ConversationState>>> {
        {
            let mut conversations = self.conversations.lock().await;
            if let Some(entry) = conversations.get_mut(&id) {
                entry.last_used = Instant::now();
                return Ok(Arc::clone(&entry.state));
            }
        }
        self.prune_conversations(
            MAX_CACHED_CONVERSATIONS.saturating_sub(1),
            CONVERSATION_IDLE_TTL,
        )
        .await;
        let mut tool_runtime = SessionToolRuntime::new(
            &self.tool_dir,
            None,
            self.permission_axes,
            self.workspace_trusted,
            None,
        )?;
        tool_runtime
            .permissions
            .web_search
            .set_enabled(self.web_search_enabled);
        tool_runtime
            .permissions
            .action_review
            .configure(self.action_review.clone());
        tool_runtime.permissions.action_review = tool_runtime
            .permissions
            .action_review
            .with_origin(crate::runtime::action_review::Origin::Durable);
        let state = Arc::new(Mutex::new(ConversationState {
            provider: self.subagent_config.provider_client(None)?,
            mcp: mcp::McpClientManager::new(self.mcp_config.clone(), self.tool_dir.clone()),
            goal: GoalState::default(),
            todos: TodoState::default(),
            codemode_store: codemode::CodeModeStore::default(),
            workflows: workflow::WorkflowRegistry::default(),
            session_allowed_tools: HashSet::new(),
            tool_runtime,
            last_messages: Vec::new(),
        }));
        let result = {
            let mut conversations = self.conversations.lock().await;
            let entry = conversations
                .entry(id)
                .or_insert_with(|| CachedConversation {
                    state,
                    last_used: Instant::now(),
                });
            entry.last_used = Instant::now();
            Arc::clone(&entry.state)
        };
        self.prune_conversations(MAX_CACHED_CONVERSATIONS, CONVERSATION_IDLE_TTL)
            .await;
        Ok(result)
    }

    async fn generate(&self, request: GenerationRequest) -> Result<GenerationStep> {
        let conversation_id = request.submission.conversation_id;
        let step = self.generate_inner(request).await;
        match &step {
            Ok(GenerationStep::Answer { .. } | GenerationStep::Aborted { .. }) | Err(_) => {
                self.evict_conversation(conversation_id).await;
            }
            Ok(GenerationStep::ToolCalls { .. }) => {}
        }
        step
    }

    async fn generate_inner(&self, request: GenerationRequest) -> Result<GenerationStep> {
        let conversation = self
            .conversation(request.submission.conversation_id)
            .await?;
        let mut state = conversation.lock().await;
        let messages = transcript_messages(&request.transcript)?;
        if state.last_messages.len() > messages.len() {
            state
                .tool_runtime
                .workspace
                .reset_read_state(!messages.is_empty());
        }
        state
            .tool_runtime
            .workspace
            .ensure_read_state_seeded(&messages)
            .await;
        // MCP definitions are only known after the connection attempt, so the
        // tool loadout is computed afterwards, matching the interactive loop.
        let state = &mut *state;
        state
            .mcp
            .connect(&state.tool_runtime.permissions, None)
            .await;
        let discovery = Discovery::from_messages(&messages)
            .with_json_string_arguments(state.provider.tool_call_uses_json_string());
        let mut cancellation = request.cancellation.clone();
        let names = discovery.names();
        tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancellation) => return Ok(GenerationStep::Aborted {
                reason: Some("generation aborted".to_owned()),
            }),
            _ = state.mcp.prepare_discovery(&names) => {}
        }
        let catalog = model_catalog(
            &state.mcp,
            &self.tool_dir,
            &state.tool_runtime.permissions,
            state.provider.history_identity().2,
            state.goal.current().is_some(),
        )?;

        let mut tool_specs = catalog.visible(&messages, &state.mcp, None);
        if agent::persistent::codex_budget(&state.provider, &self.request_options).is_some() {
            tool_specs.specs.push(agent::persistent::clock_spec());
        }
        // A Durable prompt is stored without a time (see `user_entry`), and
        // nothing but prompts is stored that way here.
        state.tool_runtime.permissions.review_task =
            messages.iter().rev().find_map(|message| match message {
                model::Message::User(text) => Some(Arc::from(text.as_str())),
                _ => None,
            });
        let base =
            agent::model_system_prompt(&self.system_prompt, &mut tool_specs, &state.provider);
        let review = access_review(&state.tool_runtime.permissions);
        let mut system_prompt =
            active_system_prompt(&base, &state.tool_runtime.permissions, review);
        agent::Environment {
            working_directory: &self.tool_dir,
            workspace: &state.tool_runtime.workspace,
            permissions: &state.tool_runtime.permissions,
            executor: state.tool_runtime.command_executor.as_ref(),
            offers_shell: tool_specs.offers_shell(),
            resource_review: review.resources,
        }
        .append_to(&mut system_prompt);
        let mut options = self.request_options.clone();
        let timestamp = unix_timestamp_ms();
        let client_deadline = agent::persistent::prepare_codex_request(
            &state.provider,
            &messages,
            timestamp,
            &mut options,
        );
        let started = Instant::now();
        let stream_timing = std::sync::Mutex::new(agent::ResponseStreamTiming::new(started));
        let mut streamed_text = String::new();
        let mut aborted = false;
        let completion = {
            let mut on_text = |text: &str| {
                stream_timing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .observe_text(text, Instant::now());
                streamed_text.push_str(text);
                Ok(())
            };
            let mut on_stream_event = |event| {
                stream_timing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .observe_stream_event(&event, Instant::now());
                Ok(())
            };
            let completion = state.provider.complete_with_stream_events(
                &messages,
                &system_prompt,
                &tool_specs.specs,
                &options,
                &mut on_text,
                &mut on_stream_event,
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
        let thinking_level = self.request_options.thinking_name().map(str::to_owned);
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let (mut message, tool_calls) = agent::assistant_message_from_completion(
            &completion,
            provider_id,
            api,
            model_id,
            thinking_level,
            &streamed_text,
            if client_deadline.is_some() {
                timestamp
            } else {
                unix_timestamp_ms()
            },
            Some(duration_ms),
        );
        if let model::Message::Assistant {
            replay: Some(replay),
            ..
        } = &mut message
        {
            replay.reasoning_deadline_ms = replay.reasoning_deadline_ms.or(client_deadline);
        }
        stream_timing
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .apply_to_message(&mut message, false);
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
        // A tool task can restart without its generation's in-memory transcript.
        // Save the reviewed contract with the task, never in the provider message.
        let mut fork_messages = messages;
        fork_messages.push(message);
        state.last_messages = fork_messages;
        Ok(GenerationStep::ToolCalls {
            entry,
            calls: tool_calls
                .into_iter()
                .map(|mut call| {
                    if call.name == "tool_call"
                        && let Err(error) = discovery.seal(&mut call, &catalog, &state.mcp)
                    {
                        // Only carry safe rejection metadata across a restart, never the invalid input.
                        call.input = json!({"rejection": error.details()});
                        call.arguments_error = Some(error.to_string());
                    }
                    DurableToolCall {
                        id: call.id,
                        name: call.name,
                        input: call.input,
                        arguments_error: call.arguments_error,
                    }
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
        state
            .mcp
            .connect(&state.tool_runtime.permissions, None)
            .await;
        state
            .tool_runtime
            .workspace
            .ensure_read_state_seeded(&state.last_messages)
            .await;
        let original = model::ToolCall {
            id: call.id,
            name: call.name,
            input: call.input,
            arguments_error: call.arguments_error,
        };
        let image_resize = self.image_resize.clone();
        let cancellation = CancellationToken::new();
        let mut abort = context.cancellation.clone();
        // Human approvals still require a connected frontend. The shared
        // authorization path can use an automatic reviewer if policy enables it.
        let reviewer = crate::runtime::auto_review::ProviderAutoReviewer::new(
            &state.provider,
            &self.request_options,
        );
        let mut target = None;
        let mut immediate = None;
        if matches!(original.name.as_str(), "tool_search" | "tool_call") {
            let names = lookup_names(&original);
            tokio::select! {
                biased;
                _ = wait_for_cancel(&mut abort) => bail!("Tool execution aborted"),
                _ = state.mcp.prepare_discovery(&names) => {}
            }
            let catalog = model_catalog(
                &state.mcp,
                &self.tool_dir,
                &state.tool_runtime.permissions,
                state.provider.history_identity().2,
                state.goal.current().is_some(),
            )?;
            let visible = catalog.visible(&[], &state.mcp, None);
            let prepared: Result<()> = async {
                anyhow::ensure!(
                    visible.specs.iter().any(|tool| tool.name == original.name),
                    "Tool not available"
                );
                if let Some(error) = original.arguments_error_message() {
                    bail!("{error}");
                }
                let mut authorized_call = original.clone();
                if original.name == "tool_search" {
                    let spec = visible
                        .specs
                        .iter()
                        .find(|spec| spec.name == original.name)
                        .context("Tool not available")?;
                    if let Err(error) =
                        tools::prepare_call_with_schema(&mut authorized_call, &spec.input_schema)
                    {
                        immediate = Some(tools::argument_validation_result(&original.name, error));
                        return Ok(());
                    }
                }
                tools::authorize(
                    &authorized_call,
                    &self.tool_dir,
                    &mut state.tool_runtime.permissions,
                    None,
                    &mut state.session_allowed_tools,
                    &cancellation,
                    Some(&reviewer),
                )
                .await?;
                if original.name == "tool_search" {
                    let (content, details) = Discovery::from_messages(&state.last_messages)
                        .with_json_string_arguments(state.provider.tool_call_uses_json_string())
                        .search(
                            &authorized_call.input,
                            SearchScope {
                                catalog: &catalog,
                                direct: &visible.specs,
                                mcp: &state.mcp,
                                base_prompt: &self.system_prompt,
                                inline_budget: None,
                                budget: match state.provider.context_window() {
                                    0 => 8192,
                                    window => window.saturating_sub(
                                        provider::estimate::estimate_context_tokens(
                                            &state.last_messages,
                                            &self.system_prompt,
                                            &visible.specs,
                                        ),
                                    ),
                                },
                            },
                        )?;
                    let mut result = tools::ToolResult::text(content, false);
                    result.details = Some(details);
                    immediate = Some(result);
                } else {
                    target = Some(Discovery::unseal(&original, &catalog, &state.mcp)?);
                }
                Ok(())
            }
            .await;
            if let Err(error) = prepared {
                let mut result = tools::ToolResult::text(error.to_string(), true);
                if original.name == "tool_call" && original.arguments_error.is_some() {
                    result.details = original.input.get("rejection").cloned();
                } else if let Some(rejection) =
                    error.downcast_ref::<agent::deferred_tools::Rejection>()
                {
                    result.details = Some(rejection.details());
                }
                immediate = Some(result);
            }
        } else if state.mcp.is_indirect(&original.name) {
            immediate = Some(tools::ToolResult::text(
                "Use tool_search and tool_call for deferred MCP tools".into(),
                true,
            ));
        }
        let tool_call = target.as_ref().unwrap_or(&original);
        let codex_clock =
            agent::persistent::codex_budget(&state.provider, &self.request_options).is_some();
        // A resumed direct call can outlive its request's tool list. Validate
        // the registered schema, leaving disabled web search to the permission
        // gate. A bridge target already passed validation against its sealed schema.
        let direct_schema = if immediate.is_some()
            || target.is_some()
            || (tool_call.name == "web_search"
                && !state.tool_runtime.permissions.web_search.enabled())
        {
            None
        } else if codex_clock && tool_call.name == agent::persistent::CLOCK_TOOL {
            Some(agent::persistent::clock_spec().input_schema)
        } else {
            tools::registered_input_schema(&tool_call.name, &state.mcp, None)
        };
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut persist_plan = |_plan: &PlanState| Ok(());
        let mut persist_codemode_store = |_writes: &codemode::StoreWrites| Ok(());
        let mut execution_started_at = None;
        let mut subagent_config = self.subagent_config.clone();
        subagent_config.fork_messages = agent::tool_call_requests_subagent_fork(tool_call)
            .then(|| Arc::from(state.last_messages.as_slice()));
        let (result, aborted) = if let Some(result) = immediate {
            (result, false)
        } else {
            let steering = Default::default();
            let execution = tools::execute(tools::ToolExecuteContext {
                call: tool_call,
                input_schema: direct_schema.as_ref(),
                root: &self.tool_dir,
                workspace: &state.tool_runtime.workspace,
                command_executor: &state.tool_runtime.command_executor,
                desktop: None,
                codex_clock,
                permissions: &mut state.tool_runtime.permissions,
                reviewer: Some(&reviewer),
                interaction: None,
                queue: None,
                steering: &steering,
                session_allowed_tools: &mut state.session_allowed_tools,
                mcp: &mut state.mcp,
                goal: &mut state.goal,
                todos: &mut state.todos,
                persist_goal: &mut persist_goal,
                persist_todos: &mut persist_todos,
                publish_preview: None,
                persist_plan: &mut persist_plan,
                emit_event: &mut emit_event,
                codemode_store: &mut state.codemode_store,
                workflows: &mut state.workflows,
                persist_codemode_store: &mut persist_codemode_store,
                subagent_config: &subagent_config,
                background_subagents: None,
                cancellation: &cancellation,
                allowed_tools: None,
                model_image_resize: image_resize.as_ref(),
                execution_started_at: &mut execution_started_at,
                plugins: None,
                session_id: "",
                session_search: None,
                plugin_actions: None,
                multi_user_mode: crate::runtime::multi_user::SuperAgentTurnMode::SingleUser,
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
            &original,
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
                "reviewUsage": reviewer.take_usage(),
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

    fn release<'a>(
        &'a self,
        conversation_id: ConversationId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(self.runtime.evict_conversation(conversation_id))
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
            "read" | "grep" | "find" | "ls" | "glob" | "tool_search" | "todo" | "goal" | "ps" => {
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
        Box::pin(async move {
            let (id, name) = (call.id.clone(), call.name.clone());
            let error = match self.runtime.execute_tool(call, context).await {
                Ok(result) => return Ok(result),
                Err(error) => format!("{error:#}"),
            };
            // The transcript needs an answer to every call, also to one that
            // was aborted or could not start.
            let failed = model::ToolCall {
                id,
                name,
                input: json!({}),
                arguments_error: None,
            };
            let message = agent::tool_result_message_with_blocks_and_details(
                &failed,
                error.clone(),
                true,
                None,
                Vec::new(),
                None,
                None,
                None,
            );
            Ok(DurableToolResult {
                output: json!({ "error": error }),
                is_error: true,
                model: vec![serde_json::to_value(&message)?],
            })
        })
    }
}

/// Durable executions have no interactive approval channel, so only the
/// automatic reviewer can approve a request.
fn access_review(permissions: &SessionPermissions) -> AccessReview {
    AccessReview::new(None, permissions.effective_axes().auto_review)
}

fn model_catalog(
    mcp: &mcp::McpClientManager,
    root: &std::path::Path,
    permissions: &SessionPermissions,
    model: &str,
    has_goal: bool,
) -> Result<agent::ModelToolCatalog> {
    let mut catalog = agent::ModelToolCatalog::new(
        mcp,
        None,
        None,
        crate::runtime::CodeModeMode::On,
        false,
        false,
        // The durable runner has no provider client; the id heuristic applies.
        agent::EditToolPreference::for_model(model, None),
    )?;
    if !permissions.web_search.enabled() {
        catalog.disable_web_search();
    }
    if !permissions.action_review.enabled() {
        catalog.remove(crate::runtime::action_review::TOOL_NAME);
    }
    // Durable conversations have neither a Team session ID nor a child run inbox.
    catalog.remove("send_message");
    catalog.promote_goal_if_present(has_goal);
    catalog.apply_sandbox_tools(permissions, access_review(permissions));
    Ok(catalog.for_turn(root, permissions, false).into_owned())
}

/// Rebuild the provider transcript from committed Durable entries.
fn transcript_messages(entries: &[EntryRecord]) -> Result<Vec<model::Message>> {
    let mut messages = Vec::new();
    for entry in entries {
        if entry.kind != AGENT_MESSAGE_ENTRY_KIND && entry.kind != AGENT_TOOL_RESULT_ENTRY_KIND {
            continue;
        }
        // Earlier versions stored no message for a tool that was aborted before
        // it ran.
        if entry.kind == AGENT_TOOL_RESULT_ENTRY_KIND && entry.model.is_none() {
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
            entry(3, AGENT_TOOL_RESULT_ENTRY_KIND, None),
            entry(4, AGENT_MESSAGE_ENTRY_KIND, Some(vec![assistant])),
        ];
        let messages = transcript_messages(&entries).unwrap();
        assert_eq!(messages.len(), 2);
        assert!(matches!(&messages[0], model::Message::User(text) if text == "hello"));
        assert!(matches!(&messages[1], model::Message::Assistant { text, .. } if text == "hi"));
    }

    #[test]
    fn transcript_rejects_a_message_entry_without_model_content() {
        let entries = vec![entry(1, AGENT_MESSAGE_ENTRY_KIND, None)];
        assert!(transcript_messages(&entries).is_err());
    }

    #[test]
    fn durable_model_tools_respect_session_capabilities() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mcp = mcp::McpClientManager::empty(root.path().to_owned());
        let permissions = crate::runtime::permissions::SessionPermissions::new(
            crate::runtime::PermissionPreset::FullAccess,
            Default::default(),
            false,
        );
        let defaults = model_catalog(&mcp, root.path(), &permissions, "claude-sonnet-4", false)?
            .visible(&[], &mcp, None);
        assert_eq!(
            defaults.specs.iter().any(|tool| tool.name == "web_search"),
            !tools::search_disabled_by_env()
        );

        assert!(
            defaults
                .specs
                .iter()
                .all(|tool| !tool.name.starts_with("team_") && tool.name != "send_message")
        );
        permissions.web_search.set_enabled(false);
        let disabled = model_catalog(&mcp, root.path(), &permissions, "claude-sonnet-4", false)?
            .visible(&[], &mcp, None);
        assert!(disabled.specs.iter().any(|tool| tool.name == "web_fetch"));
        assert!(disabled.specs.iter().any(|tool| tool.name == "codemode"));
        assert!(disabled.specs.iter().all(|tool| tool.name != "web_search"));
        Ok(())
    }
}
