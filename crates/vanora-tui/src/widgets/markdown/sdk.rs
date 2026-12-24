//! Vanora's presentation and rendering extensions for Teahouse Markdown.

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use vanora_tui_sdk::markdown::{
    FenceRenderer, MarkdownExtensions, MarkdownOptions, MarkdownRenderer, MarkdownStyle,
    MarkdownText, ParagraphSegment, RowMapping, StatefulRows, TableStyle,
};

use super::{
    CODE_BLOCK_CLOSE, CODE_BLOCK_RAIL, code, code_block_opening, code_rail_indent, latex,
    lovely_mermaid,
};
use crate::{
    display_width, preferences, theme,
    widgets::{mermaid, text},
};

pub(crate) use vanora_tui_sdk::markdown::MarkdownState as MarkdownLayout;

/// Distinguish parsed prose from literal HTML before handing rows to the transcript.
/// This bit is removed before the rows leave the Markdown adapter.
const PROSE_TAG: Modifier = Modifier::REVERSED;

struct Presentation {
    palette: MarkdownStyle,
    indent: String,
    syntax: vanora_tui_sdk::markdown::code::CodeStyle,
    mermaid: bool,
    hyperlinks: bool,
    thinking: bool,
    workspace_root: Option<PathBuf>,
}

impl Presentation {
    fn new(thinking: bool) -> Self {
        Self {
            palette: MarkdownStyle {
                text: theme::fg("text"),
                heading: theme::fg("mdHeading"),
                emphasis: Style::default(),
                strong: Style::default(),
                strike: Style::default(),
                code: theme::fg("mdCode"),
                quote: theme::fg("mdQuote").add_modifier(Modifier::ITALIC),
                marker: theme::fg("mdListBullet"),
                quote_marker: theme::fg("mdQuoteBorder"),
                table_border: theme::fg("mdCodeBlockBorder"),
                table_header: theme::fg("text").add_modifier(Modifier::BOLD),
                link: theme::fg("mdLink").add_modifier(Modifier::UNDERLINED),
                link_url: theme::fg("mdLinkUrl"),
                rule: theme::fg("mdHr"),
            },
            indent: preferences::markdown_code_block_indent(),
            syntax: code::code_style(),
            mermaid: preferences::markdown_mermaid() != preferences::MarkdownMermaidMode::Off,
            hyperlinks: crate::terminal_supports_hyperlinks(),
            thinking,
            workspace_root: None,
        }
    }

    fn renderer(&self) -> MarkdownRenderer<'_> {
        MarkdownRenderer {
            style: &self.palette,
            options: MarkdownOptions {
                hyperlinks: self.hyperlinks,
                table: TableStyle::Box,
                wrap: false,
                quote_rail: true,
                quote_wrap: true,
                block_spacing: true,
                source_bullets: true,
                list_indent: Some(4),
                heading_marker_min: 3,
                show_link_destination: true,
                image_source: true,
                static_page: true,
                ..MarkdownOptions::default()
            },
            fences: self,
            extensions: self,
        }
    }
}

impl FenceRenderer for Presentation {
    fn can_replace(&self, language: &str) -> bool {
        self.mermaid && language == "mermaid"
    }

    fn render(&self, _: &str, source: &[&str], width: usize) -> Option<Vec<Line<'static>>> {
        let source = source.join("\n");
        let width = width.saturating_sub(display_width(&self.indent));
        let mut lines =
            lovely_mermaid::render(&source, width).or_else(|| mermaid::render(&source, width))?;
        for row in &mut lines {
            row.spans.insert(0, Span::raw(self.indent.clone()));
        }
        Some(lines)
    }

    fn open(&self, language: &str) -> Option<Line<'static>> {
        Some(Line::styled(
            code_block_opening(language),
            text::frame_decoration(self.palette.table_border),
        ))
    }

    fn close(&self) -> Option<Line<'static>> {
        Some(Line::styled(
            CODE_BLOCK_CLOSE,
            text::frame_decoration(self.palette.table_border),
        ))
    }

    fn code_with_state(
        &self,
        language: &str,
        line: &str,
        in_block_comment: &mut bool,
    ) -> Option<Line<'static>> {
        let rail = format!("{CODE_BLOCK_RAIL}{}", code_rail_indent(&self.indent));
        let mut spans = vec![Span::styled(
            rail,
            text::decoration(self.palette.table_border),
        )];
        spans.extend(vanora_tui_sdk::markdown::code::highlight_code_line(
            line,
            language,
            in_block_comment,
            &self.syntax,
        ));
        Some(Line::from(spans))
    }
}

