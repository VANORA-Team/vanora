use super::*;

pub(crate) fn transcript_from_session(
    store: &vanora_core::SessionStore,
    id: vanora_core::SessionId,
) -> Result<Transcript> {
    let snapshot = store.load(id)?;
    transcript_from_snapshot(&snapshot)
}

pub(crate) fn transcript_from_snapshot(
    snapshot: &vanora_core::SessionSnapshot,
) -> Result<Transcript> {
    let mut transcript = Transcript::default();
    let mut tool_names = std::collections::HashMap::new();
    for entry in snapshot.active_branch()? {
        if entry.kind == COMPACTION_ENTRY_KIND {
            append_compaction_summary(&mut transcript, entry);
            continue;
        }
        if entry.kind == BRANCH_SUMMARY_ENTRY_KIND {
            append_branch_summary(&mut transcript, entry);
            continue;
        }
        if entry.kind != "message" {
            continue;
        }
        let Some(kind) = entry.data.get("type").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let payload = entry.data.get("payload");
        match kind {
            // `user_at` is the timed variant of `user`: its payload is
            // `{"text": …}` and it never carries images.
            "user" | "user_with_images" | "user_at" => {
                let text = payload.and_then(serde_json::Value::as_str).or_else(|| {
                    payload
                        .and_then(|value| value.get("text"))
                        .and_then(serde_json::Value::as_str)
                });
                let has_images = kind == "user_with_images"
                    && payload
                        .and_then(|value| value.get("images"))
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|images| !images.is_empty());
                if text.is_some() || has_images {
                    let text = text.map(sanitize_terminal_text).unwrap_or_default();
                    let image_marker = if has_images { " [image]" } else { "" };
                    append_user_transcript_message(
                        &mut transcript,
                        &text,
                        image_marker,
                        preferences::current().output_pad.min(1),
                    );
                    if has_images && let Some(payload) = payload {
                        transcript.record_persisted_user_images(payload);
                    }
                }
            }
            "assistant" => {
                let Some(payload) = payload else {
                    continue;
                };
                append_assistant_content(&mut transcript, payload);
                if let Some(calls) = payload
                    .get("tool_calls")
                    .and_then(serde_json::Value::as_array)
                {
                    for call in calls {
                        let id = call
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let name = call
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("tool");
                        tool_names.insert(id.to_owned(), name.to_owned());
                        let input = call.get("input").cloned().unwrap_or_else(|| json!({}));
                        transcript.record_tool_start(id.to_owned(), name.to_owned(), input);
                    }
                }
                if payload
                    .get("stop_reason")
                    .and_then(serde_json::Value::as_str)
                    == Some("aborted")
                {
                    transcript.push_str("[interrupted]\n");
                }
                transcript.push('\n');
            }
            "tool_result" => {
                let Some(payload) = payload else {
                    continue;
                };
                let is_error = payload
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let id = payload
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let name = tool_names.get(id).map(String::as_str).unwrap_or("tool");
                let content = payload
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let duration_ms = payload
                    .get("duration_ms")
                    .or_else(|| {
                        payload
                            .get("replay")
                            .and_then(|replay| replay.get("duration_ms"))
                    })
                    .and_then(serde_json::Value::as_u64);
                let result_details = payload
                    .get("replay")
                    .and_then(|replay| replay.get("details"))
                    .or_else(|| payload.get("details"))
                    .cloned();
                if !transcript.record_tool_end(
                    id,
                    content.to_owned(),
                    is_error,
                    duration_ms,
                    result_details,
                ) {
                    let label = if is_error {
                        "tool error"
                    } else {
                        "tool result"
                    };
                    transcript.push_str(&format!(
                        "[{label}: {}] {}\n",
                        sanitize_terminal_text(name),
                        sanitize_terminal_text(content)
                    ));
                }
                transcript.record_persisted_tool_result_images(payload);
            }
            _ => {}
        }
    }
    Ok(transcript)
}

/// Width of the dim rules that frame a summary card. The transcript is a text buffer without a
/// known terminal width, so a card uses a fixed rule instead of drawing to the live width.
pub(crate) const SUMMARY_CARD_RULE_WIDTH: usize = 60;

