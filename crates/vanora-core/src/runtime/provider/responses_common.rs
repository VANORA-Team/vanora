//! Request options and item handling shared by Responses adapters.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::callbacks::{StreamEventCallback, TextCallback};
use crate::runtime::tool_sampling::{
    GrammarToolInputBuffer, append_grammar_tool_input_json_delta, close_grammar_tool_input_json,
};
use crate::runtime::{
    AssistantStreamEvent, ModelSpeed, ProviderRequestOptions,
    model::{
        Message, PiAssistantContent, ToolCall, normalize_tool_call_arguments,
        parse_tool_call_arguments,
    },
};

/// Which reasoning delta stream opened a Responses `reasoning` output item,
/// so endpoints emitting both raw `reasoning_text` and `reasoning_summary_text`
/// deltas for the same item do not interleave or duplicate the thinking block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ReasoningDeltaKind {
    Summary,
    Text,
}

pub(super) fn request_service_tier(options: &ProviderRequestOptions) -> Option<&str> {
    match options.model_speed {
        Some(ModelSpeed::Standard) => Some("default"),
        Some(ModelSpeed::Fast) => Some("priority"),
        None => options
            .service_tier
            .as_deref()
            .filter(|tier| !tier.is_empty()),
    }
}

/// `persistent` is the session's selection. The Responses API accepts a deadline
/// in place of a fixed effort, including when switching inside a cached prefix.
pub(super) fn responses_reasoning(selection: &str) -> Value {
    if selection == "persistent" {
        json!({"experimental":{"persistent":{"deadline":"24h"}}})
    } else {
        json!({"effort":selection})
    }
}

pub(super) fn request_effort_baseline(
    input: &mut Vec<Value>,
    effort: Option<&str>,
) -> Option<String> {
    let effort = effort?;
    input.push(json!({
        "type": "configuration_update",
        "reasoning": responses_reasoning(effort)
    }));
    // The first effort sets the request baseline. Replaying it as an update
    // can lower the initial effort and invalidate an otherwise reusable prefix.
    let mut baseline = None;
    let mut previous = None;
    input.retain(|item| {
        if item["type"] != "configuration_update" {
            return true;
        }
        let effort = if item["reasoning"]["experimental"]["persistent"].is_object() {
            "persistent"
        } else if let Some(effort) = item["reasoning"]["effort"].as_str() {
            effort
        } else {
            return true;
        };
        if previous.as_deref() == Some(effort) {
            return false;
        }
        previous = Some(effort.to_owned());
        if baseline.is_none() {
            baseline.clone_from(&previous);
            return false;
        }
        true
    });
    baseline
}

/// Apply Pi's Responses transcript repair rules that fit the current message
/// contract: drop failed assistant turns and empty user block lists, and close
/// tool calls that never received a result.
///
/// Messages are borrowed so a long session's images and tool output are not
/// copied on every request; only the synthesized tool results are owned. The
/// richer Pi transform also carries provider identity, multimodal tool output,
/// and per-message system updates; those need fields that `Message` does not
/// have and remain available through each message's replay record.
pub(super) fn prepare_responses_messages(messages: &[Message]) -> Vec<Cow<'_, Message>> {
    fn close_pending_tool_calls<'a>(
        result: &mut Vec<Cow<'a, Message>>,
        pending_tool_calls: &mut Vec<&'a ToolCall>,
        existing_tool_result_ids: &mut BTreeSet<&'a str>,
    ) {
        if !pending_tool_calls.is_empty() {
            for call in pending_tool_calls.iter() {
                if !existing_tool_result_ids.contains(call.id.as_str()) {
                    result.push(Cow::Owned(Message::ToolResult {
                        id: call.id.clone(),
                        content: "No result provided".to_owned(),
                        is_error: true,
                        replay: None,
                    }));
                }
            }
            pending_tool_calls.clear();
            existing_tool_result_ids.clear();
        }
    }

    let mut result = Vec::with_capacity(messages.len());
    let mut pending_tool_calls = Vec::<&ToolCall>::new();
    let mut existing_tool_result_ids = BTreeSet::<&str>::new();
    let mut dropped_tool_call_ids = BTreeSet::<&str>::new();
    let mut after_dropped_assistant = false;

    for message in messages {
        match message {
            Message::Archived(_) => {}
            Message::Assistant {
                tool_calls,
                stop_reason,
                ..
            } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
                    for call in tool_calls {
                        dropped_tool_call_ids.insert(call.id.as_str());
                    }
                    after_dropped_assistant = true;
                    continue;
                }
                after_dropped_assistant = false;
                if !tool_calls.is_empty() {
                    for call in tool_calls {
                        dropped_tool_call_ids.remove(call.id.as_str());
                    }
                    pending_tool_calls.clear();
                    pending_tool_calls.extend(tool_calls.iter());
                    existing_tool_result_ids.clear();
                }
                result.push(Cow::Borrowed(message));
            }
            Message::UserWithImages { text, images, .. }
                if text.is_empty() && images.is_empty() =>
            {
                // Pi's Responses converter drops a user block list with no content.
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
            }
            Message::User(_)
            | Message::UserAt { .. }
            | Message::UserWithImages { .. }
            | Message::Developer { .. }
            | Message::Notification { .. } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                result.push(Cow::Borrowed(message));
            }
            Message::ToolResult { id, .. } => {
                if (after_dropped_assistant && pending_tool_calls.is_empty())
                    || dropped_tool_call_ids.contains(id.as_str())
                {
                    continue;
                }
                existing_tool_result_ids.insert(id.as_str());
                result.push(Cow::Borrowed(message));
            }
        }
    }

    close_pending_tool_calls(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );
    result
}