impl MarkdownExtensions for Presentation {
    fn separate_decoration_spans(&self) -> bool {
        true
    }

    fn math(&self, source: &str, display: bool) -> Option<String> {
        latex::render_latex(source, display)
    }

    fn paragraph_segments<'a>(
        &self,
        line: &'a str,
        complete: bool,
    ) -> Option<Vec<ParagraphSegment<'a>>> {
        if !self.thinking {
            return None;
        }
        Some(
            joined_thinking_titles(line, !complete)?
                .into_iter()
                .map(|text| ParagraphSegment {
                    text,
                    modifiers: Modifier::BOLD,
                })
                .collect(),
        )
    }

    fn resolve_link(&self, href: &str) -> Option<String> {
        resolve_markdown_file_link(href, self.workspace_root.as_deref())
    }
}

/// Resolves an existing local absolute or workspace-relative file link (with optional `#L...`
/// fragment or `:line[:col]` suffix) into a `file://` URL.
fn resolve_markdown_file_link(href: &str, workspace_root: Option<&Path>) -> Option<String> {
    if href.is_empty()
        || href.len() > 4096
        || href.starts_with('#')
        || href.starts_with("//")
        || href.starts_with(r"\\")
        || href.chars().any(char::is_control)
    {
        return None;
    }
    let (raw_path, fragment) = match href.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment)),
        None => (href, None),
    };
    if raw_path.is_empty() {
        return None;
    }
    if let Some((prefix, rest)) = raw_path.split_once(':') {
        let is_drive = prefix.len() == 1 && prefix.bytes().all(|b| b.is_ascii_alphabetic());
        let is_line_suffix = is_line_col_suffix(rest);
        if !is_drive && !is_line_suffix && !prefix.contains(['/', '\\']) && prefix.len() > 1 {
            return None;
        }
    }
    let candidate = existing_local_path(raw_path, workspace_root).or_else(|| {
        let stripped = strip_line_col_suffix(raw_path)?;
        existing_local_path(stripped, workspace_root)
    })?;
    let mut url = crate::widgets::tool_card::file_url(&candidate.to_string_lossy(), None)?;
    if let Some(fragment) = fragment
        && !fragment.is_empty()
        && !fragment
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        url.push('#');
        url.push_str(fragment);
    }
    Some(url)
}

fn is_line_col_suffix(value: &str) -> bool {
    let mut parts = value.split(':');
    let Some(line) = parts.next() else {
        return false;
    };
    if line.is_empty() || !line.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(column) => {
            !column.is_empty()
                && column.bytes().all(|b| b.is_ascii_digit())
                && parts.next().is_none()
        }
    }
}

fn strip_line_col_suffix(path: &str) -> Option<&str> {
    let (head, tail) = path.rsplit_once(':')?;
    if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
        if let Some((inner_head, inner_tail)) = head.rsplit_once(':')
            && !inner_tail.is_empty()
            && inner_tail.bytes().all(|b| b.is_ascii_digit())
        {
            return (!inner_head.is_empty()).then_some(inner_head);
        }
        return (!head.is_empty()).then_some(head);
    }
    None
}

fn existing_local_path(raw_path: &str, workspace_root: Option<&Path>) -> Option<PathBuf> {
    let path = Path::new(raw_path);
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next()
        && !matches!(
            prefix.kind(),
            std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
        )
    {
        return None;
    }
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else if !path.has_root() {
        workspace_root?.join(path)
    } else {
        return None;
    };
    resolved.exists().then_some(resolved)
}

/// The prepared segment and its resolved application inputs.
pub(crate) struct MarkdownSource<'a> {
    text: &'a MarkdownText<'a>,
    presentation: Presentation,
    locate_images: bool,
}

// A source borrows its resolved settings for one parse. The caller creates
// these settings once before preparing its cuts, preserving the initial state.
impl<'a> MarkdownSource<'a> {
    pub(crate) fn new(text: &'a MarkdownText<'a>, thinking: bool) -> Self {
        Self {
            text,
            presentation: Presentation::new(thinking),
            locate_images: false,
        }
    }

    pub(crate) fn locate_images(mut self) -> Self {
        self.presentation.palette.text = self.presentation.palette.text.remove_modifier(PROSE_TAG);
        self.locate_images = true;
        self
    }

    pub(crate) fn with_workspace_root(mut self, workspace_root: Option<&Path>) -> Self {
        self.presentation.workspace_root = workspace_root.map(Path::to_path_buf);
        self
    }

