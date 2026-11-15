//! Headless agent loop shared by every frontend.

use std::path::Path;

use anyhow::{Result, bail};

use crate::{AgentEvent, model::Message, provider::ProviderClient, tools};

const MAX_TURNS: usize = 64;

const SYSTEM_PROMPT: &str = "You are Pi, a coding agent. Use the provided tools to inspect and change the working tree when needed. Explain the result clearly. File tools resolve paths inside the working directory. Shell commands run with that directory as their current directory.";

pub(crate) async fn run_prompt<F>(
    provider: &ProviderClient,
    messages: &mut Vec<Message>,
    tool_dir: &Path,
    prompt: String,
    persist: &mut impl FnMut(&Message) -> Result<()>,
    sink: &mut F,
) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    let tool_specs = tools::definitions();
    append_message(messages, Message::User(prompt), persist)?;
    for turn in 1..=MAX_TURNS {
        sink(AgentEvent::TurnStart { turn })?;
        let mut on_text = |text: &str| {
            sink(AgentEvent::TextDelta {
                text: text.to_owned(),
            })
        };
        let completion = provider
            .complete(
                messages.as_slice(),
                SYSTEM_PROMPT,
                &tool_specs,
                &mut on_text,
            )
            .await?;
        drop(on_text);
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
            return Ok(());
        }
        for call in &completion.tool_calls {
            sink(AgentEvent::ToolCallStart {
                id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
            })?;
            let result = tools::execute(call, tool_dir).await;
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

fn append_message(
    messages: &mut Vec<Message>,
    message: Message,
    persist: &mut impl FnMut(&Message) -> Result<()>,
) -> Result<()> {
    persist(&message)?;
    messages.push(message);
    Ok(())
}
