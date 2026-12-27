//! The transcript document: its text, markers, tool details and render cache.

use super::*;
use vanora_core::runtime::environment_limit_from;

mod assistant_text;
mod block_parse;
mod cache_layout;
mod image_preview;
mod markdown_images;
mod markers;
mod recording;
mod render_cache;
mod source_map;
mod tool_render;

pub(crate) use assistant_text::{AssistantText, ThinkingTags};
pub(crate) use block_parse::*;
pub(crate) use cache_layout::*;
pub(crate) use image_preview::*;
pub(crate) use markers::*;
pub(crate) use recording::*;
pub(crate) use render_cache::*;
use source_map::SourceEdit;
pub(crate) use source_map::{SourceRevision, TranscriptSourcePoint};
pub(crate) use tool_render::*;

/// A local notice, such as a `/goal` summary, at the point of the output that had arrived when
/// it was asked for.
///
/// The rows are not in the text: they belong to the notice and move with it, so a streamed
/// response can be replaced without taking them along.
struct StreamNotice {
    /// The byte of the transcript text the notice follows.
    offset: usize,
    foreground: &'static str,
    message: String,
}

pub(crate) struct Transcript {
    /// Local notices at the end of the output received when they arrived.
    stream_notices: Vec<StreamNotice>,
    pub(crate) text: String,
    /// File links added by successful HTML exports on the TUI machine.
    pub(crate) export_links: HashSet<String>,
    pub(crate) tool_details: BTreeMap<u64, ToolCallDetails>,
    /// Tool calls the model is still streaming, keyed by content index.
    pub(crate) streaming_tool_calls: BTreeMap<usize, StreamingToolCall>,
    /// The `!` command currently running, painted in place in the transcript.
    pub(crate) live_bash: Option<LiveBash>,
    pub(crate) live_bash_revision: u64,
    /// The finished `!` command blocks placed by their marker in `text`.
    pub(crate) bash_blocks: BTreeMap<u64, BashBlock>,
    pub(crate) next_bash_id: u64,
    pub(crate) call_detail_ids: HashMap<String, u64>,
    pub(crate) next_detail_id: u64,
    /// Maps background `bash` `sessionId`s to their shell command text for `write_stdin` titles.
    pub(crate) process_commands: HashMap<String, String>,
    /// Deduplicates `TurnEnd(aborted)` and `AgentCancelled` within the same interrupted turn.
    pub(crate) interrupted_notice_shown: bool,
    pub(crate) image_preview_count: usize,
    /// Inline image previews, indexed by the marker that places them in `text`.
    pub(crate) inline_previews: Vec<ImagePreview>,
    /// Rasters shared by the cached inline and tool image rows.
    pub(crate) image_rasters: Vec<Arc<ImageRaster>>,
    /// Local Markdown images are resolved on demand and their indices survive layout rebuilds.
    markdown_image_rasters: RefCell<markdown_images::MarkdownImageRasters>,
    /// Whether tool-result and message images become previews.
    pub(crate) image_previews_enabled: bool,
    /// The thumbnail width in terminal cells for new image previews.
    pub(crate) image_width_cells: u32,
    /// Tool detail ids in marker order; appended on `record_tool_start` and rebuilt when history is
    /// spliced into the transcript.
    pub(crate) tool_order: Vec<u64>,
    /// Monotonic counter per tool detail so the render cache can re-render only touched blocks.
    pub(crate) detail_revisions: BTreeMap<u64, u64>,
    /// Monotonic counter for text mutations so an unchanged transcript reuses the render cache.
    pub(crate) text_revision: u64,
    source_id: u64,
    // In-memory edits translate positions captured before an insertion or rewrite.
    source_edits: Vec<SourceEdit>,
    /// The laid-out transcript: blocks, their wrapped rows and the per-block line starts.
    pub(crate) layout: RefCell<Option<TranscriptLayout>>,
    /// The earliest byte rewritten or truncated since the last layout. The next layout re-parses
    /// the affected blocks from that point.
    pub(crate) truncated_to: std::cell::Cell<Option<usize>>,
    /// Whether a layout at another width is kept while the terminal is being resized; see
    /// [`Transcript::hold_layout_width`].
    pub(crate) hold_layout_width: std::cell::Cell<bool>,
    /// The collapsed tool cards the reader opened into a scrollable viewport, with the first body
    /// row each shows (`None` for the card's own starting place). A viewport stays open, at its
    /// scroll position, after the card loses focus.
    pub(crate) card_viewports: BTreeMap<u64, Option<usize>>,
    /// The viewport card the wheel and Esc act on, framed as focused.
    pub(crate) focused_card: Option<u64>,
    /// The whole wrapped body of every open viewport, as its last render laid it out, for copying
    /// text selected inside it.
    pub(crate) card_viewport_rows: RefCell<HashMap<u64, Arc<Vec<Line<'static>>>>>,
    /// Bounded unpack cache for aged finished tool cards whose payloads are zstd-compressed.
    pub(crate) cold_tool_cache: RefCell<ColdToolCache>,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            text: String::new(),
            stream_notices: Vec::new(),
            export_links: HashSet::new(),
            tool_details: BTreeMap::new(),
            streaming_tool_calls: BTreeMap::new(),
            live_bash: None,
            live_bash_revision: 0,
            bash_blocks: BTreeMap::new(),
            next_bash_id: 0,
            call_detail_ids: HashMap::new(),
            next_detail_id: 0,
            process_commands: HashMap::new(),
            interrupted_notice_shown: false,
            image_preview_count: 0,
            inline_previews: Vec::new(),
            image_rasters: Vec::new(),
            markdown_image_rasters: RefCell::default(),
            image_previews_enabled: true,
            image_width_cells: TOOL_IMAGE_THUMBNAIL_WIDTH,
            tool_order: Vec::new(),
            detail_revisions: BTreeMap::new(),
            text_revision: 0,
            source_id: source_map::next_document_id(),
            source_edits: Vec::new(),
            layout: RefCell::new(None),
            truncated_to: std::cell::Cell::new(None),
            hold_layout_width: std::cell::Cell::new(false),
            card_viewports: BTreeMap::new(),
            focused_card: None,
            card_viewport_rows: RefCell::new(HashMap::new()),
            cold_tool_cache: RefCell::new(ColdToolCache::default()),
        }
    }
}

