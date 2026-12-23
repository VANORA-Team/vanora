//! Script output collection, token budgets, and truncation.

use std::{collections::HashMap, io::Write, time::Instant as StdInstant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::Value;
use tempfile::Builder as TempFileBuilder;

use crate::runtime::{
    ProviderUsage,
    model::{PiImageContent, PiInputContent, PiTextContent},
    tools::{self, ToolResult},
};

pub(crate) const DEFAULT_MAX_OUTPUT_TOKENS: usize = 10_000;
pub(crate) const CHARS_PER_TOKEN: usize = 4;

#[derive(Serialize)]
pub(crate) struct BridgeReply {
    pub(crate) ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScriptNestedCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) args: String,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cost: Option<f64>,
    #[serde(skip)]
    pub(crate) started_at: StdInstant,
}

pub(crate) enum ScriptOutputItem {
    Text { text: String, console: bool },
    Image(PiImageContent),
}

pub(crate) fn finish_nested_result(
    record: &mut ScriptNestedCall,
    result: ToolResult,
    started_at: StdInstant,
    cancelled: bool,
) -> BridgeReply {
    record.duration_ms = Some(started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
    record.status = if result.is_error {
        if cancelled {
            "cancelled".to_owned()
        } else {
            "error".to_owned()
        }
    } else {
        "ok".to_owned()
    };
    if result.is_error {
        let error = if result.content.is_empty() {
            format!("Tool {:?} failed", record.name)
        } else {
            result.content.clone()
        };
        record.error = Some(truncate_chars(&error, 500));
    }

    let image = result.content_blocks.iter().find_map(|block| match block {
        PiInputContent::Image(image) => Some(image.clone()),
        PiInputContent::Text(_) => None,
    });
    if let Some(value) = result.codemode_value {
        BridgeReply {
            ok: true,
            value: Some(value),
            error: None,
        }
    } else if let Some(resource_result) = result
        .details
        .as_ref()
        .and_then(|details| details.get("mcpResourceResult"))
    {
        BridgeReply {
            ok: true,
            value: Some(resource_result.clone()),
            error: None,
        }
    } else if result.is_error {
        // A script gets one message for the error, so it includes the text
        // that a direct call would receive in further blocks.
        let mut error = result.content;
        for block in &result.content_blocks {
            if let PiInputContent::Text(text) = block {
                error.push('\n');
                error.push_str(&text.text);
            }
        }
        BridgeReply {
            ok: false,
            value: None,
            error: Some(error),
        }
    } else if let Some(image) = image {
        BridgeReply {
            ok: true,
            value: Some(serde_json::json!({
                "type": "image",
                "data": image.data,
                "mimeType": image.mime_type,
                "note": result.content,
            })),
            error: None,
        }
    } else {
        BridgeReply {
            ok: true,
            value: Some(Value::String(result.content)),
            error: None,
        }
    }
}

/// Read what a script returned when it ended. By then it has already printed and
/// called tools, so a value that cannot be read is an error of the script and
/// not a reason to withhold the rest.
pub(crate) fn read_script_response(
    raw: &str,
    tool_label: &str,
) -> std::result::Result<(Value, Vec<ScriptOutputItem>), String> {
    let response = serde_json::from_str::<Value>(raw).map_err(|error| {
        format!(
            "{tool_label} could not read the script's result ({error}). Return a string or a less deeply nested value."
        )
    })?;
    let items = response_output_items(&response, tool_label)?;
    Ok((response, items))
}

fn response_output_items(
    response: &Value,
    tool_label: &str,
) -> std::result::Result<Vec<ScriptOutputItem>, String> {
    if let Some(items) = response.get("outputItems").and_then(Value::as_array) {
        let mut output = Vec::with_capacity(items.len());
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = item.get("text").and_then(Value::as_str).ok_or_else(|| {
                        format!("{tool_label} returned a text output item without text")
                    })?;
                    let console = item
                        .get("console")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    output.push(ScriptOutputItem::Text {
                        text: text.to_owned(),
                        console,
                    });
                }
                Some("image") => {
                    let image = serde_json::from_value::<PiImageContent>(item.clone()).map_err(
                        |error| format!("{tool_label} returned an invalid image block: {error}"),
                    )?;
                    output.push(ScriptOutputItem::Image(image));
                }
                _ => return Err(format!("{tool_label} returned an unknown output item")),
            }
        }
        return Ok(output);
    }

    let mut output = Vec::new();
    for text in response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        output.push(ScriptOutputItem::Text {
            text: text.to_owned(),
            console: false,
        });
    }
    for text in response
        .get("consoleOutput")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        output.push(ScriptOutputItem::Text {
            text: text.to_owned(),
            console: true,
        });
    }
    for image in response
        .get("imageOutput")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let image = serde_json::from_value::<PiImageContent>(image.clone())
            .map_err(|error| format!("{tool_label} returned an invalid image block: {error}"))?;
        output.push(ScriptOutputItem::Image(image));
    }
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_script_result(
    succeeded: bool,
    wall_time_seconds: f64,
    output_items: Vec<ScriptOutputItem>,
    error: Option<String>,
    usage: Option<ProviderUsage>,
    calls: &[ScriptNestedCall],
    max_output_tokens: usize,
) -> ToolResult {
    let header = format!(
        "{}\nWall time {wall_time_seconds:.1} seconds\nOutput:\n",
        if succeeded {
            "Script completed"
        } else {
            "Script failed"
        }
    );
    let text_count = output_items
        .iter()
        .filter(|item| matches!(item, ScriptOutputItem::Text { console: false, .. }))
        .count();
    let mut body = String::new();
    let mut ordered_items = Vec::new();
    let mut image_blocks = Vec::new();
    let mut console_lines = Vec::new();
    let mut labels: HashMap<String, String> = HashMap::new();
    let mut text_index = 0usize;

    for item in output_items {
        match item {
            ScriptOutputItem::Text {
                text,
                console: false,
            } => {
                text_index += 1;
                let prefix = if text_count > 1 {
                    format!("==> text {text_index}/{text_count} <==\n")
                } else {
                    String::new()
                };
                body.push_str(&prefix);
                push_body_line(&mut body, &text);
                ordered_items.push(PiInputContent::Text(PiTextContent {
                    text: format!("{prefix}{text}"),
                    text_signature: None,
                }));
            }
            ScriptOutputItem::Text {
                text,
                console: true,
            } => {
                console_lines.push(text);
            }
            ScriptOutputItem::Image(image) => {
                let label = if let Some(label) = labels.get(&image.data) {
                    label.clone()
                } else {
                    let label = save_image_label(&image);
                    labels.insert(image.data.clone(), label.clone());
                    label
                };
                image_blocks.push(PiInputContent::Text(PiTextContent {
                    text: label.clone(),
                    text_signature: None,
                }));
                image_blocks.push(PiInputContent::Image(image.clone()));
                ordered_items.push(PiInputContent::Text(PiTextContent {
                    text: label,
                    text_signature: None,
                }));
                ordered_items.push(PiInputContent::Image(image));
            }
        }
    }

    if !console_lines.is_empty() {
        let mut console_text = String::from("<console_output>\n");
        push_body_line(&mut body, "<console_output>");
        for line in &console_lines {
            body.push_str(line);
            body.push('\n');
            console_text.push_str(line);
            console_text.push('\n');
        }
        push_body_line(&mut body, "</console_output>");
        console_text.push_str("</console_output>\n");
        ordered_items.push(PiInputContent::Text(PiTextContent {
            text: console_text,
            text_signature: None,
        }));
    }

    if let Some(error) = &error {
        push_body_line(&mut body, "Script error:");
        push_body_line(&mut body, error);
        body.push('\n');
        let summary = format_call_summary(calls);
        push_body_line(&mut body, &summary);
        let mut error_text = String::from("Script error:\n");
        error_text.push_str(error);
        error_text.push_str("\n\n");
        error_text.push_str(&summary);
        error_text.push('\n');
        ordered_items.push(PiInputContent::Text(PiTextContent {
            text: error_text,
            text_signature: None,
        }));
    }

    let (body, full_output_path, truncated) = truncate_script_output(body, max_output_tokens);
    let content = format!("{header}{body}");
    let ordered_content = if truncated {
        let mut ordered = Vec::with_capacity(image_blocks.len() + 2);
        ordered.push(PiInputContent::Text(PiTextContent {
            text: header,
            text_signature: None,
        }));
        ordered.push(PiInputContent::Text(PiTextContent {
            text: body,
            text_signature: None,
        }));
        ordered.extend(image_blocks);
        ordered
    } else {
        let mut ordered = Vec::with_capacity(ordered_items.len() + 1);
        ordered.push(PiInputContent::Text(PiTextContent {
            text: header,
            text_signature: None,
        }));
        ordered.extend(ordered_items);
        ordered
    };
    let mut details = serde_json::json!({"calls": calls});
    if let Some(path) = full_output_path {
        details["fullOutputPath"] = Value::String(path);
    }
    ToolResult {
        content,
        is_error: !succeeded,
        content_blocks: Vec::new(),
        details: Some(details),
        usage,
        ordered_content: Some(ordered_content),
        codemode_value: None,
    }
}

