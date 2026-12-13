//! Session-tree entries, branch picker rows, and the /tree command.

use crate::*;

fn session_tree_payload_text(payload: &Value) -> String {
    if let Some(text) = payload.as_str() {
        return text.to_owned();
    }
    if let Some(text) = payload.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(text) = payload.get("content").and_then(Value::as_str) {
        return text.to_owned();
    }
    payload
        .get("replay")
        .and_then(|replay| replay.get("content"))
        .or_else(|| payload.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// One tool call found in an assistant message, kept so a tool-result row can print the call's
/// name and arguments the way pi's tree does.
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeToolCall {
    pub(crate) name: String,
    pub(crate) input: Value,
}

/// pi's `shortenHomePath` for the tree rows: the user's home becomes `~`, everything else is
/// left alone.
fn tree_shorten_path(path: &str) -> String {
    let home = crate::home_dir();
    crate::shorten_display_path(path, None, home.as_deref())
}

fn tree_arg<'a>(input: &'a Value, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// pi's tree row for a tool call: `[read: ~/path:12-19]`, `[bash: cmd]`, and so on.
fn tree_tool_call_text(call: &TreeToolCall) -> String {
    let input = &call.input;
    let path_arg = |key: &str| {
        let path = tree_arg(input, key);
        if path.is_empty() {
            ".".to_owned()
        } else {
            tree_shorten_path(path)
        }
    };
    match call.name.as_str() {
        "read" => {
            let path = if tree_arg(input, "path").is_empty() {
                tree_arg(input, "file_path")
            } else {
                tree_arg(input, "path")
            };
            format!(
                "[read: {}{}]",
                tree_shorten_path(path),
                crate::read_line_range_suffix(input)
            )
        }
        "write" => format!("[write: {}]", tree_shorten_path(tree_arg(input, "path"))),
        "edit" => format!("[edit: {}]", tree_shorten_path(tree_arg(input, "path"))),
        "bash" => {
            let command = tree_arg(input, "command").replace(['\n', '\t'], " ");
            let command = command.trim();
            let truncated = command.chars().take(50).collect::<String>();
            format!(
                "[bash: {truncated}{}]",
                if command.chars().count() > 50 {
                    "..."
                } else {
                    ""
                }
            )
        }
        "grep" => format!(
            "[grep: /{}/ in {}]",
            tree_arg(input, "pattern"),
            path_arg("path")
        ),
        "find" => format!(
            "[find: {} in {}]",
            tree_arg(input, "pattern"),
            path_arg("path")
        ),
        "ls" => format!("[ls: {}]", path_arg("path")),
        name => {
            let args = sanitize_single_line(&input.to_string());
            let truncated = args.chars().take(40).collect::<String>();
            format!(
                "[{name}: {truncated}{}]",
                if args.chars().count() > 40 { "..." } else { "" }
            )
        }
    }
}

fn tree_tool_call_text_for(tool_calls: &HashMap<String, TreeToolCall>, id: &str) -> Option<String> {
    tool_calls.get(id).map(tree_tool_call_text)
}

/// The text pi prints for one tree row, and its own label when the entry carries one.
pub(crate) fn session_tree_entry_text(
    kind: &str,
    data: &Value,
    tool_calls: &HashMap<String, TreeToolCall>,
) -> (String, Option<String>) {
    let label = data
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
        .map(sanitize_single_line);
    let text = if kind == "message" {
        let role = data
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message");
        let payload = data.get("payload").unwrap_or(&Value::Null);
        let mut preview = session_tree_payload_text(payload);
        match role {
            "user" | "user_at" | "user_with_images" => {
                if preview.is_empty()
                    && payload
                        .get("images")
                        .and_then(Value::as_array)
                        .is_some_and(|images| !images.is_empty())
                {
                    preview = "(image message)".to_owned();
                }
                format!("user: {}", sanitize_single_line(&preview))
            }
            "assistant" => {
                if preview.trim().is_empty() {
                    let stop_reason = payload
                        .get("stop_reason")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if stop_reason == "aborted" {
                        "assistant: (aborted)".to_owned()
                    } else if stop_reason == "error" {
                        "assistant: (error)".to_owned()
                    } else {
                        "assistant: (no content)".to_owned()
                    }
                } else {
                    format!("assistant: {}", sanitize_single_line(&preview))
                }
            }
            "tool_result" => payload
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| tree_tool_call_text_for(tool_calls, id))
                .unwrap_or_else(|| "[tool]".to_owned()),
            other => format!("{other}: {}", sanitize_single_line(&preview)),
        }
    } else {
        match kind {
            "custom_message"
                if data["customType"] == vanora_core::runtime::RUNTIME_NOTIFICATION_TYPE =>
            {
                let text = data["content"].as_str().unwrap_or_default();
                format!("[runtime]: {}", sanitize_single_line(text))
            }
            "model_change" => {
                let model = data
                    .get("model_id")
                    .or_else(|| data.get("modelId"))
                    .or_else(|| data.get("model"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                format!("[model: {}]", sanitize_single_line(model))
            }
            "thinking_level_change" => {
                let level = data
                    .get("thinking_level")
                    .or_else(|| data.get("thinkingLevel"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                format!("[thinking: {}]", sanitize_single_line(level))
            }
            "agent_settings_change" => "[settings]".to_owned(),
            "context_edit" => "[context edit]".to_owned(),
            COMPACTION_ENTRY_KIND => {
                let summary = data
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(sanitize_single_line)
                    .unwrap_or_default();
                let tokens_before = data
                    .get("tokensBefore")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                if summary.trim().is_empty() {
                    if tokens_before > 0 {
                        format!("[compaction: ~{tokens_before} tokens before]")
                    } else {
                        "[compaction]".to_owned()
                    }
                } else {
                    format!("compaction: {summary}")
                }
            }
            "goal_state" => "[goal]".to_owned(),
            "todo_state" => "[todos]".to_owned(),
            "codemode_store" => "[codemode]".to_owned(),
            "workspace_checkpoint" => "[workspace checkpoint]".to_owned(),
            other => format!("[{other}]"),
        }
    };
    let text = text.chars().take(120).collect::<String>();
    (text, label)
}

/// Whether an entry's content carries any non-empty text, which is what pi checks before it
/// hides a tool-call-only assistant row.
fn session_tree_content_has_text(content: &Value) -> bool {
    match content {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(blocks) => blocks.iter().any(|block| {
            block.get("type").and_then(Value::as_str) == Some("text")
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
        }),
        Value::Object(_) => {
            content
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
                || content
                    .get("content")
                    .is_some_and(session_tree_content_has_text)
        }
        _ => false,
    }
}

/// Whether one raw entry is an assistant message that carries tool calls but no text. The
/// default tree hides these rows unless the entry is the current leaf.
fn session_tree_entry_is_tool_call_only(entry: &Value) -> bool {
    if entry.get("kind").and_then(Value::as_str) == Some("message") {
        let data = entry.get("data").unwrap_or(&Value::Null);
        if data.get("type").and_then(Value::as_str) != Some("assistant") {
            return false;
        }
        let payload = data.get("payload").unwrap_or(&Value::Null);
        let has_text = !session_tree_payload_text(payload).trim().is_empty();
        let stop = payload
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return !has_text && !matches!(stop, "error" | "aborted");
    }
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return false;
    }
    let message = entry.get("message").unwrap_or(&Value::Null);
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    let has_text = session_tree_content_has_text(message.get("content").unwrap_or(&Value::Null));
    let stop = message
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let error_or_aborted = !stop.is_empty() && stop != "stop" && stop != "toolUse";
    !has_text && !error_or_aborted
}
pub(crate) fn session_tree_text_is_bookkeeping(text: &str) -> bool {
    [
        "[model:",
        "[thinking:",
        "[settings]",
        "[context edit]",
        "[goal]",
        "[todos]",
        "[codemode]",
        "[workspace checkpoint]",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

/// Whether a formatted session tree row represents a tool result entry (`[read: ...]`,
/// `[bash: ...]`, `[tool]`, or legacy `"tool_result "` fixtures).
pub(crate) fn session_tree_text_is_tool(text: &str) -> bool {
    if text.starts_with("tool_result ") {
        return true;
    }
    if session_tree_text_is_bookkeeping(text)
        || text.starts_with("[runtime]: ")
        || text == "[compaction]"
        || text.starts_with("[compaction:")
        || text == "[branch_summary]"
        || text.starts_with("[branch_summary:")
        || text == "[custom]"
        || text == "[custom_message]"
        || text == "[session_info]"
        || text == "[label]"
    {
        return false;
    }
    text.starts_with('[') && (text.contains(": ") || text.ends_with(']'))
}

/// The entry text in the runs pi colours: the role prefix takes the colour of the role and the
/// rest stays in the default foreground, while a tool entry is muted and a bookkeeping entry is
/// dimmed as a whole.
fn session_tree_text_runs(node: &SessionTreeNode) -> Vec<TreeTextRun> {
    let text = node.text.as_str();
    let run = |foreground: Option<&'static str>, text: &str| TreeTextRun {
        text: text.to_owned(),
        foreground,
    };
    if let Some(rest) = text.strip_prefix("user: ") {
        return vec![run(Some("accent"), "user: "), run(None, rest)];
    }
    if let Some(rest) = text.strip_prefix("assistant: ") {
        let rest_color = matches!(rest, "(aborted)" | "(no text)").then_some("muted");
        return vec![run(Some("success"), "assistant: "), run(rest_color, rest)];
    }
    if let Some(rest) = text.strip_prefix("[runtime]: ") {
        return vec![
            run(Some("customMessageLabel"), "[runtime]: "),
            run(None, rest),
        ];
    }
    if session_tree_text_is_tool(text) {
        return vec![run(Some("muted"), text)];
    }
    if session_tree_text_is_bookkeeping(text) {
        return vec![run(Some("dim"), text)];
    }
    vec![run(None, text)]
}

fn session_tree_node_matches_filter(node: &SessionTreeNode, filter: SessionTreeFilter) -> bool {
    match filter {
        SessionTreeFilter::Default => !session_tree_text_is_bookkeeping(&node.text),
        SessionTreeFilter::NoTools => {
            !session_tree_text_is_bookkeeping(&node.text) && !session_tree_text_is_tool(&node.text)
        }
        SessionTreeFilter::UserOnly => node.user_prompt,
        SessionTreeFilter::LabeledOnly => node.label.is_some(),
        SessionTreeFilter::All => true,
    }
}

fn session_tree_node_matches_search(node: &SessionTreeNode, query: &str) -> bool {
    let searchable = format!(
        "{} {}",
        node.text,
        node.label.as_deref().unwrap_or_default()
    )
    .to_lowercase();
    query
        .split_whitespace()
        .all(|token| searchable.contains(&token.to_lowercase()))
}

fn session_tree_node_is_visible(
    tree: &SessionTreeState,
    id: EntryId,
    node: &SessionTreeNode,
) -> bool {
    if node.tool_call_only && tree.leaf != Some(id) {
        return false;
    }
    session_tree_node_matches_filter(node, tree.filter)
        && session_tree_node_matches_search(node, &tree.search_query)
}

/// Pi renders a label timestamp as a short clock, adding the date when the
/// label was not created today. Vanora timestamps are UTC ISO-8601.
fn format_label_timestamp(timestamp: &str) -> Option<String> {
    let date = timestamp.get(0..10)?;
    let time = timestamp.get(11..16)?;
    if !time
        .as_bytes()
        .get(2)
        .is_some_and(|separator| *separator == b':')
    {
        return None;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()?;
    let now = vanora_core::runtime::pi_iso_timestamp(now_ms)?;
    let now_date = now.get(0..10)?;
    if date == now_date {
        return Some(time.to_owned());
    }
    let year = date.get(0..4)?;
    let month = date.get(5..7)?.parse::<u32>().ok()?;
    let day = date.get(8..10)?.parse::<u32>().ok()?;
    if year == now.get(0..4)? {
        return Some(format!("{month}/{day} {time}"));
    }
    Some(format!("{}/{}/{} {time}", year.get(2..4)?, month, day))
}

fn session_tree_sort_active_first(ids: &mut [EntryId], active_path: &HashSet<EntryId>) {
    if let Some(position) = ids.iter().position(|id| active_path.contains(id)) {
        ids[..=position].rotate_right(1);
    }
}

/// A row of the visible tree, with the indentation and gutter state pi's flatten pass computes.
#[derive(Clone, Debug)]
struct TreeLayoutRow {
    id: EntryId,
    indent: usize,
    show_connector: bool,
    is_last: bool,
    gutters: Vec<(usize, bool)>,
    is_virtual_root_child: bool,
}

/// Whether a node can fold: it has visible children and is either a visible root or the first
/// child of a visible branch.
fn session_tree_is_foldable(
    id: EntryId,
    visible_parent: &HashMap<EntryId, Option<EntryId>>,
    visible_children: &HashMap<Option<EntryId>, Vec<EntryId>>,
) -> bool {
    let Some(children) = visible_children.get(&Some(id)) else {
        return false;
    };
    if children.is_empty() {
        return false;
    }
    match visible_parent.get(&id).copied().flatten() {
        None => true,
        Some(parent) => visible_children
            .get(&Some(parent))
            .is_some_and(|siblings| siblings.len() > 1),
    }
}

/// The indentation pi paints: gutters at ancestor branch points, the connector at the entry's own
/// level, and the fold glyph on that connector.
fn session_tree_prefix(
    indent: usize,
    gutters: &[(usize, bool)],
    show_connector: bool,
    is_last: bool,
    folded: bool,
    foldable: bool,
) -> String {
    let connector_position = indent.checked_sub(1);
    let mut prefix = String::with_capacity(indent * 3);
    for level in 0..indent {
        if let Some((_, show)) = gutters.iter().find(|(position, _)| *position == level) {
            prefix.push(if *show { '│' } else { ' ' });
            prefix.push_str("  ");
        } else if show_connector && Some(level) == connector_position {
            prefix.push(if is_last { '└' } else { '├' });
            prefix.push(if folded {
                '⊞'
            } else if foldable {
                '⊟'
            } else {
                '─'
            });
            prefix.push(' ');
        } else {
            prefix.push_str("   ");
        }
    }
    prefix
}

/// The visible entry IDs in full-tree pre-order, with hidden entries replaced by their children
/// and folded entries cutting off their subtree.
fn session_tree_visible_ids(tree: &SessionTreeState) -> Vec<EntryId> {
    let mut ordered = Vec::new();
    let mut stack = tree.roots.iter().rev().copied().collect::<Vec<_>>();
    while let Some(id) = stack.pop() {
        let Some(node) = tree.nodes.get(&id) else {
            continue;
        };
        let folded = tree.folded.contains(&id);
        if session_tree_node_is_visible(tree, id, node) {
            ordered.push(id);
        }
        if !folded {
            stack.extend(node.children.iter().rev().copied());
        }
    }
    ordered
}

/// The nearest visible ancestor of `id`, or `None` when the entry is a visible root.
fn session_tree_visible_parent(
    tree: &SessionTreeState,
    visible: &HashSet<EntryId>,
    id: EntryId,
) -> Option<EntryId> {
    let mut parent = tree.nodes.get(&id).and_then(|node| node.parent_id);
    while let Some(current) = parent {
        if visible.contains(&current) {
            return Some(current);
        }
        parent = tree.nodes.get(&current).and_then(|node| node.parent_id);
    }
    None
}

/// The index of the entry, or of its nearest visible ancestor, in `items`.
pub(crate) fn tree_nearest_visible_index(
    tree: &SessionTreeState,
    items: &[BranchPickerItem],
    entry_id: Option<EntryId>,
) -> Option<usize> {
    let mut current = entry_id;
    while let Some(id) = current {
        if let Some(index) = items.iter().position(|item| item.entry_id == Some(id)) {
            return Some(index);
        }
        current = tree.nodes.get(&id).and_then(|node| node.parent_id);
    }
    None
}

/// Flatten the visible tree into rows, using pi's indentation rules: a single-child chain stays
/// flat, a branch point indents its children by one level, and gutters carry the branch lines
/// down to their descendants.
pub(crate) fn flatten_session_tree(tree: &SessionTreeState) -> Vec<BranchPickerItem> {
    let visible_ids = session_tree_visible_ids(tree);
    let visible = visible_ids.iter().copied().collect::<HashSet<_>>();
    let mut visible_parent = HashMap::with_capacity(visible_ids.len());
    let mut visible_children: HashMap<Option<EntryId>, Vec<EntryId>> = HashMap::new();
    for id in &visible_ids {
        let parent = session_tree_visible_parent(tree, &visible, *id);
        visible_parent.insert(*id, parent);
        visible_children.entry(parent).or_default().push(*id);
    }
    let roots = visible_children.get(&None).cloned().unwrap_or_default();
    let multiple_roots = roots.len() > 1;
    let mut rows: Vec<TreeLayoutRow> = Vec::with_capacity(visible_ids.len());
    struct Frame {
        id: EntryId,
        indent: usize,
        just_branched: bool,
        show_connector: bool,
        is_last: bool,
        gutters: Vec<(usize, bool)>,
        is_virtual_root_child: bool,
    }
    let mut stack = Vec::new();
    for (index, id) in roots.iter().enumerate().rev() {
        stack.push(Frame {
            id: *id,
            indent: usize::from(multiple_roots),
            just_branched: multiple_roots,
            show_connector: multiple_roots,
            is_last: index + 1 == roots.len(),
            gutters: Vec::new(),
            is_virtual_root_child: multiple_roots,
        });
    }
    while let Some(frame) = stack.pop() {
        let display_indent = if multiple_roots {
            frame.indent.saturating_sub(1)
        } else {
            frame.indent
        };
        rows.push(TreeLayoutRow {
            id: frame.id,
            indent: display_indent,
            show_connector: frame.show_connector,
            is_last: frame.is_last,
            gutters: frame.gutters.clone(),
            is_virtual_root_child: frame.is_virtual_root_child,
        });
        let children = visible_children
            .get(&Some(frame.id))
            .cloned()
            .unwrap_or_default();
        let multiple_children = children.len() > 1;
        let child_indent = if multiple_children || (frame.just_branched && frame.indent > 0) {
            frame.indent + 1
        } else {
            frame.indent
        };
        let connector_displayed = frame.show_connector && !frame.is_virtual_root_child;
        let connector_position = display_indent.saturating_sub(1);
        let mut child_gutters = frame.gutters;
        if connector_displayed {
            child_gutters.push((connector_position, !frame.is_last));
        }
        for (index, child) in children.iter().enumerate().rev() {
            stack.push(Frame {
                id: *child,
                indent: child_indent,
                just_branched: multiple_children,
                show_connector: multiple_children,
                is_last: index + 1 == children.len(),
                gutters: child_gutters.clone(),
                is_virtual_root_child: false,
            });
        }
    }
    rows.into_iter()
        .filter_map(|row| {
            let node = tree.nodes.get(&row.id)?;
            let folded = tree.folded.contains(&row.id);
            let foldable = session_tree_is_foldable(row.id, &visible_parent, &visible_children);
            let connector_displayed = row.show_connector && !row.is_virtual_root_child;
            let fold_marker = if folded && !connector_displayed {
                "⊞ "
            } else {
                ""
            };
            let label_timestamp = if tree.show_label_timestamps {
                node.label_timestamp
                    .as_deref()
                    .and_then(format_label_timestamp)
            } else {
                None
            };
            Some(BranchPickerItem {
                entry_id: Some(row.id),
                row: BranchPickerRow::Tree(TreeRow {
                    prefix: session_tree_prefix(
                        row.indent,
                        &row.gutters,
                        connector_displayed,
                        row.is_last,
                        folded,
                        foldable,
                    ),
                    fold_marker,
                    foldable,
                    on_active_path: tree.active_path.contains(&row.id),
                    label: node.label.clone(),
                    label_timestamp,
                    content: session_tree_text_runs(node),
                }),
            })
        })
        .collect()
}

fn session_tree_content_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Some(blocks) = value.as_array() {
        let mut parts = Vec::new();
        let mut had_image = false;
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    }
                }
                Some("image") => had_image = true,
                _ => {}
            }
        }
        if parts.is_empty() && had_image {
            return "(image message)".to_owned();
        }
        return parts.join("\n");
    }
    session_tree_payload_text(value)
}

fn session_tree_remote_entry_text(
    entry: &Value,
    tool_calls: &HashMap<String, TreeToolCall>,
) -> String {
    if let (Some(kind), Some(data)) = (entry.get("kind").and_then(Value::as_str), entry.get("data"))
    {
        let (text, _) = session_tree_entry_text(kind, data, tool_calls);
        return text;
    }
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("entry");
    if kind == "message" {
        let message = entry.get("message").unwrap_or(&Value::Null);
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("message");
        let preview = session_tree_content_text(message.get("content").unwrap_or(&Value::Null));
        return match role {
            "user" => {
                if preview.is_empty() {
                    "user: (image message)".to_owned()
                } else {
                    format!("user: {}", sanitize_single_line(&preview))
                }
            }
            "assistant" => {
                if preview.trim().is_empty() {
                    let stop = message
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if stop == "aborted" {
                        "assistant: (aborted)".to_owned()
                    } else if let Some(error) = message.get("errorMessage").and_then(Value::as_str)
                    {
                        format!(
                            "assistant: {}",
                            sanitize_single_line(error)
                                .chars()
                                .take(80)
                                .collect::<String>()
                        )
                    } else if stop == "error" {
                        "assistant: (error)".to_owned()
                    } else {
                        "assistant: (no content)".to_owned()
                    }
                } else {
                    format!("assistant: {}", sanitize_single_line(&preview))
                }
            }
            "toolResult" | "tool_result" => message
                .get("toolCallId")
                .and_then(Value::as_str)
                .and_then(|id| tree_tool_call_text_for(tool_calls, id))
                .unwrap_or_else(|| {
                    format!(
                        "[{}]",
                        message
                            .get("toolName")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                    )
                }),
            other => format!("{other}: {}", sanitize_single_line(&preview)),
        };
    }
    let (text, _) = session_tree_entry_text(kind, entry, tool_calls);
    text
}
fn session_tree_remote_parent_id(entry: &Value) -> Option<EntryId> {
    entry
        .get("parent_id")
        .or_else(|| entry.get("parentId"))
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
}

/// Walk a nested tree in pre-order with an explicit stack: a session nests as
/// deep as it is long, too deep to recurse over.
fn collect_remote_tree_tool_calls(nodes: &[Value], tool_calls: &mut HashMap<String, TreeToolCall>) {
    let mut stack = nodes.iter().rev().collect::<Vec<_>>();
    while let Some(node) = stack.pop() {
        collect_entry_tool_calls(node.get("entry").unwrap_or(node), tool_calls);
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            stack.extend(children.iter().rev());
        }
    }
}

