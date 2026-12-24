//! Local file previews for Markdown in the conversation.

use std::ops::Range;

use crate::widgets::markdown::sdk::MarkdownRows;
use indexmap::IndexMap;
use vanora_tui_sdk::markdown::{RowMapping, is_escaped_markdown_position};

use super::{
    image_preview::{decode_image_preview, prepare_preview_raster, raster_rows},
    *,
};

// Inline attachments and tool results use the first indices in the image row markers.
const FIRST_MARKDOWN_RASTER: usize = MAX_TRANSCRIPT_IMAGE_PREVIEWS;

#[derive(Default)]
pub(super) struct MarkdownImageRasters(IndexMap<PathBuf, MarkdownRaster>);

struct MarkdownRaster {
    dimensions: (u32, u32),
    raster: Arc<ImageRaster>,
}

impl MarkdownRaster {
    fn load(path: &Path) -> Option<Self> {
        // Check the format and file type before opening a path from transcript text.
        let format = tool_image_format(ImageFormat::from_path(path).ok()?.to_mime_type())?;
        let metadata = path.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > max_prompt_image_raw_bytes() as u64 {
            return None;
        }
        let bytes = read_prompt_image_file(path).ok()?;
        let decoded = decode_image_preview(&bytes, format)?;
        Some(Self {
            dimensions: decoded.dimensions(),
            raster: prepare_preview_raster(bytes, format, decoded)?,
        })
    }
}

impl MarkdownImageRasters {
    fn preview(&mut self, path: PathBuf) -> Option<(usize, (u32, u32))> {
        if let Some((index, _, preview)) = self.0.get_full(&path) {
            return Some((FIRST_MARKDOWN_RASTER + index, preview.dimensions));
        }
        if self.0.len() >= MAX_TRANSCRIPT_IMAGE_PREVIEWS {
            return None;
        }
        let preview = MarkdownRaster::load(&path)?;
        let dimensions = preview.dimensions;
        let (index, _) = self.0.insert_full(path, preview);
        Some((FIRST_MARKDOWN_RASTER + index, dimensions))
    }

    pub(super) fn clear(&mut self) -> bool {
        let changed = !self.0.is_empty();
        self.0.clear();
        changed
    }
}

impl Transcript {
    pub(crate) fn raster(&self, index: usize) -> Option<Arc<ImageRaster>> {
        if let Some(index) = index.checked_sub(FIRST_MARKDOWN_RASTER) {
            let images = self.markdown_image_rasters.borrow();
            let (_, image) = images.0.get_index(index)?;
            Some(Arc::clone(&image.raster))
        } else {
            self.image_rasters.get(index).cloned()
        }
    }

    pub(super) fn markdown_images<'a>(&'a self, key: &'a RenderKey) -> Option<MarkdownImages<'a>> {
        Some(MarkdownImages {
            rasters: &self.markdown_image_rasters,
            workspace: key.workspace_root.as_deref()?,
            cell_size: key.image_cell_size?,
            width_cells: key.markdown_image_width?,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct MarkdownImages<'a> {
    rasters: &'a RefCell<MarkdownImageRasters>,
    workspace: &'a Path,
    cell_size: ImageCellSize,
    width_cells: u16,
}

impl MarkdownImages<'_> {
    pub(super) fn expand(&self, rows: &mut MarkdownRows, source: &str, width: usize) {
        if rows.image_sources.is_empty() || width == 0 {
            return;
        }
        let columns = width.min(usize::from(self.width_cells)) as u16;
        let mut candidates = std::mem::take(&mut rows.image_sources)
            .into_iter()
            .peekable();
        let lines = std::mem::take(&mut rows.lines);
        let mappings = std::mem::take(&mut rows.mappings);
        let mut old_links = std::mem::take(&mut rows.links).into_iter().peekable();
        for (row, (line, mapping)) in lines.into_iter().zip(mappings).enumerate() {
            let preview = candidates
                .next_if(|(index, _)| *index == row)
                .and_then(|(_, range)| {
                    let (alt, destination) = parse_image_line(source.get(range.clone())?)?;
                    let path = local_image_path(self.workspace, destination)?;
                    let (index, dimensions) = self.rasters.borrow_mut().preview(path)?;
                    Some((
                        range.start + alt.start..range.start + alt.end,
                        index,
                        dimensions,
                    ))
                });
            if let Some((alt, index, dimensions)) = preview {
                while old_links.next_if(|link| link.row <= row).is_some() {}
                let caption_text = &source[alt.clone()];
                let (caption, mapping) = if caption_text.trim().is_empty() {
                    (
                        Line::styled("Image", text::decoration(theme::fg("muted"))),
                        RowMapping::default(),
                    )
                } else {
                    (
                        Line::styled(caption_text.to_owned(), theme::fg("text")),
                        RowMapping::plain(caption_text, alt.start),
                    )
                };
                rows.lines.push(caption);
                rows.mappings.push(mapping);
                rows.lines
                    .extend(raster_rows(index, dimensions, columns, self.cell_size));
                rows.mappings
                    .resize_with(rows.lines.len(), RowMapping::default);
            } else {
                let target_row = rows.lines.len();
                while let Some(mut link) = old_links.next_if(|link| link.row == row) {
                    link.row = target_row;
                    rows.links.push(link);
                }
                rows.lines.push(line);
                rows.mappings.push(mapping);
            }
        }
    }
}

/// A standalone inline image, with angle brackets for destinations containing spaces.
fn parse_image_line(line: &str) -> Option<(Range<usize>, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    if indent > 3 || trimmed.chars().any(char::is_control) {
        return None;
    }
    let body = trimmed.trim_end().strip_prefix("![")?;
    let mut depth = 1;
    let close = body.char_indices().find_map(|(index, ch)| {
        if matches!(ch, '[' | ']') && !is_escaped_markdown_position(body, index) {
            if ch == '[' {
                depth += 1;
            } else {
                depth -= 1;
            }
        }
        (depth == 0).then_some(index)
    })?;
    let alt_start = indent + "![".len();
    let target = body[close + 1..]
        .strip_prefix('(')?
        .strip_suffix(')')?
        .trim();
    let path = if let Some(angled) = target.strip_prefix('<') {
        let path = angled.strip_suffix('>')?;
        if path.contains(['<', '>']) {
            return None;
        }
        path
    } else {
        let mut depth = 0;
        for ch in target.chars() {
            match ch {
                '(' => depth += 1,
                ')' if depth > 0 => depth -= 1,
                ')' | '<' | '>' => return None,
                ch if ch.is_whitespace() => return None,
                _ => {}
            }
        }
        if depth != 0 {
            return None;
        }
        target
    };
    (!path.is_empty()).then_some((alt_start..alt_start + close, path))
}

fn local_image_path(workspace: &Path, destination: &str) -> Option<PathBuf> {
    let path = if destination
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
        let url = url::Url::parse(destination).ok()?;
        if url.has_host() || url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        url.to_file_path().ok()?
    } else {
        if destination.starts_with("//") || destination.starts_with(r"\\") {
            return None;
        }
        PathBuf::from(destination)
    };
    // Disk paths are local. UNC shares and device paths use other Windows prefixes.
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next()
        && !matches!(
            prefix.kind(),
            std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
        )
    {
        return None;
    }
    if path.is_absolute() {
        Some(path)
    } else if !path.has_root() && !destination.split(['/', '\\']).next()?.contains(':') {
        Some(workspace.join(path))
    } else {
        None
    }
}
