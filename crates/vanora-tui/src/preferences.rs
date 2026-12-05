//! TUI-only rendering preferences from `settings.json`.
//!
//! Pi keeps these keys in the global settings file. Vanora reads the same
//! document and preserves unrelated keys when a preference is changed from the
//! settings picker.

use std::{
    path::{Path, PathBuf},
    sync::{
        OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use vanora_core::{
    TaskCompletionNotificationMode, edit_settings_value_at, read_settings_value_at,
    set_settings_value_at,
};

pub(crate) use vanora_core::plugins::merge_trusted_plugins;
#[cfg(test)]
use vanora_core::plugins::{remove_trusted_plugins, trusted_plugin_hashes};

use crate::SessionTreeFilter;

const EDITOR_PADDING_X: &str = "editorPaddingX";
const OUTPUT_PAD: &str = "outputPad";
const DEFAULT_MODEL: &str = "defaultModel";
const AUTOCOMPLETE_MAX_VISIBLE: &str = "autocompleteMaxVisible";
const NOTIFICATIONS: &str = "notifications";
const TASK_COMPLETION: &str = "taskCompletion";
const HIDE_THINKING_BLOCK: &str = "hideThinkingBlock";
const SHOW_CACHE_MISS_NOTICES: &str = "showCacheMissNotices";
const NOTICES: &str = "notices";
const CACHE_MISSES: &str = "cacheMisses";
const CACHE_WARMING: &str = "cacheWarming";
const COMPACTION_COSTS: &str = "compactionCosts";
const REASONING_DROPS: &str = "reasoningDrops";
const SHOW_TIPS: &str = "showTips";
const QUIET_STARTUP: &str = "quietStartup";
const DOUBLE_ESCAPE_ACTION: &str = "doubleEscapeAction";
const TREE_FILTER_MODE: &str = "treeFilterMode";
const ENABLE_SKILL_COMMANDS: &str = "enableSkillCommands";
const TERMINAL: &str = "terminal";
const SHOW_IMAGES: &str = "showImages";
const IMAGE_WIDTH_CELLS: &str = "imageWidthCells";
const SHOW_TERMINAL_PROGRESS: &str = "showTerminalProgress";
const CLEAR_ON_SHRINK: &str = "clearOnShrink";
const IMAGES: &str = "images";
const AUTO_RESIZE: &str = "autoResize";
const BLOCK_IMAGES: &str = "blockImages";
const SHOW_HARDWARE_CURSOR: &str = "showHardwareCursor";
const FULLSCREEN_SCROLLBAR: &str = "fullscreenScrollbar";
const FULLSCREEN_COPY_ON_SELECT: &str = "fullscreenCopyOnSelect";
const FULLSCREEN_WHEEL_SCROLL_LINES: &str = "fullscreenWheelScrollLines";
const FULLSCREEN_EXIT_OUTPUT: &str = "fullscreenExitOutput";
const DEFAULT_PROJECT_TRUST: &str = "defaultProjectTrust";
const TUI_MODE: &str = "tuiMode";
const TUI_MARGINS: &str = "tuiMargins";
const MARKDOWN: &str = "markdown";
const MERMAID: &str = "mermaid";
const CODE_BLOCK_INDENT: &str = "codeBlockIndent";

/// Whether the fullscreen transcript draws its scrollbar.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ScrollbarMode {
    /// Draw the scrollbar only while the rows overflow the viewport.
    #[default]
    Auto,
    /// Always draw the track, with a full-height thumb when the rows fit.
    Always,
    /// Never draw the scrollbar.
    Hidden,
}

impl ScrollbarMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Hidden => "hidden",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Auto => Self::Always,
            Self::Always => Self::Hidden,
            Self::Hidden => Self::Auto,
        }
    }
}

/// Where the TUI paints. Pi 1.5.2 defaults to the alternate screen.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum TuiMode {
    /// Paint into the terminal's main screen so finished frames stay in scrollback.
    Regular,
    /// Paint into the alternate screen.
    #[default]
    Fullscreen,
}

impl From<TuiMode> for vanora_tui_sdk::ScreenMode {
    fn from(mode: TuiMode) -> Self {
        match mode {
            TuiMode::Regular => Self::Regular,
            TuiMode::Fullscreen => Self::Fullscreen,
        }
    }
}

impl TuiMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "regular" => Some(Self::Regular),
            "fullscreen" => Some(Self::Fullscreen),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Regular => "regular",
            Self::Fullscreen => "fullscreen",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Regular => Self::Fullscreen,
            Self::Fullscreen => Self::Regular,
        }
    }
}

/// What a fullscreen exit prints after leaving the alternate screen. Pi stores
/// this as `fullscreenExitOutput` with the values `transcript` and `resume-hint`;
/// Vanora adds `banner`, its default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum FullscreenExitOutput {
    /// Print the Vanora mark with the command that resumes the current session, and nothing of
    /// the conversation: the terminal looks the way it did before Vanora started, plus that.
    #[default]
    Banner,
    /// Print the current tab's rendered transcript to the main screen.
    Transcript,
    /// Print the command that resumes the current session.
    ResumeHint,
}

impl FullscreenExitOutput {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "banner" => Some(Self::Banner),
            "transcript" => Some(Self::Transcript),
            "resume-hint" => Some(Self::ResumeHint),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Banner => "banner",
            Self::Transcript => "transcript",
            Self::ResumeHint => "resume-hint",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Banner => Self::Transcript,
            Self::Transcript => Self::ResumeHint,
            Self::ResumeHint => Self::Banner,
        }
    }
}

/// What startup does about project plugin trust. Pi stores this as
/// `defaultProjectTrust` with the values `ask`, `always`, and `never`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ProjectTrustMode {
    /// Ask before loading untrusted project plugins.
    #[default]
    Ask,
    /// Treat project plugins as trusted for this run without writing hashes.
    Always,
    /// Leave project plugins unloaded without asking.
    Never,
}

impl ProjectTrustMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "ask" => Some(Self::Ask),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Ask => Self::Always,
            Self::Always => Self::Never,
            Self::Never => Self::Ask,
        }
    }
}

/// How the markdown renderer treats fenced mermaid diagrams.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum MarkdownMermaidMode {
    #[default]
    Streaming,
    Off,
}

impl MarkdownMermaidMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "streaming" => Some(Self::Streaming),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Off => "off",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Streaming => Self::Off,
            Self::Off => Self::Streaming,
        }
    }
}

/// What pressing Escape twice in an empty editor opens. Pi stores this as
/// `doubleEscapeAction` with the values `none`, `tree`, and `fork`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum DoubleEscapeAction {
    Disabled,
    #[default]
    Tree,
    Fork,
}

impl DoubleEscapeAction {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::Disabled),
            "tree" => Some(Self::Tree),
            "fork" => Some(Self::Fork),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "none",
            Self::Tree => "tree",
            Self::Fork => "fork",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Disabled => Self::Tree,
            Self::Tree => Self::Fork,
            Self::Fork => Self::Disabled,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MarginSide {
    Top,
    Right,
    Bottom,
    Left,
}

impl MarginSide {
    pub(crate) const ALL: [Self; 4] = [Self::Top, Self::Right, Self::Bottom, Self::Left];

    fn key(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Right => "right",
            Self::Bottom => "bottom",
            Self::Left => "left",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Top => "Top",
            Self::Right => "Right",
            Self::Bottom => "Bottom",
            Self::Left => "Left",
        }
    }
}

/// Each unset side uses the terminal-size-dependent default.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FrameMargins {
    pub(crate) enabled: bool,
    pub(crate) top: Option<u16>,
    pub(crate) right: Option<u16>,
    pub(crate) bottom: Option<u16>,
    pub(crate) left: Option<u16>,
}

