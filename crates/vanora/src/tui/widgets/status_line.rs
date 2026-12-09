//! The composer's top border (status band) and the working row above it.
//!
//! The band forms the top edge of the composer's rounded frame (`╭─ left ─ gauge ─ right ─╮`),
//! matching the framed cards used for tool calls and interaction panels. The left group names the
//! activity, the model and its thinking level, the working directory and the git branch; the right
//! group carries the cache hit rate, how fast the model writes, and the plan quota or session
//! spend; the token counts behind them are on the `/session` page. The border rule between them
//! doubles as a context gauge: its filled part is the share of the context window the session
//! uses, with the percentage riding on the boundary and the window size and compaction icon at its
//! end.
//!
//! The working row sits above the frame. It shows the spinner, the working label, the elapsed time
//! and the interrupt key while a turn runs, and the session name on its right edge at all times.
//!
//! The band draws with plain Unicode by default. A terminal font with powerline glyphs gets thin
//! powerline separators and the branch glyph (and rounded tab pills on the tab strip):
//! `VANORA_SYMBOLS=powerline` asks for it, `VANORA_SYMBOLS=unicode` refuses it, and without either
//! the band follows Oh My Posh, whose prompt already needs those glyphs, when the shell it was
//! started from runs it.

use std::{
    env,
    path::{Path, PathBuf},
    time::Instant,
};

#[cfg(not(test))]
use std::sync::OnceLock;

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::tui::{
    App, InteractionKind, ModelSpeed, RunState, ThinkingLevel, ThinkingSelection, display_width,
    format_token_count, keymap, sanitize_single_line, sanitize_terminal_text, theme,
    thinking_theme_token, widgets::text,
};

/// The braille spinner the activity mark and the working row cycle through.
pub(crate) const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The band's own mark while nothing runs.
const IDLE_MARK: &str = "◆";
/// The filled part of the context gauge.
const GAUGE_USED: &str = "━";
/// The free part of the context gauge.
const GAUGE_FREE: &str = "─";
/// The icon that marks automatic compaction beside the window size.
const AUTO_ICON: &str = "⟲";
/// The icon in front of the background run summary.
const RUNS_ICON: &str = "⧉";
/// The mark in front of the model's writing speed; one column wide, unlike the lightning emoji.
const SPEED_ICON: &str = "↯";
/// The mark after a plan quota with more windows than the band shows: a click cycles them.
const QUOTA_CYCLE_ICON: &str = "⇄";
/// The narrowest gauge the top border draws; a smaller gap shows the compact ratio or plain rule.
const MIN_GAUGE_WIDTH: usize = 16;
/// The narrowest a shortened path gets before the band drops it.
const MIN_PATH_WIDTH: usize = 10;

/// The glyphs the band and the tab strip draw their runs with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Symbols {
    /// The separator between two segments of the left group.
    pub(crate) left_separator: &'static str,
    /// The separator between two segments of the right group.
    pub(crate) right_separator: &'static str,
    /// The rounded cap that opens a tab pill, when the font has one.
    pub(crate) round_open: Option<&'static str>,
    /// The rounded cap that closes a tab pill, when the font has one.
    pub(crate) round_close: Option<&'static str>,
    /// The git branch icon.
    pub(crate) branch: &'static str,
}

/// Glyphs every terminal font carries.
pub(crate) const UNICODE_SYMBOLS: Symbols = Symbols {
    left_separator: "›",
    right_separator: "·",
    round_open: None,
    round_close: None,
    branch: "⑂",
};

/// The powerline glyphs of a patched (Nerd Font or Powerline) terminal font.
pub(crate) const POWERLINE_SYMBOLS: Symbols = Symbols {
    left_separator: "\u{e0b1}",
    right_separator: "\u{e0b3}",
    round_open: Some("\u{e0b6}"),
    round_close: Some("\u{e0b4}"),
    branch: "\u{e0a0}",
};

/// The environment variables Oh My Posh sets in the shell it draws the prompt of.
const OH_MY_POSH_VARIABLES: [&str; 4] = ["POSH_THEME", "POSH_SHELL", "POSH_PID", "POSH_SESSION_ID"];

/// The symbol set the environment asks for: `VANORA_SYMBOLS` when it names one, else powerline
/// glyphs while Oh My Posh runs in the parent shell, else plain Unicode.
pub(crate) fn symbols_from_env(lookup: impl Fn(&str) -> Option<String>) -> Symbols {
    let mut symbols = match lookup("VANORA_SYMBOLS")
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("powerline" | "nerd" | "nerdfont") => POWERLINE_SYMBOLS,
        Some("unicode" | "plain" | "ascii") => UNICODE_SYMBOLS,
        _ if OH_MY_POSH_VARIABLES
            .iter()
            .any(|name| lookup(name).is_some_and(|value| !value.is_empty())) =>
        {
            POWERLINE_SYMBOLS
        }
        _ => UNICODE_SYMBOLS,
    };
    // Konsole's rounded Powerline glyphs can leave seams where they meet the tab background.
    // Fill those cells with the same background as the title so the highlight is continuous.
    if lookup("KONSOLE_VERSION").is_some_and(|value| !value.trim().is_empty()) {
        symbols.round_open = None;
        symbols.round_close = None;
    }
    symbols
}

#[cfg(test)]
thread_local! {
    /// The set a test renders with; plain Unicode unless the test switches it.
    pub(crate) static TEST_SYMBOLS: std::cell::Cell<Symbols> =
        const { std::cell::Cell::new(UNICODE_SYMBOLS) };
}

/// The symbol set this process draws with, read from the environment once.
pub(crate) fn symbols() -> Symbols {
    #[cfg(test)]
    {
        TEST_SYMBOLS.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        static SYMBOLS: OnceLock<Symbols> = OnceLock::new();
        *SYMBOLS.get_or_init(|| symbols_from_env(|name| env::var(name).ok()))
    }
}

/// The glyph that stands for a thinking selection, so the level reads at a glance.
pub(crate) fn thinking_glyph(selection: ThinkingSelection) -> &'static str {
    match selection {
        ThinkingSelection::Unspecified => "◇",
        ThinkingSelection::Off => "⦸",
        ThinkingSelection::Level(ThinkingLevel::Minimal) => "○",
        ThinkingSelection::Level(ThinkingLevel::Low) => "◔",
        ThinkingSelection::Level(ThinkingLevel::Medium) => "◑",
        ThinkingSelection::Level(ThinkingLevel::High) => "◒",
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => "◕",
        ThinkingSelection::Level(ThinkingLevel::Max) => "◉",
    }
}

/// The short level name the model segment carries after the model.
fn thinking_short_label(selection: ThinkingSelection) -> Option<&'static str> {
    match selection {
        ThinkingSelection::Unspecified => None,
        ThinkingSelection::Off => Some("off"),
        ThinkingSelection::Level(ThinkingLevel::Minimal) => Some("min"),
        ThinkingSelection::Level(ThinkingLevel::Low) => Some("low"),
        ThinkingSelection::Level(ThinkingLevel::Medium) => Some("med"),
        ThinkingSelection::Level(ThinkingLevel::High) => Some("high"),
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => Some("xhigh"),
        ThinkingSelection::Level(ThinkingLevel::Max) => Some("max"),
    }
}

/// One segment of a group: its spans and the width they paint.
#[derive(Clone)]
struct Segment {
    kind: SegmentKind,
    spans: Vec<Span<'static>>,
}

