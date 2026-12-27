//! Image previews in the transcript and prompt image loading.

use super::*;

/// Preserve enough pixels for a terminal-sized preview and bound the retained PNGs.
const MAX_RASTER_EDGE: u32 = 1024;
const MAX_RASTER_BYTES: usize = 4 * 1024 * 1024;
const MAX_PREVIEW_ROWS: u16 = 9;

/// Span metadata follows the same convention as other transcript decorations. It marks an
/// empty span before the reserved image columns and survives the card and message framing.
const IMAGE_ROW_TAG: Modifier = Modifier::CROSSED_OUT;

#[derive(Clone)]
pub(crate) struct ImagePreview {
    label: String,
    image: Option<PreviewImage>,
}

#[derive(Clone)]
struct PreviewImage {
    raster_index: usize,
    dimensions: (u32, u32),
    width_cells: u16,
}

impl ImagePreview {
    pub(crate) fn notice(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            image: None,
        }
    }

    pub(crate) fn from_block(
        image: &Value,
        width_cells: u32,
        rasters: &mut Vec<Arc<ImageRaster>>,
    ) -> Self {
        let Some(mime_type) = image
            .get("mimeType")
            .or_else(|| image.get("mime_type"))
            .and_then(Value::as_str)
        else {
            return Self::notice("[Image preview unavailable: missing MIME type.]");
        };
        let safe_mime_type = sanitize_single_line(mime_type);
        let Some(format) = tool_image_format(mime_type) else {
            return Self::notice(format!(
                "[Image preview unavailable: unsupported {safe_mime_type} format.]"
            ));
        };
        let invalid_data = || {
            Self::notice(format!(
                "[Image preview unavailable: invalid {safe_mime_type} data.]"
            ))
        };
        let Some(encoded) = image.get("data").and_then(Value::as_str) else {
            return invalid_data();
        };
        if encoded.len() > TranscriptSizeLimits::configured().image_base64_bytes {
            return Self::notice(format!(
                "[Image preview skipped: {safe_mime_type} payload is too large.]"
            ));
        }
        let Ok(bytes) = STANDARD.decode(encoded) else {
            return invalid_data();
        };
        let Some(decoded) = decode_image_preview(&bytes, format) else {
            return Self::notice(format!(
                "[Image preview unavailable: could not decode {safe_mime_type}.]"
            ));
        };
        let dimensions = decoded.dimensions();
        let (width, height) = dimensions;
        let mut preview = Self::notice(format!("Image · {width}×{height}"));
        if let Some(raster) = prepare_preview_raster(bytes, format, decoded) {
            preview.image = Some(PreviewImage {
                raster_index: rasters.len(),
                dimensions,
                width_cells: width_cells.clamp(1, 200) as u16,
            });
            rasters.push(raster);
        }
        preview
    }

    pub(crate) fn remap_raster(&mut self, offset: usize, kept: usize) {
        if let Some(mut image) = self.image.take()
            && image.raster_index < kept
        {
            image.raster_index += offset;
            self.image = Some(image);
        }
    }

    pub(crate) fn rows(
        &self,
        width: usize,
        cell_size: Option<ImageCellSize>,
    ) -> Vec<Line<'static>> {
        let mut lines = vec![self.label_row()];
        if let (Some(cell_size), Some(image)) = (cell_size, &self.image) {
            let max_columns = width.min(usize::from(image.width_cells)) as u16;
            lines.extend(raster_rows(
                image.raster_index,
                image.dimensions,
                max_columns,
                cell_size,
            ));
        }
        lines.push(Line::default());
        lines
    }

    /// The preview's heading: a compact image label in the transcript's own colors, or the
    /// notice's text in the muted color every other notice uses.
    fn label_row(&self) -> Line<'static> {
        let Some(image) = &self.image else {
            return text::line(vec![text::span(theme::fg("muted"), self.label.clone())]);
        };
        let (width, height) = image.dimensions;
        text::line(vec![
            text::span(theme::fg("accent"), "🖼 "),
            text::span(theme::fg("text"), "Image"),
            text::span(theme::fg("muted"), format!(" · {width}×{height}")),
        ])
    }
}