impl Default for FrameMargins {
    fn default() -> Self {
        Self {
            enabled: true,
            top: None,
            right: None,
            bottom: None,
            left: None,
        }
    }
}

impl FrameMargins {
    const MAX_CELLS: u16 = 16;

    fn from_json(value: &Value) -> Self {
        let read = |side: MarginSide| {
            value
                .get(side.key())
                .and_then(Value::as_u64)
                .map(|cells| cells.min(u64::from(Self::MAX_CELLS)) as u16)
        };
        Self {
            enabled: bool_setting(value.get("enabled"), true),
            top: read(MarginSide::Top),
            right: read(MarginSide::Right),
            bottom: read(MarginSide::Bottom),
            left: read(MarginSide::Left),
        }
    }

    pub(crate) fn side(self, side: MarginSide) -> Option<u16> {
        match side {
            MarginSide::Top => self.top,
            MarginSide::Right => self.right,
            MarginSide::Bottom => self.bottom,
            MarginSide::Left => self.left,
        }
    }

    pub(crate) fn adjust_side(&mut self, side: MarginSide, increase: bool) {
        let value = match side {
            MarginSide::Top => &mut self.top,
            MarginSide::Right => &mut self.right,
            MarginSide::Bottom => &mut self.bottom,
            MarginSide::Left => &mut self.left,
        };
        *value = if increase {
            Some(value.map_or(0, |cells| (cells + 1).min(Self::MAX_CELLS)))
        } else {
            value.and_then(|cells| cells.checked_sub(1))
        };
    }
}

/// Rendering preferences that apply to every TUI tab.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TuiPreferences {
    pub(crate) editor_padding_x: usize,
    pub(crate) output_pad: usize,
    pub(crate) autocomplete_max_visible: usize,
    pub(crate) task_completion_notification_mode: TaskCompletionNotificationMode,
    pub(crate) hide_thinking_block: bool,
    /// `notices.cacheMisses`: report unexpected prompt cache drops.
    pub(crate) notice_cache_misses: bool,
    /// `notices.cacheWarming`: report prompt cache warming writes.
    pub(crate) notice_cache_warming: bool,
    /// `notices.compactionCosts`: report compaction token and cost summaries.
    pub(crate) notice_compaction_costs: bool,
    /// `notices.reasoningDrops`: report withheld or dropped provider reasoning diagnostics.
    pub(crate) notice_reasoning_drops: bool,
    /// `showTips`: render rotating contextual tips beneath the working indicator.
    pub(crate) show_tips: bool,
    pub(crate) quiet_startup: bool,
    pub(crate) double_escape_action: DoubleEscapeAction,
    pub(crate) tree_filter_mode: SessionTreeFilter,
    pub(crate) enable_skill_commands: bool,
    pub(crate) show_images: bool,
    pub(crate) image_width_cells: usize,
    pub(crate) auto_resize_images: bool,
    pub(crate) block_images: bool,
    pub(crate) show_hardware_cursor: bool,
    /// `terminal.showTerminalProgress`: report runs through the terminal's OSC 9;4 indicator.
    pub(crate) show_terminal_progress: bool,
    /// `terminal.clearOnShrink`: erase the rows a shrunk frame no longer covers.
    pub(crate) clear_on_shrink: bool,
    /// `fullscreenScrollbar`: draw the transcript scrollbar automatically, always, or never.
    pub(crate) fullscreen_scrollbar: ScrollbarMode,
    /// `fullscreenCopyOnSelect`, the copy behavior: on by default, a mouse selection is copied to
    /// the clipboard once it settles after the drag ends. Off, the explicit behavior, a selection
    /// stays highlighted until a right click or the copy key copies it.
    pub(crate) fullscreen_copy_on_select: bool,
    /// `fullscreenWheelScrollLines`: transcript rows per wheel notch; `None` means automatic.
    pub(crate) fullscreen_wheel_scroll_lines: Option<usize>,
    /// `tuiMode`: paint the TUI into the main screen or the alternate screen. Read once at startup.
    pub(crate) tui_mode: TuiMode,
    /// `tuiMargins`: the outer margins shared by both screen modes.
    pub(crate) frame_margins: FrameMargins,
    /// `fullscreenExitOutput`: what a fullscreen exit prints after the alternate screen is gone.
    pub(crate) fullscreen_exit_output: FullscreenExitOutput,
    /// `defaultProjectTrust`: ask, trust, or decline project plugins before startup.
    pub(crate) default_project_trust: ProjectTrustMode,
    /// `markdown.mermaid`: render supported mermaid fences as diagrams, or keep them as code.
    pub(crate) markdown_mermaid: MarkdownMermaidMode,
    /// `markdown.codeBlockIndent`: the spaces in front of fenced code lines.
    pub(crate) markdown_code_block_indent: String,
}

impl Default for TuiPreferences {
    fn default() -> Self {
        Self {
            editor_padding_x: 0,
            output_pad: 1,
            autocomplete_max_visible: 5,
            task_completion_notification_mode: TaskCompletionNotificationMode::Background,
            hide_thinking_block: false,
            notice_cache_misses: false,
            notice_cache_warming: false,
            notice_compaction_costs: false,
            notice_reasoning_drops: false,
            show_tips: true,
            quiet_startup: false,
            double_escape_action: DoubleEscapeAction::Tree,
            tree_filter_mode: SessionTreeFilter::Default,
            enable_skill_commands: true,
            show_images: true,
            image_width_cells: 60,
            auto_resize_images: true,
            block_images: false,
            show_hardware_cursor: false,
            show_terminal_progress: false,
            clear_on_shrink: false,
            fullscreen_scrollbar: ScrollbarMode::Auto,
            fullscreen_copy_on_select: true,
            fullscreen_wheel_scroll_lines: None,
            tui_mode: TuiMode::Fullscreen,
            frame_margins: FrameMargins::default(),
            fullscreen_exit_output: FullscreenExitOutput::Banner,
            default_project_trust: ProjectTrustMode::Ask,
            markdown_mermaid: MarkdownMermaidMode::Streaming,
            markdown_code_block_indent: "  ".to_owned(),
        }
    }
}