impl Segment {
    fn new(kind: SegmentKind, spans: Vec<Span<'static>>) -> Self {
        Self { kind, spans }
    }

    fn width(&self) -> usize {
        self.spans
            .iter()
            .map(|span| display_width(span.content.as_ref()))
            .sum()
    }
}

/// What a segment shows; the order of [`DROP_ORDER`] decides which ones go first on a narrow band.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SegmentKind {
    Mark,
    Model,
    Path,
    Git,
    Runs,
    Cache,
    Speed,
    Cost,
    /// The plan's remaining quota, in the spend's place.
    Quota,
}

/// The segments a band too narrow for everything gives up, first to last. The mark and the model
/// are never dropped; the model is shortened instead.
const DROP_ORDER: [SegmentKind; 7] = [
    SegmentKind::Git,
    SegmentKind::Cache,
    SegmentKind::Speed,
    SegmentKind::Cost,
    SegmentKind::Quota,
    SegmentKind::Runs,
    SegmentKind::Path,
];

/// The working directory the band names: the tab's root, relative to the home directory when it
/// sits under it.
pub(crate) fn display_path(root: Option<&Path>) -> String {
    let Some(root) = root else {
        return "remote session".to_owned();
    };
    let root = strip_verbatim_prefix(root);
    let root = root.as_path();
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if let Some(home) = home
        && let Ok(relative) = root.strip_prefix(&home)
    {
        return if relative.as_os_str().is_empty() {
            "~".to_owned()
        } else {
            format!("~/{}", relative.display()).replace('\\', "/")
        };
    }
    root.display().to_string()
}

/// `path` without the `\\?\` prefix a canonicalized Windows path carries (`\\?\UNC\` becomes
/// `\\`), which only tells Windows APIs to skip path parsing and means nothing to the reader.
pub(crate) fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// `text` shortened from the left to `width` columns behind an ellipsis.
///
/// Walks grapheme clusters from the right using terminal display width so macOS NFD combining
/// accents stay attached to their base letters and double-width CJK clusters never overflow
/// `width`.
fn truncate_left(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut kept = Vec::new();
    let mut used = display_width("…");
    for grapheme in UnicodeSegmentation::graphemes(text, true).rev() {
        let grapheme_width = crate::tui::grapheme_width(grapheme);
        if used + grapheme_width > width {
            break;
        }
        used += grapheme_width;
        kept.push(grapheme);
    }
    kept.reverse();
    let mut out = String::with_capacity(
        "…".len() + kept.iter().map(|grapheme| grapheme.len()).sum::<usize>(),
    );
    out.push('…');
    for grapheme in kept {
        out.push_str(grapheme);
    }
    out
}

/// `text` shortened from the right to `width` columns behind an ellipsis.
pub(crate) fn truncate_right(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    format!("{}…", text::clip_text(text, width - 1))
}

fn current_model_provider(app: &App) -> Option<&str> {
    app.current_model_value
        .as_deref()
        .and_then(|value| value.split_once('/'))
        .map(|(provider, _)| provider)
        .or_else(|| {
            (!app.provider_label.is_empty() && app.provider_label != "Remote server")
                .then_some(app.provider_label.as_str())
        })
}

/// The model segment: the thinking glyph in the level's color, the model, the provider it comes
/// from, the level name and the provider-routed model. `qualified` names the provider in
/// parentheses after the model.
fn model_segment(app: &App, surface: Style, qualified: bool, max_width: usize) -> Segment {
    let mut model = sanitize_single_line(&app.model_label);
    if app.needs_login {
        return Segment::new(
            SegmentKind::Model,
            vec![text::span(surface.patch(theme::fg("warning")), model)],
        );
    }
    let provider = current_model_provider(app).map(sanitize_single_line);
    // A remote session's label already leads with its provider; the parentheses name it instead.
    if let Some(provider) = &provider
        && let Some(bare) = model.strip_prefix(&format!("{provider}/"))
    {
        model = bare.to_owned();
    }
    let level_style = surface.patch(theme::fg(thinking_theme_token(app.thinking_selection)));
    let mut spans = vec![
        text::span(level_style, thinking_glyph(app.thinking_selection)),
        text::span(surface, " "),
    ];
    let provider = provider
        .filter(|provider| qualified && !provider.is_empty())
        .map(|provider| format!(" ({provider})"))
        .unwrap_or_default();
    let level = thinking_short_label(app.thinking_selection)
        .map(|label| format!(" {label}"))
        .unwrap_or_default();
    let routed = app
        .last_routed_model
        .as_deref()
        .map(|routed| format!(" → {routed}"))
        .unwrap_or_default();
    let speed = if app.model_speed == Some(ModelSpeed::Fast) {
        " Fast"
    } else {
        ""
    };
    // A model or thinking level chosen while the agent works, which takes over when the run ends.
    let next = {
        let mut parts = Vec::new();
        if let Some(next) = &app.next_run_model {
            let (_, model_id) = crate::tui::model_picker_identity(&next.value);
            parts.push(sanitize_single_line(model_id));
        }
        if let Some(selection) = app.next_run_thinking {
            parts.push(format!(
                "thinking {}",
                crate::tui::thinking_selection_label(selection)
            ));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" · next {}", parts.join(", "))
        }
    };
    let fixed = 2
        + display_width(&provider)
        + display_width(&level)
        + display_width(speed)
        + display_width(&routed)
        + display_width(&next);
    let name = truncate_right(&model, max_width.saturating_sub(fixed).max(4));
    spans.push(text::span(
        surface
            .patch(theme::fg("accent"))
            .add_modifier(Modifier::BOLD),
        name,
    ));
    if !provider.is_empty() {
        spans.push(text::span(surface.patch(theme::fg("muted")), provider));
    }
    if !level.is_empty() {
        spans.push(text::span(level_style, level));
    }
    if !speed.is_empty() {
        spans.push(text::span(surface.patch(theme::fg("warning")), speed));
    }
    if !routed.is_empty() {
        spans.push(text::span(surface.patch(theme::fg("muted")), routed));
    }
    if !next.is_empty() {
        spans.push(text::span(surface.patch(theme::fg("warning")), next));
    }
    Segment::new(SegmentKind::Model, spans)
}

/// The activity mark: a question mark while the tab waits for the reader, the accent diamond while
/// it works, and the band's own diamond otherwise.
///
/// The working row above the band carries the spinner while the tab works, so the mark only spins
/// when that row is off screen (`working_row` is false), on a terminal too short for it; two
/// spinners on adjacent rows would say the same thing twice.
fn mark_segment(app: &App, surface: Style, working_row: bool) -> Segment {
    let (glyph, token) = if let Some(request) = app.current_interaction() {
        match request.kind() {
            InteractionKind::Permission { .. }
            | InteractionKind::PlanApproval { .. }
            | InteractionKind::HostCoordination { .. } => ("!", "warning"),
            InteractionKind::Question { .. } => ("?", "warning"),
        }
    } else if matches!(
        app.state,
        RunState::Running | RunState::Connecting | RunState::Cancelling
    ) {
        if working_row {
            (IDLE_MARK, "accent")
        } else {
            (SPINNER[app.spinner_frame % SPINNER.len()], "accent")
        }
    } else if matches!(app.state, RunState::Uncertain | RunState::Unavailable) {
        ("✗", "error")
    } else {
        (IDLE_MARK, "borderAccent")
    };
    Segment::new(
        SegmentKind::Mark,
        vec![text::span(surface.patch(theme::fg(token)), glyph)],
    )
}

