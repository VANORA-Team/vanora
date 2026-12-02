//! Image previews in the transcript and prompt image loading.

use super::*;

/// The thumbnail rows of an image tool result: a header row and one row of half-block cells per
/// two pixel rows, each cell carrying the colours of the pixels it covers on its own span.
#[cfg_attr(not(test), allow(dead_code))] // Read by the frozen image-preview oracle.
pub(crate) fn render_image_preview(image: &Value) -> Vec<Line<'static>> {
    render_image_preview_with_width(image, TOOL_IMAGE_THUMBNAIL_WIDTH)
}

pub(crate) fn render_image_preview_with_width(
    image: &Value,
    width_cells: u32,
) -> Vec<Line<'static>> {
    render_image_preview_with_bounds(image, width_cells, TOOL_IMAGE_THUMBNAIL_HEIGHT)
}

pub(crate) fn render_image_preview_with_bounds(
    image: &Value,
    width_cells: u32,
    height_pixels: u32,
) -> Vec<Line<'static>> {
    let Some(mime_type) = image
        .get("mimeType")
        .or_else(|| image.get("mime_type"))
        .and_then(Value::as_str)
    else {
        return vec![plain_row("[Image preview unavailable: missing MIME type.]")];
    };
    let safe_mime_type = sanitize_single_line(mime_type);
    let Some(format) = tool_image_format(mime_type) else {
        return preview_notice(format!(
            "[Image preview unavailable: unsupported {safe_mime_type} format.]"
        ));
    };
    let Some(encoded) = image.get("data").and_then(Value::as_str) else {
        return preview_notice(format!(
            "[Image preview unavailable: invalid {safe_mime_type} data.]"
        ));
    };
    if encoded.len() > MAX_IMAGE_BASE64_BYTES {
        return preview_notice(format!(
            "[Image preview skipped: {safe_mime_type} payload is too large.]"
        ));
    }
    let Ok(bytes) = STANDARD.decode(encoded) else {
        return preview_notice(format!(
            "[Image preview unavailable: invalid {safe_mime_type} data.]"
        ));
    };
    let Some(decoded) = decode_image_preview(&bytes, format) else {
        return preview_notice(format!(
            "[Image preview unavailable: could not decode {safe_mime_type}.]"
        ));
    };
    let (source_width, source_height) = decoded.dimensions();
    let thumbnail = decoded.thumbnail(width_cells.max(1), height_pixels.max(1));
    let mut lines = vec![plain_row(format!(
        "Image preview · {safe_mime_type} · {source_width}×{source_height}"
    ))];
    lines.extend(thumbnail_rows(&thumbnail, preview_background_rgb()));
    // The builder closed every row with a reset and a newline, which opens a last empty row.
    lines.push(text::line(Vec::new()));
    lines
}

fn decode_image_preview(bytes: &[u8], format: ImageFormat) -> Option<image::DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODED_BYTES);
    reader.limits(limits);
    reader.decode().ok()
}

fn thumbnail_rows(thumbnail: &image::DynamicImage, background: [u8; 3]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for y in (0..thumbnail.height()).step_by(2) {
        let mut spans = Vec::with_capacity(thumbnail.width() as usize);
        for x in 0..thumbnail.width() {
            let top = blend_preview_pixel_on(thumbnail.get_pixel(x, y).0, background);
            let bottom = (y + 1 < thumbnail.height())
                .then(|| blend_preview_pixel_on(thumbnail.get_pixel(x, y + 1).0, background));
            let mut style = Style::new().fg(Color::Rgb(top[0], top[1], top[2]));
            if let Some(bottom) = bottom {
                style = style.bg(Color::Rgb(bottom[0], bottom[1], bottom[2]));
            }
            spans.push(text::span(style, "▀"));
        }
        lines.push(text::line(spans));
    }
    lines
}

/// Draft thumbnails are decoded once per attachment and re-rendered when the active theme's
/// background changes, even while the editor is redrawn for typing or streaming output.
#[derive(Default)]
pub(crate) struct PromptImagePreviews {
    background: Option<[u8; 3]>,
    images: Vec<RawImageContent>,
    thumbnails: Vec<Option<PromptImageThumbnail>>,
}

pub(crate) struct PromptImageThumbnail {
    pub(crate) rows: Vec<Line<'static>>,
    pub(crate) png: Arc<[u8]>,
}

impl PromptImageThumbnail {
    fn from_image(image: &RawImageContent, background: [u8; 3]) -> Option<Self> {
        let format = tool_image_format(image.mime_type())?;
        let decoded = decode_image_preview(image.as_bytes(), format)?;
        let raster = decoded.resize(96, 96, image::imageops::FilterType::Triangle);
        let mut png = Cursor::new(Vec::new());
        raster.write_to(&mut png, ImageFormat::Png).ok()?;
        Some(Self {
            rows: thumbnail_rows(&raster.thumbnail(6, 6), background),
            png: png.into_inner().into(),
        })
    }
}

impl PromptImagePreviews {
    pub(crate) fn for_images(
        &mut self,
        images: &[RawImageContent],
    ) -> &[Option<PromptImageThumbnail>] {
        self.for_images_on(images, preview_background_rgb())
    }

