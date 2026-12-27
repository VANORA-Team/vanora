//! Tool call titles, summaries, bash blocks and tool output trimming.

use super::*;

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

/// The rows of the `!` command still running: the command in the frame's top border, the live
/// output tail inside it, and the spinner with the cancel key in its bottom border, the frame a
/// finished command keeps.
pub(crate) fn live_bash_rows(bash: &LiveBash, width: usize) -> Vec<Line<'static>> {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let color = if bash.exclude_from_context {
        "dim"
    } else {
        "bashMode"
    };
    let inner = width.max(12) - text::FRAME_COLUMNS;
    let header = text::span(
        theme::fg(color).add_modifier(Modifier::BOLD),
        format!("$ {}", sanitize_single_line(&bash.command)),
    );
    let output = sanitize_terminal_text(&bash.output);
    let rows = output
        .lines()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|line| text::line(vec![text::span(theme::fg("muted"), line.to_owned())]))
        .collect::<Vec<_>>();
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
    let color = if block.exclude_from_context {
        "dim"
    } else {
        "bashMode"
    };
    let inner = width.max(12) - text::FRAME_COLUMNS;
    let header = text::span(
        theme::fg(color).add_modifier(Modifier::BOLD),
        format!("$ {}", sanitize_single_line(&block.command)),
    );
    let mut rows = Vec::new();
    // The rows keep the colours the command asked for; every escape sequence stays out of them.
    let lines = block.output.lines().collect::<Vec<_>>();
    let hidden = lines.len().saturating_sub(20);
    let visible = if expanded {
        lines.as_slice()
    } else {
        &lines[lines.len().saturating_sub(20)..]
    };
    for line in visible {
        rows.push(text::ansi_line(line, theme::fg("muted")));
    }
    if hidden > 0 {
        rows.push(text::line(vec![text::span(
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
        rows.push(text::line(vec![text::span(theme::fg("warning"), notice)]));
    }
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
        bold: false,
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
            token: "toolOutput",
            bold: false,
            text: format!("{prefix}{limit}{suffix}"),
        })
    };
    let plain = |text: String| {
        vec![ToolTitleSegment {
            token: "toolTitle",
            bold: false,
            text,
        }]
    };
    match detail.name.as_str() {
        "bash" => plain(bash_call_summary(detail, workspace_root, render_value)),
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
                    token: "toolOutput",
                    bold: false,
                    text: format!(
                        " · {}",
                        render_value(&shorten_paths_in_text(
                            command,
                            workspace_root,
                            home.as_deref()
                        ))
                    ),
                });
            }
            segments
        }
        "agent" => {
            let mut segments = vec![name("agent")];
            if let Some(summary) = agent_call_summary(&detail.input) {
                segments.push(ToolTitleSegment {
                    token: "toolOutput",
                    bold: false,
                    text: format!(" {}", render_value(&summary)),
                });
            }
            segments
        }
        "workflow" => {
            let mut segments = vec![name("workflow")];
            if let Some(summary) = workflow_call_summary(&detail.input) {
                segments.push(ToolTitleSegment {
                    token: "toolOutput",
                    bold: false,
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
                    token: "toolOutput",
                    bold: false,
                    text: format!(" {}", render_value(&question.question)),
                }),
                many => segments.push(ToolTitleSegment {
                    token: "toolOutput",
                    bold: false,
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
                    bold: false,
                    text: range,
                });
            }
            segments
        }
        "edit" | "write" => vec![name(&detail.name), path()],
        "session_search" => {
            let mut segments = vec![name(&detail.name)];
            if let Some(query) = detail
                .input
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|query| !query.is_empty())
            {
                segments.push(ToolTitleSegment {
                    token: "accent",
                    bold: false,
                    text: format!(" “{}”", render_value(query)),
                });
            }
            segments.extend(limit(" (limit ", ")"));
            segments
        }
        "find" => {
            let mut segments = vec![
                name("find"),
                ToolTitleSegment {
                    token: "accent",
                    bold: false,
                    text: format!(" {}", pattern()),
                },
                ToolTitleSegment {
                    token: "toolOutput",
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
                    bold: false,
                    text: format!(" /{}/", pattern()),
                },
                ToolTitleSegment {
                    token: "toolOutput",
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
                    token: "toolOutput",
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
                    bold: false,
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
            // resolved file list the preview or result recorded instead.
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
                        bold: false,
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
                None => segments.push(ToolTitleSegment {
                    token: "muted",
                    bold: false,
                    text: " patch".to_owned(),
                }),
            }
            segments
        }
        _ => plain(sanitize_single_line(&detail.name)),
    }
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

/// What an `agent` call delegates: one agent and its task, or a batch or chain by its agents.
fn agent_call_summary(input: &Value) -> Option<String> {
    let agents = |key: &str| {
        input.get(key).and_then(Value::as_array).map(|tasks| {
            tasks
                .iter()
                .filter_map(|task| task.get("agent").and_then(Value::as_str))
                .collect::<Vec<_>>()
        })
    };
    if let Some(batch) = agents("tasks") {
        return Some(format!("batch of {}: {}", batch.len(), batch.join(", ")));
    }
    if let Some(chain) = agents("chain") {
        return Some(format!("chain of {}: {}", chain.len(), chain.join(" → ")));
    }
    let agent = input.get("agent").and_then(Value::as_str)?;
    let task = input
        .get("task")
        .and_then(Value::as_str)
        .and_then(|task| task.lines().find(|line| !line.trim().is_empty()))
        .unwrap_or_default();
    Some(if task.is_empty() {
        agent.to_owned()
    } else {
        format!("{agent}: {}", task.trim())
    })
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

fn bash_call_summary(
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
    render_value: fn(&str) -> String,
) -> String {
    let home = home_dir();
    detail
        .input
        .get("command")
        .and_then(Value::as_str)
        .map(|command| {
            format!(
                "$ {}",
                render_value(&shorten_paths_in_text(
                    command,
                    workspace_root,
                    home.as_deref()
                ))
            )
        })
        .unwrap_or_else(|| sanitize_single_line(&detail.name))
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
