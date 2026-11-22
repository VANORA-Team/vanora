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
                    if let Some((name, content)) = parse_skill_message(&text) {
                        append_skill_card(&mut transcript, entry.id, name, &content);
                    } else {
                        let image_marker = if has_images { " [image]" } else { "" };
                        append_user_transcript_message(
                            &mut transcript,
                            &text,
                            image_marker,
                            preferences::current().output_pad.min(1),
                        );
                    }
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

/// The name and body of a user message that starts with pi's `<skill name="…">…</skill>` block.
///
/// The outer tags are dropped and any text after the closing tag is kept as the invocation's
/// arguments, so the card shows everything the user asked for. `None` means the message stays a
/// normal user message.
pub(crate) fn parse_skill_message(text: &str) -> Option<(&str, String)> {
    const CLOSE_TAG: &str = "</skill>";
    let rest = text.strip_prefix("<skill ")?;
    let rest = rest.strip_prefix("name=\"")?;
    let name_end = rest.find('"')?;
    let name = &rest[..name_end];
    if name.is_empty() {
        return None;
    }
    let open_end = rest[name_end + 1..].find('>')? + name_end + 1;
    let body_and_args = &rest[open_end + 1..];
    let close_start = body_and_args.find(CLOSE_TAG)?;
    let body = body_and_args[..close_start].trim();
    let args = body_and_args[close_start + CLOSE_TAG.len()..].trim();
    let content = match (body.is_empty(), args.is_empty()) {
        (true, _) => args.to_owned(),
        (false, true) => body.to_owned(),
        (false, false) => format!("{body}\n\n{args}"),
    };
    Some((name, content))
}

/// Appends a summary entry as pi's collapsible card: the marker that names the card and its
/// entry, the markdown summary the open card shows, and the end marker.
///
/// The card's rows are rendered from the markers at paint time, so its collapsed and expanded
/// shapes both come from the same stored text.
pub(crate) fn append_summary_card(
    transcript: &mut Transcript,
    kind: SummaryCardKind,
    id: EntryId,
    tokens_before: u64,
    summary: &str,
) {
    append_summary_card_with_name(transcript, kind, id, tokens_before, "", summary);
}

/// Appends a skill invocation as the same collapsible card, with the skill name in its marker.
pub(crate) fn append_skill_card(
    transcript: &mut Transcript,
    id: EntryId,
    name: &str,
    content: &str,
) {
    append_summary_card_with_name(transcript, SummaryCardKind::Skill, id, 0, name, content);
}

fn append_summary_card_with_name(
    transcript: &mut Transcript,
    kind: SummaryCardKind,
    id: EntryId,
    tokens_before: u64,
    name: &str,
    summary: &str,
) {
    if !transcript.is_empty() && !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.push('\n');
    transcript.begin_theme_style("customMessageText", Some("customMessageBg"));
    transcript.push_escaped_str(&summary_card_marker(
        kind,
        tokens_before,
        id,
        &sanitize_single_line(name),
    ));
    let summary = sanitize_terminal_text(summary);
    if !summary.trim().is_empty() {
        transcript.begin_markdown();
        transcript.push_str(&summary);
        transcript.end_markdown();
        transcript.push('\n');
    }
    transcript.push_escaped_str(SUMMARY_CARD_END_MARKER);
    transcript.end_theme_style();
    transcript.push('\n');
}

pub(crate) fn append_branch_summary(
    transcript: &mut Transcript,
    entry: &vanora_core::SessionEntry,
) {
    let Some(data) = BranchSummaryData::from_entry(entry) else {
        return;
    };
    append_summary_card(
        transcript,
        SummaryCardKind::Branch,
        entry.id,
        0,
        &data.summary,
    );
}

pub(crate) fn append_compaction_summary(
    transcript: &mut Transcript,
    entry: &vanora_core::SessionEntry,
) {
    let Some(data) = CompactionEntryData::from_entry(entry) else {
        return;
    };
    append_summary_card(
        transcript,
        SummaryCardKind::Compaction,
        entry.id,
        data.tokens_before,
        &data.summary,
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