pub(super) fn raster_rows(
    index: usize,
    dimensions: (u32, u32),
    max_columns: u16,
    cell_size: ImageCellSize,
) -> impl Iterator<Item = Line<'static>> {
    let (columns, rows) = cell_size.fit(dimensions, max_columns, MAX_PREVIEW_ROWS);
    let blank = " ".repeat(usize::from(columns));
    (0..rows).map(move |row| {
        let marker = Style::new().remove_modifier(IMAGE_ROW_TAG).fg(Color::Rgb(
            index as u8,
            row as u8,
            rows as u8,
        ));
        text::line(vec![
            Span::styled("", marker),
            text::span(text::frame_decoration(Style::new()), blank.clone()),
        ])
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImagePreviewRow {
    pub(crate) raster_index: usize,
    pub(crate) offset: usize,
    pub(crate) rows: usize,
    pub(crate) column: usize,
    pub(crate) columns: usize,
}

/// Read the position of an image row after its surrounding card or message has been framed.
pub(crate) fn image_preview_row(line: &Line<'_>) -> Option<ImagePreviewRow> {
    for (span_index, [marker, blank]) in line.spans.array_windows().enumerate() {
        if marker.content.is_empty()
            && marker.style.sub_modifier.contains(IMAGE_ROW_TAG)
            && let Some(Color::Rgb(index, offset, rows)) = marker.style.fg
        {
            return Some(ImagePreviewRow {
                raster_index: usize::from(index),
                offset: usize::from(offset),
                rows: usize::from(rows),
                column: line.spans[..span_index]
                    .iter()
                    .map(|span| display_width(&span.content))
                    .sum(),
                columns: blank.content.len(),
            });
        }
    }
    None
}

fn encode_preview_raster(decoded: image::DynamicImage, edge: u32) -> Option<Arc<ImageRaster>> {
    let decoded = if decoded.width().max(decoded.height()) > edge {
        decoded.resize(edge, edge, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let mut png = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(decoded.into_rgba8())
        .write_to(&mut png, ImageFormat::Png)
        .ok()?;
    Some(ImageRaster::new(png.into_inner()))
}

pub(super) fn prepare_preview_raster(
    bytes: Vec<u8>,
    format: ImageFormat,
    decoded: image::DynamicImage,
) -> Option<Arc<ImageRaster>> {
    if format == ImageFormat::Png
        && decoded.width().max(decoded.height()) <= MAX_RASTER_EDGE
        && bytes.len() <= MAX_RASTER_BYTES
    {
        Some(ImageRaster::new(bytes))
    } else {
        encode_preview_raster(decoded, MAX_RASTER_EDGE)
    }
}

pub(super) fn decode_image_preview(
    bytes: &[u8],
    format: ImageFormat,
) -> Option<image::DynamicImage> {
    let limits_config = TranscriptSizeLimits::configured();
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(limits_config.image_dimension);
    limits.max_image_height = Some(limits_config.image_dimension);
    limits.max_alloc = Some(limits_config.image_decoded_bytes);
    reader.limits(limits);
    reader.decode().ok()
}

/// Draft attachments keep their prepared PNG across editor redraws.
#[derive(Default)]
pub(crate) struct PromptImagePreviews {
    images: Vec<RawImageContent>,
    thumbnails: Vec<Option<PromptImageThumbnail>>,
}

pub(crate) struct PromptImageThumbnail {
    pub(crate) dimensions: (u32, u32),
    pub(crate) raster: Arc<ImageRaster>,
}

impl PromptImageThumbnail {
    fn from_image(image: &RawImageContent) -> Option<Self> {
        let format = tool_image_format(image.mime_type())?;
        let decoded = decode_image_preview(image.as_bytes(), format)?;
        Some(Self {
            dimensions: decoded.dimensions(),
            raster: encode_preview_raster(decoded, 96)?,
        })
    }
}

impl PromptImagePreviews {
    pub(crate) fn for_images(
        &mut self,
        images: &[RawImageContent],
    ) -> &[Option<PromptImageThumbnail>] {
        let common = self
            .images
            .iter()
            .zip(images)
            .take_while(|(a, b)| a == b)
            .count();
        self.images.truncate(common);
        self.thumbnails.truncate(common);
        for image in &images[common..] {
            self.images.push(image.clone());
            self.thumbnails
                .push(PromptImageThumbnail::from_image(image));
        }
        &self.thumbnails
    }
}

pub(crate) fn tool_image_format(mime_type: &str) -> Option<ImageFormat> {
    match mime_type {
        "image/bmp" => Some(ImageFormat::Bmp),
        "image/gif" => Some(ImageFormat::Gif),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/png" => Some(ImageFormat::Png),
        "image/webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}

pub(crate) fn load_prompt_image(argument: &str) -> Result<(RawImageContent, String, usize)> {
    let path_text = unquote_image_path(argument.trim());
    if path_text.is_empty() {
        bail!("provide a file path");
    }
    let path = PathBuf::from(path_text);
    let bytes = read_prompt_image_file(&path)?;
    let image = RawImageContent::from_image_bytes(&bytes).context("read image attachment")?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(sanitize_single_line)
        .unwrap_or_else(|| "image".to_owned());
    Ok((image, name, bytes.len()))
}

pub(crate) fn read_prompt_image_file(path: &Path) -> Result<Vec<u8>> {
    let raw_limit = max_prompt_image_raw_bytes();
    let mut reader = File::open(path)
        .with_context(|| format!("open {}", path.display()))?
        .take((raw_limit as u64).saturating_add(1));
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    if bytes.len() > raw_limit {
        bail!(
            "image file exceeds the {} MiB attachment limit",
            raw_limit / (1024 * 1024)
        );
    }
    if bytes.is_empty() {
        bail!("image file is empty");
    }
    Ok(bytes)
}

/// Some terminals and file managers paste a copied image's file address.
pub(crate) fn pasted_image_path(text: &str) -> Option<PathBuf> {
    let text = unquote_image_path(text.trim());
    if text.contains(['\r', '\n', '\0']) {
        return None;
    }
    let path = if text.starts_with("file://") {
        let url = url::Url::parse(text).ok()?;
        url.to_file_path().ok()?
    } else {
        PathBuf::from(text)
    };
    if !path.is_absolute() {
        return None;
    }
    let format = ImageFormat::from_path(&path).ok()?;
    (matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
    ) && path.is_file())
    .then_some(path)
}

fn unquote_image_path(path: &str) -> &str {
    if path.len() >= 2 {
        let (first, last) = (path.as_bytes()[0], path.as_bytes()[path.len() - 1]);
        if matches!((first, last), (b'"', b'"') | (b'\'', b'\'')) {
            return &path[1..path.len() - 1];
        }
    }
    path
}
