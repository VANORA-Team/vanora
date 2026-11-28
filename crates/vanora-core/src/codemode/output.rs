//! CodeMode output collection, token budgets, and truncation.

use std::{collections::HashMap, io::Write, time::Instant as StdInstant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::Value;
use tempfile::Builder as TempFileBuilder;

use super::js::BridgeReply;
use crate::{
    ProviderUsage,
    model::{PiImageContent, PiInputContent, PiTextContent},
    tools::{self, ToolResult},
};

pub(super) const DEFAULT_MAX_OUTPUT_TOKENS: usize = 10_000;
pub(super) const CHARS_PER_TOKEN: usize = 4;
pub(super) const DEFAULT_INLINE_BUDGET: usize = 3_000;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CodeModeNestedCall {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) args: String,
    pub(super) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cost: Option<f64>,
    #[serde(skip)]
    pub(super) started_at: StdInstant,
}

pub(super) enum CodeModeOutputItem {
    Text { text: String, console: bool },
    Image(PiImageContent),
}

pub(super) fn finish_nested_result(
    record: &mut CodeModeNestedCall,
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
        BridgeReply {
            ok: false,
            value: None,
            error: Some(result.content),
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

pub(super) fn response_output_items(
    response: &Value,
) -> std::result::Result<Vec<CodeModeOutputItem>, String> {
    if let Some(items) = response.get("outputItems").and_then(Value::as_array) {
        let mut output = Vec::with_capacity(items.len());
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = item.get("text").and_then(Value::as_str).ok_or_else(|| {
                        "codemode returned a text output item without text".to_owned()
                    })?;
                    let console = item
                        .get("console")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    output.push(CodeModeOutputItem::Text {
                        text: text.to_owned(),
                        console,
                    });
                }
                Some("image") => {
                    let image = serde_json::from_value::<PiImageContent>(item.clone()).map_err(
                        |error| format!("codemode returned an invalid image block: {error}"),
                    )?;
                    output.push(CodeModeOutputItem::Image(image));
                }
                _ => return Err("codemode returned an unknown output item".to_owned()),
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
        output.push(CodeModeOutputItem::Text {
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
        output.push(CodeModeOutputItem::Text {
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
            .map_err(|error| format!("codemode returned an invalid image block: {error}"))?;
        output.push(CodeModeOutputItem::Image(image));
    }
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish_codemode_result(
    succeeded: bool,
    wall_time_seconds: f64,
    output_items: Vec<CodeModeOutputItem>,
    error: Option<String>,
    usage: Option<ProviderUsage>,
    calls: &[CodeModeNestedCall],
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
        .filter(|item| matches!(item, CodeModeOutputItem::Text { console: false, .. }))
        .count();
    let mut body = String::new();
    let mut ordered_items = Vec::new();
    let mut image_blocks = Vec::new();
    let mut console_lines = Vec::new();
    let mut labels: HashMap<String, String> = HashMap::new();
    let mut text_index = 0usize;

    for item in output_items {
        match item {
            CodeModeOutputItem::Text {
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
            CodeModeOutputItem::Text {
                text,
                console: true,
            } => {
                console_lines.push(text);
            }
            CodeModeOutputItem::Image(image) => {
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

    let (body, full_output_path, truncated) = truncate_codemode_output(body, max_output_tokens);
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

fn push_body_line(body: &mut String, line: &str) {
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(line);
    if !body.ends_with('\n') {
        body.push('\n');
    }
}

fn format_call_summary(calls: &[CodeModeNestedCall]) -> String {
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

fn truncate_codemode_output(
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
    match write_codemode_output_file(&text) {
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

fn write_codemode_output_file(text: &str) -> std::io::Result<String> {
    let mut file = TempFileBuilder::new()
        .prefix("vanora-codemode-")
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
    match write_codemode_image_file(bytes.as_deref().unwrap_or_default(), extension) {
        Ok(path) => format!("[Image saved to {path} ({kind})]"),
        Err(error) => format!("[Image ({kind}) could not be saved: {error}]"),
    }
}

fn write_codemode_image_file(bytes: &[u8], extension: &str) -> std::io::Result<String> {
    let mut file = TempFileBuilder::new()
        .prefix("vanora-codemode-")
        .suffix(extension)
        .tempfile()?;
    file.as_file_mut().write_all(bytes)?;
    let (file, path) = file.keep().map_err(|error| error.error)?;
    drop(file);
    Ok(path.to_string_lossy().into_owned())
}

pub(super) fn preview_json(value: &Value) -> String {
    let rendered = serde_json::to_string(value).unwrap_or_default();
    truncate_chars(&rendered, 200)
}

pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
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

pub(super) fn model_args_preview(arguments: &Value) -> String {
    let Some(model) = arguments.as_array().and_then(|arguments| arguments.first()) else {
        return String::new();
    };
    let provider = model
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = model.get("id").and_then(Value::as_str).unwrap_or_default();
    if provider.is_empty() && id.is_empty() {
        String::new()
    } else {
        format!("{provider}/{id}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_codemode_output_does_not_duplicate_surrogate_pair_emojis() {
        // Each emoji is 1 scalar char but 2 UTF-16 code units: 3 emojis = 6 UTF-16 units.
        // With budget = 4 UTF-16 units (1 token), head takes 1 emoji (2 units) and tail takes
        // 1 emoji (2 units), dropping the middle emoji without overlap or duplication.
        let text = "😀🚀🎉".to_owned();
        let (truncated, path, was_truncated) = truncate_codemode_output(text.clone(), 1);
        if let Some(path) = path {
            let _ = std::fs::remove_file(path);
        }
        assert!(was_truncated);
        assert!(
            truncated.contains("😀…1 tokens truncated…🎉"),
            "{truncated}"
        );
        assert!(
            !truncated.contains('🚀'),
            "middle emoji must be removed, not duplicated: {truncated}"
        );

        // Even with many emojis, kept head + tail UTF-16 length never exceeds the budget.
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
