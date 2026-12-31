//! Tool call titles, summaries, bash blocks and tool output trimming.

use super::*;

#[derive(Clone)]
pub(crate) struct ToolCallDetails {
    pub(crate) name: String,
    pub(crate) input: Value,
    pub(crate) session_command: Option<String>,
    pub(crate) output: Option<String>,
    /// The `\n` bytes in `output`, kept as the deltas arrive so the tail trim does not recount the
    /// output on every one of them.
    pub(crate) output_newlines: usize,
    pub(crate) preview_details: Option<Value>,
    pub(crate) result_details: Option<Value>,
    pub(crate) finished: bool,
    /// Whether the model is still writing this call, before the runtime starts executing it.
    pub(crate) streaming: bool,
    /// Whether the model has not finished writing the call's arguments yet.
    pub(crate) arguments_pending: bool,
    pub(crate) output_truncated: bool,
    pub(crate) image_previews: Vec<ImagePreview>,
    pub(crate) is_error: bool,
    pub(crate) duration_ms: Option<u64>,
    /// True when this card was created from a `tool_result` whose matching `assistant` call sits
    /// in an unloaded older history page; prepending that page fills in `name` and `input`.
    pub(crate) awaiting_call_header: bool,
    /// When `Some`, `input`, `output`, `preview_details`, and `result_details` have been zstd
    /// level-1 compressed into this buffer to bound heap usage on aged finished tool cards.
    pub(crate) cold_payload: Option<Arc<[u8]>>,
}

/// Number of most recent finished tool cards kept hot (uncompressed) for instant tail interaction.
pub(crate) const HOT_RECENT_TOOL_DETAILS: usize = 4;
const COLD_TOOL_PAYLOAD_MIN_BYTES: usize = 1024;
const COLD_TOOL_UNPACK_CACHE_CAPACITY: usize = 4;

#[derive(serde::Serialize)]
struct ColdToolPayloadRef<'a> {
    input: &'a Value,
    output: Option<&'a str>,
    preview_details: Option<&'a Value>,
    result_details: Option<&'a Value>,
}

#[derive(serde::Deserialize)]
struct ColdToolPayload {
    input: Value,
    output: Option<String>,
    preview_details: Option<Value>,
    result_details: Option<Value>,
}

#[derive(Default)]
pub(crate) struct ColdToolCache {
    entries: HashMap<(u64, u64), (Arc<ToolCallDetails>, u64)>,
    clock: u64,
}

impl ColdToolCache {
    pub(crate) fn get_or_unpack(
        &mut self,
        detail_id: u64,
        revision: u64,
        detail: &ToolCallDetails,
    ) -> Option<Arc<ToolCallDetails>> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if let Some((cached, last_used)) = self.entries.get_mut(&(detail_id, revision)) {
            *last_used = tick;
            return Some(Arc::clone(cached));
        }
        let unpacked = Arc::new(detail.unpacked_clone()?);
        if self.entries.len() >= COLD_TOOL_UNPACK_CACHE_CAPACITY
            && let Some(&evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| key)
        {
            self.entries.remove(&evict_key);
        }
        self.entries
            .insert((detail_id, revision), (Arc::clone(&unpacked), tick));
        Some(unpacked)
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
}

/// A tool call the model is streaming, before the runtime takes it over.
#[derive(Clone, Debug)]
pub(crate) struct StreamingToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
    /// Whether the model has finished writing the call.
    pub(crate) complete: bool,
    /// The transcript detail that paints this call in place.
    pub(crate) detail_id: u64,
    /// The separation newlines the marker inserted, so cancelling removes them cleanly.
    pub(crate) leading_newlines: usize,
}

/// The live output of one `!` command, painted in the transcript while it runs.
#[derive(Clone, Debug)]
pub(crate) struct LiveBash {
    pub(crate) command: String,
    pub(crate) output: String,
    pub(crate) exclude_from_context: bool,
    pub(crate) cancel_key: String,
    pub(crate) spinner_frame: usize,
}

/// A streaming tool call that is still being written: one row with its name and argument size.
/// Its card waits for the whole call so half-written arguments never show or redraw.
pub(crate) fn tool_call_being_written(
    name: &str,
    arguments_len: usize,
    width: usize,
) -> Line<'static> {
    let mut spans = vec![
        text::span(theme::fg("accent"), "◌"),
        text::plain(" "),
        text::span(
            theme::fg("toolTitle").add_modifier(Modifier::BOLD),
            sanitize_single_line(name),
        ),
        text::span(theme::fg("muted"), " · writing the call…"),
    ];
    if arguments_len > 0 {
        spans.push(text::span(
            theme::fg("dim"),
            format!(" {}", widgets::tool_card::format_size(arguments_len as u64)),
        ));
    }
    text::clip(
        text::line(spans),
        u16::try_from(width.max(1)).unwrap_or(u16::MAX),
    )
}

/// The rows of the `!` command still running: the command in the frame's top border when it fits
/// on one line (or wrapped inside the top of the box otherwise), the live output tail inside it,
/// and the spinner with the cancel key in its bottom border, the frame a finished command keeps.
pub(crate) fn live_bash_rows(bash: &LiveBash, width: usize) -> Vec<Line<'static>> {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let color = if bash.exclude_from_context {
        "dim"
    } else {
        "bashMode"
    };
    let inner = width.max(12) - text::FRAME_COLUMNS;
    let command_style = theme::fg(color).add_modifier(Modifier::BOLD);
    let normalized = bash.command.replace("\r\n", "\n").replace('\r', "\n");
    let command = normalized.trim_end_matches('\n');
    let inline_header = format!("$ {}", sanitize_single_line(command));
    let fits_header =
        !command.contains('\n') && display_width(&inline_header) <= inner.saturating_sub(2);
    let output = sanitize_terminal_text(&bash.output);
    let output_rows = output
        .lines()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|line| text::line(vec![text::span(theme::fg("muted"), line.to_owned())]))
        .collect::<Vec<_>>();
    let (header, rows) = if fits_header {
        (text::span(command_style, inline_header), output_rows)
    } else {
        let mut rows = user_bash_command_rows(command, command_style);
        if !output_rows.is_empty() {
            rows.push(text::line(vec![text::span(
                text::frame_decoration(theme::fg(color)),
                "─".repeat(inner),
            )]));
            rows.extend(output_rows);
        }
        (text::span(command_style, "bash"), rows)
    };
    let spinner = SPINNER[bash.spinner_frame % SPINNER.len()];
    text::framed_box(
        vec![header],
        &rows,
        Some(text::span(
            theme::fg("muted"),
            format!("{spinner} Running... ({} to cancel)", bash.cancel_key),
        )),
        theme::fg(color),
        None,
        inner,
    )
}