/// Record the name and arguments of each tool call in one entry, raw or Pi-shaped.
fn collect_entry_tool_calls(entry: &Value, tool_calls: &mut HashMap<String, TreeToolCall>) {
    if entry.get("kind").and_then(Value::as_str) == Some("message")
        && entry.pointer("/data/type").and_then(Value::as_str) == Some("assistant")
        && let Some(calls) = entry
            .pointer("/data/payload/tool_calls")
            .and_then(Value::as_array)
    {
        for call in calls {
            if let (Some(id), Some(name)) = (
                call.get("id").and_then(Value::as_str),
                call.get("name").and_then(Value::as_str),
            ) {
                tool_calls.insert(
                    id.to_owned(),
                    TreeToolCall {
                        name: name.to_owned(),
                        input: call.get("input").cloned().unwrap_or(Value::Null),
                    },
                );
            }
        }
    }
    if let Some(blocks) = entry.pointer("/message/content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("toolCall")
                && let (Some(id), Some(name)) = (
                    block.get("id").and_then(Value::as_str),
                    block.get("name").and_then(Value::as_str),
                )
            {
                tool_calls.insert(
                    id.to_owned(),
                    TreeToolCall {
                        name: name.to_owned(),
                        input: block.get("arguments").cloned().unwrap_or(Value::Null),
                    },
                );
            }
        }
    }
}
/// One tree node without its children. `label` and `label_timestamp` are the
/// node's own, falling back to the entry's fields.
fn session_tree_node(
    entry: &Value,
    label: Option<&str>,
    label_timestamp: Option<String>,
    parent_id: Option<EntryId>,
    tool_calls: &HashMap<String, TreeToolCall>,
) -> SessionTreeNode {
    SessionTreeNode {
        parent_id,
        children: Vec::new(),
        text: session_tree_remote_entry_text(entry, tool_calls),
        // RPC bash output can be stored as a user-shaped message in local transcripts.
        user_prompt: if entry["kind"] == "message" {
            matches!(
                entry["data"]["type"].as_str(),
                Some("user" | "user_at" | "user_with_images")
            ) && entry["data"]["vanoraRpcBash"] != true
        } else {
            entry["type"] == "message" && entry["message"]["role"] == "user"
        },
        tool_call_only: session_tree_entry_is_tool_call_only(entry),
        label: label
            .or_else(|| entry.get("label").and_then(Value::as_str))
            .filter(|label| !label.is_empty())
            .map(sanitize_single_line),
        label_timestamp: label_timestamp.or_else(|| {
            entry
                .get("labelTimestamp")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
    }
}

/// Insert the nodes of a nested tree in pre-order and return its roots. A
/// node whose ID does not parse is skipped together with its subtree.
fn insert_remote_session_tree_nodes(
    tree: &[Value],
    tool_calls: &HashMap<String, TreeToolCall>,
    nodes: &mut HashMap<EntryId, SessionTreeNode>,
) -> Vec<EntryId> {
    let mut roots = Vec::new();
    let mut stack = tree
        .iter()
        .rev()
        .map(|node| (node, None))
        .collect::<Vec<(&Value, Option<EntryId>)>>();
    while let Some((node, inherited_parent)) = stack.pop() {
        let entry = node.get("entry").unwrap_or(node);
        let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<EntryId>().ok())
        else {
            continue;
        };
        let label = node
            .get("label")
            .or_else(|| entry.get("label"))
            .and_then(Value::as_str);
        let label_timestamp = node
            .get("labelTimestamp")
            .or_else(|| entry.get("labelTimestamp"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let parent_id = session_tree_remote_parent_id(entry).or(inherited_parent);
        nodes.insert(
            id,
            session_tree_node(entry, label, label_timestamp, parent_id, tool_calls),
        );
        match inherited_parent {
            Some(parent) => {
                if let Some(parent) = nodes.get_mut(&parent) {
                    parent.children.push(id);
                }
            }
            None => roots.push(id),
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            stack.extend(children.iter().rev().map(|child| (child, Some(id))));
        }
    }
    roots
}

/// Build the tree view from a nested tree, such as a server's `get_tree`.
pub(crate) fn session_tree_state_from_values(
    tree: &[Value],
    leaf_id: Option<&str>,
) -> Result<SessionTreeState, String> {
    let mut tool_calls = HashMap::new();
    collect_remote_tree_tool_calls(tree, &mut tool_calls);
    let mut nodes = HashMap::new();
    let roots = insert_remote_session_tree_nodes(tree, &tool_calls, &mut nodes);
    if nodes.is_empty() {
        return Err("server returned an empty session tree".to_owned());
    }
    Ok(finish_session_tree_state(nodes, roots, leaf_id))
}

/// Build the tree view of a local session from its flat entries, in append
/// order, without the nested projection: a linear session nests as deep as it
/// is long. The result matches [`session_tree_state_from_values`] over
/// `nested_tree(SessionTreeOrder::Append, ..)` of the same snapshot.
pub(crate) fn session_tree_state_from_entries(
    entries: &[Value],
    labels: &HashMap<String, vanora_core::runtime::SessionEntryLabel>,
    leaf_id: Option<&str>,
) -> Result<SessionTreeState, String> {
    let mut tool_calls = HashMap::new();
    for entry in entries {
        collect_entry_tool_calls(entry, &mut tool_calls);
    }
    let mut index_by_id = HashMap::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            index_by_id.insert(id, index);
        }
    }
    // Place each entry like the nested projection does: under an earlier
    // entry named by `parent_id`, else as a root. Entries whose ID does not
    // parse are left out with everything below them.
    let mut placed_ids = Vec::<Option<EntryId>>::with_capacity(entries.len());
    let mut nodes = HashMap::with_capacity(entries.len());
    let mut roots = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let raw_id = entry.get("id").and_then(Value::as_str);
        let structural_parent = entry
            .get("parent_id")
            .and_then(Value::as_str)
            .filter(|parent| Some(*parent) != raw_id)
            .and_then(|parent| index_by_id.get(parent).copied())
            .filter(|parent| *parent < index);
        let placed = match (
            raw_id.and_then(|id| id.parse::<EntryId>().ok()),
            structural_parent,
        ) {
            (Some(id), Some(parent)) => placed_ids[parent].map(|parent| (id, Some(parent))),
            (Some(id), None) => Some((id, None)),
            (None, _) => None,
        };
        placed_ids.push(placed.map(|(id, _)| id));
        let Some((id, structural_parent)) = placed else {
            continue;
        };
        let label = raw_id.and_then(|id| labels.get(id));
        let label_timestamp =
            label.and_then(|label| vanora_core::runtime::pi_iso_timestamp(label.timestamp_ms));
        let parent_id = session_tree_remote_parent_id(entry).or(structural_parent);
        nodes.insert(
            id,
            session_tree_node(
                entry,
                label.map(|label| label.label.as_str()),
                label_timestamp,
                parent_id,
                &tool_calls,
            ),
        );
        match structural_parent {
            Some(parent) => {
                if let Some(parent) = nodes.get_mut(&parent) {
                    parent.children.push(id);
                }
            }
            None => roots.push(id),
        }
    }
    if nodes.is_empty() {
        return Err("session has no readable entries".to_owned());
    }
    Ok(finish_session_tree_state(nodes, roots, leaf_id))
}