/// The band's right group: the cache hit rate of the last request, how fast the model writes, and
/// what the plan has left, or the session's spend when the provider reports no plan. The token
/// counts behind them are on the `/session` page.
fn usage_segments(app: &App, surface: Style) -> Vec<Segment> {
    let muted = surface.patch(theme::fg("muted"));
    let mut segments = Vec::new();
    if let Some(rate) = app.last_cache_hit_rate.filter(|rate| rate.is_finite()) {
        // A warm cache is the cheap path, so the rate reads green once most of the prompt hits it.
        let token = if rate >= 70.0 {
            "success"
        } else if rate >= 30.0 {
            "warning"
        } else {
            "muted"
        };
        segments.push(Segment::new(
            SegmentKind::Cache,
            vec![
                text::span(muted, "cache "),
                text::span(
                    surface.patch(theme::fg(token)),
                    crate::tui::format_cache_rate(rate),
                ),
            ],
        ));
    }
    if let Some(speed) = app.token_speed.last {
        segments.push(Segment::new(
            SegmentKind::Speed,
            vec![
                text::span(surface.patch(theme::fg("accent")), SPEED_ICON),
                text::span(muted, format!(" {}", crate::tui::format_token_speed(speed))),
            ],
        ));
    }
    if let Some(window) = app.displayed_plan_quota_window() {
        // The window that runs out first is the one that stops the work, so it speaks for the plan
        // until the reader clicks through to another.
        let left = window.remaining_percent();
        let token = if left <= 10.0 {
            "error"
        } else if left <= 30.0 {
            "warning"
        } else {
            "success"
        };
        let label = if window.window_minutes.is_some() {
            window.label()
        } else {
            app.plan_quota
                .as_ref()
                .and_then(|quota| quota.plan.as_deref())
                .map(sanitize_single_line)
                .filter(|plan| !plan.is_empty())
                .unwrap_or_else(|| window.label())
        };
        let mut spans = vec![
            text::span(muted, format!("{label} ")),
            text::span(surface.patch(theme::fg(token)), format!("{left:.0}% left")),
        ];
        if app
            .plan_quota
            .as_ref()
            .is_some_and(|quota| quota.windows.len() > 1)
        {
            // The plan has more windows than the band shows; a click cycles through them.
            spans.push(text::span(
                surface.patch(theme::fg("dim")),
                format!(" {QUOTA_CYCLE_ICON}"),
            ));
        }
        segments.push(Segment::new(SegmentKind::Quota, spans));
    } else if app.session_cost > 0.0 || app.subscription_credential {
        let mut spans = vec![text::span(
            surface.patch(theme::fg("warning")),
            format!("${:.3}", app.session_cost),
        )];
        if app.subscription_credential {
            spans.push(text::span(muted, " sub"));
        }
        segments.push(Segment::new(SegmentKind::Cost, spans));
    }
    segments
}

/// The background run summary the band shows when the sidebar is not on screen.
fn runs_segment(app: &App, surface: Style, sidebar_visible: bool) -> Option<Segment> {
    if sidebar_visible
        || (app.subagent_runs.is_empty()
            && app.workflow_runs.is_empty()
            && app.background_processes.is_empty())
    {
        return None;
    }
    let top_runs = app
        .subagent_runs
        .iter()
        .filter(|run| crate::tui::run_workflow(app, run).is_none())
        .collect::<Vec<_>>();
    let running = top_runs
        .iter()
        .filter(|run| !crate::tui::subagent_run_terminal(run.status))
        .count()
        + app
            .workflow_runs
            .iter()
            .filter(|run| run.is_active())
            .count()
        + app
            .background_processes
            .iter()
            .filter(|process| process.is_running())
            .count();
    let completed = top_runs
        .iter()
        .filter(|run| run.status == crate::tui::BackgroundSubagentStatus::Completed)
        .count()
        + app
            .workflow_runs
            .iter()
            .filter(|run| !run.is_active() && !run.failed && !run.cancelled)
            .count()
        + app
            .background_processes
            .iter()
            .filter(|process| !process.is_running() && !process.is_failed())
            .count();
    let failed = top_runs
        .iter()
        .filter(|run| run.status == crate::tui::BackgroundSubagentStatus::Failed)
        .count()
        + app
            .workflow_runs
            .iter()
            .filter(|run| !run.is_active() && run.failed)
            .count()
        + app
            .background_processes
            .iter()
            .filter(|process| !process.is_running() && process.is_failed())
            .count();
    let stopped = top_runs
        .iter()
        .filter(|run| {
            matches!(
                run.status,
                crate::tui::BackgroundSubagentStatus::Cancelled
                    | crate::tui::BackgroundSubagentStatus::Interrupted
            )
        })
        .count()
        + app
            .workflow_runs
            .iter()
            .filter(|run| !run.is_active() && run.cancelled)
            .count();
    let mut parts = Vec::new();
    if running > 0 || (completed > 0 && failed == 0 && stopped == 0) {
        parts.push(format!("{running} running"));
    }
    if completed > 0 || parts.is_empty() && failed == 0 && stopped == 0 {
        parts.push(format!("{completed} done"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    if stopped > 0 {
        parts.push(format!("{stopped} stopped"));
    }
    let icon_color = if running > 0 {
        "accent"
    } else if failed > 0 {
        "error"
    } else {
        "accent"
    };
    Some(Segment::new(
        SegmentKind::Runs,
        vec![
            text::span(surface.patch(theme::fg(icon_color)), RUNS_ICON),
            text::span(
                surface.patch(theme::fg("muted")),
                format!(" {}", parts.join(" · ")),
            ),
        ],
    ))
}

/// What the band needs to know about the tab beside the app.
pub(crate) struct BandContext<'a> {
    pub(crate) root: Option<&'a Path>,
    pub(crate) git_branch: Option<&'a str>,
    /// Whether the subagent sidebar is on screen, which shows the runs the band would summarise.
    pub(crate) sidebar_visible: bool,
    /// Whether the working row is on screen above the band, which spins while the tab works, so
    /// the band's mark need not.
    pub(crate) working_row: bool,
}

/// Lays out one group: `seg › seg › seg` without outer padding, because the rounded top border
/// supplies the spacing around each group. `separator` joins the segments.
fn group_spans(segments: &[Segment], separator: &str) -> Vec<Span<'static>> {
    let separator_style = theme::fg("dim");
    let mut spans = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 && segments[index - 1].kind == SegmentKind::Mark {
            // The activity mark leads the model the way an icon leads its label.
            spans.push(text::plain(" "));
        } else if index > 0 {
            spans.push(text::span(separator_style, format!(" {separator} ")));
        }
        spans.extend(segment.spans.iter().cloned());
    }
    spans
}

fn group_width(segments: &[Segment], separator: &str) -> usize {
    if segments.is_empty() {
        return 0;
    }
    let separators = segments
        .windows(2)
        .map(|pair| {
            if pair[0].kind == SegmentKind::Mark {
                1
            } else {
                display_width(separator) + 2
            }
        })
        .sum::<usize>();
    separators + segments.iter().map(Segment::width).sum::<usize>()
}

/// The compaction icon after the window size: in the accent while automatic compaction is on, dim
/// while it is off. Either way a click on it offers to compact now.
fn compact_icon(app: &App) -> Span<'static> {
    let token = if app.auto_compaction_enabled {
        "accent"
    } else {
        "dim"
    };
    text::span(theme::fg(token), format!(" {AUTO_ICON}"))
}