fn user_bash_command_rows(command: &str, style: Style) -> Vec<Line<'static>> {
    command
        .split('\n')
        .enumerate()
        .map(|(index, line)| {
            let text = sanitize_terminal_text(line);
            if index == 0 {
                text::line(vec![text::span(style, format!("$ {text}"))])
            } else {
                text::line(vec![
                    text::span(text::decoration(Style::default()), "  "),
                    text::span(style, text),
                ])
            }
        })
        .collect()
}

impl ToolCallDetails {
    pub(crate) fn shows_image_inline(&self) -> bool {
        self.name == "read" && !self.is_error && !self.image_previews.is_empty()
    }

    pub(crate) fn is_cold(&self) -> bool {
        self.cold_payload.is_some()
    }

    /// Compress this card's JSON input, output, and result details into a level-1 zstd blob when
    /// it is a settled finished card whose payload exceeds [`COLD_TOOL_PAYLOAD_MIN_BYTES`].
    pub(crate) fn pack_cold(&mut self) -> bool {
        if self.cold_payload.is_some()
            || !self.finished
            || self.streaming
            || self.arguments_pending
            || self.awaiting_call_header
            || matches!(self.name.as_str(), "create_preview" | "publish_preview")
        {
            return false;
        }
        if !self.is_error
            && let Some(details) = self.result_details.as_ref()
        {
            let status = details.get("status").and_then(Value::as_str);
            let running = match self.name.as_str() {
                "bash" | "write_stdin" => status == Some("running"),
                "agent" => {
                    details.get("taskId").is_some()
                        && matches!(status, None | Some("running") | Some("cancelling"))
                }
                "workflow" => {
                    details.get("run_id").is_some()
                        && matches!(status, None | Some("running") | Some("queued"))
                }
                _ => status == Some("running"),
            };
            if running {
                return false;
            }
        }
        if self.output.as_ref().map_or(0, String::len) < COLD_TOOL_PAYLOAD_MIN_BYTES
            && self.preview_details.is_none()
            && self.result_details.is_none()
            && matches!(self.input, Value::Null | Value::Bool(_) | Value::Number(_))
        {
            return false;
        }
        let Ok(raw) = serde_json::to_vec(&ColdToolPayloadRef {
            input: &self.input,
            output: self.output.as_deref(),
            preview_details: self.preview_details.as_ref(),
            result_details: self.result_details.as_ref(),
        }) else {
            return false;
        };
        if raw.len() < COLD_TOOL_PAYLOAD_MIN_BYTES {
            return false;
        }
        let Ok(compressed) = vanora_core::runtime::compress_cold_payload(&raw) else {
            return false;
        };
        if compressed.len() >= raw.len() {
            return false;
        }
        self.cold_payload = Some(Arc::from(compressed));
        self.input = Value::Null;
        self.output = None;
        self.preview_details = None;
        self.result_details = None;
        true
    }

    /// Decompress a cold card back into its hot fields in place before mutating it.
    pub(crate) fn unpack_in_place(&mut self) {
        let Some(compressed) = self.cold_payload.take() else {
            return;
        };
        if let Ok(raw) = vanora_core::runtime::decompress_cold_payload(&compressed)
            && let Ok(payload) = serde_json::from_slice::<ColdToolPayload>(&raw)
        {
            self.input = payload.input;
            self.output = payload.output;
            self.preview_details = payload.preview_details;
            self.result_details = payload.result_details;
        } else {
            self.cold_payload = Some(compressed);
        }
    }

    /// Return a hot copy of a cold card for read-only rendering without mutating the stored entry.
    pub(crate) fn unpacked_clone(&self) -> Option<Self> {
        let compressed = self.cold_payload.as_ref()?;
        let raw = vanora_core::runtime::decompress_cold_payload(compressed).ok()?;
        let payload = serde_json::from_slice::<ColdToolPayload>(&raw).ok()?;
        Some(Self {
            name: self.name.clone(),
            input: payload.input,
            session_command: self.session_command.clone(),
            output: payload.output,
            output_newlines: self.output_newlines,
            preview_details: payload.preview_details,
            result_details: payload.result_details,
            finished: self.finished,
            streaming: self.streaming,
            arguments_pending: self.arguments_pending,
            output_truncated: self.output_truncated,
            image_previews: self.image_previews.clone(),
            is_error: self.is_error,
            duration_ms: self.duration_ms,
            awaiting_call_header: self.awaiting_call_header,
            cold_payload: None,
        })
    }

    /// A copy of a streamed call with the preview details its expanded card shows.
    pub(crate) fn with_preview_details(&self, preview_details: Option<Value>) -> Self {
        Self {
            name: self.name.clone(),
            input: self.input.clone(),
            session_command: self.session_command.clone(),
            output: self.output.clone(),
            output_newlines: self.output_newlines,
            preview_details,
            result_details: self.result_details.clone(),
            finished: self.finished,
            streaming: self.streaming,
            arguments_pending: self.arguments_pending,
            output_truncated: self.output_truncated,
            image_previews: Vec::new(),
            is_error: self.is_error,
            duration_ms: self.duration_ms,
            awaiting_call_header: self.awaiting_call_header,
            cold_payload: None,
        }
    }
}