/// Appends a summary entry as a card: dim rule, coloured title, markdown summary, optional dim
/// details, dim rule.
pub(crate) fn append_summary_card(
    transcript: &mut Transcript,
    title: &str,
    title_color: &str,
    details: &str,
    summary: &str,
    empty_notice: &str,
) {
    if !transcript.is_empty() && !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.push('\n');
    let rule = "─".repeat(SUMMARY_CARD_RULE_WIDTH);
    transcript.push_theme_style("dim", None, &rule);
    transcript.push('\n');
    transcript.push_theme_style(title_color, None, title);
    transcript.push('\n');
    if summary.trim().is_empty() {
        transcript.push_theme_style("dim", None, empty_notice);
        transcript.push('\n');
    } else {
        transcript.begin_markdown();
        transcript.push_str(&sanitize_terminal_text(summary));
        transcript.end_markdown();
        transcript.push('\n');
    }
    if !details.is_empty() {
        transcript.push_theme_style("dim", None, details);
        transcript.push('\n');
    }
    transcript.push_theme_style("dim", None, &rule);
    transcript.push('\n');
}

pub(crate) fn append_branch_summary(
    transcript: &mut Transcript,
    entry: &vanora_core::SessionEntry,
) {
    let Some(data) = BranchSummaryData::from_entry(entry) else {
        return;
    };
    let mut details = format!("from {}", sanitize_single_line(&data.from_id));
    if let Some(total_tokens) = data
        .usage
        .as_ref()
        .and_then(|usage| usage.get("total_tokens"))
        .and_then(serde_json::Value::as_u64)
        .filter(|tokens| *tokens > 0)
    {
        details.push_str(&format!(" · {total_tokens} tokens"));
    }
    append_summary_card(
        transcript,
        "[branch summary]",
        "warning",
        &details,
        &data.summary,
        "Branch summary with no text summary.",
    );
}

pub(crate) fn append_compaction_summary(
    transcript: &mut Transcript,
    entry: &vanora_core::SessionEntry,
) {
    let Some(data) = CompactionEntryData::from_entry(entry) else {
        return;
    };
    let details = if data.tokens_before > 0 {
        format!(
            "estimated context before compaction: {} tokens",
            data.tokens_before
        )
    } else {
        String::new()
    };
    append_summary_card(
        transcript,
        "[compaction summary]",
        "accent",
        &details,
        &data.summary,
        "Provider-native compaction with no text summary.",
    );
}

pub(crate) fn append_assistant_content(transcript: &mut Transcript, payload: &serde_json::Value) {
    transcript.begin_markdown();
    let replay_content = payload
        .get("replay")
        .and_then(|replay| replay.get("content"))
        .or_else(|| payload.get("content"))
        .and_then(serde_json::Value::as_array);
    if let Some(blocks) = replay_content.filter(|blocks| !blocks.is_empty()) {
        for block in blocks {
            match block.get("type").and_then(serde_json::Value::as_str) {
                Some("text") => {
                    if let Some(text) = block
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        transcript.push_str(&sanitize_terminal_text(text));
                    }
                }
                Some("thinking") => {
                    if let Some(thinking) =
                        block.get("thinking").and_then(serde_json::Value::as_str)
                    {
                        append_thinking_block(transcript, thinking);
                    }
                }
                Some("image") => {
                    transcript.end_markdown();
                    transcript.record_inline_image_blocks(std::iter::once(block));
                    transcript.begin_markdown();
                }
                _ => {}
            }
        }
    } else if let Some(text) = payload
        .get("text")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
    {
        transcript.push_str(&sanitize_terminal_text(text));
    }
    transcript.end_markdown();
    if !transcript.ends_with('\n') {
        transcript.push('\n');
    }
}

pub(crate) fn append_thinking_block(transcript: &mut Transcript, thinking: &str) {
    let thinking = sanitize_terminal_text(thinking);
    if thinking.trim().is_empty() {
        return;
    }
    transcript.end_markdown();
    if !transcript.is_empty() && !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.begin_theme_style("thinkingText", None);
    transcript.begin_thinking();
    transcript.push_str(&thinking);
    if !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.push('\n');
    transcript.end_thinking();
    transcript.end_theme_style();
    transcript.begin_markdown();
}