/// Mark the path to the leaf and order each branch with that path first.
fn finish_session_tree_state(
    mut nodes: HashMap<EntryId, SessionTreeNode>,
    mut roots: Vec<EntryId>,
    leaf_id: Option<&str>,
) -> SessionTreeState {
    let leaf = leaf_id
        .and_then(|id| id.parse::<EntryId>().ok())
        .filter(|id| nodes.contains_key(id));
    let mut active_path = HashSet::new();
    let mut cursor = leaf;
    while let Some(id) = cursor {
        if !active_path.insert(id) {
            break;
        }
        cursor = nodes.get(&id).and_then(|node| node.parent_id);
    }
    for node in nodes.values_mut() {
        session_tree_sort_active_first(&mut node.children, &active_path);
    }
    session_tree_sort_active_first(&mut roots, &active_path);
    SessionTreeState {
        nodes,
        roots,
        active_path,
        folded: HashSet::new(),
        leaf,
        filter: SessionTreeFilter::Default,
        search_query: LineEditor::default(),
        show_label_timestamps: false,
    }
}

pub(crate) fn refresh_branch_picker_tree(picker: &mut BranchPicker) {
    let previous = picker
        .items
        .get(picker.selected)
        .and_then(|item| item.entry_id)
        .or(picker.last_selected);
    let tree = picker.tree.clone();
    if let Some(tree) = tree.as_ref() {
        picker.items = flatten_session_tree(tree);
    }
    let selected = tree
        .as_ref()
        .and_then(|tree| tree_nearest_visible_index(tree, &picker.items, previous))
        .or_else(|| (!picker.items.is_empty()).then(|| picker.items.len() - 1));
    if let Some(selected) = selected {
        picker.selected = selected;
        picker.last_selected = picker.items[selected].entry_id;
    } else {
        picker.selected = 0;
    }
}