/// One finished `!` command, painted as pi's bordered block.
#[derive(Clone, Debug)]
pub(crate) struct BashBlock {
    pub(crate) command: String,
    pub(crate) output: String,
    pub(crate) is_error: bool,
    pub(crate) cancelled: bool,
    pub(crate) exit_code: Option<i32>,
    pub(crate) full_output_path: Option<String>,
    pub(crate) full_output_error: Option<String>,
    pub(crate) exclude_from_context: bool,
    pub(crate) truncated: bool,
}

/// The rows of one finished `!` command: pi's `BashExecutionComponent` box with the command, the
/// last 20 output rows, the hidden-line count, and the exit/cancel/truncation notice.
pub(crate) fn bash_block_rows(
    block: &BashBlock,
    width: usize,
    expanded: bool,
    expand_key: &str,
) -> Vec<Line<'static>> {
    const MAX_COLLAPSED_COMMAND_ROWS: usize = 6;
    let color = if block.exclude_from_context {
        "dim"
    } else {
        "bashMode"
    };
    let inner = width.max(12) - text::FRAME_COLUMNS;
    let command_style = theme::fg(color).add_modifier(Modifier::BOLD);
    let normalized = block.command.replace("\r\n", "\n").replace('\r', "\n");
    let command = normalized.trim_end_matches('\n');
    let inline_header = format!("$ {}", sanitize_single_line(command));
    let fits_header =
        !command.contains('\n') && display_width(&inline_header) <= inner.saturating_sub(2);
    let mut output_rows = Vec::new();
    // The rows keep the colours the command asked for; every escape sequence stays out of them.
    let lines = block.output.lines().collect::<Vec<_>>();
    let hidden = lines.len().saturating_sub(20);
    let visible = if expanded {
        lines.as_slice()
    } else {
        &lines[lines.len().saturating_sub(20)..]
    };
    for line in visible {
        output_rows.push(text::ansi_line(line, theme::fg("muted")));
    }
    if hidden > 0 {
        output_rows.push(text::line(vec![text::span(
            theme::fg("dim"),
            if expanded {
                format!("({expand_key} to collapse)")
            } else {
                format!("... {hidden} more lines ({expand_key} to expand)")
            },
        )]));
    }
    if block.truncated {
        let notice = if let Some(path) = block.full_output_path.as_deref() {
            format!("Output truncated. Full output: {path}")
        } else if let Some(error) = block.full_output_error.as_deref() {
            format!(
                "Output truncated. Full output unavailable: {}",
                sanitize_single_line(error)
            )
        } else {
            "Output truncated. Full output unavailable".to_owned()
        };
        output_rows.push(text::line(vec![text::span(theme::fg("warning"), notice)]));
    }
    let (header, rows) = if fits_header {
        (text::span(command_style, inline_header), output_rows)
    } else {
        let wrapped = text::wrap_lines(&user_bash_command_rows(command, command_style), inner);
        let mut rows = if !expanded && wrapped.len() > MAX_COLLAPSED_COMMAND_ROWS {
            let hidden_cmd = wrapped.len() - MAX_COLLAPSED_COMMAND_ROWS;
            let mut rows = wrapped
                .into_iter()
                .take(MAX_COLLAPSED_COMMAND_ROWS)
                .collect::<Vec<_>>();
            rows.push(text::line(vec![text::span(
                theme::fg("dim"),
                format!("... ({hidden_cmd} more command lines, {expand_key} to expand)"),
            )]));
            rows
        } else {
            wrapped
        };
        if !output_rows.is_empty() {
            rows.push(text::line(vec![text::span(
                text::frame_decoration(theme::fg(color)),
                "─".repeat(inner),
            )]));
            rows.extend(output_rows);
        }
        (text::span(command_style, "bash"), rows)
    };
    // The outcome rides on the bottom border, the way a card carries its timer.
    let meta = if block.cancelled {
        Some(text::span(theme::fg("warning"), "(cancelled)"))
    } else if block.is_error
        && let Some(code) = block.exit_code
    {
        Some(text::span(theme::fg("error"), format!("(exit {code})")))
    } else {
        None
    };
    text::framed_box(vec![header], &rows, meta, theme::fg(color), None, inner)
}

#[cfg(test)]
fn compact_tool_summary(value: &str) -> String {
    const MAX_GRAPHEMES: usize = 160;
    let mut graphemes = value.graphemes(true);
    let mut summary = String::new();
    for grapheme in graphemes.by_ref().take(MAX_GRAPHEMES) {
        summary.push_str(&sanitize_single_line(grapheme));
    }
    if graphemes.next().is_some() {
        summary.push('…');
    }
    summary
}