/// The context gauge embedded in the top border's `width`-column middle span, and the column of
/// its compaction icon from the gauge's start, when it has room for one.
///
/// The span always closes on a border dash (`─`) so the top rule runs continuously into the right
/// group or corner without leaving a blank hole in the frame.
fn gauge_spans(app: &App, width: usize, border: Style) -> (Vec<Span<'static>>, Option<usize>) {
    if width == 0 {
        return (Vec::new(), None);
    }
    let window = app.context_window.unwrap_or(0);
    let window_label = format!(" {}", format_token_count(window));
    let icon = compact_icon(app);
    let icon_width = display_width(&icon.content);
    let percent = app.context_percent;
    let percent_text = match percent {
        Some(percent) => format!("{percent:.0}%"),
        None => "?".to_owned(),
    };
    let fill_token = match percent {
        Some(percent) if percent > 90.0 => "error",
        Some(percent) if percent > 70.0 => "warning",
        _ => "borderAccent",
    };
    let fill = theme::fg(fill_token);
    let label_style = theme::fg(match percent {
        Some(percent) if percent > 70.0 => fill_token,
        _ => "muted",
    });
    // Trail `" ─"` (2 cols) connects the gauge back into the top border rail.
    const TRAIL: &str = " ─";
    const TRAIL_WIDTH: usize = 2;
    let fixed =
        display_width(&percent_text) + 2 + display_width(&window_label) + icon_width + TRAIL_WIDTH;
    if width < MIN_GAUGE_WIDTH || width < fixed + 4 {
        // Too narrow for a rule: right-align the compact ratio inside the top border dashes.
        let compact = format!("{percent_text}/{}", format_token_count(window));
        let compact_width = display_width(&compact);
        if compact_width + icon_width + 4 <= width {
            let lead = width - compact_width - icon_width - 3;
            return (
                vec![
                    text::span(border, GAUGE_FREE.repeat(lead)),
                    text::plain(" "),
                    text::span(label_style, compact),
                    icon,
                    text::span(border, TRAIL),
                ],
                Some(width - 1 - TRAIL_WIDTH),
            );
        }
        if compact_width + 4 <= width {
            let lead = width - compact_width - 3;
            return (
                vec![
                    text::span(border, GAUGE_FREE.repeat(lead)),
                    text::plain(" "),
                    text::span(label_style, compact),
                    text::span(border, TRAIL),
                ],
                None,
            );
        }
        return (vec![text::span(border, GAUGE_FREE.repeat(width))], None);
    }
    let rule = width - fixed;
    let used = percent.map_or(0, |percent| {
        ((rule as f64) * (percent / 100.0).clamp(0.0, 1.0)).round() as usize
    });
    let used = used.min(rule);
    let spans = if used == 0 {
        // Keep one leading border dash at 0% so the top rule begins immediately after the left group.
        vec![
            text::span(border, GAUGE_FREE),
            text::span(label_style, format!(" {percent_text} ")),
            text::span(border, GAUGE_FREE.repeat(rule - 1)),
            text::span(theme::fg("dim"), window_label),
            icon,
            text::span(border, TRAIL),
        ]
    } else if used == rule {
        vec![
            text::span(fill, GAUGE_USED.repeat(rule + 1)),
            text::span(label_style, format!(" {percent_text}")),
            text::span(theme::fg("dim"), window_label),
            icon,
            text::span(border, TRAIL),
        ]
    } else {
        vec![
            text::span(fill, GAUGE_USED.repeat(used)),
            text::span(label_style, format!(" {percent_text} ")),
            text::span(border, GAUGE_FREE.repeat(rule - used)),
            text::span(theme::fg("dim"), window_label),
            icon,
            text::span(border, TRAIL),
        ]
    };
    (spans, Some(width - 1 - TRAIL_WIDTH))
}

/// What a click on the status band can land on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BandTarget {
    /// The model: opens the model picker, as `/model` does.
    Model,
    /// The working directory: selects it to copy.
    Path,
    /// The compaction icon after the context size: asks whether to compact now.
    Compact,
    /// The cache hit rate: opens the session details, as `/session` does.
    Cache,
    /// The token speed: opens the speed picker, when the model has speeds to pick from.
    Speed,
    /// The plan quota: shows the plan's next window.
    Quota,
    /// The subagent runs, counted while the sidebar is off screen: focuses the agents list.
    Agents,
}

/// One click target on the band: its first and last column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BandHit {
    pub(crate) target: BandTarget,
    pub(crate) start: u16,
    pub(crate) end: u16,
}

/// The click target a segment of `kind` is, when it is one.
fn band_target(kind: SegmentKind) -> Option<BandTarget> {
    match kind {
        SegmentKind::Model => Some(BandTarget::Model),
        SegmentKind::Path => Some(BandTarget::Path),
        SegmentKind::Cache => Some(BandTarget::Cache),
        SegmentKind::Speed => Some(BandTarget::Speed),
        SegmentKind::Quota => Some(BandTarget::Quota),
        SegmentKind::Runs => Some(BandTarget::Agents),
        SegmentKind::Mark | SegmentKind::Git | SegmentKind::Cost => None,
    }
}

/// The click targets among `segments`, laid out the way [`group_spans`] lays them out from
/// column `group_start`.
fn segment_hits(segments: &[Segment], separator: &str, group_start: usize) -> Vec<BandHit> {
    let column = |value: usize| u16::try_from(value).unwrap_or(u16::MAX);
    let mut start = group_start;
    let mut hits = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            start += if segments[index - 1].kind == SegmentKind::Mark {
                1
            } else {
                display_width(separator) + 2
            };
        }
        let width = segment.width();
        if let Some(target) = band_target(segment.kind).filter(|_| width > 0) {
            hits.push(BandHit {
                target,
                start: column(start),
                end: column(start + width - 1),
            });
        }
        start += width;
    }
    hits
}