/// The nearest visible parent of `id` in the picker's rows.
fn tree_visible_parent(
    tree: &SessionTreeState,
    items: &[BranchPickerItem],
    id: EntryId,
) -> Option<EntryId> {
    let mut parent = tree.nodes.get(&id).and_then(|node| node.parent_id);
    while let Some(current) = parent {
        if items.iter().any(|item| item.entry_id == Some(current)) {
            return Some(current);
        }
        parent = tree.nodes.get(&current).and_then(|node| node.parent_id);
    }
    None
}

/// The visible children of `id`, in row order.
fn tree_visible_children(
    tree: &SessionTreeState,
    items: &[BranchPickerItem],
    id: EntryId,
) -> Vec<EntryId> {
    items
        .iter()
        .filter_map(|item| {
            let child = item.entry_id?;
            (tree_visible_parent(tree, items, child) == Some(id)).then_some(child)
        })
        .collect()
}

/// Pi's branch segment start: the first child of the nearest branch point walking up, or the
/// deepest single-child descendant walking down.
fn tree_branch_segment_start(
    tree: &SessionTreeState,
    items: &[BranchPickerItem],
    selected: usize,
    down: bool,
) -> Option<usize> {
    let selected_id = items.get(selected)?.entry_id?;
    let index_of = |id: EntryId| items.iter().position(|item| item.entry_id == Some(id));
    if down {
        let mut current = selected_id;
        loop {
            let children = tree_visible_children(tree, items, current);
            match children.len() {
                0 => return index_of(current),
                1 => current = children[0],
                _ => return index_of(children[0]),
            }
        }
    }
    let mut current = selected_id;
    loop {
        let Some(parent) = tree_visible_parent(tree, items, current) else {
            return index_of(current);
        };
        if tree_visible_children(tree, items, parent).len() > 1 {
            let segment_start = index_of(current)?;
            if segment_start < selected {
                return Some(segment_start);
            }
        }
        current = parent;
    }
}