fn tool_render_limit(input: &Value) -> Option<String> {
    let value = input.get("limit").filter(|value| !value.is_null())?;
    parse_render_number(value)
        .and_then(|limit| limit.is_finite().then(|| format!("{}", limit as u64)))
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

pub(crate) fn shorten_display_path(
    path: &str,
    workspace_root: Option<&Path>,
    home: Option<&Path>,
) -> String {
    if path.is_empty() || path == "~" || path.starts_with("~/") {
        return path.to_owned();
    }
    // Windows spells a resolved path with or without the `\\?\` prefix. The
    // prefix means nothing to a reader and can remain even when `dunce` keeps
    // it for compatibility, such as on long paths or UNC paths.
    let path_buf = crate::widgets::status_line::strip_verbatim_prefix(Path::new(path));
    if !path_buf.is_absolute() {
        return path_buf.to_string_lossy().into_owned();
    }
    let workspace_root = workspace_root.map(crate::widgets::status_line::strip_verbatim_prefix);
    if let Some(root) = workspace_root.as_deref() {
        if path_buf == root {
            return ".".to_owned();
        }
        if let Ok(relative) = path_buf.strip_prefix(root)
            && !relative.as_os_str().is_empty()
        {
            return relative.to_string_lossy().into_owned();
        }
    }
    if let Some(home) = home {
        let home = crate::widgets::status_line::strip_verbatim_prefix(home);
        let home = home.as_path();
        if path_buf == home {
            return "~".to_owned();
        }
        if let Ok(relative) = path_buf.strip_prefix(home)
            && !relative.as_os_str().is_empty()
        {
            return format!("~/{}", relative.to_string_lossy());
        }
    }
    path_buf.to_string_lossy().into_owned()
}

pub(crate) fn shorten_paths_in_text(
    text: &str,
    workspace_root: Option<&Path>,
    home: Option<&Path>,
) -> String {
    let mut shortened = text.to_owned();
    if let Some(root) = workspace_root {
        let root = crate::widgets::status_line::strip_verbatim_prefix(root);
        let root = root.to_string_lossy();
        let root = root.trim_end_matches(['/', '\\']);
        if !root.is_empty() {
            shortened = shortened.replace(&format!("{root}/"), "");
            shortened = shortened.replace(&format!("{root}\\"), "");
        }
    }
    if let Some(home) = home {
        let home = crate::widgets::status_line::strip_verbatim_prefix(home);
        let home_text = home.to_string_lossy();
        let home_text = home_text.trim_end_matches(['/', '\\']);
        if !home_text.is_empty() {
            shortened = shortened.replace(&format!("{home_text}/"), "~/");
            shortened = shortened.replace(&format!("{home_text}\\"), "~\\");
            if shortened == home_text {
                shortened = "~".to_owned();
            }
        }
    }
    shortened
}

fn tool_render_path(
    input: &Value,
    workspace_root: Option<&Path>,
    render_value: fn(&str) -> String,
) -> String {
    input
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(|path| {
            render_value(&shorten_display_path(
                path,
                workspace_root,
                home_dir().as_deref(),
            ))
        })
        .unwrap_or_else(|| ".".to_owned())
}

/// One painted part of a tool card title.
///
/// pi's call renderers color the tool name, the path or search pattern and a read line range in
/// separate tokens, so the title keeps its parts apart: the card paints them as spans and the
/// plain summary joins the same text.
pub(crate) struct ToolTitleSegment {
    pub(crate) token: &'static str,
    pub(crate) bold: bool,
    pub(crate) text: String,
}

#[cfg(test)]
pub(crate) fn tool_title_segments(
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
) -> Vec<ToolTitleSegment> {
    tool_title_segments_with(detail, workspace_root, compact_tool_summary)
}

fn tool_title_segments_with(
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
    render_value: fn(&str) -> String,
) -> Vec<ToolTitleSegment> {
    let detail = crate::session_transcript::displayed_tool_detail(detail);
    let detail = detail.as_ref();
    let home = home_dir();
    let shorten =
        |path: &str| render_value(&shorten_display_path(path, workspace_root, home.as_deref()));
    let name = |name: &str| ToolTitleSegment {
        token: "toolTitle",
        bold: true,
        text: name.to_owned(),
    };
    let path = || ToolTitleSegment {
        token: "accent",
        bold: true,
        text: format!(
            " {}",
            detail
                .input
                .get("path")
                .and_then(Value::as_str)
                .map(shorten)
                .unwrap_or_else(|| "?".to_owned())
        ),
    };
    let pattern = || {
        detail
            .input
            .get("pattern")
            .and_then(Value::as_str)
            .map(render_value)
            .unwrap_or_else(|| "?".to_owned())
    };
    let limit = |prefix: &str, suffix: &str| {
        tool_render_limit(&detail.input).map(|limit| ToolTitleSegment {
            token: "muted",
            bold: false,
            text: format!("{prefix}{limit}{suffix}"),
        })
    };
    let str_field = |key: &str| {
        detail
            .input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    match detail.name.as_str() {
        "bash" => match detail.input.get("command").and_then(Value::as_str) {
            Some(command) => vec![
                ToolTitleSegment {
                    token: "bashMode",
                    bold: true,
                    text: "$ ".to_owned(),
                },
                ToolTitleSegment {
                    token: "toolTitle",
                    bold: true,
                    text: render_value(&shorten_paths_in_text(
                        command,
                        workspace_root,
                        home.as_deref(),
                    )),
                },
            ],
            None => vec![name("bash")],
        },
        "write_stdin" => {
            let terminate = detail
                .input
                .get("terminate")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_chars = detail
                .input
                .get("chars")
                .and_then(Value::as_str)
                .is_some_and(|chars| !chars.is_empty());
            let action = if terminate {
                "bash (stop)"
            } else if has_chars {
                "bash (stdin)"
            } else {
                "bash (output)"
            };
            let mut segments = vec![name(action)];
            if let Some(command) = detail
                .session_command
                .as_deref()
                .map(str::trim)
                .filter(|command| !command.is_empty())
            {
                segments.push(ToolTitleSegment {
                    token: "muted",
                    bold: false,
                    text: " · ".to_owned(),
                });
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: true,
                    text: render_value(&shorten_paths_in_text(
                        command,
                        workspace_root,
                        home.as_deref(),
                    )),
                });
            }
            segments
        }
        "agent" => {
            let mut segments = vec![name("agent")];
            let collect_roles = |key: &str| {
                detail
                    .input
                    .get(key)
                    .and_then(Value::as_array)
                    .map(|tasks| {
                        tasks
                            .iter()
                            .filter_map(|task| task.get("agent").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                    })
            };
            if let Some(batch) = collect_roles("tasks") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" batch of {}", batch.len()),
                });
                if !batch.is_empty() {
                    segments.push(ToolTitleSegment {
                        token: "toolTitle",
                        bold: false,
                        text: format!(": {}", render_value(&batch.join(", "))),
                    });
                }
            } else if let Some(chain) = collect_roles("chain") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" chain of {}", chain.len()),
                });
                if !chain.is_empty() {
                    segments.push(ToolTitleSegment {
                        token: "toolTitle",
                        bold: false,
                        text: format!(": {}", render_value(&chain.join(" → "))),
                    });
                }
            } else if let Some(target) = str_field("agent").or_else(|| str_field("resume")) {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(target)),
                });
                if let Some(task) = str_field("task").and_then(first_non_empty_line) {
                    segments.push(ToolTitleSegment {
                        token: "toolTitle",
                        bold: false,
                        text: format!(": {}", render_value(task)),
                    });
                }
            }
            segments
        }
        "workflow" => {
            let mut segments = vec![name("workflow")];
            if let Some(summary) = workflow_call_summary(&detail.input) {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(&summary)),
                });
            }
            segments
        }
        "ask" => {
            let questions = ask_questions(&detail.input);
            let mut segments = vec![name("ask")];
            match questions.as_slice() {
                [] => {}
                [question] => segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(" {}", render_value(&question.question)),
                }),
                many => segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {} questions", many.len()),
                }),
            }
            segments
        }
        "read" => {
            let mut segments = vec![name("read"), path()];
            let range = read_line_range_suffix(&detail.input);
            if !range.is_empty() {
                segments.push(ToolTitleSegment {
                    token: "warning",
                    bold: true,
                    text: range,
                });
            }
            segments
        }
        "edit" | "write" => vec![name(&detail.name), path()],
        "session_search" | "web_search" | "tool_search" => {
            let mut segments = vec![name(&detail.name)];
            if let Some(query) = str_field("query") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" “{}”", render_value(query)),
                });
            }
            if let Some(limit_val) = detail
                .input
                .get("limit")
                .or_else(|| detail.input.get("max_results"))
                .filter(|value| !value.is_null())
                .and_then(parse_render_number)
                .and_then(|limit| limit.is_finite().then(|| format!("{}", limit as u64)))
            {
                segments.push(ToolTitleSegment {
                    token: "muted",
                    bold: false,
                    text: format!(" (limit {limit_val})"),
                });
            }
            segments
        }
        "web_fetch" => {
            let mut segments = vec![name("web_fetch")];
            if let Some(url) = str_field("url") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(url)),
                });
            }
            segments
        }
        "lsp" => {
            let mut segments = vec![name("lsp")];
            if let Some(operation) = str_field("operation") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(operation)),
                });
            }
            if let Some(file_path) = str_field("filePath").or_else(|| str_field("path")) {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: true,
                    text: format!(" {}", shorten(file_path)),
                });
                if let Some(line) = detail
                    .input
                    .get("line")
                    .and_then(parse_render_number)
                    .filter(|n| n.is_finite())
                {
                    let mut pos = format!(":{}", line as u64);
                    if let Some(character) = detail
                        .input
                        .get("character")
                        .and_then(parse_render_number)
                        .filter(|n| n.is_finite())
                    {
                        pos.push_str(&format!(":{}", character as u64));
                    }
                    segments.push(ToolTitleSegment {
                        token: "warning",
                        bold: false,
                        text: pos,
                    });
                }
            }
            if let Some(query) = str_field("query") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" “{}”", render_value(query)),
                });
            }
            segments
        }
        "lsp_diagnostics" => {
            let mut segments = vec![name("lsp_diagnostics")];
            let paths = detail
                .input
                .get("paths")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|path| !path.is_empty())
                        .collect::<Vec<_>>()
                })
                .filter(|paths| !paths.is_empty());
            if let Some(paths) = paths {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", shorten(paths[0])),
                });
                if paths.len() > 1 {
                    segments.push(ToolTitleSegment {
                        token: "muted",
                        bold: false,
                        text: format!(" and {} more", paths.len() - 1),
                    });
                }
            } else if let Some(file_path) = str_field("path") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", shorten(file_path)),
                });
            }
            if let Some(severity) = str_field("severity").filter(|severity| *severity != "all") {
                segments.push(ToolTitleSegment {
                    token: if severity == "errors" {
                        "warning"
                    } else {
                        "muted"
                    },
                    bold: false,
                    text: format!(" ({})", render_value(severity)),
                });
            }
            segments
        }
        "codemode" => {
            let mut segments = vec![name("codemode")];
            if let Some((first_line, count)) = codemode_title_summary(&detail.input) {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(first_line)),
                });
                if count > 1 {
                    segments.push(ToolTitleSegment {
                        token: "muted",
                        bold: false,
                        text: format!(" (+{} lines)", count - 1),
                    });
                }
            }
            segments
        }
        "image_generate" => {
            let mut segments = vec![name("image_generate"), path()];
            if let Some(size) = str_field("size") {
                segments.push(ToolTitleSegment {
                    token: "muted",
                    bold: false,
                    text: format!(" ({})", render_value(size)),
                });
            }
            if let Some(prompt) = str_field("prompt").and_then(first_non_empty_line) {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(" “{}”", render_value(prompt)),
                });
            }
            segments
        }
        "todo" => {
            let mut segments = vec![name("todo")];
            if let Some(todos) = detail.input.get("todos").and_then(Value::as_array) {
                if todos.is_empty() {
                    segments.push(ToolTitleSegment {
                        token: "muted",
                        bold: false,
                        text: " cleared".to_owned(),
                    });
                } else {
                    let completed = todos
                        .iter()
                        .filter(|item| {
                            item.get("status").and_then(Value::as_str) == Some("completed")
                        })
                        .count();
                    segments.push(ToolTitleSegment {
                        token: "accent",
                        bold: true,
                        text: format!(" {completed}/{} completed", todos.len()),
                    });
                    if let Some(active) = todos
                        .iter()
                        .find(|item| {
                            item.get("status").and_then(Value::as_str) == Some("in_progress")
                        })
                        .and_then(|item| {
                            item.get("activeForm")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|text| !text.is_empty())
                                .or_else(|| {
                                    item.get("title")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|text| !text.is_empty())
                                })
                        })
                    {
                        segments.push(ToolTitleSegment {
                            token: "toolTitle",
                            bold: false,
                            text: format!(" · {}", render_value(active)),
                        });
                    }
                }
            }
            segments
        }
        "goal" => {
            let mut segments = vec![name("goal")];
            if let Some(action) = str_field("action") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(action)),
                });
            }
            if let Some(summary) = ["title", "progress", "summary", "reason"]
                .into_iter()
                .find_map(str_field)
                .and_then(first_non_empty_line)
            {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(": {}", render_value(summary)),
                });
            }
            segments
        }
        "exit_plan_mode" => {
            let mut segments = vec![name("exit_plan_mode")];
            if let Some(heading) = str_field("plan")
                .and_then(first_non_empty_line)
                .map(|line| line.trim_start_matches('#').trim())
                .filter(|line| !line.is_empty())
            {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(": {}", render_value(heading)),
                });
            }
            segments
        }
        "send_message" => {
            let mut segments = vec![name("send_message")];
            if let Some(target) = str_field("session").or_else(|| str_field("taskId")) {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" → {}", render_value(target)),
                });
            }
            if str_field("delivery") == Some("follow_up") {
                segments.push(ToolTitleSegment {
                    token: "muted",
                    bold: false,
                    text: " (follow_up)".to_owned(),
                });
            }
            if let Some(message) = str_field("message").and_then(first_non_empty_line) {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(": {}", render_value(message)),
                });
            }
            segments
        }
        "task_get" | "task_stop" => {
            let mut segments = vec![name(&detail.name)];
            if let Some(task_id) = str_field("taskId").or_else(|| str_field("id")) {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(task_id)),
                });
            }
            segments
        }
        "list_agents" => {
            let mut segments = vec![name("list_agents")];
            if let Some(scope) = str_field("agentScope") {
                segments.push(ToolTitleSegment {
                    token: "muted",
                    bold: false,
                    text: format!(" ({})", render_value(scope)),
                });
            }
            segments
        }
        "agent_workspaces" => {
            let mut segments = vec![name("agent_workspaces")];
            if let Some(action) = str_field("action") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(action)),
                });
            }
            if let Some(task) = str_field("task") {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: true,
                    text: format!(" {}", render_value(task)),
                });
            }
            segments
        }
        "team_session_create" => {
            let mut segments = vec![name("team_session_create")];
            if let Some(session_name) = str_field("name") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(session_name)),
                });
            }
            if let Some(task) = str_field("task").and_then(first_non_empty_line) {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(": {}", render_value(task)),
                });
            }
            segments
        }
        "team_task_create" => {
            let mut segments = vec![name("team_task_create")];
            if let Some(title) = str_field("title") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" “{}”", render_value(title)),
                });
            }
            segments
        }
        "team_task_update" => {
            let mut segments = vec![name("team_task_update")];
            if let Some(id) = str_field("id") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" #{}", render_value(id)),
                });
            }
            if let Some(status) = str_field("status") {
                segments.push(ToolTitleSegment {
                    token: "warning",
                    bold: false,
                    text: format!(" → {}", render_value(status)),
                });
            }
            segments
        }
        "team_task_claim" => {
            let mut segments = vec![name("team_task_claim")];
            if let Some(id) = str_field("id") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" #{}", render_value(id)),
                });
            }
            segments
        }
        "browser_use" | "browser" => {
            let mut segments = vec![name(&detail.name)];
            if let Some(action) = str_field("action") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(action)),
                });
            }
            if let Some(url) = str_field("url") {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(" {}", render_value(url)),
                });
            } else if let Some(element_ref) = str_field("element_ref") {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(" {}", render_value(element_ref)),
                });
            } else if let Some(key) = str_field("key") {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(" [{}]", render_value(key)),
                });
            } else if let Some(text) = str_field("text").and_then(first_non_empty_line) {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(" “{}”", render_value(text)),
                });
            }
            segments
        }
        "computer_use" => {
            let mut segments = vec![name("computer_use")];
            if let Some(action) = str_field("action") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(action)),
                });
            }
            if let Some(target) = detail
                .input
                .pointer("/input/type")
                .or_else(|| detail.input.pointer("/source/environmentId"))
                .or_else(|| detail.input.pointer("/source/kind"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(" {}", render_value(target)),
                });
            }
            segments
        }
        "host_tasks" => {
            let mut segments = vec![name("host_tasks")];
            if let Some(operation) = str_field("operation") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(operation)),
                });
            }
            if let Some(host_or_id) = str_field("host").or_else(|| str_field("id")) {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: true,
                    text: format!(" {}", render_value(host_or_id)),
                });
            }
            if let Some(task) = str_field("task").and_then(first_non_empty_line) {
                segments.push(ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(": {}", render_value(task)),
                });
            }
            segments
        }
        "action_review" => {
            let mut segments = vec![name("action_review")];
            if let Some(tool) = str_field("tool") {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(tool)),
                });
            }
            segments
        }
        "create_preview" | "publish_preview" => {
            let mut segments = vec![name(&detail.name)];
            if let Some(target) = str_field("title").or_else(|| str_field("id")) {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", render_value(target)),
                });
            }
            segments
        }
        "ps" | "task_list" | "team_session_list" | "team_task_list" => {
            vec![name(&detail.name)]
        }
        "find" => {
            let mut segments = vec![
                name("find"),
                ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" {}", pattern()),
                },
                ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(
                        " in {}",
                        tool_render_path(&detail.input, workspace_root, render_value)
                    ),
                },
            ];
            segments.extend(limit(" (limit ", ")"));
            segments
        }
        "grep" => {
            let mut segments = vec![
                name("grep"),
                ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(" /{}/", pattern()),
                },
                ToolTitleSegment {
                    token: "toolTitle",
                    bold: false,
                    text: format!(
                        " in {}",
                        tool_render_path(&detail.input, workspace_root, render_value)
                    ),
                },
            ];
            if let Some(glob) = detail
                .input
                .get("glob")
                .and_then(Value::as_str)
                .filter(|glob| !glob.is_empty())
            {
                segments.push(ToolTitleSegment {
                    token: "warning",
                    bold: false,
                    text: format!(" ({})", render_value(glob)),
                });
            }
            segments.extend(limit(" limit ", ""));
            segments
        }
        "ls" => {
            let mut segments = vec![
                name("ls"),
                ToolTitleSegment {
                    token: "accent",
                    bold: true,
                    text: format!(
                        " {}",
                        tool_render_path(&detail.input, workspace_root, render_value)
                    ),
                },
            ];
            segments.extend(limit(" (limit ", ")"));
            segments
        }
        "apply_patch" => {
            // The paths live inside the patch text, so the title reads the
            // resolved file list the preview or result recorded, falling back
            // to the patch headers while the call is still running or awaiting approval.
            let files = detail
                .preview_details
                .as_ref()
                .and_then(|details| details.get("files"))
                .or_else(|| {
                    detail
                        .result_details
                        .as_ref()
                        .and_then(|details| details.get("files"))
                })
                .and_then(Value::as_array);
            let mut segments = vec![name("apply_patch")];
            match files.and_then(|files| files.first().map(|first| (files.len(), first))) {
                Some((count, first)) => {
                    let path = first.get("path").and_then(Value::as_str).unwrap_or("?");
                    segments.push(ToolTitleSegment {
                        token: "accent",
                        bold: true,
                        text: format!(" {}", shorten(path)),
                    });
                    if count > 1 {
                        segments.push(ToolTitleSegment {
                            token: "muted",
                            bold: false,
                            text: format!(" and {} more", count - 1),
                        });
                    }
                }
                None => {
                    let header_paths = patch_input_files(&detail.input);
                    if let Some((first, rest)) = header_paths.split_first() {
                        segments.push(ToolTitleSegment {
                            token: "accent",
                            bold: true,
                            text: format!(" {}", shorten(first)),
                        });
                        if !rest.is_empty() {
                            segments.push(ToolTitleSegment {
                                token: "muted",
                                bold: false,
                                text: format!(" and {} more", rest.len()),
                            });
                        }
                    } else {
                        segments.push(ToolTitleSegment {
                            token: "muted",
                            bold: false,
                            text: " patch".to_owned(),
                        });
                    }
                }
            }
            segments
        }
        _ => generic_tool_title_segments(
            &detail.name,
            &detail.input,
            workspace_root,
            home.as_deref(),
            render_value,
        ),
    }
}