/// Report a message item's final text once, unless it already streamed as
/// deltas or was finalized earlier.
pub(super) fn set_final_text(
    index: usize,
    final_text: String,
    text_by_index: &mut BTreeMap<usize, String>,
    text_delta_indexes: &BTreeSet<usize>,
    finalized_text_indexes: &mut BTreeSet<usize>,
    on_text: &mut TextCallback<'_>,
) -> Result<()> {
    if !text_delta_indexes.contains(&index)
        && !finalized_text_indexes.contains(&index)
        && !final_text.is_empty()
    {
        on_text(&final_text)?;
    }
    text_by_index.insert(index, final_text);
    finalized_text_indexes.insert(index);
    Ok(())
}

#[derive(Default)]
pub(super) struct PartialToolCall {
    pub(super) call_id: String,
    pub(super) item_id: String,
    pub(super) name: String,
    pub(super) arguments: String,
    pub(super) is_custom: bool,
    pub(super) grammar_input: Option<GrammarToolInputBuffer>,
}

pub(super) fn partial_tool_identity(partial: &PartialToolCall) -> Option<(String, String)> {
    if partial.call_id.is_empty() || partial.name.is_empty() {
        return None;
    }
    let id = if partial.item_id.is_empty() {
        partial.call_id.clone()
    } else {
        format!("{}|{}", partial.call_id, partial.item_id)
    };
    Some((id, partial.name.clone()))
}

pub(super) fn emit_tool_call_start(
    content_index: usize,
    partial: &PartialToolCall,
    started_indexes: &mut BTreeSet<usize>,
    on_stream_event: &mut StreamEventCallback<'_>,
) -> Result<()> {
    if let Some((id, name)) = partial_tool_identity(partial)
        && started_indexes.insert(content_index)
    {
        on_stream_event(AssistantStreamEvent::ToolCallStart {
            content_index,
            id,
            name,
            arguments: partial.arguments.clone(),
        })?;
    }
    Ok(())
}

pub(super) fn event_index(payload: &Value, label: &str) -> Result<usize> {
    payload
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .with_context(|| format!("{label} event is missing a valid output_index"))
}

/// Server-executed searches are observations, never a request to invoke a local tool.
pub(super) fn is_client_tool_call(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("function_call" | "custom_tool_call")
    ) || (item["type"] == "tool_search_call" && item["execution"] == "client")
}