impl TuiPreferences {
    fn from_json(value: &Value) -> Self {
        let defaults = Self::default();
        let editor_padding_x =
            numeric_setting(value.get(EDITOR_PADDING_X), defaults.editor_padding_x).min(3);
        let output_pad = match value.get(OUTPUT_PAD).and_then(Value::as_f64) {
            Some(padding) if padding.floor() == 0.0 => 0,
            Some(padding) if padding.is_finite() => 1,
            _ => defaults.output_pad,
        };
        let autocomplete_max_visible = numeric_setting(
            value.get(AUTOCOMPLETE_MAX_VISIBLE),
            defaults.autocomplete_max_visible,
        )
        .clamp(3, 20);
        let task_completion_notification_mode = value
            .get(NOTIFICATIONS)
            .and_then(Value::as_object)
            .and_then(|notifications| notifications.get(TASK_COMPLETION))
            .and_then(Value::as_str)
            .and_then(TaskCompletionNotificationMode::parse)
            .unwrap_or(defaults.task_completion_notification_mode);
        let hide_thinking_block =
            bool_setting(value.get(HIDE_THINKING_BLOCK), defaults.hide_thinking_block);
        let legacy_notices = bool_setting(value.get(SHOW_CACHE_MISS_NOTICES), false);
        let notices = value.get(NOTICES).and_then(Value::as_object);
        let notice_cache_misses = bool_setting(
            notices.and_then(|section| section.get(CACHE_MISSES)),
            legacy_notices,
        );
        let notice_cache_warming = bool_setting(
            notices.and_then(|section| section.get(CACHE_WARMING)),
            legacy_notices,
        );
        let notice_compaction_costs = bool_setting(
            notices.and_then(|section| section.get(COMPACTION_COSTS)),
            legacy_notices,
        );
        let notice_reasoning_drops = bool_setting(
            notices.and_then(|section| section.get(REASONING_DROPS)),
            legacy_notices,
        );
        let show_tips = bool_setting(value.get(SHOW_TIPS), defaults.show_tips);
        let quiet_startup = bool_setting(value.get(QUIET_STARTUP), defaults.quiet_startup);
        let double_escape_action = value
            .get(DOUBLE_ESCAPE_ACTION)
            .and_then(Value::as_str)
            .and_then(DoubleEscapeAction::parse)
            .unwrap_or(defaults.double_escape_action);
        let tree_filter_mode = value
            .get(TREE_FILTER_MODE)
            .and_then(Value::as_str)
            .and_then(SessionTreeFilter::parse)
            .unwrap_or(defaults.tree_filter_mode);
        let enable_skill_commands = bool_setting(
            value.get(ENABLE_SKILL_COMMANDS),
            defaults.enable_skill_commands,
        );
        let terminal = value.get(TERMINAL).and_then(Value::as_object);
        let images = value.get(IMAGES).and_then(Value::as_object);
        let show_images = bool_setting(
            terminal.and_then(|section| section.get(SHOW_IMAGES)),
            defaults.show_images,
        );
        let image_width_cells = numeric_setting(
            terminal.and_then(|section| section.get(IMAGE_WIDTH_CELLS)),
            defaults.image_width_cells,
        )
        .clamp(1, 200);
        let auto_resize_images = bool_setting(
            images.and_then(|section| section.get(AUTO_RESIZE)),
            defaults.auto_resize_images,
        );
        let block_images = bool_setting(
            images.and_then(|section| section.get(BLOCK_IMAGES)),
            defaults.block_images,
        );
        let show_hardware_cursor = bool_setting(
            value.get(SHOW_HARDWARE_CURSOR),
            defaults.show_hardware_cursor,
        );
        let show_terminal_progress = bool_setting(
            terminal.and_then(|section| section.get(SHOW_TERMINAL_PROGRESS)),
            defaults.show_terminal_progress,
        );
        let clear_on_shrink = bool_setting(
            terminal.and_then(|section| section.get(CLEAR_ON_SHRINK)),
            defaults.clear_on_shrink,
        );
        let fullscreen_scrollbar = value
            .get(FULLSCREEN_SCROLLBAR)
            .and_then(Value::as_str)
            .and_then(ScrollbarMode::parse)
            .unwrap_or(defaults.fullscreen_scrollbar);
        let fullscreen_copy_on_select = bool_setting(
            value.get(FULLSCREEN_COPY_ON_SELECT),
            defaults.fullscreen_copy_on_select,
        );
        let fullscreen_wheel_scroll_lines = match value.get(FULLSCREEN_WHEEL_SCROLL_LINES) {
            Some(Value::String(value)) if value == "auto" => None,
            Some(value) => value
                .as_f64()
                .filter(|value| value.is_finite())
                .map(|value| (value.floor() as i64).clamp(1, 100) as usize)
                .or(defaults.fullscreen_wheel_scroll_lines),
            None => defaults.fullscreen_wheel_scroll_lines,
        };
        let tui_mode = value
            .get(TUI_MODE)
            .and_then(Value::as_str)
            .and_then(TuiMode::parse)
            .unwrap_or(defaults.tui_mode);
        let fullscreen_exit_output = value
            .get(FULLSCREEN_EXIT_OUTPUT)
            .and_then(Value::as_str)
            .and_then(FullscreenExitOutput::parse)
            .unwrap_or(defaults.fullscreen_exit_output);
        let default_project_trust = value
            .get(DEFAULT_PROJECT_TRUST)
            .and_then(Value::as_str)
            .and_then(ProjectTrustMode::parse)
            .unwrap_or(defaults.default_project_trust);
        let markdown = value.get(MARKDOWN).and_then(Value::as_object);
        let markdown_mermaid = markdown
            .and_then(|section| section.get(MERMAID))
            .and_then(Value::as_str)
            .and_then(MarkdownMermaidMode::parse)
            .unwrap_or(defaults.markdown_mermaid);
        let markdown_code_block_indent = markdown
            .and_then(|section| section.get(CODE_BLOCK_INDENT))
            .and_then(Value::as_str)
            .filter(|indent| indent.len() <= 8 && indent.chars().all(|c| c == ' ' || c == '\t'))
            .map(str::to_owned)
            .unwrap_or_else(|| defaults.markdown_code_block_indent.clone());
        Self {
            editor_padding_x,
            output_pad,
            autocomplete_max_visible,
            task_completion_notification_mode,
            hide_thinking_block,
            notice_cache_misses,
            notice_cache_warming,
            notice_compaction_costs,
            notice_reasoning_drops,
            show_tips,
            quiet_startup,
            double_escape_action,
            tree_filter_mode,
            enable_skill_commands,
            show_images,
            image_width_cells,
            auto_resize_images,
            block_images,
            show_hardware_cursor,
            show_terminal_progress,
            clear_on_shrink,
            fullscreen_scrollbar,
            fullscreen_copy_on_select,
            fullscreen_wheel_scroll_lines,
            tui_mode,
            frame_margins: value
                .get(TUI_MARGINS)
                .map_or_else(FrameMargins::default, FrameMargins::from_json),
            fullscreen_exit_output,
            default_project_trust,
            markdown_mermaid,
            markdown_code_block_indent,
        }
    }

    fn load_from(path: &Path) -> Self {
        match read_settings_value_at(path) {
            Ok(value) => Self::from_json(&value),
            Err(error) => {
                eprintln!("Vanora TUI settings could not be read: {error:#}; using defaults");
                Self::default()
            }
        }
    }

    pub(crate) fn next_editor_padding_x(&self) -> usize {
        match self.editor_padding_x {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => 0,
        }
    }

    pub(crate) fn next_output_pad(&self) -> usize {
        usize::from(self.output_pad == 0)
    }

    pub(crate) fn next_autocomplete_max_visible(&self) -> usize {
        const VALUES: [usize; 6] = [3, 5, 7, 10, 15, 20];
        const FIRST: usize = 3;
        VALUES
            .into_iter()
            .find(|value| *value > self.autocomplete_max_visible)
            .unwrap_or(FIRST)
    }

    pub(crate) fn next_task_completion_notification_mode(&self) -> TaskCompletionNotificationMode {
        self.task_completion_notification_mode.next()
    }

    pub(crate) fn next_hide_thinking_block(&self) -> bool {
        !self.hide_thinking_block
    }

    pub(crate) fn next_notice_cache_misses(&self) -> bool {
        !self.notice_cache_misses
    }

    pub(crate) fn next_notice_cache_warming(&self) -> bool {
        !self.notice_cache_warming
    }

    pub(crate) fn next_notice_compaction_costs(&self) -> bool {
        !self.notice_compaction_costs
    }

    pub(crate) fn next_notice_reasoning_drops(&self) -> bool {
        !self.notice_reasoning_drops
    }

    pub(crate) fn next_show_tips(&self) -> bool {
        !self.show_tips
    }

    pub(crate) fn next_quiet_startup(&self) -> bool {
        !self.quiet_startup
    }

    pub(crate) fn next_double_escape_action(&self) -> DoubleEscapeAction {
        self.double_escape_action.next()
    }

    pub(crate) fn next_tree_filter_mode(&self) -> SessionTreeFilter {
        self.tree_filter_mode.next()
    }

    pub(crate) fn next_enable_skill_commands(&self) -> bool {
        !self.enable_skill_commands
    }

    pub(crate) fn next_show_images(&self) -> bool {
        !self.show_images
    }

    pub(crate) fn next_image_width_cells(&self) -> usize {
        const VALUES: [usize; 4] = [20, 40, 60, 80];
        const FIRST: usize = 20;
        VALUES
            .into_iter()
            .find(|value| *value > self.image_width_cells)
            .unwrap_or(FIRST)
    }