fn first_non_empty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn patch_input_files(input: &Value) -> Vec<&str> {
    let Some(patch) = input.get("input").and_then(Value::as_str) else {
        return Vec::new();
    };
    patch
        .lines()
        .filter_map(|line| {
            line.strip_prefix("*** Update File: ")
                .or_else(|| line.strip_prefix("*** Add File: "))
                .or_else(|| line.strip_prefix("*** Delete File: "))
                .map(str::trim)
                .filter(|path| !path.is_empty())
        })
        .collect()
}

fn codemode_title_summary(input: &Value) -> Option<(&str, usize)> {
    let code = input.get("code").and_then(Value::as_str)?;
    let non_empty: Vec<&str> = code
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let first = non_empty
        .iter()
        .copied()
        .find(|line| !line.starts_with("//"))
        .or_else(|| non_empty.first().copied())?;
    Some((first, non_empty.len()))
}

fn generic_tool_title_segments(
    tool_name: &str,
    input: &Value,
    workspace_root: Option<&Path>,
    home: Option<&Path>,
    render_value: fn(&str) -> String,
) -> Vec<ToolTitleSegment> {
    const PRIORITY_KEYS: &[&str] = &[
        "path",
        "file",
        "filePath",
        "url",
        "uri",
        "query",
        "pattern",
        "command",
        "action",
        "operation",
        "title",
        "name",
        "id",
        "repo",
        "issue",
        "prompt",
        "message",
        "question",
        "text",
    ];
    const SKIP_BODY_KEYS: &[&str] = &["content", "html", "code", "patch", "oldText", "newText"];
    const SENSITIVE_SUBSTRINGS: &[&str] = &[
        "secret",
        "token",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "auth",
        "credential",
        "cookie",
    ];

    let mut segments = vec![ToolTitleSegment {
        token: "toolTitle",
        bold: true,
        text: sanitize_single_line(tool_name),
    }];
    let Some(map) = input.as_object() else {
        return segments;
    };
    let is_skipped_key = |key: &str| {
        if SKIP_BODY_KEYS.contains(&key) {
            return true;
        }
        let lower = key.to_ascii_lowercase();
        SENSITIVE_SUBSTRINGS
            .iter()
            .any(|needle| lower.contains(needle))
    };
    let format_scalar = |key: &str, value: &Value| -> Option<String> {
        let raw = match value {
            Value::String(text) => first_non_empty_line(text)?.to_owned(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => return None,
        };
        let rendered = if matches!(key, "path" | "file" | "filePath") {
            render_value(&shorten_display_path(&raw, workspace_root, home))
        } else {
            render_value(&raw)
        };
        (!rendered.is_empty()).then_some(rendered)
    };

    let mut picked: Vec<(&str, String)> = Vec::with_capacity(2);
    for &key in PRIORITY_KEYS {
        if picked.len() >= 2 {
            break;
        }
        if let Some(value) = map.get(key)
            && !is_skipped_key(key)
            && let Some(rendered) = format_scalar(key, value)
        {
            picked.push((key, rendered));
        }
    }
    if picked.len() < 2 {
        for (key, value) in map {
            if picked.len() >= 2 {
                break;
            }
            if is_skipped_key(key) || picked.iter().any(|(seen, _)| *seen == key.as_str()) {
                continue;
            }
            if let Some(rendered) = format_scalar(key, value) {
                picked.push((key.as_str(), rendered));
            }
        }
    }

    if let Some((_, primary)) = picked.first() {
        segments.push(ToolTitleSegment {
            token: "accent",
            bold: true,
            text: format!(" {primary}"),
        });
    }
    if let Some((key, secondary)) = picked.get(1) {
        segments.push(ToolTitleSegment {
            token: "muted",
            bold: false,
            text: format!(" {key}={secondary}"),
        });
    }
    segments
}

/// What a `workflow` call shows in its card title: its human title on start, or its action on
/// status/result/cancel (never its internal `run_id`).
fn workflow_call_summary(input: &Value) -> Option<String> {
    let action = input
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("start");
    match action {
        "start" => input
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned),
        other if !other.trim().is_empty() => Some(other.trim().to_owned()),
        _ => None,
    }
}

