//! Headless agent loop shared by every frontend.

mod compaction;

use std::{cell::Cell, cell::RefCell, path::Path};
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;

use crate::codemode::{CodeModeStore, StoreWrites};
use crate::{
    AgentEvent, AgentQueueHandle, AssistantStreamEvent, CancellationToken, GoalState,
    InteractionClient, PermissionMode, ProviderRequestOptions, SubagentConfig, TodoState,
    ToolCommandExecutor, ToolWorkspace,
    mcp::McpClientManager,
    model::{
        Completion, Message, PiAssistantContent, PiInputContent, PiTextContent,
        PiToolResultMessage, ToolCall, UserInput,
    },
    provider::ProviderClient,
    subagent_runtime::BackgroundSubagentManager,
    tools,
};

pub(crate) const SYSTEM_PROMPT: &str = "You are Vanora, a coding agent. Use the provided tools to inspect and change the working tree when needed. Use ls to inspect a directory, find to locate paths by glob, and grep to search file contents; these file tools respect ignore rules and stay inside the working directory. Explain the result clearly. File tools resolve paths inside the working directory. Shell commands run with that directory as its current directory. Use bash for short commands. Use process to start long-running commands that should keep running while you continue the conversation; read their output only when useful, and terminate sessions you started when they are no longer needed. Use ask when a user decision or missing preference blocks progress; do not assume an answer. Use goal for the persistent objective of substantial multi-step work: define how success will be checked, record progress, and only complete it with concrete evidence. Pause, resume, or clear a goal only when the user explicitly asks. Use todo to keep an actionable checklist for work with multiple concrete steps, and update item statuses as work progresses. Use subagent for independent work when a configured agent fits; list agents first if you do not know their IDs. Respect permission denials and do not retry the same side effect through another tool.";

pub(crate) async fn run_prompt<F>(
    provider: &ProviderClient,
    messages: &mut Vec<Message>,
    tool_dir: &Path,
    tool_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    goal: &mut GoalState,
    todos: &mut TodoState,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    prompt: String,
    cancellation: &CancellationToken,
    system_prompt: &str,
    allowed_tools: Option<&HashSet<String>>,
    persist: &mut impl FnMut(&Message) -> Result<()>,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    request_options: &ProviderRequestOptions,
    sink: &mut F,
) -> Result<bool>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    let mut codemode_store = CodeModeStore::default();
    let mut persist_codemode_store = |_writes: &StoreWrites| Ok(());
    run_prompt_inner(
        provider,
        messages,
        tool_dir,
        tool_workspace,
        command_executor,
        permission_mode,
        interaction,
        session_allowed_tools,
        mcp,
        goal,
        todos,
        subagent_config,
        background_subagents,
        Some(UserInput::text(prompt)),
        cancellation,
        system_prompt,
        allowed_tools,
        persist,
        persist_goal,
        persist_todos,
        &mut codemode_store,
        &mut persist_codemode_store,
        None,
        request_options,
        sink,
    )
    .await
}