/// The status band for `app` at `width` columns; the frame paints [`status_band_layout`], which
/// also reports where a click lands.
#[cfg(test)]
pub(crate) fn status_band(app: &App, context: &BandContext<'_>, width: usize) -> Line<'static> {
    status_band_layout(app, context, width).line
}

/// The status band and the columns a click on it can land on.
pub(crate) struct StatusBand {
    pub(crate) line: Line<'static>,
    pub(crate) hits: Vec<BandHit>,
}

impl StatusBand {
    /// The target under `column`, when there is one.
    #[cfg(test)]
    pub(crate) fn target_at(&self, column: u16) -> Option<BandTarget> {
        band_target_at(&self.hits, column)
    }

    /// The columns of `target`, when the band shows it.
    #[cfg(test)]
    pub(crate) fn columns(&self, target: BandTarget) -> Option<(u16, u16)> {
        self.hits
            .iter()
            .find(|hit| hit.target == target)
            .map(|hit| (hit.start, hit.end))
    }
}

/// The target of `hits` under `column`.
pub(crate) fn band_target_at(hits: &[BandHit], column: u16) -> Option<BandTarget> {
    hits.iter()
        .find(|hit| (hit.start..=hit.end).contains(&column))
        .map(|hit| hit.target)
}

/// [`status_band`] with the columns a click on the band can land on.
pub(crate) fn status_band_layout(app: &App, context: &BandContext<'_>, width: usize) -> StatusBand {
    if width == 0 {
        return StatusBand {
            line: Line::default(),
            hits: Vec::new(),
        };
    }
    let border = crate::tui::widgets::composer::frame_border_style(app);
    if width < 6 {
        let line = match width {
            1 => text::line(vec![text::span(border, "─")]),
            _ => text::line(vec![text::span(
                border,
                format!("╭{}╮", "─".repeat(width - 2)),
            )]),
        };
        return StatusBand {
            line,
            hits: Vec::new(),
        };
    }
    let symbols = symbols();
    let surface = Style::default();

    let mut path = display_path(context.root);
    // A selected path is highlighted the way a transcript selection is, until it is copied or
    // another press drops it.
    let path_style = if app.band_path_selection.is_some() {
        theme::selection_style()
    } else {
        theme::fg("text")
    };
    let mut left = vec![mark_segment(app, surface, context.working_row)];
    let model_index = left.len();
    left.push(model_segment(app, surface, true, width));
    left.push(Segment::new(
        SegmentKind::Path,
        vec![text::span(path_style, path.clone())],
    ));
    if let Some(branch) = context.git_branch {
        left.push(Segment::new(
            SegmentKind::Git,
            vec![
                text::span(theme::fg("success"), symbols.branch),
                text::span(
                    theme::fg("success"),
                    format!(" {}", sanitize_single_line(branch)),
                ),
            ],
        ));
    }
    if let Some(runs) = runs_segment(app, surface, context.sidebar_visible) {
        left.push(runs);
    }
    let mut right = usage_segments(app, surface);

    // `╭─ ` + left + ` ` + middle + (` ` + right + ` ─╮` | `╮`).
    let total = |left: &[Segment], right: &[Segment]| {
        let left_part = 3 + group_width(left, symbols.left_separator) + 1;
        let right_part = if right.is_empty() {
            1
        } else {
            1 + group_width(right, symbols.right_separator) + 3
        };
        left_part + right_part
    };
    // The gauge wants its minimum width (including its trailing ` ─`); the segments give way to it
    // in drop order, and the path shortens before it is dropped.
    let budget = width.saturating_sub(MIN_GAUGE_WIDTH);
    // The path's head goes first: its tail names the folder, and every segment of the right group
    // says more than the directories above it.
    let mut shorten_path = |left: &mut Vec<Segment>, over: usize| -> bool {
        let path_width = display_width(&path);
        let shortened = path_width.saturating_sub(over).max(MIN_PATH_WIDTH);
        if shortened >= path_width {
            return false;
        }
        path = truncate_left(&path, shortened);
        if let Some(segment) = left
            .iter_mut()
            .find(|segment| segment.kind == SegmentKind::Path)
        {
            segment.spans = vec![text::span(path_style, path.clone())];
        }
        true
    };
    if let Some(over) = total(&left, &right)
        .checked_sub(budget)
        .filter(|over| *over > 0)
    {
        shorten_path(&mut left, over);
    }
    for kind in DROP_ORDER {
        if total(&left, &right) <= budget {
            break;
        }
        if kind == SegmentKind::Path {
            // The model's provider gives way just before the working directory does.
            left[model_index] = model_segment(app, surface, false, width);
            if total(&left, &right) <= budget {
                break;
            }
        }
        left.retain(|segment| segment.kind != kind);
        right.retain(|segment| segment.kind != kind);
    }
    // Still too wide: the model shortens to leave room for the right corner (and at least one
    // closing dash).
    let max_used = width.saturating_sub(1);
    if total(&left, &right) > max_used {
        let over = total(&left, &right) - max_used;
        let model_width = left[model_index].width();
        left[model_index] =
            model_segment(app, surface, false, model_width.saturating_sub(over).max(4));
    }

    let mut spans = vec![text::span(border, "╭─ ")];
    let left_start = 3;
    let mut hits = segment_hits(&left, symbols.left_separator, left_start);
    let left_spans = group_spans(&left, symbols.left_separator);
    let right_reserved = if right.is_empty() {
        1
    } else {
        1 + group_width(&right, symbols.right_separator) + 3
    };
    let left_room = width.saturating_sub(left_start + 1 + right_reserved);
    let left_line = text::clip(
        text::line(left_spans),
        u16::try_from(left_room).unwrap_or(u16::MAX),
    );
    let left_drawn = text::line_width(&left_line);
    // Drop any left-group hit that clipping trimmed off.
    hits.retain(|hit| usize::from(hit.end) < left_start + left_drawn);
    spans.extend(left_line.spans);
    spans.push(text::plain(" "));

    let gauge_start = left_start + left_drawn + 1;
    let gap = width.saturating_sub(gauge_start + right_reserved);
    if gap > 0 {
        let (gauge, icon) = gauge_spans(app, gap, border);
        spans.extend(gauge);
        if let Some(offset) = icon {
            let column = u16::try_from(gauge_start + offset).unwrap_or(u16::MAX);
            hits.push(BandHit {
                target: BandTarget::Compact,
                start: column,
                end: column,
            });
        }
    }
    if right.is_empty() {
        spans.push(text::span(border, "╮"));
    } else {
        spans.push(text::plain(" "));
        let right_start = gauge_start + gap + 1;
        hits.extend(segment_hits(&right, symbols.right_separator, right_start));
        spans.extend(group_spans(&right, symbols.right_separator));
        spans.push(text::span(border, " ─╮"));
    }
    // A target clipped past the left content or past the border is no target.
    hits.retain(|hit| usize::from(hit.end) < width.saturating_sub(1));
    StatusBand {
        line: text::clip(text::line(spans), u16::try_from(width).unwrap_or(u16::MAX)),
        hits,
    }
}

/// The label the working row shows for the tab's state, or `None` while it is idle. A tab that
/// waits for the reader shows none: the interaction panel above it already says what it waits for.
pub(crate) fn working_label(app: &App) -> Option<&'static str> {
    match app.state {
        RunState::Running if app.manual_compaction_pending => Some("Compacting context…"),
        RunState::Running => Some("Working…"),
        RunState::Cancelling => Some("Cancelling…"),
        RunState::Connecting => Some("Connecting…"),
        RunState::Uncertain => Some("Turn state uncertain…"),
        _ => None,
    }
}

/// `elapsed` as the working row prints it: `12s`, `3m 05s`, `1h 02m`.
pub(crate) fn format_elapsed(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3_600, (seconds % 3_600) / 60)
    }
}

