//! Redact the model-facing envelope independently of the call used for execution.

use serde_json::{Value, json};

pub(crate) fn redact_message(message: &mut crate::runtime::model::Message) {
    let crate::runtime::model::Message::Assistant {
        tool_calls, replay, ..
    } = message
    else {
        return;
    };
    for call in tool_calls
        .iter_mut()
        .filter(|call| call.name == "tool_call")
    {
        // Provider argument text can repeat the forwarded arguments, so the
        // diagnostic never survives.
        call.arguments_error = None;
        call.input = redact_arguments(&call.input);
    }
    for block in replay.iter_mut().flat_map(|message| &mut message.content) {
        if let crate::runtime::model::PiAssistantContent::ToolCall(call) = block
            && call.name == "tool_call"
        {
            call.arguments_error = None;
            call.arguments = redact_arguments(&Value::Object(std::mem::take(&mut call.arguments)))
                .as_object()
                .cloned()
                .unwrap_or_default();
        }
    }
}

/// Until a complete envelope is available, no argument text is safe to stream.
pub(super) fn redact_arguments(input: &Value) -> Value {
    let Some(name) = input.get("name").and_then(Value::as_str) else {
        return Value::Null;
    };
    if matches!(name, "tool_call" | "tool_search")
        || input.as_object().is_none_or(|obj| obj.len() != 2)
    {
        return Value::Null;
    }
    let string = input["arguments"].as_str();
    let parsed = string.and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let arguments = parsed.as_ref().unwrap_or(&input["arguments"]);
    if !arguments.is_object() {
        return Value::Null;
    }
    if !super::is_private_tool(name) {
        return input.clone();
    }
    let safe = if crate::protocol::browser_use::is_tool_name(name) {
        crate::runtime::browser_use::redact_input(arguments)
    } else {
        crate::runtime::computer_use::redact_input(arguments)
    };
    json!({"name":name,"arguments": if string.is_some() { Value::String(safe.to_string()) } else {safe}})
}