pub(crate) async fn run_prompt_with_queue<F>(
    provider: &ProviderClient,
    messages: &mut Vec<Message>,
    tool_dir: &Path,
    tool_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    goal: &mut GoalState,
    todos: &mut TodoState,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    prompt: Option<UserInput>,
    cancellation: &CancellationToken,
    system_prompt: &str,
    allowed_tools: Option<&HashSet<String>>,
    persist: &mut impl FnMut(&Message) -> Result<()>,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
    queue: &AgentQueueHandle,
    request_options: &ProviderRequestOptions,
    sink: &mut F,
) -> Result<bool>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    run_prompt_inner(
        provider,
        messages,
        tool_dir,
        tool_workspace,
        command_executor,
        permission_mode,
        interaction,
        session_allowed_tools,
        mcp,
        goal,
        todos,
        subagent_config,
        background_subagents,
        prompt,
        cancellation,
        system_prompt,
        allowed_tools,
        persist,
        persist_goal,
        persist_todos,
        codemode_store,
        persist_codemode_store,
        Some(queue),
        request_options,
        sink,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_prompt_inner<F>(
    provider: &ProviderClient,
    messages: &mut Vec<Message>,
    tool_dir: &Path,
    tool_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    goal: &mut GoalState,
    todos: &mut TodoState,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    prompt: Option<UserInput>,
    cancellation: &CancellationToken,
    system_prompt: &str,
    allowed_tools: Option<&HashSet<String>>,
    persist: &mut impl FnMut(&Message) -> Result<()>,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
    queue: Option<&AgentQueueHandle>,
    request_options: &ProviderRequestOptions,
    sink: &mut F,
) -> Result<bool>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    let mut tool_specs = tools::definitions_for(allowed_tools)?;
    tool_specs.extend(mcp.definitions().iter().cloned());
    let starting_from_queue = prompt.is_none();
    let continuing_assistant_tail = starting_from_queue
        && messages.last().is_some_and(|message| {
            matches!(message, Message::Assistant { .. })
                && !compaction::is_checkpoint_message(message)
        });
    if let Some(prompt) = prompt {
        append_message(messages, prompt.into_message(), persist)?;
    }
    let mut turn = 1;
    loop {
        if cancellation.is_cancelled() {
            return finish_cancelled(messages, String::new(), persist, sink).map(|()| true);
        }

        // Pi drains steering at the initial request boundary and after every
        // completed assistant/tool turn, but never aborts the in-flight model
        // request merely because new steering arrived.
        if let Some(queue) = queue {
            let mut steering = queue.take_steering();
            if turn == 1 && continuing_assistant_tail && steering.is_empty() {
                steering = queue.take_follow_up();
            }
            if turn == 1 && starting_from_queue && steering.is_empty() {
                return Ok(false);
            }
            for message in steering {
                append_message(messages, message.into_message(), persist)?;
            }
        }

        let compaction = compaction::compact_if_needed(
            provider,
            messages,
            system_prompt,
            &tool_specs,
            cancellation,
            request_options,
            persist,
        )
        .await?;
        if matches!(compaction, compaction::CompactionOutcome::Cancelled) {
            return finish_cancelled(messages, String::new(), persist, sink).map(|()| true);
        }
        let context_messages = compaction::project_context(messages, provider.history_identity());

        sink(AgentEvent::TurnStart { turn })?;
        let mut streamed_text = String::new();
        let sink_ref = RefCell::new(&mut *sink);
        let sink_error = RefCell::new(None::<String>);
        let stream_started = Cell::new(false);
        let stream_terminal = Cell::new(false);
        let completion = {
            let mut on_text = |text: &str| {
                streamed_text.push_str(text);
                if sink_error.borrow().is_some() {
                    return Err(anyhow::anyhow!("agent event sink already failed"));
                }
                if let Err(error) = (*sink_ref.borrow_mut())(AgentEvent::TextDelta {
                    text: text.to_owned(),
                }) {
                    sink_error.replace(Some(format!("{error:#}")));
                    return Err(error);
                }
                Ok(())
            };
            let mut on_stream_event = |event| {
                match &event {
                    AssistantStreamEvent::Start => stream_started.set(true),
                    AssistantStreamEvent::Done { .. } | AssistantStreamEvent::Error { .. } => {
                        stream_terminal.set(true)
                    }
                    _ => {}
                }
                if sink_error.borrow().is_some() {
                    return Err(anyhow::anyhow!("agent event sink already failed"));
                }
                if let Err(error) = (*sink_ref.borrow_mut())(AgentEvent::AssistantStream { event })
                {
                    sink_error.replace(Some(format!("{error:#}")));
                    return Err(error);
                }
                Ok(())
            };
            let request_started = Instant::now();
            let completion_future = provider.complete_with_stream_events(
                context_messages.as_slice(),
                system_prompt,
                &tool_specs,
                request_options,
                &mut on_text,
                &mut on_stream_event,
            );
            tokio::pin!(completion_future);
            tokio::select! {
                biased;
                result = &mut completion_future => Some((result, request_started.elapsed())),
                _ = cancellation.cancelled() => None,
            }
        };
        drop(sink_ref);
        if let Some(error) = sink_error.into_inner() {
            return Err(anyhow::anyhow!("agent event sink failed: {error}"));
        }
        let Some((completion, duration)) = completion else {
            if stream_started.get() && !stream_terminal.get() {
                sink(AgentEvent::AssistantStream {
                    event: AssistantStreamEvent::Error {
                        reason: "aborted".to_owned(),
                        message: "Request was aborted".to_owned(),
                    },
                })?;
            }
            return finish_cancelled(messages, streamed_text, persist, sink).map(|()| true);
        };
        let mut completion = match completion {
            Ok(completion) => completion,
            Err(error) => {
                let aborted = cancellation.is_cancelled();
                Completion {
                    text: streamed_text.clone(),
                    stop_reason: Some(if aborted { "aborted" } else { "error" }.to_owned()),
                    error_message: Some(if aborted {
                        "Request was aborted".to_owned()
                    } else {
                        format!("{error:#}")
                    }),
                    content: if streamed_text.is_empty() {
                        Vec::new()
                    } else {
                        vec![PiAssistantContent::Text(PiTextContent {
                            text: streamed_text.clone(),
                            text_signature: None,
                        })]
                    },
                    ..Completion::default()
                }
            }
        };

        // The token may be cancelled after the provider future wins the select
        // but before the completion is added to the conversation. Keep all
        // accumulated provider fields and use the common stop-reason gate below.
        if cancellation.is_cancelled() {
            completion.stop_reason = Some("aborted".to_owned());
            completion.error_message = Some("Request was aborted".to_owned());
        }

        let usage = completion.usage.clone();
        let stop_reason = completion.stop_reason.clone();
        let response_id = completion.response_id.clone();
        let error_message = completion.error_message.clone();
        let (provider_id, api, model_id) = provider.history_identity();
        let thinking_level = request_options
            .reasoning
            .map(|level| format!("{level:?}").to_ascii_lowercase());
        let replay = completion.to_pi_assistant_message(
            provider_id,
            api,
            model_id,
            thinking_level,
            &streamed_text,
            unix_timestamp_ms(),
            Some(duration.as_millis().min(u128::from(u64::MAX)) as u64),
        );
        let text = replay.text_projection();
        let tool_calls = replay.tool_call_projection();
        let call_count = tool_calls.len();
        append_message(
            messages,
            Message::Assistant {
                text,
                tool_calls: tool_calls.clone(),
                usage: usage.clone(),
                stop_reason: stop_reason.clone(),
                response_id: response_id.clone(),
                replay: Some(replay),
            },
            persist,
        )?;
        if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
            sink(AgentEvent::TurnEnd {
                turn,
                tool_calls: 0,
                usage,
                stop_reason,
                response_id,
                error_message,
            })?;
            return Ok(false);
        }
        if call_count == 0 {
            sink(AgentEvent::TurnEnd {
                turn,
                tool_calls: 0,
                usage,
                stop_reason,
                response_id,
                error_message,
            })?;
            if let Some(queue) = queue {
                let steering = queue.take_steering();
                if !steering.is_empty() {
                    for message in steering {
                        append_message(messages, message.into_message(), persist)?;
                    }
                    turn = turn.saturating_add(1);
                    continue;
                }

                let follow_up = queue.take_follow_up();
                if !follow_up.is_empty() {
                    for message in follow_up {
                        append_message(messages, message.into_message(), persist)?;
                    }
                    turn = turn.saturating_add(1);
                    continue;
                }
            }
            return Ok(false);
        }

        for (index, call) in tool_calls.iter().enumerate() {
            if cancellation.is_cancelled() {
                finish_cancelled_tool_batch(
                    messages,
                    &tool_calls,
                    index,
                    false,
                    None,
                    persist,
                    sink,
                )?;
                return Ok(true);
            }

            sink(AgentEvent::ToolCallStart {
                id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
                arguments_error: call.arguments_error.clone(),
            })?;

            // Pi rejects every tool call in a length-truncated assistant
            // response, even when the final argument text parses as an object.
            if stop_reason.as_deref() == Some("length") {
                let content = format!(
                    "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                    call.name
                );
                sink(AgentEvent::ToolCallEnd {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    content: content.clone(),
                    is_error: true,
                })?;
                append_message(
                    messages,
                    tool_result_message(call, content, true, None),
                    persist,
                )?;
                continue;
            }

            if !tool_specs
                .iter()
                .any(|tool| tool.name == call.name.as_str())
            {
                let content = format!("Tool \"{}\" not found", call.name);
                sink(AgentEvent::ToolCallEnd {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    content: content.clone(),
                    is_error: true,
                })?;
                append_message(
                    messages,
                    tool_result_message(call, content, true, None),
                    persist,
                )?;
                continue;
            }

            if let Some(content) = call.arguments_error_message() {
                sink(AgentEvent::ToolCallEnd {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    content: content.clone(),
                    is_error: true,
                })?;
                append_message(
                    messages,
                    tool_result_message(call, content, true, None),
                    persist,
                )?;
                continue;
            }

            let previous_goal = goal.clone();
            let previous_todos = todos.clone();
            let tool_started_at = Instant::now();
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => None,
                result = tools::execute(
                    call,
                    tool_dir,
                    tool_workspace,
                    command_executor,
                    permission_mode,
                    interaction,
                    session_allowed_tools,
                    mcp,
                    goal,
                    todos,
                    persist_goal,
                    persist_todos,
                    codemode_store,
                    persist_codemode_store,
                    subagent_config,
                    background_subagents,
                    cancellation,
                    allowed_tools,
                ) => Some(result),
            };
            let Some(mut result) = result else {
                let duration_ms = Some(
                    tool_started_at
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64,
                );
                finish_cancelled_tool_batch(
                    messages,
                    &tool_calls,
                    index,
                    true,
                    duration_ms,
                    persist,
                    sink,
                )?;
                return Ok(true);
            };
            let duration_ms = Some(
                tool_started_at
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            );

            // Goal state is independent session data rather than conversation
            // text. Roll back an in-memory update if the durable append fails,
            // then report the failure to the model as the tool result.
            if call.name == "goal" && *goal != previous_goal {
                if let Err(error) = persist_goal(goal) {
                    *goal = previous_goal;
                    result.content = format!("tool error: could not persist goal state: {error:#}");
                    result.is_error = true;
                }
            }
            if call.name == "todo" && *todos != previous_todos {
                if let Err(error) = persist_todos(todos) {
                    *todos = previous_todos;
                    result.content = format!("tool error: could not persist TODO state: {error:#}");
                    result.is_error = true;
                }
            }

            sink(AgentEvent::ToolCallEnd {
                id: call.id.clone(),
                name: call.name.clone(),
                content: result.content.clone(),
                is_error: result.is_error,
            })?;
            append_message(
                messages,
                tool_result_message(call, result.content, result.is_error, duration_ms),
                persist,
            )?;
        }

        if cancellation.is_cancelled() {
            return finish_cancelled(messages, String::new(), persist, sink).map(|()| true);
        }

        sink(AgentEvent::TurnEnd {
            turn,
            tool_calls: call_count,
            usage,
            stop_reason,
            response_id,
            error_message,
        })?;
        turn = turn.saturating_add(1);
    }
}