pub(crate) fn session_tree_fold_or_up(picker: &mut BranchPicker) {
    let Some(item) = picker.items.get(picker.selected) else {
        return;
    };
    let Some(id) = item.entry_id else {
        return;
    };
    let foldable = matches!(&item.row, BranchPickerRow::Tree(row) if row.foldable);
    let Some(tree) = picker.tree.as_mut() else {
        return;
    };
    if foldable && !tree.folded.contains(&id) {
        tree.folded.insert(id);
        refresh_branch_picker_tree(picker);
        return;
    }
    if let Some(index) = tree_branch_segment_start(tree, &picker.items, picker.selected, false) {
        picker.selected = index;
    }
}

pub(crate) fn session_tree_unfold_or_down(picker: &mut BranchPicker) {
    let Some(item) = picker.items.get(picker.selected) else {
        return;
    };
    let Some(id) = item.entry_id else {
        return;
    };
    let Some(tree) = picker.tree.as_mut() else {
        return;
    };
    if tree.folded.remove(&id) {
        refresh_branch_picker_tree(picker);
        return;
    }
    if let Some(index) = tree_branch_segment_start(tree, &picker.items, picker.selected, true) {
        picker.selected = index;
    }
}

pub(crate) fn request_branch_tree(
    app: &mut App,
    tab_id: usize,
    reader: Option<SessionReadHandle>,
    session_id: Option<SessionId>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let (Some(reader), Some(session_id)) = (reader, session_id) else {
        app.status = "Session tree is available for local tabs".to_owned();
        return;
    };
    // The reader parses the whole session file, so the load runs off the event loop and
    // the picker is built from the snapshot the reply carries.
    app.status = "Loading session tree…".to_owned();
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let loaded = tokio::task::spawn_blocking(move || reader.load_flat()).await;
        let snapshot = match loaded {
            Ok(Ok(snapshot)) => Ok(snapshot),
            Ok(Err(error)) => Err(format!("Could not load session: {error:#}")),
            Err(error) => Err(format!("session reader task failed: {error}")),
        };
        let _ = event_tx.send((
            tab_id,
            UiEvent::LocalTreeLoaded {
                session_id,
                snapshot,
            },
        ));
    });
}