/// The working row and any feedback that needs the scrollable document to display it.
pub(crate) fn working_row_layout(
    app: &App,
    width: usize,
    now: Instant,
) -> (Line<'static>, Vec<Line<'static>>) {
    let name = app.session_name.as_deref().map(sanitize_single_line);
    let presence = (app.participants.len() > 1).then(|| {
        let names = app
            .participants
            .iter()
            .take(3)
            .map(|p| sanitize_single_line(&p.name))
            .collect::<Vec<_>>()
            .join(", ");
        if app.participants.len() > 3 {
            format!("{} online ({names}…)", app.participants.len())
        } else {
            format!("{} online ({names})", app.participants.len())
        }
    });
    let right_label = match (presence, name) {
        (Some(presence), Some(name)) => Some(format!("{presence} · {name}")),
        (Some(presence), None) => Some(presence),
        (None, Some(name)) => Some(name),
        (None, None) => None,
    };
    let reserved_for_name = right_label
        .as_ref()
        .map_or(0, |label| (display_width(label) + 3).min(width / 3));
    let mut left = Vec::new();
    if let Some(label) = working_label(app) {
        let waiting = app.state == RunState::AwaitingInteraction;
        let spinner = if waiting {
            "◌"
        } else {
            SPINNER[app.spinner_frame % SPINNER.len()]
        };
        left.push(text::plain(" "));
        left.push(text::span(
            theme::fg(if waiting { "warning" } else { "accent" }),
            spinner,
        ));
        left.push(text::plain(" "));
        left.push(text::span(
            theme::fg(if waiting { "warning" } else { "text" }),
            label,
        ));
        if !waiting && let Some(since) = app.working_since {
            let elapsed = now.saturating_duration_since(since).as_secs();
            left.push(text::span(
                theme::fg("dim"),
                format!(" {}", format_elapsed(elapsed)),
            ));
        }
        if matches!(app.state, RunState::Running | RunState::Connecting) && !app.is_message_only() {
            let key = app
                .keymap
                .current()
                .action_keys(keymap::APP_INTERRUPT)
                .first()
                .cloned();
            if let Some(key) = key {
                // An open `/btw` card takes the key first, so the row says what it does now.
                let action = if app.shown_side_question().is_some() {
                    " to close btw"
                } else {
                    " to interrupt"
                };
                left.push(text::span(theme::fg("dim"), " · "));
                left.push(text::span(theme::fg("muted"), key.to_lowercase()));
                left.push(text::span(
                    theme::fg("dim").add_modifier(Modifier::ITALIC),
                    action,
                ));
            }
        }
        // The model turns since the reader's last message, counted on through the passes an active
        // goal starts by itself. The row names what it counts, so the number does not read as the
        // goal's own turn count or a turn of the session; a row too narrow for the whole phrase
        // leaves it out rather than show a bare number.
        if app.turns_since_message > 0 && matches!(app.state, RunState::Running) {
            let turns = [
                text::span(theme::fg("dim"), " · "),
                text::span(
                    theme::fg("muted"),
                    format!("turn {}", app.turns_since_message),
                ),
                text::span(theme::fg("dim"), " since your message"),
            ];
            let used = left
                .iter()
                .chain(&turns)
                .map(|span| display_width(&span.content))
                .sum::<usize>();
            if used + reserved_for_name <= width {
                left.extend(turns);
            }
        }
    }
    let waiting_on = app.host_tasks.awaiting_reply_on();
    let status = match waiting_on {
        Some(host) => format!("/host-task · {} needs a reply", sanitize_single_line(host)),
        None => sanitize_terminal_text(&app.status),
    };
    let mut feedback = Vec::new();
    if !status.is_empty() && !working_label(app).is_some_and(|label| status == label) {
        let has_activity = !left.is_empty();
        let separator = if has_activity { " · " } else { " " };
        let used = left
            .iter()
            .map(|span| display_width(&span.content))
            .sum::<usize>();
        let room = width.saturating_sub(used + display_width(separator) + reserved_for_name);
        let color = theme::fg(if waiting_on.is_some() {
            "warning"
        } else {
            "muted"
        });
        if !status.contains('\n') && display_width(&status) <= room {
            left.push(text::span(theme::fg("dim"), separator));
            left.push(text::span(color, status));
        } else {
            feedback.extend(
                status
                    .split('\n')
                    .map(|row| text::line(vec![text::span(color, row.to_owned())])),
            );
        }
    }

    let mut line = text::line(left);
    let used = text::line_width(&line);
    if let Some(name) = right_label {
        let room = width.saturating_sub(used + 3);
        if room >= 6 {
            let name = truncate_right(&name, room);
            let name_width = display_width(&name);
            line.spans.push(text::plain(
                " ".repeat(width.saturating_sub(used + name_width + 1)),
            ));
            line.spans.push(text::span(
                theme::fg("muted").add_modifier(Modifier::ITALIC),
                name,
            ));
            line.spans.push(text::plain(" "));
        }
    }
    (
        text::clip(line, u16::try_from(width).unwrap_or(u16::MAX)),
        feedback,
    )
}