    pub(crate) fn next_auto_resize_images(&self) -> bool {
        !self.auto_resize_images
    }

    pub(crate) fn next_block_images(&self) -> bool {
        !self.block_images
    }

    pub(crate) fn next_show_hardware_cursor(&self) -> bool {
        !self.show_hardware_cursor
    }

    pub(crate) fn next_show_terminal_progress(&self) -> bool {
        !self.show_terminal_progress
    }

    pub(crate) fn next_clear_on_shrink(&self) -> bool {
        !self.clear_on_shrink
    }

    pub(crate) fn next_fullscreen_scrollbar(&self) -> ScrollbarMode {
        self.fullscreen_scrollbar.next()
    }

    pub(crate) fn next_fullscreen_copy_on_select(&self) -> bool {
        !self.fullscreen_copy_on_select
    }

    pub(crate) fn next_fullscreen_wheel_scroll_lines(&self) -> Option<usize> {
        match self.fullscreen_wheel_scroll_lines {
            None => Some(1),
            Some(1) => Some(3),
            Some(3) => Some(5),
            Some(5) => Some(10),
            Some(_) => None,
        }
    }

    pub(crate) fn next_tui_mode(&self) -> TuiMode {
        self.tui_mode.next()
    }

    pub(crate) fn next_fullscreen_exit_output(&self) -> FullscreenExitOutput {
        self.fullscreen_exit_output.next()
    }

    pub(crate) fn next_default_project_trust(&self) -> ProjectTrustMode {
        self.default_project_trust.next()
    }

    pub(crate) fn next_markdown_mermaid(&self) -> MarkdownMermaidMode {
        self.markdown_mermaid.next()
    }

    pub(crate) fn next_markdown_code_block_indent(&self) -> String {
        match self.markdown_code_block_indent.as_str() {
            "" => "  ",
            "  " => "    ",
            "    " => "      ",
            _ => "",
        }
        .to_owned()
    }
}

fn bool_setting(value: Option<&Value>, fallback: bool) -> bool {
    value.and_then(Value::as_bool).unwrap_or(fallback)
}

fn numeric_setting(value: Option<&Value>, fallback: usize) -> usize {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map_or(fallback, |value| value.floor().max(0.0) as usize)
}

static CURRENT: OnceLock<RwLock<TuiPreferences>> = OnceLock::new();
static SETTINGS_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Bumped whenever a preference changes in memory.
///
/// The transcript layout keeps rows rendered with the code-block indent, the mermaid mode, and the
/// output padding, so it compares this counter to tell that a settings change left them stale.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The preferences generation; it changes whenever any preference changes.
#[cfg(not(test))]
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// The preference changes this thread made.
///
/// Every test runs on a thread of its own, so a test that changes a preference cannot lay out
/// again the transcript another test is in the middle of checking.
#[cfg(test)]
pub(crate) fn generation() -> u64 {
    TEST_GENERATION.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    static TEST_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn note_change() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    #[cfg(test)]
    TEST_GENERATION.with(|generation| generation.set(generation.get().wrapping_add(1)));
}

/// Load the user settings file once at startup.
pub(crate) fn initialize(settings_path: PathBuf) {
    let preferences = TuiPreferences::load_from(&settings_path);
    let _ = SETTINGS_PATH.set(settings_path);
    let _ = CURRENT.set(RwLock::new(preferences));
    note_change();
}