pub(crate) fn install_branch_tree(
    app: &mut App,
    session_id: SessionId,
    snapshot: std::result::Result<vanora_core::runtime::SessionReadSnapshot, String>,
) {
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(error) => {
            app.status = error;
            return;
        }
    };
    if snapshot.entries.is_empty() {
        app.status = "No session entries to show".to_owned();
        return;
    }
    let mut tree = match session_tree_state_from_entries(
        &snapshot.entries,
        &snapshot.labels,
        snapshot.active_leaf.as_deref(),
    ) {
        Ok(tree) => tree,
        Err(error) => {
            app.status = format!("Could not read session tree: {error}");
            return;
        }
    };
    tree.filter = app.tree_filter_mode;
    let items = flatten_session_tree(&tree);
    if items.is_empty() {
        app.status = "No session entries to show".to_owned();
        return;
    }
    let selected = tree_nearest_visible_index(&tree, &items, tree.leaf)
        .unwrap_or(items.len().saturating_sub(1));
    let last_selected = items.get(selected).and_then(|item| item.entry_id);
    app.branch_picker = Some(BranchPicker {
        session_id,
        kind: BranchPickerKind::Tree,
        items,
        selected,
        last_selected,
        tree: Some(tree),
    });
    app.status = "Session tree".to_owned();
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_tui_tree_command(
    app: &mut App,
    tab_id: usize,
    reader: Option<&SessionReadHandle>,
    session_id: Option<SessionId>,
    remote: bool,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/tree") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if remote {
        if setting_tx.send(SessionSettingRequest::LoadTree).is_ok() {
            app.status = "Loading remote session tree…".to_owned();
        } else {
            app.status = "Remote session unavailable · tree was not requested".to_owned();
        }
    } else {
        request_branch_tree(app, tab_id, reader.cloned(), session_id, event_tx);
    }
    clear_submitted_command(app, prompt);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_keeps_errored_and_aborted_tool_call_only_assistant_entries_visible() {
        let id = |value: u128| uuid::Uuid::from_u128(value).to_string();
        let assistant = |id: &str, stop_reason: &str| {
            json!({
                "id": id,
                "kind": "message",
                "data": {
                    "type": "assistant",
                    "payload": { "text": "", "stop_reason": stop_reason }
                }
            })
        };
        let errored = id(1);
        let aborted = id(2);
        let normal = id(3);
        let snapshot = vanora_core::runtime::SessionReadSnapshot {
            session_id: None,
            session_name: None,
            message_count: 3,
            stats: Default::default(),
            model: None,
            thinking_selection: vanora_core::runtime::ThinkingSelection::Unspecified,
            auto_compaction_enabled: false,
            auto_retry_enabled: false,
            goal: Value::Null,
            todos: Value::Null,
            plan: Value::Null,
            messages: Vec::new(),
            fork_messages: Vec::new(),
            entries: vec![
                assistant(&errored, "error"),
                assistant(&aborted, "aborted"),
                assistant(&normal, "tool_use"),
            ],
            labels: HashMap::new(),
            active_leaf: None,
            last_assistant_text: None,
        };
        let mut app = App::new("test", None, "model", String::new(), None);
        install_branch_tree(
            &mut app,
            vanora_core::runtime::SessionId::new(),
            Ok(snapshot),
        );

        let picker = app.branch_picker.as_ref().expect("branch picker");
        let tree = picker.tree.as_ref().expect("session tree");
        let visible = flatten_session_tree(tree)
            .into_iter()
            .filter_map(|item| item.entry_id)
            .collect::<Vec<_>>();
        let entry = |value: &str| {
            value
                .parse::<vanora_core::runtime::EntryId>()
                .expect("entry id")
        };
        assert!(
            visible.contains(&entry(&errored)),
            "an errored row stays visible"
        );
        assert!(
            visible.contains(&entry(&aborted)),
            "an aborted row stays visible"
        );
        assert!(
            !visible.contains(&entry(&normal)),
            "a plain tool-call-only row stays hidden"
        );
    }
}
