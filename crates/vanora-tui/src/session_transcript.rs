use super::*;

/// Stored calls retain the provider's envelope. Rebuild the same card the
/// scheduler emitted for the target, including JSON-encoded arguments.
pub(crate) fn displayed_tool(name: &str, input: Value) -> (String, Value) {
    if name == "tool_call"
        && let Some(target) = input
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|target| !target.is_empty() && *target != "tool_call")
    {
        let arguments = match input.get("arguments") {
            Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).ok(),
            Some(Value::Null) | None => Some(Value::Object(serde_json::Map::new())),
            Some(value) => Some(value.clone()),
        };
        if let Some(arguments) = arguments.filter(Value::is_object) {
            return (target.to_owned(), arguments);
        }
    }
    (name.to_owned(), input)
}

/// Unwraps a deferred `tool_call` envelope without allocating for direct tool calls.
pub(crate) fn displayed_tool_detail(
    detail: &ToolCallDetails,
) -> std::borrow::Cow<'_, ToolCallDetails> {
    if detail.name != "tool_call" {
        return std::borrow::Cow::Borrowed(detail);
    }
    let (name, input) = displayed_tool(&detail.name, detail.input.clone());
    if name == "tool_call" {
        return std::borrow::Cow::Borrowed(detail);
    }
    let mut unwrapped = detail.clone();
    unwrapped.name = name;
    unwrapped.input = input;
    std::borrow::Cow::Owned(unwrapped)
}

/// The text of every user message in `messages`, the active branch's message records oldest
/// first. Pi fills the editor history from the rendered user messages when it restores a
/// session, so Up walks the sent messages of the session, not only the ones submitted in this
/// process. Skill invocations are skipped: their body is a system payload, not a message the
/// user typed.
pub(crate) fn user_prompts_from_messages<'a>(
    messages: impl IntoIterator<Item = &'a serde_json::Value>,
) -> Vec<String> {
    let mut prompts = Vec::new();
    for message in messages {
        let Some(kind) = message.get("type").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !matches!(kind, "user" | "user_with_images" | "user_at") {
            continue;
        }
        let payload = message.get("payload");
        let text = payload
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                payload
                    .and_then(|value| value.get("text"))
                    .and_then(serde_json::Value::as_str)
            })
            .map(sanitize_terminal_text)
            .unwrap_or_default();
        if text.trim().is_empty() || parse_skill_message(&text).is_some() {
            continue;
        }
        prompts.push(text);
    }
    prompts
}

/// The transcript of `entries`, a branch in order, laid out the way a resumed session shows it,
/// and where `anchor` starts in its text when it is one of them.
#[cfg(test)]
pub(crate) fn transcript_from_entries<'a>(
    entries: impl IntoIterator<Item = &'a vanora_core::runtime::SessionEntry>,
    anchor: Option<EntryId>,
) -> (Transcript, Option<usize>) {
    transcript_from_entries_with_older(entries, anchor, false)
}