pub(crate) fn worker_admission_result(started_at: StdInstant, error: String) -> ToolResult {
    let wall_time = started_at.elapsed().as_secs_f64();
    ToolResult {
        content: format!(
            "Script failed\nWall time {wall_time:.1} seconds\nOutput:\nScript error:\n{error}\n\nThe script did not start.\n"
        ),
        is_error: true,
        content_blocks: Vec::new(),
        details: Some(serde_json::json!({"calls": [], "failureStage": "worker_admission"})),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

fn push_body_line(body: &mut String, line: &str) {
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(line);
    if !body.ends_with('\n') {
        body.push('\n');
    }
}

fn format_call_summary(calls: &[ScriptNestedCall]) -> String {
    if calls.is_empty() {
        return "No tool calls were made.".to_owned();
    }
    format!(
        "Tool calls made before the failure (they are not undone): {}",
        calls
            .iter()
            .map(|call| format!("{} ({})", call.name, call.status))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn truncate_script_output(
    text: String,
    max_output_tokens: usize,
) -> (String, Option<String>, bool) {
    let budget = max_output_tokens.saturating_mul(CHARS_PER_TOKEN);
    let total = text.encode_utf16().count();
    if total <= budget {
        return (text, None, false);
    }
    let head_budget = budget / 2;
    let tail_budget = budget - head_budget;
    let (head, head_units) = slice_head_utf16(&text, head_budget);
    let (tail, tail_units) = slice_tail_utf16(&text[head.len()..], tail_budget);
    let removed = total.saturating_sub(head_units + tail_units);
    let mut truncated = format!(
        "Warning: truncated output (original token count: {})\nTotal output lines: {}\n\n{}…{} tokens truncated…{}",
        total.div_ceil(CHARS_PER_TOKEN),
        text.split('\n').count(),
        head,
        removed.div_ceil(CHARS_PER_TOKEN),
        tail
    );
    match write_script_output_file(&text) {
        Ok(path) => {
            truncated.push_str(&format!(
                "\n\n[Full output: {path} (read with offset/limit)]"
            ));
            (truncated, Some(path), true)
        }
        Err(error) => {
            truncated.push_str(&format!("\n\n[Could not save the full output: {error}]"));
            (truncated, None, true)
        }
    }
}

fn slice_head_utf16(text: &str, max_units: usize) -> (&str, usize) {
    let mut units = 0usize;
    for (index, ch) in text.char_indices() {
        let next = units.saturating_add(ch.len_utf16());
        if next > max_units {
            return (&text[..index], units);
        }
        units = next;
    }
    (text, units)
}

fn slice_tail_utf16(text: &str, max_units: usize) -> (&str, usize) {
    let mut units = 0usize;
    let mut start = text.len();
    for (index, ch) in text.char_indices().rev() {
        let next = units.saturating_add(ch.len_utf16());
        if next > max_units {
            break;
        }
        units = next;
        start = index;
    }
    (&text[start..], units)
}

fn write_script_output_file(text: &str) -> std::io::Result<String> {
    let mut file = TempFileBuilder::new()
        .prefix("vanora-script-")
        .suffix(".txt")
        .tempfile()?;
    file.as_file_mut().write_all(text.as_bytes())?;
    let (file, path) = file.keep().map_err(|error| error.error)?;
    drop(file);
    Ok(path.to_string_lossy().into_owned())
}

fn save_image_label(image: &PiImageContent) -> String {
    let bytes = STANDARD.decode(&image.data);
    let size = bytes.as_ref().map_or(0, Vec::len);
    let kind = format!("{}, {}", image.mime_type, tools::format_size(size));
    let extension = match image.mime_type.as_str() {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => {
            return format!(
                "[Image ({kind}) could not be saved: no file extension for image type {}]",
                image.mime_type
            );
        }
    };
    match write_script_image_file(bytes.as_deref().unwrap_or_default(), extension) {
        Ok(path) => format!("[Image saved to {path} ({kind})]"),
        Err(error) => format!("[Image ({kind}) could not be saved: {error}]"),
    }
}

fn write_script_image_file(bytes: &[u8], extension: &str) -> std::io::Result<String> {
    let mut file = TempFileBuilder::new()
        .prefix("vanora-script-")
        .suffix(extension)
        .tempfile()?;
    file.as_file_mut().write_all(bytes)?;
    let (file, path) = file.keep().map_err(|error| error.error)?;
    drop(file);
    Ok(path.to_string_lossy().into_owned())
}

pub(crate) fn preview_json(value: &Value) -> String {
    let rendered = serde_json::to_string(value).unwrap_or_default();
    truncate_chars(&rendered, 200)
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut truncated = text
        .chars()
        .take(max_chars.saturating_sub(3))
        .collect::<String>();
    truncated.push_str("...");
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_script_output_does_not_duplicate_surrogate_pair_emojis() {
        let text = "😀🚀🎉".to_owned();
        let (truncated, path, was_truncated) = truncate_script_output(text, 1);
        if let Some(path) = path {
            let _ = std::fs::remove_file(path);
        }
        assert!(was_truncated);
        assert!(
            truncated.contains('😀') && truncated.contains('🎉'),
            "{truncated}"
        );
        assert!(
            !truncated.contains('🚀'),
            "middle emoji must be removed, not duplicated: {truncated}"
        );
        assert!(!truncated.contains('\u{fffd}'), "{truncated}");

        let many = "😀".repeat(20);
        let (head, head_units) = slice_head_utf16(&many, 5);
        let (tail, tail_units) = slice_tail_utf16(&many[head.len()..], 5);
        assert_eq!(head, "😀😀");
        assert_eq!(head_units, 4);
        assert_eq!(tail, "😀😀");
        assert_eq!(tail_units, 4);
        assert!(head.len() + tail.len() < many.len());
    }
}