pub(crate) const TOOL_DETAIL_MARKER_PREFIX: &str = "\u{e000}vanora-tool:";
/// One finished `!` command block; the payload is the block id.
pub(crate) const BASH_BLOCK_MARKER_PREFIX: &str = "\u{e000}vanora-bash:";
/// The one `!` command still running, painted where it started.
pub(crate) const LIVE_BASH_MARKER: &str = "\u{e000}vanora-live-bash\u{e001}";
pub(crate) const TRANSCRIPT_IMAGE_MARKER_PREFIX: &str = "\u{e000}vanora-image:";
pub(crate) const TOOL_DETAIL_MARKER_SUFFIX: char = '\u{e001}';
pub(crate) const MARKDOWN_MARKER_PREFIX: &str = "\u{e000}vanora-md:";
pub(crate) const MARKDOWN_START_MARKER: &str = "\u{e000}vanora-md:start\u{e001}";
pub(crate) const MARKDOWN_END_MARKER: &str = "\u{e000}vanora-md:end\u{e001}";
pub(crate) const TRANSCRIPT_MARKER_LEAD: char = '\u{e000}';
pub(crate) const TRANSCRIPT_THEME_STYLE_MARKER_PREFIX: &str = "\u{e000}vanora-theme-style:";
pub(crate) const TRANSCRIPT_THEME_STYLE_END_MARKER: &str = "\u{e000}vanora-theme-style:end\u{e001}";
/// OSC 133 prompt zones, prefixed to the first and last painted row of a user message.
pub(crate) const OSC133_ZONE_START: &str = "\x1b]133;A\x07";
pub(crate) const OSC133_ZONE_END: &str = "\x1b]133;B\x07";
pub(crate) const OSC133_ZONE_FINAL: &str = "\x1b]133;C\x07";