pub(super) fn merge_partial_tool_call(
    partial: &mut PartialToolCall,
    item: &Value,
    grammar_tool_input_properties: &BTreeMap<String, String>,
    label: &str,
) -> Result<()> {
    if let Some(value) = item.get("call_id").and_then(Value::as_str) {
        partial.call_id = value.to_owned();
    }
    if item["type"] == "tool_search_call" {
        partial.name = "tool_search".to_owned();
        return Ok(());
    }
    if let Some(value) = item.get("id").and_then(Value::as_str) {
        partial.item_id = value.to_owned();
    }
    if let Some(value) = item.get("name").and_then(Value::as_str) {
        partial.name = value.to_owned();
    }
    match item.get("type").and_then(Value::as_str) {
        Some("custom_tool_call") => {
            partial.is_custom = true;
            if partial.grammar_input.is_none() {
                let input_property = grammar_tool_input_properties
                    .get(&partial.name)
                    .map(String::as_str)
                    .unwrap_or("input");
                let initial_input = match item.get("input") {
                    Some(Value::String(input)) => input.as_str(),
                    Some(Value::Null) | None => "",
                    Some(other) => {
                        bail!("{label} custom tool input must be a string, got {other}")
                    }
                };
                let mut buffer = GrammarToolInputBuffer::default();
                if let Some(json_delta) = append_grammar_tool_input_json_delta(
                    &mut buffer,
                    input_property,
                    initial_input,
                )? {
                    partial.arguments.push_str(&json_delta);
                }
                partial.grammar_input = Some(buffer);
            }
        }
        Some("function_call") => {
            if let Some(value) = item.get("arguments").and_then(Value::as_str)
                && !value.is_empty()
            {
                partial.arguments = value.to_owned();
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn response_tool_call(
    item: &Value,
    partial: Option<&PartialToolCall>,
    grammar_tool_input_properties: &BTreeMap<String, String>,
    label: &str,
) -> Result<ToolCall> {
    let is_custom = item.get("type").and_then(Value::as_str) == Some("custom_tool_call")
        || partial.is_some_and(|partial| partial.is_custom);
    let call_kind = if is_custom {
        "custom tool call"
    } else {
        "function call"
    };
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.call_id.as_str())
                .filter(|id| !id.is_empty())
        })
        .with_context(|| format!("{label} {call_kind} is missing call_id"))?;
    if item["type"] == "tool_search_call" {
        // Tool search uses the call id alone and supplies structured arguments.
        let arguments = item.get("arguments").filter(|args| !args.is_null());
        let (input, arguments_error) = match arguments {
            Some(Value::String(text)) => parse_tool_call_arguments("tool_search", text),
            Some(value) => normalize_tool_call_arguments(value.clone()),
            None => {
                parse_tool_call_arguments("tool_search", partial.map_or("", |call| &call.arguments))
            }
        };
        return Ok(ToolCall {
            id: call_id.to_owned(),
            name: "tool_search".into(),
            input,
            arguments_error,
        });
    }
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.name.as_str())
                .filter(|name| !name.is_empty())
        })
        .with_context(|| format!("{label} {call_kind} is missing name"))?;
    if is_custom {
        let input_property = grammar_tool_input_properties
            .get(name)
            .map(String::as_str)
            .unwrap_or("input");
        let final_input = match item.get("input") {
            Some(Value::String(input)) => Some(input.as_str()),
            Some(Value::Null) | None => None,
            Some(other) => {
                bail!("{label} custom tool input must be a string, got {other}")
            }
        };
        let mut buffer = partial
            .and_then(|partial| partial.grammar_input.clone())
            .unwrap_or_default();
        let mut serialized_arguments = partial
            .map(|partial| partial.arguments.clone())
            .unwrap_or_default();
        if let Some(json_delta) =
            close_grammar_tool_input_json(&mut buffer, input_property, final_input)?
        {
            serialized_arguments.push_str(&json_delta);
        }
        let (input, arguments_error) = if serialized_arguments.is_empty() {
            (json!({(input_property): buffer.input()}), None)
        } else {
            parse_tool_call_arguments(name, &serialized_arguments)
        };
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or_else(|| {
                partial
                    .map(|partial| partial.item_id.as_str())
                    .filter(|id| !id.is_empty())
            });
        let id = item_id.map_or_else(
            || call_id.to_owned(),
            |item_id| format!("{call_id}|{item_id}"),
        );
        return Ok(ToolCall {
            id,
            name: name.to_owned(),
            input,
            arguments_error,
        });
    }
    let arguments = item
        .get("arguments")
        .filter(|arguments| !arguments.is_null());
    let (input, arguments_error) = match arguments {
        Some(Value::String(arguments)) if !arguments.trim().is_empty() => {
            parse_tool_call_arguments(name, arguments)
        }
        Some(Value::Object(_) | Value::Array(_))
        | Some(Value::Bool(_))
        | Some(Value::Number(_)) => {
            normalize_tool_call_arguments(arguments.expect("matched Some").clone())
        }
        Some(Value::String(_)) | Some(Value::Null) | None => {
            parse_tool_call_arguments(name, partial.map_or("", |call| &call.arguments))
        }
    };
    let item_id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.item_id.as_str())
                .filter(|id| !id.is_empty())
        });
    let id = item_id.map_or_else(
        || call_id.to_owned(),
        |item_id| format!("{call_id}|{item_id}"),
    );
    Ok(ToolCall {
        id,
        name: name.to_owned(),
        input,
        arguments_error,
    })
}