    fn for_images_on(
        &mut self,
        images: &[RawImageContent],
        background: [u8; 3],
    ) -> &[Option<PromptImageThumbnail>] {
        if self.background != Some(background) {
            self.images.clear();
            self.thumbnails.clear();
            self.background = Some(background);
        }
        let common = self
            .images
            .iter()
            .zip(images)
            .take_while(|(a, b)| a == b)
            .count();
        self.images.truncate(common);
        self.thumbnails.truncate(common);
        for image in &images[common..] {
            self.thumbnails
                .push(PromptImageThumbnail::from_image(image, background));
            self.images.push(image.clone());
        }
        &self.thumbnails
    }
}

/// A one-row preview notice followed by the empty row the builder's trailing newline painted.
fn preview_notice(message: String) -> Vec<Line<'static>> {
    vec![plain_row(message), text::line(Vec::new())]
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
    let mut reader = File::open(path)
        .with_context(|| format!("open {}", path.display()))?
        .take((MAX_PROMPT_IMAGE_RAW_BYTES as u64).saturating_add(1));
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    if bytes.len() > MAX_PROMPT_IMAGE_RAW_BYTES {
        bail!(
            "image file exceeds the {} MiB attachment limit",
            MAX_PROMPT_IMAGE_RAW_BYTES / (1024 * 1024)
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

/// Active theme surface color used to composite transparent image pixels so line art and icons
/// remain legible on both dark and light themes.
pub(crate) fn preview_background_rgb() -> [u8; 3] {
    theme::color("toolPendingBg")
        .or_else(|| theme::color("userMessageBg"))
        .and_then(color_to_rgb)
        .unwrap_or_else(|| {
            if theme::color("text")
                .and_then(color_to_rgb)
                .is_some_and(is_dark_rgb)
            {
                [240, 240, 240]
            } else {
                [20, 20, 20]
            }
        })
}

fn color_to_rgb(color: Color) -> Option<[u8; 3]> {
    match color {
        Color::Rgb(red, green, blue) => Some([red, green, blue]),
        Color::Indexed(index) => Some(xterm_index_to_rgb(index)),
        _ => None,
    }
}

fn xterm_index_to_rgb(index: u8) -> [u8; 3] {
    const ANSI: [[u8; 3]; 16] = [
        [0, 0, 0],
        [128, 0, 0],
        [0, 128, 0],
        [128, 128, 0],
        [0, 0, 128],
        [128, 0, 128],
        [0, 128, 128],
        [192, 192, 192],
        [128, 128, 128],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [0, 0, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    match index {
        0..=15 => ANSI[usize::from(index)],
        16..=231 => {
            const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let offset = usize::from(index - 16);
            [CUBE[offset / 36], CUBE[(offset / 6) % 6], CUBE[offset % 6]]
        }
        232..=255 => {
            let level = 8 + (index - 232) * 10;
            [level, level, level]
        }
    }
}

fn is_dark_rgb([red, green, blue]: [u8; 3]) -> bool {
    (0.2126 * f64::from(red) + 0.7152 * f64::from(green) + 0.0722 * f64::from(blue)) / 255.0 < 0.5
}

#[cfg_attr(not(test), allow(dead_code))] // Read by the frozen image-preview oracle.
pub(crate) fn blend_preview_pixel(pixel: [u8; 4]) -> [u8; 3] {
    blend_preview_pixel_on(pixel, preview_background_rgb())
}

pub(crate) fn blend_preview_pixel_on(
    [red, green, blue, alpha]: [u8; 4],
    background: [u8; 3],
) -> [u8; 3] {
    let alpha = u32::from(alpha);
    let blend = |channel: u8, bg: u8| {
        ((u32::from(channel) * alpha + u32::from(bg) * (255 - alpha) + 127) / 255) as u8
    };
    [
        blend(red, background[0]),
        blend(green, background[1]),
        blend(blue, background[2]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transparent_png() -> Vec<u8> {
        use image::ImageEncoder;
        let buffer = image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 0]));
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(buffer.as_raw(), 4, 4, image::ExtendedColorType::Rgba8)
            .expect("encode test png");
        bytes
    }

    #[test]
    fn transparent_pixels_blend_against_the_supplied_background_and_invalidate_cache() {
        let dark_bg = [38, 36, 48];
        let light_bg = [232, 232, 238];

        // Transparent pixels inherit the active background, while opaque black strokes stay black.
        assert_eq!(blend_preview_pixel_on([0, 0, 0, 0], dark_bg), dark_bg);
        assert_eq!(blend_preview_pixel_on([0, 0, 0, 0], light_bg), light_bg);
        assert_eq!(blend_preview_pixel_on([0, 0, 0, 255], light_bg), [0, 0, 0]);

        let raw =
            RawImageContent::from_image_bytes(&transparent_png()).expect("decode transparent png");
        let images = [raw];
        let mut cache = PromptImagePreviews::default();

        let dark_bg_cell = cache.for_images_on(&images, dark_bg)[0]
            .as_ref()
            .expect("dark thumbnail")
            .rows[0]
            .spans[0]
            .style
            .fg;
        assert_eq!(
            dark_bg_cell,
            Some(Color::Rgb(dark_bg[0], dark_bg[1], dark_bg[2]))
        );

        let light_bg_cell = cache.for_images_on(&images, light_bg)[0]
            .as_ref()
            .expect("light thumbnail")
            .rows[0]
            .spans[0]
            .style
            .fg;
        assert_eq!(
            light_bg_cell,
            Some(Color::Rgb(light_bg[0], light_bg[1], light_bg[2])),
            "switching background RGB must invalidate and re-blend cached prompt thumbnails"
        );
    }
}