/// How long a copy confirmation stays in the top-right corner, matching pi's flash.
pub(crate) const CLIPBOARD_FLASH_DURATION: Duration = Duration::from_secs(1);
/// The flash after a successful clipboard write.
pub(crate) const CLIPBOARD_COPIED_FLASH: &str = "Copied!";
/// The flash when all attempted clipboard writes fail.
pub(crate) const CLIPBOARD_COPY_FAILED_FLASH: &str = "Copy failed";

/// Theme background token that paints a user message as a full-width band.
pub(crate) const USER_MESSAGE_BACKGROUND_TOKEN: &str = "userMessageBg";
pub(crate) const THINKING_START_MARKER: &str = "\u{e000}vanora-thinking:start\u{e001}";
pub(crate) const THINKING_END_MARKER: &str = "\u{e000}vanora-thinking:end\u{e001}";
/// A collapsible compaction, branch, or skill card; the payload after the prefix is
/// `<kind>:<tokensBefore>:<entry id>` and a skill card appends `<name>` as a fourth field.
const SUMMARY_CARD_START_MARKER_PREFIX: &str = "\u{e000}vanora-summary-card:";
pub(crate) const SUMMARY_CARD_END_MARKER: &str = "\u{e000}vanora-summary-card:end\u{e001}";
/// How many rendered tool cards the transcript keeps; a long session paints many more.
const MAX_TOOL_IMAGE_PREVIEWS: usize = 3;
const MAX_TRANSCRIPT_IMAGE_PREVIEWS: usize = 24;
const MAX_MESSAGE_IMAGE_PREVIEWS: usize = 3;
pub(crate) const MAX_TOOL_OUTPUT_UPDATE_BYTES: usize = 50 * 1024;
/// The live `!` output kept for painting; the final result still holds the whole output.
pub(crate) const MAX_LIVE_BASH_BYTES: usize = 50 * 1024;
/// The live `!` lines kept for the box preview.
pub(crate) const MAX_LIVE_BASH_LINES: usize = 2_000;
pub(crate) const MAX_TOOL_OUTPUT_UPDATE_LINES: usize = 2_000;
pub(crate) const MAX_IMAGE_BASE64_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_IMAGE_DECODED_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_IMAGE_DIMENSION: u32 = 16_384;

const MAX_TOOL_OUTPUT_UPDATE_BYTES_ENV: &str = "VANORA_TUI_MAX_TOOL_OUTPUT_UPDATE_BYTES";
const MAX_TOOL_OUTPUT_UPDATE_LINES_ENV: &str = "VANORA_TUI_MAX_TOOL_OUTPUT_UPDATE_LINES";
const MAX_IMAGE_BASE64_BYTES_ENV: &str = "VANORA_TUI_MAX_IMAGE_BASE64_BYTES";
const MAX_IMAGE_DECODED_BYTES_ENV: &str = "VANORA_TUI_MAX_IMAGE_DECODED_BYTES";
const MAX_IMAGE_DIMENSION_ENV: &str = "VANORA_TUI_MAX_IMAGE_DIMENSION";

/// Deployment overrides for the transcript's streaming and image size guards.
///
/// The compiled constants stay in effect when a variable is absent, malformed,
/// or zero. Resolving them once keeps the per-delta tool output trim off the
/// environment lookup path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptSizeLimits {
    pub(crate) tool_output_update_bytes: usize,
    pub(crate) tool_output_update_lines: usize,
    pub(crate) image_base64_bytes: usize,
    pub(crate) image_decoded_bytes: u64,
    pub(crate) image_dimension: u32,
}

impl Default for TranscriptSizeLimits {
    fn default() -> Self {
        Self {
            tool_output_update_bytes: MAX_TOOL_OUTPUT_UPDATE_BYTES,
            tool_output_update_lines: MAX_TOOL_OUTPUT_UPDATE_LINES,
            image_base64_bytes: MAX_IMAGE_BASE64_BYTES,
            image_decoded_bytes: MAX_IMAGE_DECODED_BYTES,
            image_dimension: MAX_IMAGE_DIMENSION,
        }
    }
}