pub(crate) fn current() -> TuiPreferences {
    CURRENT
        .get()
        .map(|preferences| {
            preferences
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
        .unwrap_or_default()
}

pub(crate) fn frame_margins() -> FrameMargins {
    CURRENT
        .get()
        .map(|preferences| {
            preferences
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .frame_margins
        })
        .unwrap_or_default()
}

/// Persist one preference and update the process-wide value.
fn persist(key: &str, value: Value, update: impl FnOnce(&mut TuiPreferences)) -> Result<()> {
    if let Some(preferences) = CURRENT.get() {
        update(
            &mut preferences
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }
    // The in-memory value is what renders, so it counts as changed even when saving fails.
    note_change();
    if let Some(path) = SETTINGS_PATH.get() {
        persist_value(path, key, value)?;
    }
    Ok(())
}

fn persist_nested(
    keys: &[&str],
    value: Value,
    update: impl FnOnce(&mut TuiPreferences),
) -> Result<()> {
    if let Some(preferences) = CURRENT.get() {
        update(
            &mut preferences
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }
    note_change();
    if let Some(path) = SETTINGS_PATH.get() {
        persist_nested_value(path, keys, value)?;
    }
    Ok(())
}

fn persist_value(path: &Path, key: &str, value: Value) -> Result<()> {
    set_settings_value_at(path, key, Some(value))
}

/// The `markdown.codeBlockIndent` setting, defaulting to two spaces.
///
/// The markdown renderer asks for it per code block, so only this field is copied out instead of
/// every preference [`current`] clones.
pub(crate) fn markdown_code_block_indent() -> String {
    match CURRENT.get() {
        Some(preferences) => preferences
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .markdown_code_block_indent
            .clone(),
        None => TuiPreferences::default().markdown_code_block_indent,
    }
}

/// The `markdown.mermaid` setting, read without cloning every preference.
pub(crate) fn markdown_mermaid() -> MarkdownMermaidMode {
    match CURRENT.get() {
        Some(preferences) => {
            preferences
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .markdown_mermaid
        }
        None => TuiPreferences::default().markdown_mermaid,
    }
}

/// The top-level `defaultModel` setting, if the settings file names one.
pub(crate) fn default_model(path: &Path) -> Option<String> {
    read_settings_value_at(path)
        .ok()?
        .get(DEFAULT_MODEL)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
}

/// Merge one nested settings key path such as `compaction.enabled` into the
/// user settings file, preserving unrelated keys at every level.
pub(crate) fn persist_nested_value(path: &Path, keys: &[&str], value: Value) -> Result<()> {
    let (&top, remaining) = keys
        .split_first()
        .context("Vanora settings key path is empty")?;
    let Some((leaf, sections)) = remaining.split_last() else {
        return persist_value(path, top, value);
    };
    edit_settings_value_at(path, top, |current| {
        let mut current = current.get_or_insert_with(|| json!({}));
        for section in sections {
            current = current
                .as_object_mut()
                .with_context(|| format!("Vanora settings {section} must contain a JSON object"))?
                .entry((*section).to_owned())
                .or_insert_with(|| json!({}));
        }
        current
            .as_object_mut()
            .with_context(|| format!("Vanora settings {leaf} must contain a JSON object"))?
            .insert((*leaf).to_owned(), value);
        Ok(())
    })
}

pub(crate) fn set_editor_padding_x(value: usize) -> Result<()> {
    let value = value.min(3);
    persist(EDITOR_PADDING_X, json!(value), |preferences| {
        preferences.editor_padding_x = value;
    })
}

pub(crate) fn set_output_pad(value: usize) -> Result<()> {
    let value = usize::from(value != 0);
    persist(OUTPUT_PAD, json!(value), |preferences| {
        preferences.output_pad = value;
    })
}

fn persist_frame_margins(path: &Path, margins: FrameMargins) -> Result<()> {
    edit_settings_value_at(path, TUI_MARGINS, |current| {
        let section = current
            .get_or_insert_with(|| json!({}))
            .as_object_mut()
            .context("Vanora settings tuiMargins must contain a JSON object")?;
        section.insert("enabled".to_owned(), json!(margins.enabled));
        for side in MarginSide::ALL {
            section.insert(side.key().to_owned(), json!(margins.side(side)));
        }
        Ok(())
    })
}

pub(crate) fn set_frame_margins(margins: FrameMargins) -> Result<()> {
    if let Some(path) = SETTINGS_PATH.get() {
        persist_frame_margins(path, margins)?;
    }
    if let Some(preferences) = CURRENT.get() {
        preferences
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .frame_margins = margins;
    }
    note_change();
    Ok(())
}

pub(crate) fn set_autocomplete_max_visible(value: usize) -> Result<()> {
    let value = value.clamp(3, 20);
    persist(AUTOCOMPLETE_MAX_VISIBLE, json!(value), |preferences| {
        preferences.autocomplete_max_visible = value
    })
}

pub(crate) fn set_hide_thinking_block(value: bool) -> Result<()> {
    persist(HIDE_THINKING_BLOCK, json!(value), |preferences| {
        preferences.hide_thinking_block = value;
    })
}

pub(crate) fn set_notice_cache_misses(value: bool) -> Result<()> {
    persist_nested(&[NOTICES, CACHE_MISSES], json!(value), |preferences| {
        preferences.notice_cache_misses = value;
    })
}

pub(crate) fn set_notice_cache_warming(value: bool) -> Result<()> {
    persist_nested(&[NOTICES, CACHE_WARMING], json!(value), |preferences| {
        preferences.notice_cache_warming = value;
    })
}

pub(crate) fn set_notice_compaction_costs(value: bool) -> Result<()> {
    persist_nested(&[NOTICES, COMPACTION_COSTS], json!(value), |preferences| {
        preferences.notice_compaction_costs = value;
    })
}

pub(crate) fn set_notice_reasoning_drops(value: bool) -> Result<()> {
    persist_nested(&[NOTICES, REASONING_DROPS], json!(value), |preferences| {
        preferences.notice_reasoning_drops = value;
    })
}

pub(crate) fn set_show_tips(value: bool) -> Result<()> {
    persist(SHOW_TIPS, json!(value), |preferences| {
        preferences.show_tips = value;
    })
}

pub(crate) fn set_quiet_startup(value: bool) -> Result<()> {
    persist(QUIET_STARTUP, json!(value), |preferences| {
        preferences.quiet_startup = value;
    })
}

pub(crate) fn set_double_escape_action(value: DoubleEscapeAction) -> Result<()> {
    persist(DOUBLE_ESCAPE_ACTION, json!(value.as_str()), |preferences| {
        preferences.double_escape_action = value;
    })
}

pub(crate) fn set_tree_filter_mode(value: SessionTreeFilter) -> Result<()> {
    persist(TREE_FILTER_MODE, json!(value.label()), |preferences| {
        preferences.tree_filter_mode = value;
    })
}

pub(crate) fn set_enable_skill_commands(value: bool) -> Result<()> {
    persist(ENABLE_SKILL_COMMANDS, json!(value), |preferences| {
        preferences.enable_skill_commands = value;
    })
}

pub(crate) fn set_show_images(value: bool) -> Result<()> {
    persist_nested(&[TERMINAL, SHOW_IMAGES], json!(value), |preferences| {
        preferences.show_images = value;
    })
}

pub(crate) fn set_image_width_cells(value: usize) -> Result<()> {
    let value = value.clamp(1, 200);
    persist_nested(
        &[TERMINAL, IMAGE_WIDTH_CELLS],
        json!(value),
        |preferences| {
            preferences.image_width_cells = value;
        },
    )
}

pub(crate) fn set_auto_resize_images(value: bool) -> Result<()> {
    persist_nested(&[IMAGES, AUTO_RESIZE], json!(value), |preferences| {
        preferences.auto_resize_images = value;
    })
}

pub(crate) fn set_block_images(value: bool) -> Result<()> {
    persist_nested(&[IMAGES, BLOCK_IMAGES], json!(value), |preferences| {
        preferences.block_images = value;
    })
}

pub(crate) fn set_show_hardware_cursor(value: bool) -> Result<()> {
    persist(SHOW_HARDWARE_CURSOR, json!(value), |preferences| {
        preferences.show_hardware_cursor = value;
    })
}

pub(crate) fn set_show_terminal_progress(value: bool) -> Result<()> {
    persist_nested(
        &[TERMINAL, SHOW_TERMINAL_PROGRESS],
        json!(value),
        |preferences| {
            preferences.show_terminal_progress = value;
        },
    )
}

/// Persist `terminal.clearOnShrink`. A failed write leaves the in-memory
/// preference unchanged, so the settings row keeps showing the value the
/// renderer is actually using.
pub(crate) fn set_clear_on_shrink(value: bool) -> Result<()> {
    if let Some(path) = SETTINGS_PATH.get() {
        persist_nested_value(path, &[TERMINAL, CLEAR_ON_SHRINK], json!(value))?;
    }
    if let Some(preferences) = CURRENT.get() {
        preferences
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_on_shrink = value;
    }
    note_change();
    Ok(())
}

pub(crate) fn set_fullscreen_scrollbar(value: ScrollbarMode) -> Result<()> {
    persist(FULLSCREEN_SCROLLBAR, json!(value.as_str()), |preferences| {
        preferences.fullscreen_scrollbar = value;
    })
}

pub(crate) fn set_fullscreen_copy_on_select(value: bool) -> Result<()> {
    persist(FULLSCREEN_COPY_ON_SELECT, json!(value), |preferences| {
        preferences.fullscreen_copy_on_select = value;
    })
}

pub(crate) fn set_fullscreen_wheel_scroll_lines(value: Option<usize>) -> Result<()> {
    let value = value.map(|lines| lines.clamp(1, 100));
    let stored = match value {
        Some(lines) => json!(lines),
        None => json!("auto"),
    };
    persist(FULLSCREEN_WHEEL_SCROLL_LINES, stored, |preferences| {
        preferences.fullscreen_wheel_scroll_lines = value;
    })
}

pub(crate) fn set_tui_mode(value: TuiMode) -> Result<()> {
    persist(TUI_MODE, json!(value.as_str()), |preferences| {
        preferences.tui_mode = value;
    })
}

pub(crate) fn set_fullscreen_exit_output(value: FullscreenExitOutput) -> Result<()> {
    persist(
        FULLSCREEN_EXIT_OUTPUT,
        json!(value.as_str()),
        |preferences| {
            preferences.fullscreen_exit_output = value;
        },
    )
}

pub(crate) fn set_default_project_trust(value: ProjectTrustMode) -> Result<()> {
    persist(
        DEFAULT_PROJECT_TRUST,
        json!(value.as_str()),
        |preferences| {
            preferences.default_project_trust = value;
        },
    )
}

pub(crate) fn set_markdown_mermaid(value: MarkdownMermaidMode) -> Result<()> {
    persist_nested(&[MARKDOWN, MERMAID], json!(value.as_str()), |preferences| {
        preferences.markdown_mermaid = value;
    })
}

pub(crate) fn set_markdown_code_block_indent(value: String) -> Result<()> {
    let stored = value.clone();
    persist_nested(
        &[MARKDOWN, CODE_BLOCK_INDENT],
        json!(value),
        |preferences| {
            preferences.markdown_code_block_indent = stored;
        },
    )
}

pub(crate) fn set_task_completion_notification_mode(
    value: TaskCompletionNotificationMode,
) -> Result<()> {
    if let Some(preferences) = CURRENT.get() {
        let mut guard = preferences
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.task_completion_notification_mode = value;
    }
    note_change();
    if let Some(path) = SETTINGS_PATH.get() {
        persist_nested_value(
            path,
            &[NOTIFICATIONS, TASK_COMPLETION],
            json!(value.as_str()),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn temp_settings_path(label: &str) -> PathBuf {
        let sequence = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "vanora-tui-preferences-{label}-{}-{sequence}.json",
            std::process::id()
        ))
    }

    #[test]
    fn settings_are_clamped_to_pi_ranges_and_defaults() {
        let defaults = TuiPreferences::from_json(&json!({}));
        assert_eq!(defaults, TuiPreferences::default());
        assert_eq!(defaults.editor_padding_x, 0);
        assert_eq!(defaults.output_pad, 1);
        assert_eq!(defaults.autocomplete_max_visible, 5);
        assert_eq!(
            defaults.task_completion_notification_mode,
            TaskCompletionNotificationMode::Background
        );
        assert!(!defaults.hide_thinking_block);
        assert!(!defaults.notice_cache_misses);
        assert!(!defaults.notice_cache_warming);
        assert!(!defaults.notice_compaction_costs);
        assert!(!defaults.notice_reasoning_drops);
        assert!(defaults.show_tips);
        assert!(!defaults.quiet_startup);
        assert_eq!(defaults.double_escape_action, DoubleEscapeAction::Tree);
        assert_eq!(defaults.tree_filter_mode, SessionTreeFilter::Default);
        assert!(defaults.enable_skill_commands);
        assert!(defaults.show_images);
        assert_eq!(defaults.image_width_cells, 60);
        assert!(defaults.auto_resize_images);
        assert!(!defaults.block_images);
        assert!(!defaults.show_hardware_cursor);
        assert!(!defaults.show_terminal_progress);
        assert!(!defaults.clear_on_shrink);
        assert_eq!(defaults.fullscreen_scrollbar, ScrollbarMode::Auto);
        assert!(
            defaults.fullscreen_copy_on_select,
            "a selection copies itself once it settles"
        );
        assert_eq!(defaults.fullscreen_wheel_scroll_lines, None);
        assert_eq!(defaults.tui_mode, TuiMode::Fullscreen);
        assert_eq!(
            defaults.fullscreen_exit_output,
            FullscreenExitOutput::Banner
        );
        assert_eq!(defaults.default_project_trust, ProjectTrustMode::Ask);
        assert_eq!(defaults.markdown_mermaid, MarkdownMermaidMode::Streaming);
        assert_eq!(defaults.markdown_code_block_indent, "  ");

        let clamped = TuiPreferences::from_json(&json!({
            "editorPaddingX": 9,
            "outputPad": 2,
            "autocompleteMaxVisible": 100,
            "notifications": {"taskCompletion": "always"},
            "hideThinkingBlock": true,
            "showCacheMissNotices": true,
            "showTips": false,
            "quietStartup": true,
            "doubleEscapeAction": "fork",
            "treeFilterMode": "user-only",
            "enableSkillCommands": false,
            "terminal": {
                "showImages": false,
                "imageWidthCells": 500,
                "showTerminalProgress": true,
                "clearOnShrink": true
            },
            "images": {"autoResize": false, "blockImages": true},
            "showHardwareCursor": true,
            "fullscreenScrollbar": "hidden",
            "fullscreenCopyOnSelect": false,
            "fullscreenWheelScrollLines": 500,
            "tuiMode": "regular",
            "fullscreenExitOutput": "resume-hint",
            "defaultProjectTrust": "always",
            "markdown": {"mermaid": "off", "codeBlockIndent": "    "}
        }));
        assert_eq!(clamped.editor_padding_x, 3);
        assert_eq!(clamped.output_pad, 1);
        assert_eq!(clamped.autocomplete_max_visible, 20);
        assert_eq!(
            clamped.task_completion_notification_mode,
            TaskCompletionNotificationMode::Always
        );
        assert!(clamped.hide_thinking_block);
        assert!(clamped.notice_cache_misses);
        assert!(clamped.notice_cache_warming);
        assert!(clamped.notice_compaction_costs);
        assert!(clamped.notice_reasoning_drops);
        assert!(!clamped.show_tips);
        assert!(clamped.quiet_startup);
        assert_eq!(clamped.double_escape_action, DoubleEscapeAction::Fork);
        assert_eq!(clamped.tree_filter_mode, SessionTreeFilter::UserOnly);
        assert!(!clamped.enable_skill_commands);
        assert!(!clamped.show_images);
        assert_eq!(clamped.image_width_cells, 200);
        assert!(!clamped.auto_resize_images);
        assert!(clamped.block_images);
        assert!(clamped.show_hardware_cursor);
        assert!(clamped.show_terminal_progress);
        assert!(clamped.clear_on_shrink);
        assert_eq!(clamped.fullscreen_scrollbar, ScrollbarMode::Hidden);
        assert!(!clamped.fullscreen_copy_on_select);
        assert_eq!(clamped.fullscreen_wheel_scroll_lines, Some(100));
        assert_eq!(clamped.tui_mode, TuiMode::Regular);
        assert_eq!(
            clamped.fullscreen_exit_output,
            FullscreenExitOutput::ResumeHint
        );
        assert_eq!(clamped.default_project_trust, ProjectTrustMode::Always);
        assert_eq!(clamped.markdown_mermaid, MarkdownMermaidMode::Off);
        assert_eq!(clamped.markdown_code_block_indent, "    ");

        let invalid = TuiPreferences::from_json(&json!({
            "hideThinkingBlock": "yes",
            "showCacheMissNotices": "yes",
            "showTips": "no",
            "quietStartup": 1,
            "doubleEscapeAction": "explode",
            "treeFilterMode": "everything",
            "enableSkillCommands": "no",
            "terminal": {
                "showImages": "no",
                "imageWidthCells": "wide",
                "showTerminalProgress": "yes",
                "clearOnShrink": "yes"
            },
            "images": {"autoResize": 1, "blockImages": null},
            "showHardwareCursor": "always",
            "fullscreenScrollbar": "sometimes",
            "fullscreenCopyOnSelect": "no",
            "fullscreenWheelScrollLines": "lots",
            "tuiMode": "windowed",
            "fullscreenExitOutput": "sidebar",
            "defaultProjectTrust": "sometimes",
            "markdown": {"mermaid": "maybe", "codeBlockIndent": "abcdefghijk"}
        }));
        assert!(!invalid.hide_thinking_block);
        assert!(!invalid.notice_cache_misses);
        assert!(!invalid.notice_cache_warming);
        assert!(!invalid.notice_compaction_costs);
        assert!(!invalid.notice_reasoning_drops);
        assert!(invalid.show_tips);

        let migrated_with_override = TuiPreferences::from_json(&json!({
            "showCacheMissNotices": true,
            "notices": {
                "cacheWarming": false,
                "reasoningDrops": true
            }
        }));
        assert!(migrated_with_override.notice_cache_misses);
        assert!(!migrated_with_override.notice_cache_warming);
        assert!(migrated_with_override.notice_compaction_costs);
        assert!(migrated_with_override.notice_reasoning_drops);
        assert!(!invalid.quiet_startup);
        assert_eq!(invalid.double_escape_action, DoubleEscapeAction::Tree);
        assert_eq!(invalid.tree_filter_mode, SessionTreeFilter::Default);
        assert!(invalid.enable_skill_commands);
        assert!(invalid.show_images);
        assert_eq!(invalid.image_width_cells, 60);
        assert!(invalid.auto_resize_images);
        assert!(!invalid.block_images);
        assert!(!invalid.show_hardware_cursor);
        assert!(!invalid.show_terminal_progress);
        assert!(!invalid.clear_on_shrink);
        assert_eq!(invalid.fullscreen_scrollbar, ScrollbarMode::Auto);
        assert!(invalid.fullscreen_copy_on_select);
        assert_eq!(invalid.fullscreen_wheel_scroll_lines, None);
        assert_eq!(invalid.tui_mode, TuiMode::Fullscreen);
        assert_eq!(invalid.fullscreen_exit_output, FullscreenExitOutput::Banner);
        assert_eq!(invalid.default_project_trust, ProjectTrustMode::Ask);
        assert_eq!(invalid.markdown_mermaid, MarkdownMermaidMode::Streaming);
        assert_eq!(invalid.markdown_code_block_indent, "  ");

        let low = TuiPreferences::from_json(&json!({
            "editorPaddingX": 0.0 - 4.0,
            "outputPad": 0,
            "autocompleteMaxVisible": 1,
            "terminal": {"imageWidthCells": 0},
            "fullscreenWheelScrollLines": 0,
            "markdown": {"codeBlockIndent": ""}
        }));
        assert_eq!(low.editor_padding_x, 0);
        assert_eq!(low.output_pad, 0);
        assert_eq!(low.autocomplete_max_visible, 3);
        assert_eq!(low.image_width_cells, 1);
        assert_eq!(low.fullscreen_wheel_scroll_lines, Some(1));
        assert_eq!(low.markdown_code_block_indent, "");
    }

    #[test]
    fn frame_margins_round_trip_independent_sides() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        fs::write(
            &path,
            r#"{"theme":"light","tuiMargins":{"top":4,"right":5,"left":0}}"#,
        )
        .unwrap();
        let mut margins = TuiPreferences::load_from(&path).frame_margins;
        margins.enabled = false;
        margins.adjust_side(MarginSide::Bottom, true);
        margins.adjust_side(MarginSide::Bottom, true);
        persist_frame_margins(&path, margins).unwrap();
        assert_eq!(read_settings_value_at(&path).unwrap()["theme"], "light");
        assert_eq!(
            TuiPreferences::load_from(&path).frame_margins,
            FrameMargins {
                enabled: false,
                top: Some(4),
                right: Some(5),
                bottom: Some(1),
                left: Some(0),
            }
        );
        margins.adjust_side(MarginSide::Left, false);
        persist_frame_margins(&path, margins).unwrap();
        assert_eq!(TuiPreferences::load_from(&path).frame_margins.left, None);
    }

    #[test]
    fn clear_on_shrink_round_trips_and_reports_a_write_failure() {
        let path = temp_settings_path("clear-on-shrink");
        fs::write(
            &path,
            r#"{"theme":"light","terminal":{"showImages":false}}"#,
        )
        .unwrap();

        persist_nested_value(&path, &[TERMINAL, CLEAR_ON_SHRINK], json!(true)).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "light");
        assert_eq!(value["terminal"]["showImages"], false);
        assert_eq!(value["terminal"]["clearOnShrink"], true);
        assert!(TuiPreferences::load_from(&path).clear_on_shrink);
        let _ = fs::remove_file(path);

        let directory = tempfile::tempdir().unwrap();
        let blocked = directory.path().join("settings.json");
        fs::create_dir(&blocked).unwrap();
        assert!(persist_nested_value(&blocked, &[TERMINAL, CLEAR_ON_SHRINK], json!(true)).is_err());
    }

    #[test]
    fn saving_a_preference_preserves_unrelated_settings_and_reloads() {
        let path = temp_settings_path("save");
        fs::write(&path, r#"{"theme":"light","defaultModel":"test"}"#).unwrap();

        persist_value(&path, EDITOR_PADDING_X, json!(2)).unwrap();
        persist_value(&path, OUTPUT_PAD, json!(0)).unwrap();
        persist_value(&path, AUTOCOMPLETE_MAX_VISIBLE, json!(20)).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "light");
        assert_eq!(value["defaultModel"], "test");
        assert_eq!(value["editorPaddingX"], 2);
        assert_eq!(value["outputPad"], 0);
        assert_eq!(value["autocompleteMaxVisible"], 20);

        let loaded = TuiPreferences::load_from(&path);
        assert_eq!(
            loaded,
            TuiPreferences {
                editor_padding_x: 2,
                output_pad: 0,
                autocomplete_max_visible: 20,
                task_completion_notification_mode: TaskCompletionNotificationMode::Background,
                ..TuiPreferences::default()
            }
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn saving_a_nested_setting_creates_the_file_and_preserves_siblings() {
        let path = temp_settings_path("nested");
        persist_nested_value(&path, &["compaction", "enabled"], json!(false)).unwrap();
        persist_nested_value(&path, &["compaction", "reserveTokens"], json!(4096)).unwrap();
        persist_nested_value(&path, &["retry", "enabled"], json!(true)).unwrap();
        persist_nested_value(&path, &["defaultThinkingLevel"], json!("high")).unwrap();
        persist_nested_value(&path, &["terminal", "showImages"], json!(false)).unwrap();
        persist_nested_value(&path, &["terminal", "imageWidthCells"], json!(80)).unwrap();
        persist_nested_value(&path, &["terminal", "showTerminalProgress"], json!(true)).unwrap();
        persist_nested_value(&path, &[TERMINAL, CLEAR_ON_SHRINK], json!(true)).unwrap();
        persist_nested_value(&path, &["images", "autoResize"], json!(false)).unwrap();
        persist_nested_value(&path, &["images", "blockImages"], json!(true)).unwrap();
        persist_value(&path, SHOW_HARDWARE_CURSOR, json!(true)).unwrap();
        persist_value(&path, FULLSCREEN_SCROLLBAR, json!("hidden")).unwrap();
        persist_value(&path, FULLSCREEN_COPY_ON_SELECT, json!(false)).unwrap();
        persist_value(&path, FULLSCREEN_WHEEL_SCROLL_LINES, json!(10)).unwrap();
        persist_value(&path, TUI_MODE, json!("regular")).unwrap();
        persist_value(&path, FULLSCREEN_EXIT_OUTPUT, json!("resume-hint")).unwrap();
        persist_value(&path, DEFAULT_PROJECT_TRUST, json!("never")).unwrap();
        persist_nested_value(&path, &[MARKDOWN, MERMAID], json!("off")).unwrap();
        persist_nested_value(&path, &[MARKDOWN, CODE_BLOCK_INDENT], json!("    ")).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["compaction"]["enabled"], false);
        assert_eq!(value["compaction"]["reserveTokens"], 4096);
        assert_eq!(value["retry"]["enabled"], true);
        assert_eq!(value["defaultThinkingLevel"], "high");
        assert_eq!(value["terminal"]["showImages"], false);
        assert_eq!(value["terminal"]["imageWidthCells"], 80);
        assert_eq!(value["terminal"]["showTerminalProgress"], true);
        assert_eq!(value["terminal"]["clearOnShrink"], true);
        assert_eq!(value["images"]["autoResize"], false);
        assert_eq!(value["images"]["blockImages"], true);
        assert_eq!(value["showHardwareCursor"], true);
        assert_eq!(value["fullscreenScrollbar"], "hidden");
        assert_eq!(value["fullscreenCopyOnSelect"], false);
        assert_eq!(value["fullscreenWheelScrollLines"], 10);
        assert_eq!(value["tuiMode"], "regular");
        assert_eq!(value["fullscreenExitOutput"], "resume-hint");
        assert_eq!(value["defaultProjectTrust"], "never");
        assert_eq!(value["markdown"]["mermaid"], "off");
        assert_eq!(value["markdown"]["codeBlockIndent"], "    ");

        let loaded = TuiPreferences::load_from(&path);
        assert!(!loaded.show_images);
        assert_eq!(loaded.image_width_cells, 80);
        assert!(!loaded.auto_resize_images);
        assert!(loaded.block_images);
        assert!(loaded.show_hardware_cursor);
        assert!(loaded.show_terminal_progress);
        assert!(loaded.clear_on_shrink);
        assert_eq!(loaded.fullscreen_scrollbar, ScrollbarMode::Hidden);
        assert!(!loaded.fullscreen_copy_on_select);
        assert_eq!(loaded.fullscreen_wheel_scroll_lines, Some(10));
        assert_eq!(loaded.tui_mode, TuiMode::Regular);
        assert_eq!(
            loaded.fullscreen_exit_output,
            FullscreenExitOutput::ResumeHint
        );
        assert_eq!(loaded.default_project_trust, ProjectTrustMode::Never);
        assert_eq!(loaded.markdown_mermaid, MarkdownMermaidMode::Off);
        assert_eq!(loaded.markdown_code_block_indent, "    ");

        fs::write(
            &path,
            r#"{"theme":"light","compaction":{"enabled":true,"reserveTokens":8}}"#,
        )
        .unwrap();
        persist_nested_value(&path, &["compaction", "enabled"], json!(false)).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "light");
        assert_eq!(value["compaction"]["enabled"], false);
        assert_eq!(value["compaction"]["reserveTokens"], 8);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn merging_trusted_plugins_preserves_other_settings_and_plugins() {
        let path = temp_settings_path("trusted-plugins");
        fs::write(
            &path,
            r#"{"theme":"light","trustedPlugins":{"old":"sha256:old"}}"#,
        )
        .unwrap();

        merge_trusted_plugins(
            &path,
            &[(String::from("project"), String::from("sha256:new"))],
        )
        .unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "light");
        assert_eq!(value["trustedPlugins"]["old"], "sha256:old");
        assert_eq!(value["trustedPlugins"]["project"], "sha256:new");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn removing_trusted_plugins_preserves_other_settings_and_plugins() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        fs::write(
            &path,
            r#"{"theme":"light","trustedPlugins":{"keep":"sha256:keep","drop":"sha256:drop"}}"#,
        )
        .unwrap();

        remove_trusted_plugins(&path, &[String::from("drop")]).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "light");
        assert_eq!(value["trustedPlugins"]["keep"], "sha256:keep");
        assert!(value["trustedPlugins"].get("drop").is_none());
    }

    #[test]
    fn trusted_plugin_hashes_reads_the_saved_map() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        assert!(trusted_plugin_hashes(&path).unwrap().is_empty());

        fs::write(&path, r#"{"trustedPlugins":{"project":"sha256:hash"}}"#).unwrap();

        assert_eq!(
            trusted_plugin_hashes(&path).unwrap(),
            [("project".to_owned(), "sha256:hash".to_owned())].into()
        );
    }

    #[test]
    fn default_model_reads_the_top_level_setting() {
        let path = temp_settings_path("default-model");
        assert_eq!(default_model(&path), None);

        fs::write(
            &path,
            r#"{"defaultModel":"openai/gpt-6.1-sol","theme":"light"}"#,
        )
        .unwrap();
        assert_eq!(default_model(&path).as_deref(), Some("openai/gpt-6.1-sol"));

        fs::write(&path, r#"{"defaultModel":"  "}"#).unwrap();
        assert_eq!(default_model(&path), None);

        fs::write(&path, r#"{"defaultModel":42}"#).unwrap();
        assert_eq!(default_model(&path), None);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn picker_cycles_cover_the_pi_values() {
        let mut preferences = TuiPreferences::default();
        for expected in [1, 2, 3, 0] {
            preferences.editor_padding_x = preferences.next_editor_padding_x();
            assert_eq!(preferences.editor_padding_x, expected);
        }

        assert_eq!(TuiPreferences::default().next_output_pad(), 0);
        preferences.output_pad = 0;
        assert_eq!(preferences.next_output_pad(), 1);

        preferences.autocomplete_max_visible = 3;
        for expected in [5, 7, 10, 15, 20, 3] {
            preferences.autocomplete_max_visible = preferences.next_autocomplete_max_visible();
            assert_eq!(preferences.autocomplete_max_visible, expected);
        }

        assert!(preferences.next_hide_thinking_block());
        assert!(!preferences.next_show_tips());
        assert!(preferences.next_quiet_startup());
        assert!(!preferences.next_enable_skill_commands());

        assert!(!preferences.next_show_images());
        assert!(!preferences.next_auto_resize_images());
        assert!(preferences.next_block_images());
        assert!(preferences.next_show_hardware_cursor());
        assert!(preferences.next_show_terminal_progress());
        assert!(preferences.next_clear_on_shrink());
        preferences.clear_on_shrink = true;
        assert!(!preferences.next_clear_on_shrink());
        preferences.image_width_cells = 60;
        for expected in [80, 20, 40, 60] {
            preferences.image_width_cells = preferences.next_image_width_cells();
            assert_eq!(preferences.image_width_cells, expected);
        }
        preferences.image_width_cells = 30;
        assert_eq!(preferences.next_image_width_cells(), 40);
        preferences.image_width_cells = 200;
        assert_eq!(preferences.next_image_width_cells(), 20);

        for expected in [
            DoubleEscapeAction::Fork,
            DoubleEscapeAction::Disabled,
            DoubleEscapeAction::Tree,
        ] {
            preferences.double_escape_action = preferences.next_double_escape_action();
            assert_eq!(preferences.double_escape_action, expected);
        }
        assert_eq!(
            DoubleEscapeAction::Disabled.as_str(),
            "none",
            "Pi stores the disabled action as none"
        );

        for (value, expected) in [
            ("default", SessionTreeFilter::Default),
            ("no-tools", SessionTreeFilter::NoTools),
            ("user-only", SessionTreeFilter::UserOnly),
            ("labeled-only", SessionTreeFilter::LabeledOnly),
            ("all", SessionTreeFilter::All),
        ] {
            assert_eq!(SessionTreeFilter::parse(value), Some(expected));
        }
        assert_eq!(SessionTreeFilter::parse("everything"), None);
        for expected in [
            SessionTreeFilter::NoTools,
            SessionTreeFilter::UserOnly,
            SessionTreeFilter::LabeledOnly,
            SessionTreeFilter::All,
            SessionTreeFilter::Default,
        ] {
            preferences.tree_filter_mode = preferences.next_tree_filter_mode();
            assert_eq!(preferences.tree_filter_mode, expected);
        }

        for expected in [
            ScrollbarMode::Always,
            ScrollbarMode::Hidden,
            ScrollbarMode::Auto,
        ] {
            preferences.fullscreen_scrollbar = preferences.next_fullscreen_scrollbar();
            assert_eq!(preferences.fullscreen_scrollbar, expected);
        }
        assert!(
            !preferences.next_fullscreen_copy_on_select(),
            "the default copies on select, so the toggle turns it to explicit"
        );
        for expected in [Some(1), Some(3), Some(5), Some(10), None] {
            preferences.fullscreen_wheel_scroll_lines =
                preferences.next_fullscreen_wheel_scroll_lines();
            assert_eq!(preferences.fullscreen_wheel_scroll_lines, expected);
        }
        for expected in [TuiMode::Regular, TuiMode::Fullscreen] {
            preferences.tui_mode = preferences.next_tui_mode();
            assert_eq!(preferences.tui_mode, expected);
        }
        for expected in [
            FullscreenExitOutput::Transcript,
            FullscreenExitOutput::ResumeHint,
            FullscreenExitOutput::Banner,
        ] {
            preferences.fullscreen_exit_output = preferences.next_fullscreen_exit_output();
            assert_eq!(preferences.fullscreen_exit_output, expected);
        }
        for expected in [
            ProjectTrustMode::Always,
            ProjectTrustMode::Never,
            ProjectTrustMode::Ask,
        ] {
            preferences.default_project_trust = preferences.next_default_project_trust();
            assert_eq!(preferences.default_project_trust, expected);
        }
        for expected in [MarkdownMermaidMode::Off, MarkdownMermaidMode::Streaming] {
            preferences.markdown_mermaid = preferences.next_markdown_mermaid();
            assert_eq!(preferences.markdown_mermaid, expected);
        }
        for expected in ["    ", "      ", "", "  "] {
            preferences.markdown_code_block_indent = preferences.next_markdown_code_block_indent();
            assert_eq!(preferences.markdown_code_block_indent, expected);
        }
    }
}