#[cfg(test)]
pub(crate) fn working_row(app: &App, width: usize, now: Instant) -> Line<'static> {
    working_row_layout(app, width, now).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::widgets::{equivalence::test_app, init_test_theme};

    fn band_text(app: &App, width: usize) -> String {
        crate::tui::line_text(&status_band(
            app,
            &BandContext {
                root: Some(Path::new("/work/vanora")),
                git_branch: Some("main"),
                sidebar_visible: false,
                working_row: false,
            },
            width,
        ))
    }

    fn usage_app() -> App {
        let mut app = test_app();
        app.model_label = "claude-opus".to_owned();
        app.current_model_value = Some("anthropic/claude-opus".to_owned());
        app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        app.context_window = Some(200_000);
        app.context_percent = Some(25.0);
        app.last_cache_hit_rate = Some(76.4);
        // One response wrote 420 tokens in ten seconds from its first token.
        let first_token = Instant::now();
        app.token_speed.start();
        app.token_speed.first_token(first_token);
        app.token_speed
            .finish(420, first_token + std::time::Duration::from_secs(10));
        app.session_cost = 0.25;
        app
    }

    #[test]
    fn working_row_displays_command_feedback_and_keeps_the_session_name() {
        let mut app = App::new("test", None, "model", String::new(), None);
        app.status = "Model switch failed: request rejected".to_owned();
        app.session_name = Some("Release".to_owned());
        let row = crate::tui::line_text(&working_row(&app, 60, Instant::now()));
        assert!(row.contains("Model switch failed"), "{row:?}");
        assert!(row.contains("Release"), "{row:?}");
    }

    #[test]
    fn the_band_fills_the_width_with_every_segment_and_the_gauge() {
        init_test_theme();
        let app = usage_app();
        let line = status_band(
            &app,
            &BandContext {
                root: Some(Path::new("/work/vanora")),
                git_branch: Some("main"),
                sidebar_visible: false,
                working_row: false,
            },
            120,
        );
        let text = crate::tui::line_text(&line);
        assert_eq!(text::line_width(&line), 120, "{text:?}");
        for part in [
            "◒ claude-opus (anthropic) high",
            "/work/vanora",
            "⑂ main",
            "25%",
            "200k",
            "cache 76.4%",
            "↯ 42 tok/s",
            "$0.250",
        ] {
            assert!(text.contains(part), "{part:?} missing from {text:?}");
        }
        assert!(
            text.find("cache 76.4%") < text.find("↯ 42 tok/s")
                && text.find("↯ 42 tok/s") < text.find("$0.250"),
            "the right group reads cache, speed, spend: {text:?}"
        );
        assert!(text.contains(GAUGE_USED) && text.contains(GAUGE_FREE));
    }

    #[test]
    fn the_cache_rate_keeps_its_tenth_and_never_reads_as_a_full_hit_early() {
        for (rate, expected) in [
            (76.4, "76.4%"),
            (57.3, "57.3%"),
            (35.294, "35.2%"),
            (80.0, "80.0%"),
            (99.96, "99.9%"),
            (100.0, "100.0%"),
            (0.0, "0.0%"),
        ] {
            assert_eq!(crate::tui::format_cache_rate(rate), expected, "{rate}");
        }
    }

    #[test]
    fn the_band_names_the_model_the_next_run_takes() {
        init_test_theme();
        let mut app = usage_app();
        assert!(!band_text(&app, 160).contains("next"));
        app.next_run_model = Some(crate::tui::NextRunModel {
            value: "anthropic/claude-sonnet-4-5".to_owned(),
            speed: ModelSpeed::Standard,
        });
        let text = band_text(&app, 160);
        assert!(
            text.contains("claude-opus"),
            "the running model stays: {text}"
        );
        assert!(text.contains("next claude-sonnet-4-5"), "{text}");
    }

    #[test]
    fn the_plan_quota_replaces_the_spend_when_the_provider_reports_one() {
        init_test_theme();
        let mut app = usage_app();
        assert!(
            band_text(&app, 120).contains("$0.250"),
            "without a quota the band shows the spend"
        );

        let window = |used_percent: f64, minutes: u64| crate::runtime::PlanQuotaWindow {
            used_percent,
            window_minutes: Some(minutes),
            resets_at: None,
        };
        app.plan_quota = Some(crate::runtime::PlanQuota {
            plan: Some("plus".to_owned()),
            windows: vec![window(23.0, 300), window(61.0, 10_080)],
        });
        let text = band_text(&app, 120);
        assert!(
            text.contains("7d 39% left"),
            "the window that runs out first speaks for the plan: {text:?}"
        );
        assert!(!text.contains("$0.250"), "{text:?}");

        app.plan_quota = Some(crate::runtime::PlanQuota {
            plan: None,
            windows: vec![window(95.0, 300)],
        });
        let line = status_band(
            &app,
            &BandContext {
                root: Some(Path::new("/work/vanora")),
                git_branch: None,
                sidebar_visible: false,
                working_row: false,
            },
            120,
        );
        let left = line
            .spans
            .iter()
            .find(|span| span.content == "5% left")
            .expect("the remaining share");
        assert_eq!(
            left.style.fg,
            theme::fg("error").fg,
            "almost spent reads red"
        );
    }

    #[test]
    fn a_click_on_the_plan_quota_cycles_through_its_windows() {
        init_test_theme();
        let mut app = usage_app();
        let window = |used_percent: f64, minutes: u64| crate::runtime::PlanQuotaWindow {
            used_percent,
            window_minutes: Some(minutes),
            resets_at: None,
        };
        app.plan_quota = Some(crate::runtime::PlanQuota {
            plan: None,
            windows: vec![window(23.0, 300), window(61.0, 10_080)],
        });
        let context = BandContext {
            root: Some(Path::new("/work/vanora")),
            git_branch: None,
            sidebar_visible: false,
            working_row: false,
        };
        let band = status_band_layout(&app, &context, 120);
        let (start, end) = band
            .columns(BandTarget::Quota)
            .expect("the quota is a click target");
        let text = crate::tui::line_text(&band.line);
        assert_eq!(
            crate::tui::slice_display_columns(&text, usize::from(start), usize::from(end)),
            "7d 39% left ⇄",
            "the columns cover the whole segment, the cycle mark included: {text:?}"
        );

        app.cycle_plan_quota_window();
        assert!(band_text(&app, 120).contains("5h 77% left ⇄"));
        app.cycle_plan_quota_window();
        assert!(
            band_text(&app, 120).contains("7d 39% left ⇄"),
            "it wraps around"
        );

        app.plan_quota = Some(crate::runtime::PlanQuota {
            plan: None,
            windows: vec![window(23.0, 300)],
        });
        let text = band_text(&app, 120);
        assert!(
            text.contains("5h 77% left") && !text.contains('⇄'),
            "one window has nothing to cycle: {text:?}"
        );

        app.plan_quota = None;
        assert_eq!(
            status_band_layout(&app, &context, 120).columns(BandTarget::Quota),
            None,
            "the spend is no click target"
        );
    }

    #[test]
    fn every_band_target_covers_the_text_it_names() {
        init_test_theme();
        let mut app = usage_app();
        app.context_window = Some(200_000);
        app.context_percent = Some(39.0);
        app.auto_compaction_enabled = true;
        let context = BandContext {
            root: Some(Path::new("/work/vanora")),
            git_branch: Some("main"),
            sidebar_visible: false,
            working_row: false,
        };
        let band = status_band_layout(&app, &context, 140);
        let text = crate::tui::line_text(&band.line);
        let covered = |target| {
            let (start, end) = band
                .columns(target)
                .unwrap_or_else(|| panic!("{target:?} is a target in {text:?}"));
            crate::tui::slice_display_columns(&text, usize::from(start), usize::from(end))
        };
        assert!(
            covered(BandTarget::Model).contains("claude-opus"),
            "{text:?}"
        );
        assert_eq!(covered(BandTarget::Path), "/work/vanora");
        assert_eq!(covered(BandTarget::Compact), AUTO_ICON);
        assert!(covered(BandTarget::Cache).starts_with("cache "), "{text:?}");
        assert!(
            covered(BandTarget::Speed).starts_with(SPEED_ICON),
            "{text:?}"
        );
        let (start, _) = band.columns(BandTarget::Compact).unwrap();
        assert_eq!(band.target_at(start), Some(BandTarget::Compact));
        assert_eq!(band.target_at(0), None, "the activity mark is no target");

        // The icon stays while automatic compaction is off, so compaction is a click away.
        app.auto_compaction_enabled = false;
        let band = status_band_layout(&app, &context, 140);
        assert!(band.columns(BandTarget::Compact).is_some());
        // A narrow band keeps the icon after the bare numbers.
        let band = status_band_layout(&app, &context, 60);
        let text = crate::tui::line_text(&band.line);
        if let Some((start, end)) = band.columns(BandTarget::Compact) {
            assert_eq!(
                crate::tui::slice_display_columns(&text, usize::from(start), usize::from(end)),
                AUTO_ICON,
                "{text:?}"
            );
        }
    }

    #[test]
    fn the_token_speed_times_each_response_from_its_first_token() {
        let start = Instant::now();
        let at = |millis: u64| start + std::time::Duration::from_millis(millis);
        let mut speed = crate::tui::TokenSpeed::default();
        assert_eq!(speed.last, None, "nothing timed before a response streams");

        // The wait before the first token is latency, not writing speed.
        speed.start();
        speed.first_token(at(1_500));
        speed.first_token(at(1_600));
        speed.finish(300, at(3_500));
        assert_eq!(
            speed.last,
            Some(150.0),
            "300 tokens over the 2s after the first"
        );

        // A stream that ended before it could be timed leaves the last speed alone.
        speed.start();
        speed.first_token(at(4_000));
        speed.finish(5, at(4_050));
        assert_eq!(speed.last, Some(150.0));

        speed.start();
        speed.first_token(at(5_000));
        speed.finish(100, at(9_000));
        assert_eq!(speed.last, Some(25.0));

        assert_eq!(crate::tui::format_token_speed(150.0), "150 tok/s");
        assert_eq!(crate::tui::format_token_speed(7.46), "7.5 tok/s");

        init_test_theme();
        let mut app = usage_app();
        app.token_speed = crate::tui::TokenSpeed::default();
        assert!(
            !band_text(&app, 120).contains("tok/s"),
            "no speed until a response is timed"
        );
    }

    #[test]
    fn a_narrow_band_shortens_the_path_then_drops_segments_then_the_provider() {
        init_test_theme();
        let app = usage_app();
        for width in (30..=120).rev() {
            let text = band_text(&app, width);
            let provider = text.contains("(anthropic)");
            if !text.contains("cache 76.4%") {
                assert!(
                    !text.contains("/work/vanora"),
                    "the path's head goes before the cache rate: {text:?}"
                );
            }
            if text.contains("$0.250") {
                assert!(provider, "the spend goes before the provider: {text:?}");
            }
            if !text.contains("vanora") {
                assert!(
                    !provider,
                    "the provider goes before the path does: {text:?}"
                );
            }
        }

        // A remote session's label already leads with its provider; it is named once, in the
        // parentheses.
        let mut remote = usage_app();
        remote.model_label = "anthropic/claude-opus".to_owned();
        let text = band_text(&remote, 120);
        assert!(text.contains("◒ claude-opus (anthropic) high"), "{text:?}");
    }

    #[test]
    fn a_narrow_band_drops_the_usage_before_the_model() {
        init_test_theme();
        let app = usage_app();
        let narrow = band_text(&app, 52);
        assert!(narrow.contains("claude-opus"), "{narrow:?}");
        assert!(
            !narrow.contains("cache 76.4%"),
            "the cache rate goes first: {narrow:?}"
        );
        assert!(display_width(&narrow) <= 52);
        let tiny = band_text(&app, 24);
        assert!(display_width(&tiny) <= 24, "{tiny:?}");
        assert!(tiny.contains("claude"), "{tiny:?}");
    }

    #[test]
    fn a_full_context_turns_the_gauge_red() {
        init_test_theme();
        let mut app = usage_app();
        app.context_percent = Some(95.0);
        let line = status_band(
            &app,
            &BandContext {
                root: None,
                git_branch: None,
                sidebar_visible: false,
                working_row: false,
            },
            120,
        );
        let fill = line
            .spans
            .iter()
            .find(|span| span.content.contains(GAUGE_USED))
            .unwrap_or_else(|| panic!("a filled gauge: {:?}", crate::tui::line_text(&line)));
        assert_eq!(fill.style.fg, theme::fg("error").fg);
    }

    #[test]
    fn the_working_row_names_the_state_and_the_session() {
        init_test_theme();
        let mut app = test_app();
        app.session_name = Some("footer fix".to_owned());
        let idle = crate::tui::line_text(&working_row(&app, 60, Instant::now()));
        assert!(idle.trim_end().ends_with("footer fix"), "{idle:?}");
        assert!(!idle.contains("Working"));

        app.state = RunState::Running;
        app.working_since = Some(Instant::now() - std::time::Duration::from_secs(75));
        let running = crate::tui::line_text(&working_row(&app, 80, Instant::now()));
        assert!(running.contains("Working… 1m 15s"), "{running:?}");
        assert!(running.contains("to interrupt"), "{running:?}");
        assert!(running.trim_end().ends_with("footer fix"), "{running:?}");
    }

    #[test]
    fn elapsed_time_reads_in_the_largest_two_units() {
        assert_eq!(format_elapsed(0), "0s");
        assert_eq!(format_elapsed(59), "59s");
        assert_eq!(format_elapsed(61), "1m 01s");
        assert_eq!(format_elapsed(3_725), "1h 02m");
    }

    #[test]
    fn the_symbol_set_follows_the_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(symbols_from_env(env(&[])), UNICODE_SYMBOLS);
        assert_eq!(
            symbols_from_env(env(&[("POSH_THEME", "C:/themes/night.omp.json")])),
            POWERLINE_SYMBOLS,
            "an Oh My Posh shell has a powerline font"
        );
        assert_eq!(
            symbols_from_env(env(&[("POSH_THEME", "x"), ("VANORA_SYMBOLS", "unicode")])),
            UNICODE_SYMBOLS,
            "the explicit setting wins"
        );
        assert_eq!(
            symbols_from_env(env(&[("VANORA_SYMBOLS", "Powerline")])),
            POWERLINE_SYMBOLS
        );
        assert_eq!(
            symbols_from_env(env(&[
                ("VANORA_SYMBOLS", "Powerline"),
                ("KONSOLE_VERSION", "260801"),
            ])),
            Symbols {
                round_open: None,
                round_close: None,
                ..POWERLINE_SYMBOLS
            },
            "Konsole fills the active tab through its end cells"
        );
        assert_eq!(
            symbols_from_env(env(&[("POSH_SHELL", "")])),
            UNICODE_SYMBOLS,
            "an empty variable is no sign of Oh My Posh"
        );
    }

    #[test]
    fn the_powerline_band_frames_its_ends_and_keeps_the_width() {
        init_test_theme();
        TEST_SYMBOLS.with(|symbols| symbols.set(POWERLINE_SYMBOLS));
        let app = usage_app();
        let line = status_band(
            &app,
            &BandContext {
                root: Some(Path::new("/work/vanora")),
                git_branch: Some("main"),
                sidebar_visible: false,
                working_row: false,
            },
            120,
        );
        TEST_SYMBOLS.with(|symbols| symbols.set(UNICODE_SYMBOLS));
        let text = crate::tui::line_text(&line);
        assert_eq!(text::line_width(&line), 120, "{text:?}");
        assert!(text.starts_with("╭─ "), "{text:?}");
        assert!(text.ends_with(" ─╮"), "{text:?}");
        assert!(text.contains("\u{e0a0} main"), "{text:?}");
        assert!(
            text.contains('\u{e0b1}') && text.contains('\u{e0b3}'),
            "{text:?}"
        );
    }

    #[test]
    fn verbatim_windows_paths_lose_their_prefix() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\E:\tmp\vanora-test")),
            PathBuf::from(r"E:\tmp\vanora-test")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new("/work/vanora")),
            PathBuf::from("/work/vanora")
        );
    }

    #[test]
    fn paths_shorten_from_the_left() {
        assert_eq!(truncate_left("/a/very/long/path", 8), "…ng/path");
        assert_eq!(truncate_left("short", 8), "short");
        assert_eq!(truncate_left("/a/b/c", 0), "");
        assert_eq!(truncate_left("/a/b/c", 1), "…");
    }

    #[test]
    fn truncate_left_preserves_nfd_combining_marks_and_cjk_column_budgets() {
        // macOS NFD decomposes `é` into `e` + U+0301; cutting at width 6 must not orphan U+0301
        // onto the leading ellipsis ("…\u{0301}/repo").
        let nfd = "/Users/cafe\u{0301}/repo";
        assert_eq!(truncate_left(nfd, 6), "…/repo");
        assert_eq!(display_width(&truncate_left(nfd, 6)), 6);
        assert_eq!(truncate_left(nfd, 7), "…e\u{0301}/repo");
        assert_eq!(display_width(&truncate_left(nfd, 7)), 7);

        // Double-width CJK graphemes stay whole and never exceed the column budget.
        let cjk = "/Users/日本語/プロジェクト";
        assert_eq!(truncate_left(cjk, 8), "…ェクト");
        assert!(display_width(&truncate_left(cjk, 8)) <= 8);
        assert_eq!(truncate_left(cjk, 7), "…ェクト");
        assert_eq!(display_width(&truncate_left(cjk, 7)), 7);
        assert_eq!(truncate_left(cjk, 6), "…クト");
        assert_eq!(display_width(&truncate_left(cjk, 6)), 5);

        let mixed = "/Users/cafe\u{0301}/日本語";
        for width in 0..=display_width(mixed) {
            let truncated = truncate_left(mixed, width);
            assert!(
                display_width(&truncated) <= width,
                "width {width} overflowed: {truncated:?}"
            );
            assert!(
                !truncated.starts_with("…\u{0301}"),
                "combining mark leaked onto ellipsis at width {width}: {truncated:?}"
            );
        }
    }
}