impl TranscriptSizeLimits {
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        Self {
            tool_output_update_bytes: usize::try_from(environment_limit_from(
                &lookup,
                MAX_TOOL_OUTPUT_UPDATE_BYTES_ENV,
                defaults.tool_output_update_bytes as u64,
            ))
            .unwrap_or(defaults.tool_output_update_bytes),
            tool_output_update_lines: usize::try_from(environment_limit_from(
                &lookup,
                MAX_TOOL_OUTPUT_UPDATE_LINES_ENV,
                defaults.tool_output_update_lines as u64,
            ))
            .unwrap_or(defaults.tool_output_update_lines),
            image_base64_bytes: usize::try_from(environment_limit_from(
                &lookup,
                MAX_IMAGE_BASE64_BYTES_ENV,
                defaults.image_base64_bytes as u64,
            ))
            .unwrap_or(defaults.image_base64_bytes),
            image_decoded_bytes: environment_limit_from(
                &lookup,
                MAX_IMAGE_DECODED_BYTES_ENV,
                defaults.image_decoded_bytes,
            ),
            image_dimension: u32::try_from(environment_limit_from(
                &lookup,
                MAX_IMAGE_DIMENSION_ENV,
                u64::from(defaults.image_dimension),
            ))
            .unwrap_or(defaults.image_dimension),
        }
    }

    pub(crate) fn configured() -> Self {
        static CONFIGURED: OnceLock<TranscriptSizeLimits> = OnceLock::new();
        *CONFIGURED.get_or_init(|| Self::from_lookup(|key| std::env::var(key).ok()))
    }
}

/// The raw attachment size that corresponds to the configured base64 limit.
pub(crate) fn max_prompt_image_raw_bytes() -> usize {
    (TranscriptSizeLimits::configured().image_base64_bytes / 4).saturating_mul(3)
}

pub(crate) const MAX_PROMPT_IMAGES: usize = 3;
pub(crate) const MAX_PROMPT_IMAGE_SOURCE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const TOOL_IMAGE_THUMBNAIL_WIDTH: u32 = 36;
pub(crate) const MAX_TUI_RPC_CORRELATION_ID_BYTES: usize = 128;

impl Deref for Transcript {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

#[cfg(test)]
mod limits_tests {
    use super::*;

    /// The compiled caps remain the transcript guards, and each deployment
    /// variable reaches only its matching limit.
    #[test]
    fn transcript_size_limits_default_to_the_built_in_caps_and_follow_overrides() {
        let defaults = TranscriptSizeLimits::from_lookup(|_: &str| None);
        assert_eq!(
            defaults,
            TranscriptSizeLimits {
                tool_output_update_bytes: MAX_TOOL_OUTPUT_UPDATE_BYTES,
                tool_output_update_lines: MAX_TOOL_OUTPUT_UPDATE_LINES,
                image_base64_bytes: MAX_IMAGE_BASE64_BYTES,
                image_decoded_bytes: MAX_IMAGE_DECODED_BYTES,
                image_dimension: MAX_IMAGE_DIMENSION,
            }
        );

        let overridden = TranscriptSizeLimits::from_lookup(|key| match key {
            MAX_TOOL_OUTPUT_UPDATE_BYTES_ENV => Some("4096".to_owned()),
            MAX_TOOL_OUTPUT_UPDATE_LINES_ENV => Some("100".to_owned()),
            MAX_IMAGE_BASE64_BYTES_ENV => Some("2048".to_owned()),
            MAX_IMAGE_DECODED_BYTES_ENV => Some("8192".to_owned()),
            MAX_IMAGE_DIMENSION_ENV => Some("512".to_owned()),
            _ => None,
        });
        assert_eq!(
            overridden,
            TranscriptSizeLimits {
                tool_output_update_bytes: 4_096,
                tool_output_update_lines: 100,
                image_base64_bytes: 2_048,
                image_decoded_bytes: 8_192,
                image_dimension: 512,
            }
        );
    }
}
