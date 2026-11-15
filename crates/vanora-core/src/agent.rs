//! Headless agent loop shared by every frontend.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Result, bail};

use crate::{
    AgentEvent, CancellationToken, GoalState, InteractionClient, PermissionMode, SubagentConfig,
    model::{Message, ToolCall},
    provider::ProviderClient,
    tools,
};

const MAX_TURNS: usize = 64;

pub(crate) const SYSTEM_PROMPT: &str = "You are Vanora, a coding agent. Use the provided tools to inspect and change the working tree when needed. Explain the result clearly. File tools resolve paths inside the working directory. Shell commands run with that directory as their current directory. Use ask when a user decision or missing preference blocks progress; do not assume an answer. Use goal for substantial multi-step work: set it, update progress, and complete it when finished. Use subagent for independent work when a configured agent fits; list agents first if you do not know their IDs. Respect permission denials and do not retry the same side effect through another tool.";

pub(crate) async fn run_prompt<F>(
    provider: &ProviderClient,
    messages: &mut Vec<Message>,
    tool_dir: &Path,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    goal: &mut GoalState,
    subagent_config: &SubagentConfig,
    prompt: String,
    cancellation: &CancellationToken,
    system_prompt: &str,
    allowed_tools: Option<&HashSet<String>>,
    persist: &mut impl FnMut(&Message) -> Result<()>,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    sink: &mut F,
) -> Result<bool>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    let tool_specs = tools::definitions_for(allowed_tools)?;
    append_message(messages, Message::User(prompt), persist)?;
    for turn in 1..=MAX_TURNS {
        if cancellation.is_cancelled() {
            return finish_cancelled(messages, String::new(), persist, sink).map(|()| true);
        }

        sink(AgentEvent::TurnStart { turn })?;
        let mut streamed_text = String::new();
        let completion = {
            let mut on_text = |text: &str| {
                streamed_text.push_str(text);
                sink(AgentEvent::TextDelta {
                    text: text.to_owned(),
                })
            };
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => None,
                result = provider.complete(
                    messages.as_slice(),
                    system_prompt,
                    &tool_specs,
                    &mut on_text,
                ) => Some(result?),
            }
        };
        let Some(completion) = completion else {
            return finish_cancelled(messages, streamed_text, persist, sink).map(|()| true);
        };

        // The token may be cancelled after the provider future wins the select
        // but before the completion is added to the conversation.
        if cancellation.is_cancelled() {
            let text = if completion.text.is_empty() {
                streamed_text
            } else {
                completion.text
            };
            return finish_cancelled(messages, text, persist, sink).map(|()| true);
        }

        let call_count = completion.tool_calls.len();
        let usage = completion.usage.clone();
        let stop_reason = completion.stop_reason.clone();
        let response_id = completion.response_id.clone();
        append_message(
            messages,
            Message::Assistant {
                text: completion.text,
                tool_calls: completion.tool_calls.clone(),
                usage: usage.clone(),
                stop_reason: stop_reason.clone(),
                response_id: response_id.clone(),
            },
            persist,
        )?;
        if call_count == 0 {
            sink(AgentEvent::TurnEnd {
                turn,
                tool_calls: 0,
                usage,
                stop_reason,
                response_id,
            })?;
            return Ok(false);
        }

        for (index, call) in completion.tool_calls.iter().enumerate() {
            if cancellation.is_cancelled() {
                finish_cancelled_tool_batch(
                    messages,
                    &completion.tool_calls,
                    index,
                    false,
                    persist,
                    sink,
                )?;
                return Ok(true);
            }

            sink(AgentEvent::ToolCallStart {
                id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
            })?;
            let previous_goal = goal.clone();
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => None,
                result = tools::execute(
                    call,
                    tool_dir,
                    permission_mode,
                    interaction,
                    session_allowed_tools,
                    goal,
                    subagent_config,
                    cancellation,
                    allowed_tools,
                ) => Some(result),
            };
            let Some(mut result) = result else {
                finish_cancelled_tool_batch(
                    messages,
                    &completion.tool_calls,
                    index,
                    true,
                    persist,
                    sink,
                )?;
                return Ok(true);
            };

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

            sink(AgentEvent::ToolCallEnd {
                id: call.id.clone(),
                name: call.name.clone(),
                content: result.content.clone(),
                is_error: result.is_error,
            })?;
            append_message(
                messages,
                Message::ToolResult {
                    id: call.id.clone(),
                    content: result.content,
                    is_error: result.is_error,
                },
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
        })?;
    }
    bail!("agent exceeded the {MAX_TURNS} turn limit")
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
        },
        persist,
    )?;
    sink(AgentEvent::AgentCancelled)
}

fn finish_cancelled_tool_batch<F>(
    messages: &mut Vec<Message>,
    calls: &[ToolCall],
    first_unfinished: usize,
    first_was_started: bool,
    persist: &mut impl FnMut(&Message) -> Result<()>,
    sink: &mut F,
) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    for (index, call) in calls.iter().enumerate().skip(first_unfinished) {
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
            })?;
        }
        append_message(
            messages,
            Message::ToolResult {
                id: call.id.clone(),
                content: content.to_owned(),
                is_error: true,
            },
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