    pub(crate) fn prepare<'b>(&'b self, state: &mut MarkdownLayout) -> Prepared<'b> {
        Prepared {
            source: vanora_tui_sdk::markdown::MarkdownSource::new(
                self.text,
                state,
                self.presentation.renderer(),
            ),
            hyperlinks: self.presentation.hyperlinks,
            locate_images: self.locate_images,
        }
    }
}

pub(crate) struct Prepared<'a> {
    source: vanora_tui_sdk::markdown::MarkdownSource<'a>,
    hyperlinks: bool,
    locate_images: bool,
}

pub(crate) struct MarkdownRows {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) mappings: Vec<RowMapping>,
    pub(crate) links: Vec<vanora_tui_sdk::markdown::Link>,
    pub(crate) image_sources: Vec<(usize, Range<usize>)>,
    pub(crate) used_lines: Option<usize>,
    pub(crate) ends_with_newline: bool,
}

impl Prepared<'_> {
    pub(crate) fn byte_at_line(&self, line: usize) -> usize {
        self.source.byte_at_line(line)
    }

    pub(crate) fn definitions_changed(&self) -> bool {
        self.source.definitions_changed()
    }

    pub(crate) fn render(
        &self,
        line: usize,
        layout: &mut MarkdownLayout,
        width: usize,
        cut: bool,
    ) -> MarkdownRows {
        let chunk = self.source.render(line, layout, width, cut);
        let mut rendered = chunk.rendered;
        let mappings = std::mem::take(&mut rendered.mappings);
        let mut image_sources = Vec::new();
        for (index, (row, mapping)) in rendered.lines.iter_mut().zip(&mappings).enumerate() {
            if self.locate_images {
                let source = &rendered.rows[index];
                if !source.literal
                    && !source.wrapped
                    && row.spans.first().is_some_and(|span| {
                        span.content.starts_with('!') && span.style.sub_modifier.contains(PROSE_TAG)
                    })
                {
                    image_sources.push((index, source.source.clone()));
                }
                for span in &mut row.spans {
                    span.style.sub_modifier.remove(PROSE_TAG);
                }
            }
            text::mark_markdown_copy(row, mapping);
        }
        let (lines, links) = if self.hyperlinks {
            (rendered.into_protocol_lines(), Vec::new())
        } else {
            (rendered.lines, rendered.links)
        };
        MarkdownRows {
            lines,
            mappings,
            links,
            image_sources,
            used_lines: chunk.used_lines,
            ends_with_newline: chunk.ends_with_newline,
        }
    }
}

pub(crate) fn markdown_lines(text: &str, state: &mut MarkdownLayout, width: usize) -> StatefulRows {
    let presentation = Presentation::new(false);
    let rows = presentation
        .renderer()
        .render_rows(text, width, state, false);
    if presentation.hyperlinks {
        rows.into_protocol_rows()
    } else {
        rows
    }
}

pub(crate) fn close_layout(
    lines: &mut Vec<Line<'static>>,
    state: &MarkdownLayout,
    ends_with_newline: bool,
) {
    if let Some(row) = state.close_open_fence(&Presentation::new(false)) {
        if !ends_with_newline {
            lines.push(Line::default());
        }
        lines.push(row);
    }
}

/// Some GPT summaries join standalone bold titles without a paragraph break. Recognize a
/// whole line of such titles so ordinary emphasis, literal stars and code keep their meaning.
fn joined_thinking_titles(mut line: &str, open_line: bool) -> Option<Vec<&str>> {
    if !line.starts_with("**") || !line.contains("****") {
        return None;
    }
    let mut titles = Vec::new();
    while let Some(close) = vanora_tui_sdk::markdown::find_markdown_closing_delimiter(line, 0, "**")
    {
        let title = &line[2..close];
        // The inline parser closes on the last pair of a four-star run. The first pair
        // closes this title and the last pair opens the next one.
        let Some(title) = title.strip_suffix("**") else {
            titles.push(title);
            return (titles.len() > 1 && close + 2 == line.len()).then_some(titles);
        };
        if title.is_empty()
            || title.ends_with('*')
            || title.ends_with(char::is_whitespace)
            || vanora_tui_sdk::markdown::is_escaped_markdown_position(line, close - 2)
        {
            return None;
        }
        titles.push(title);
        line = &line[close..];
    }
    // While deltas arrive, the second title's opener can precede its text and closer.
    let partial = &line[2..];
    if open_line && !titles.is_empty() && !partial.starts_with(char::is_whitespace) {
        titles.push(partial);
        return Some(titles);
    }
    None
}
