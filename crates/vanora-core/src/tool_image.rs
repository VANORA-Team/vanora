//! Image sniffing and inline-image preparation for the built-in `read` tool.

use std::io::Cursor;

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder,
    imageops::FilterType, metadata::Orientation,
};

pub(crate) const IMAGE_TYPE_SNIFF_BYTES: usize = 4_100;
const MAX_IMAGE_WIDTH: u32 = 2_000;
const MAX_IMAGE_HEIGHT: u32 = 2_000;
const MAX_BASE64_IMAGE_BYTES: usize = 9 * 1024 * 1024 / 2;
const MAX_DECODED_IMAGE_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) struct ProcessedImage {
    pub data: String,
    pub mime_type: String,
    pub hints: Vec<String>,
}

/// Detect the raster formats supported by Pi's `read` tool from file bytes.
pub(crate) fn detect_supported_image_mime_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return (bytes.get(3) != Some(&0xf7)).then_some("image/jpeg");
    }

    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return (is_png(bytes) && !is_animated_png(bytes)).then_some("image/png");
    }

    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }

    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(&b"WEBP"[..]) {
        return Some("image/webp");
    }

    if bytes.starts_with(b"BM") && is_bmp(bytes) {
        return Some("image/bmp");
    }

    None
}

/// Decode, resize, and encode an image to Pi's default inline provider limits.
pub(crate) fn process_image(bytes: &[u8], mime_type: &str) -> Result<ProcessedImage> {
    let format = match mime_type {
        "image/jpeg" => ImageFormat::Jpeg,
        "image/png" => ImageFormat::Png,
        "image/gif" => ImageFormat::Gif,
        "image/webp" => ImageFormat::WebP,
        "image/bmp" => ImageFormat::Bmp,
        _ => anyhow::bail!("unsupported image MIME type {mime_type:?}"),
    };

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(100_000);
    limits.max_image_height = Some(100_000);
    limits.max_alloc = Some(MAX_DECODED_IMAGE_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().context("create image decoder")?;
    let orientation = match mime_type {
        "image/jpeg" => decoder.orientation().unwrap_or(Orientation::NoTransforms),
        "image/webp" => decoder
            .exif_metadata()
            .ok()
            .flatten()
            .and_then(|exif| {
                let tiff = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif.as_slice());
                Orientation::from_exif_chunk(tiff)
            })
            .unwrap_or(Orientation::NoTransforms),
        _ => Orientation::NoTransforms,
    };
    let mut decoded = DynamicImage::from_decoder(decoder).context("decode image")?;
    // Pi applies EXIF orientation before calculating resize dimensions and encoding a resized
    // image. Preserve the original bytes when they already fit, but orient decoded pixels before
    // any re-encoding so a resize does not bake in the camera's unrotated pixel layout.
    decoded.apply_orientation(orientation);
    let original_width = decoded.width();
    let original_height = decoded.height();

    let original_base64_size = base64_len(bytes.len());
    if mime_type != "image/bmp"
        && original_width <= MAX_IMAGE_WIDTH
        && original_height <= MAX_IMAGE_HEIGHT
        && original_base64_size < MAX_BASE64_IMAGE_BYTES
    {
        return Ok(ProcessedImage {
            data: STANDARD.encode(bytes),
            mime_type: mime_type.to_owned(),
            hints: Vec::new(),
        });
    }

    let mut hints = Vec::new();
    if mime_type == "image/bmp" {
        hints.push("[Image converted from image/bmp to image/png.]".to_owned());
    }

    let scale = (MAX_IMAGE_WIDTH as f64 / original_width as f64)
        .min(MAX_IMAGE_HEIGHT as f64 / original_height as f64)
        .min(1.0);
    let mut width = ((original_width as f64 * scale).round() as u32).max(1);
    let mut height = ((original_height as f64 * scale).round() as u32).max(1);

    loop {
        let resized = decoded.resize_exact(width, height, FilterType::Lanczos3);
        let png = encode_png(&resized).context("encode resized image as PNG")?;
        let mut candidates = Vec::new();
        if !decoded.color().has_alpha() {
            let jpeg = encode_jpeg(&resized, 80).context("encode resized image as JPEG")?;
            if base64_len(jpeg.len()) < base64_len(png.len()) {
                candidates.push(("image/jpeg", jpeg));
                candidates.push(("image/png", png));
            } else {
                candidates.push(("image/png", png));
                candidates.push(("image/jpeg", jpeg));
            }
            for quality in [85, 70, 55, 40] {
                candidates.push((
                    "image/jpeg",
                    encode_jpeg(&resized, quality).context("encode resized image as JPEG")?,
                ));
            }
        } else {
            candidates.push(("image/png", png));
        }

        if let Some((mime_type, encoded)) = candidates
            .into_iter()
            .find(|(_, encoded)| base64_len(encoded.len()) < MAX_BASE64_IMAGE_BYTES)
        {
            if width != original_width || height != original_height {
                hints.push(format!(
                    "[Image resized from {original_width}x{original_height} to {width}x{height}.]"
                ));
            }
            return Ok(ProcessedImage {
                data: STANDARD.encode(encoded),
                mime_type: mime_type.to_owned(),
                hints,
            });
        }

        if width == 1 && height == 1 {
            anyhow::bail!("image could not be resized below the inline payload limit");
        }
        width = if width == 1 {
            1
        } else {
            (width * 3 / 4).max(1)
        };
        height = if height == 1 {
            1
        } else {
            (height * 3 / 4).max(1)
        };
    }
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>> {
    let mut output = Cursor::new(Vec::new());
    image.write_to(&mut output, ImageFormat::Png)?;
    Ok(output.into_inner())
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let mut output = Cursor::new(Vec::new());
    JpegEncoder::new_with_quality(&mut output, quality).encode_image(&image.to_rgb8())?;
    Ok(output.into_inner())
}

fn base64_len(byte_len: usize) -> usize {
    byte_len.div_ceil(3) * 4
}

fn is_png(bytes: &[u8]) -> bool {
    bytes.len() >= 16
        && read_u32_be(bytes, 8) == Some(13)
        && bytes.get(12..16) == Some(&b"IHDR"[..])
}

fn is_animated_png(bytes: &[u8]) -> bool {
    let mut offset = 8usize;
    while offset.checked_add(8).is_some_and(|end| end <= bytes.len()) {
        let Some(length) = read_u32_be(bytes, offset).map(|length| length as usize) else {
            return false;
        };
        let Some(chunk_type_end) = offset.checked_add(8) else {
            return false;
        };
        let Some(next_offset) = chunk_type_end
            .checked_add(length)
            .and_then(|end| end.checked_add(4))
        else {
            return false;
        };
        let chunk_type = bytes.get(offset + 4..chunk_type_end);
        if chunk_type == Some(&b"acTL"[..]) {
            return true;
        }
        if chunk_type == Some(&b"IDAT"[..]) {
            return false;
        }
        if next_offset <= offset || next_offset > bytes.len() {
            return false;
        }
        offset = next_offset;
    }
    false
}

fn is_bmp(bytes: &[u8]) -> bool {
    if bytes.len() < 26 {
        return false;
    }
    let Some(declared_size) = read_u32_le(bytes, 2) else {
        return false;
    };
    let Some(pixel_offset) = read_u32_le(bytes, 10) else {
        return false;
    };
    let Some(header_size) = read_u32_le(bytes, 14) else {
        return false;
    };
    let Some(minimum_pixel_offset) = 14u32.checked_add(header_size) else {
        return false;
    };

    !(declared_size != 0 && declared_size < 26)
        && pixel_offset >= minimum_pixel_offset
        && !(declared_size != 0 && pixel_offset >= declared_size)
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}