fn finish_cancelled<F>(
    messages: &mut Vec<Message>,
    text: String,
    persist: &mut impl FnMut(&Message) -> Result<()>,
    sink: &mut F,
) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    append_message(
        messages,
        Message::Assistant {
            text,
            tool_calls: Vec::new(),
            usage: None,
            stop_reason: Some("aborted".to_owned()),
            response_id: None,
            replay: None,
        },
        persist,
    )?;
    sink(AgentEvent::AgentCancelled)
}

fn unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn tool_result_message(
    call: &ToolCall,
    content: String,
    is_error: bool,
    duration_ms: Option<u64>,
) -> Message {
    let replay = PiToolResultMessage {
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        content: vec![PiInputContent::Text(PiTextContent {
            text: content.clone(),
            text_signature: None,
        })],
        details: None,
        usage: None,
        nested_calls: None,
        is_error,
        timestamp: unix_timestamp_ms(),
        duration_ms,
    };
    Message::ToolResult {
        id: call.id.clone(),
        content,
        is_error,
        replay: Some(replay),
    }
}

fn finish_cancelled_tool_batch<F>(
    messages: &mut Vec<Message>,
    calls: &[ToolCall],
    first_unfinished: usize,
    first_was_started: bool,
    first_duration_ms: Option<u64>,
    persist: &mut impl FnMut(&Message) -> Result<()>,
    sink: &mut F,
) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    for (index, call) in calls.iter().enumerate().skip(first_unfinished) {
        // Cancellation skips argument validation in Pi's prepareToolCall; keep
        // its outcome precedence while the start event still carries any known
        // arguments_error diagnostic.
        let content = if index == first_unfinished && first_was_started {
            "tool execution interrupted by cancellation; side effects may have completed"
        } else {
            "tool was not executed because the agent was cancelled"
        };

        if index != first_unfinished || !first_was_started {
            sink(AgentEvent::ToolCallStart {
                id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
                arguments_error: call.arguments_error.clone(),
            })?;
        }
        append_message(
            messages,
            tool_result_message(
                call,
                content.to_owned(),
                true,
                (index == first_unfinished)
                    .then_some(first_duration_ms)
                    .flatten(),
            ),
            persist,
        )?;
        sink(AgentEvent::ToolCallEnd {
            id: call.id.clone(),
            name: call.name.clone(),
            content: content.to_owned(),
            is_error: true,
        })?;
    }

    finish_cancelled(messages, String::new(), persist, sink)
}

fn append_message(
    messages: &mut Vec<Message>,
    message: Message,
    persist: &mut impl FnMut(&Message) -> Result<()>,
) -> Result<()> {
    persist(&message)?;
    messages.push(message);
    Ok(())
}