/// Like [`transcript_from_entries`], preserving orphan `tool_result` entries at the start of a
/// paginated slice as placeholder cards when `has_older_before` indicates their `assistant` call
/// lies in an older page that may be prepended later.
pub(crate) fn transcript_from_entries_with_older<'a>(
    entries: impl IntoIterator<Item = &'a vanora_core::runtime::SessionEntry>,
    anchor: Option<EntryId>,
    has_older_before: bool,
) -> (Transcript, Option<usize>) {
    let mut transcript = Transcript::default();
    let mut anchor_at = None;
    let mut tool_names = std::collections::HashMap::new();
    for entry in entries {
        if Some(entry.id) == anchor {
            anchor_at = Some(transcript.text.len());
        }
        if entry.kind == COMPACTION_ENTRY_KIND {
            append_compaction_summary(&mut transcript, entry);
            continue;
        }
        if entry.kind == BRANCH_SUMMARY_ENTRY_KIND {
            append_branch_summary(&mut transcript, entry);
            continue;
        }
        if entry.kind == "custom_message"
            && entry.data["customType"] == vanora_core::runtime::RUNTIME_NOTIFICATION_TYPE
            && entry.data["display"] == true
            && let Some(text) = entry.data["content"].as_str()
        {
            append_runtime_notification(&mut transcript, text);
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
                if let Some(block) = session_bash_block(&entry.data) {
                    transcript.record_bash_block(block);
                    continue;
                }
                if text.is_some() || has_images {
                    let text = text.map(sanitize_terminal_text).unwrap_or_default();
                    if let Some((name, content)) = parse_skill_message(&text) {
                        append_skill_card(&mut transcript, entry.id, name, &content);
                    } else if has_images || !append_deferred_answers(&mut transcript, &text) {
                        let image_marker = if has_images { " [image]" } else { "" };
                        let author = payload
                            .and_then(|value| value.get("author"))
                            .and_then(|author| author.get("name"))
                            .and_then(serde_json::Value::as_str);
                        let is_chitchat = payload
                            .and_then(|value| {
                                value.get("room_class").or_else(|| value.get("roomClass"))
                            })
                            .and_then(serde_json::Value::as_str)
                            == Some("chitchat");
                        append_authored_user_transcript_message(
                            &mut transcript,
                            author,
                            is_chitchat,
                            &text,
                            image_marker,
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
                transcript.interrupted_notice_shown = false;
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
                        let input = call.get("input").cloned().unwrap_or_else(|| json!({}));
                        let (name, input) = crate::session_transcript::displayed_tool(name, input);
                        tool_names.insert(id.to_owned(), name.clone());
                        transcript.record_tool_start(id.to_owned(), name, input);
                    }
                }
                if payload
                    .get("stop_reason")
                    .and_then(serde_json::Value::as_str)
                    == Some("aborted")
                {
                    append_interrupted_notice(
                        &mut transcript,
                        payload
                            .get("error_message")
                            .and_then(serde_json::Value::as_str),
                    );
                }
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
                if has_older_before
                    && !id.is_empty()
                    && !transcript.call_detail_ids.contains_key(id)
                {
                    let placeholder_name = payload
                        .get("replay")
                        .and_then(|replay| {
                            replay.get("toolName").or_else(|| replay.get("tool_name"))
                        })
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(name);
                    transcript.record_orphan_tool_result_placeholder(
                        id.to_owned(),
                        placeholder_name.to_owned(),
                    );
                }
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
    transcript.compact_aged_tool_details();
    (transcript, anchor_at)
}

/// The `!` block a persisted user message replays: the structured payload written next to the
/// synthetic `Ran ...` message, or that text parsed back for sessions written before the payload.
fn session_bash_block(data: &serde_json::Value) -> Option<BashBlock> {
    if let Some(block) = data
        .get(vanora_core::runtime::RPC_BASH_DATA_FIELD)
        .and_then(bash_block_from_metadata)
    {
        return Some(block);
    }
    if !data
        .get("vanoraRpcBash")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let payload = data.get("payload")?;
    let text = payload
        .as_str()
        .or_else(|| payload.get("text").and_then(serde_json::Value::as_str))?;
    parse_rpc_bash_text(text)
}

fn bash_block_from_metadata(value: &serde_json::Value) -> Option<BashBlock> {
    let command = value.get("command")?.as_str()?.to_owned();
    let exit_code = value
        .get("exitCode")
        .and_then(serde_json::Value::as_i64)
        .and_then(|code| i32::try_from(code).ok());
    let cancelled = value
        .get("cancelled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Some(BashBlock {
        command,
        output: value
            .get("output")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        is_error: exit_code.is_some_and(|code| code != 0) && !cancelled,
        cancelled,
        exit_code,
        full_output_path: value
            .get("fullOutputPath")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        full_output_error: value
            .get("fullOutputError")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        exclude_from_context: value
            .get("excludeFromContext")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        truncated: value
            .get("truncated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    })
}

/// Parse the synthetic user text `Ran \`cmd\`\n```\noutput\n```` into a bash block. The legacy
/// form has no exit status, so the box shows only what the text carried.
fn parse_rpc_bash_text(text: &str) -> Option<BashBlock> {
    let rest = text.strip_prefix("Ran `")?;
    let command_end = rest.find('`')?;
    let command = rest[..command_end].to_owned();
    let body = rest[command_end + 1..].trim_start();
    let body = body.strip_prefix("```")?.trim_start_matches('\n');
    let body = body.strip_suffix("```")?.trim_end_matches('\n');
    let (output, full_output_path, full_output_error, truncated) =
        if let Some((output, path)) = body.rsplit_once("\n\n[Full output: ") {
            (
                output,
                path.strip_suffix(']').map(str::to_owned),
                None,
                false,
            )
        } else if let Some((output, error)) =
            body.rsplit_once("\n\n[Output truncated. Full output unavailable: ")
        {
            (
                output,
                None,
                error.strip_suffix(']').map(str::to_owned),
                true,
            )
        } else if let Some(output) =
            body.strip_suffix("\n\n[Output truncated. Full output unavailable]")
        {
            (output, None, None, true)
        } else {
            (body, None, None, false)
        };
    let output = if output == "(no output)" {
        String::new()
    } else {
        output.to_owned()
    };
    Some(BashBlock {
        command,
        output,
        is_error: false,
        cancelled: false,
        exit_code: None,
        full_output_path,
        full_output_error,
        exclude_from_context: false,
        truncated,
    })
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
    entry: &vanora_core::runtime::SessionEntry,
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
    entry: &vanora_core::runtime::SessionEntry,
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
    let mut needs_spacer = true;
    let replay_content = payload
        .get("replay")
        .and_then(|replay| replay.get("content"))
        .or_else(|| payload.get("content"))
        .and_then(serde_json::Value::as_array);
    if let Some(blocks) = replay_content.filter(|blocks| !blocks.is_empty()) {
        for block in blocks {
            match block.get("type").and_then(serde_json::Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                        append_assistant_text(transcript, text, &mut needs_spacer);
                    }
                }
                Some("thinking") => {
                    if let Some(thinking) =
                        block.get("thinking").and_then(serde_json::Value::as_str)
                        && !thinking.trim().is_empty()
                    {
                        if needs_spacer {
                            transcript.separate_message();
                        } else {
                            transcript.push('\n');
                        }
                        append_thinking_block(transcript, thinking);
                        needs_spacer = true;
                    }
                }
                Some("image") => {
                    transcript.record_inline_image_blocks(std::iter::once(block));
                    needs_spacer = true;
                }
                _ => {}
            }
        }
    } else if let Some(text) = payload.get("text").and_then(serde_json::Value::as_str) {
        append_assistant_text(transcript, text, &mut needs_spacer);
    }
}

fn append_assistant_text(transcript: &mut Transcript, text: &str, needs_spacer: &mut bool) {
    let mut block = AssistantText::default();
    block.append(transcript, needs_spacer, &sanitize_terminal_text(text));
    let _ = block.finish(transcript, needs_spacer);
}

pub(crate) fn append_thinking_block(transcript: &mut Transcript, thinking: &str) {
    let thinking = sanitize_terminal_text(thinking);
    transcript.begin_theme_style("thinkingText", None);
    transcript.begin_thinking();
    transcript.push_str(thinking.trim());
    transcript.push('\n');
    transcript.end_thinking();
    transcript.end_theme_style();
}