/// The questions an `ask` call put to the user, read from its input. A call recorded before forms
/// existed carried one `question` with plain `choices`.
pub(crate) fn ask_questions(input: &Value) -> Vec<vanora_core::runtime::AskQuestion> {
    if let Some(questions) = input
        .get("questions")
        .and_then(|questions| serde_json::from_value(questions.clone()).ok())
    {
        return questions;
    }
    let Some(question) = input.get("question").and_then(Value::as_str) else {
        return Vec::new();
    };
    let choices = input
        .get("choices")
        .and_then(Value::as_array)
        .map(|choices| {
            choices
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    vec![vanora_core::runtime::AskQuestion::with_choices(
        question, &choices,
    )]
}

/// The tool card title line in pi's segmented call style: the tool name bold, paths and patterns
/// in `accent`, and a read line range in `warning`.
#[cfg(test)]
pub(crate) fn tool_call_title(
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
) -> Line<'static> {
    tool_title_row(tool_title_segments(detail, workspace_root))
}

pub(crate) fn approval_call_title(
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
) -> Line<'static> {
    tool_title_row(tool_title_segments_with(
        detail,
        workspace_root,
        sanitize_single_line,
    ))
}

fn tool_title_row(segments: Vec<ToolTitleSegment>) -> Line<'static> {
    text::line(
        segments
            .into_iter()
            .map(|segment| {
                let style = theme::fg(segment.token);
                let style = if segment.bold {
                    style.add_modifier(Modifier::BOLD)
                } else {
                    style
                };
                text::span(style, segment.text)
            })
            .collect(),
    )
}