/// Turn tool calls that never received an `output_item.done` into completed
/// calls from their streamed fragments, skipping any without an identity.
pub(super) fn finish_partial_response_tool_calls(
    partial_calls: &mut BTreeMap<usize, PartialToolCall>,
    calls: &mut BTreeMap<usize, ToolCall>,
    content: &mut BTreeMap<usize, PiAssistantContent>,
    grammar_tool_input_properties: &BTreeMap<String, String>,
    label: &str,
) {
    for (index, partial) in std::mem::take(partial_calls) {
        if partial.call_id.is_empty() || partial.name.is_empty() {
            continue;
        }
        let item_type = if partial.is_custom {
            "custom_tool_call"
        } else {
            "function_call"
        };
        let item = json!({
            "type": item_type,
            "id": partial.item_id.as_str(),
            "call_id": partial.call_id.as_str(),
            "name": partial.name.as_str(),
            "arguments": ""
        });
        let Ok(call) =
            response_tool_call(&item, Some(&partial), grammar_tool_input_properties, label)
        else {
            continue;
        };
        content.insert(index, super::openai::response_tool_content(&call, &item));
        calls.insert(index, call);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(tool_call_ids: &[&str], stop_reason: Option<&str>) -> Message {
        Message::Assistant {
            text: String::new(),
            tool_calls: tool_call_ids
                .iter()
                .map(|id| ToolCall {
                    id: (*id).to_owned(),
                    name: "read".to_owned(),
                    input: json!({}),
                    arguments_error: None,
                })
                .collect(),
            usage: None,
            stop_reason: stop_reason.map(str::to_owned),
            response_id: None,
            replay: None,
        }
    }

    fn tool_result(id: &str) -> Message {
        Message::ToolResult {
            id: id.to_owned(),
            content: "ok".to_owned(),
            is_error: false,
            replay: None,
        }
    }

    #[test]
    fn prepared_messages_borrow_the_transcript_and_close_missing_results() {
        let messages = vec![
            Message::User("go".to_owned()),
            assistant(&["call_a", "call_b"], Some("toolUse")),
            tool_result("call_a"),
            Message::User("next".to_owned()),
        ];
        let prepared = prepare_responses_messages(&messages);
        assert_eq!(prepared.len(), 5);
        assert!(matches!(&*prepared[0], Message::User(text) if text == "go"));
        assert!(
            matches!(&*prepared[1], Message::Assistant { tool_calls, .. } if tool_calls.len() == 2)
        );
        assert!(matches!(&*prepared[2], Message::ToolResult { id, .. } if id == "call_a"));
        assert!(matches!(&*prepared[4], Message::User(text) if text == "next"));
        match &*prepared[3] {
            Message::ToolResult {
                id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(id, "call_b");
                assert_eq!(content, "No result provided");
                assert!(*is_error);
            }
            other => panic!("expected a synthesized tool result, got {other:?}"),
        }
    }

    #[test]
    fn prepared_messages_skip_failed_turns_and_empty_user_blocks() {
        let messages = vec![
            Message::User("go".to_owned()),
            assistant(&["call_a"], Some("error")),
            Message::UserWithImages {
                text: String::new(),
                images: Vec::new(),
                timestamp: 0,
                author: None,
                room_class: None,
            },
            assistant(&["call_b"], Some("toolUse")),
        ];
        let prepared = prepare_responses_messages(&messages);
        assert_eq!(prepared.len(), 3);
        assert!(matches!(&*prepared[0], Message::User(text) if text == "go"));
        assert!(matches!(&*prepared[1], Message::Assistant { .. }));
        assert!(matches!(&*prepared[2], Message::ToolResult { id, .. } if id == "call_b"));
    }

    #[test]
    fn prepared_messages_drop_orphaned_tool_results_after_failed_or_aborted_assistant() {
        let messages = vec![
            Message::User("go".to_owned()),
            assistant(&["call_aborted"], Some("aborted")),
            tool_result("call_aborted"),
            assistant(&["call_err"], Some("error")),
            tool_result("call_err"),
            Message::User("retry".to_owned()),
            assistant(&["call_ok"], Some("toolUse")),
            tool_result("call_ok"),
        ];
        let prepared = prepare_responses_messages(&messages);
        assert_eq!(prepared.len(), 4);
        assert!(matches!(&*prepared[0], Message::User(text) if text == "go"));
        assert!(matches!(&*prepared[1], Message::User(text) if text == "retry"));
        assert!(matches!(&*prepared[2], Message::Assistant { .. }));
        assert!(matches!(&*prepared[3], Message::ToolResult { id, .. } if id == "call_ok"));
    }
}