/// The title's text alone, for the places that only compare or search it.
#[cfg(test)]
pub(crate) fn tool_call_summary(detail: &ToolCallDetails, workspace_root: Option<&Path>) -> String {
    tool_title_segments(detail, workspace_root)
        .into_iter()
        .map(|segment| segment.text)
        .collect()
}

/// The full `bash` command text normalized for display with workspace and home paths shortened.
pub(crate) fn bash_display_command(
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
) -> Option<String> {
    let raw = detail.input.get("command").and_then(Value::as_str)?;
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim_end_matches('\n');
    let shortened = shorten_paths_in_text(trimmed, workspace_root, home_dir().as_deref());
    (!shortened.trim().is_empty()).then_some(shortened)
}

/// The `lines()` count of an output whose `\n` bytes are already counted.
fn tool_output_line_count(output: &str, newlines: usize) -> usize {
    if output.is_empty() {
        0
    } else if output.ends_with('\n') {
        newlines
    } else {
        newlines.saturating_add(1)
    }
}

/// How many `\n` bytes `output` holds; the one scan a fresh output needs.
pub(crate) fn count_output_newlines(output: &str) -> usize {
    output.bytes().filter(|byte| *byte == b'\n').count()
}

/// Trims the streamed tool output to the newest bytes and lines.
///
/// `newlines` is the number of `\n` bytes in `output`, tracked as the deltas arrive, so the check
/// costs a comparison instead of a walk over up to `MAX_TOOL_OUTPUT_UPDATE_BYTES` on every delta.
pub(crate) fn trim_tool_output_tail(output: &mut String, newlines: &mut usize) -> bool {
    let limits = TranscriptSizeLimits::configured();
    let mut removed_output = false;
    if output.len() > limits.tool_output_update_bytes {
        let mut start = output.len() - limits.tool_output_update_bytes;
        while !output.is_char_boundary(start) {
            start += 1;
        }
        if let Some(newline) = output[start..].find('\n') {
            start += newline + 1;
        }
        *newlines = newlines.saturating_sub(count_output_newlines(&output[..start]));
        output.drain(..start);
        removed_output = true;
    }

    let excess_lines =
        tool_output_line_count(output, *newlines).saturating_sub(limits.tool_output_update_lines);
    if excess_lines > 0 {
        let mut start = 0;
        let mut removed_newlines = 0usize;
        for _ in 0..excess_lines {
            let Some(newline) = output[start..].find('\n') else {
                break;
            };
            start += newline + 1;
            removed_newlines += 1;
        }
        if start > 0 {
            *newlines = newlines.saturating_sub(removed_newlines);
            output.drain(..start);
            removed_output = true;
        }
    }
    removed_output
}

pub(crate) fn read_line_range_suffix(input: &Value) -> String {
    let offset_arg = input.get("offset").filter(|value| !value.is_null());
    let limit_arg = input.get("limit").filter(|value| !value.is_null());
    let offset = offset_arg.and_then(parse_render_number);
    let limit = limit_arg.and_then(parse_render_number);
    if offset_arg.is_some() && offset.is_none() || limit_arg.is_some() && limit.is_none() {
        return String::new();
    }
    if offset_arg.is_none() && limit_arg.is_none() {
        return String::new();
    }
    let start = offset.unwrap_or(1.0);
    if !start.is_finite() {
        return String::new();
    }
    let Some(limit) = limit else {
        return format!(":{start}");
    };
    if !limit.is_finite() {
        return String::new();
    }
    let end = start + limit - 1.0;
    if end == 0.0 {
        format!(":{start}")
    } else {
        format!(":{start}-{end}")
    }
}

fn parse_render_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(value) if !value.trim().is_empty() => value.trim().parse().ok(),
        _ => None,
    }
}
