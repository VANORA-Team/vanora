//! A compact Sixel (DECSIXEL) encoder for terminal image previews.
//!
//! Sixel draws pixels rather than cells: the terminal paints the image at the cursor and it
//! occupies as many cells as its pixel size covers on the terminal's cell grid. The caller
//! therefore encodes the raster at the exact pixel box the frame reserved for it.
//!
//! The encoder quantizes to a fixed 6×6×6 colour cube (216 registers), skips fully transparent
//! pixels, and run-length encodes each colour's six-pixel band, which keeps small thumbnails
//! compact without a separate quantizer.

use image::RgbaImage;

/// Levels per channel in the quantizing colour cube.
const CUBE_LEVELS: u8 = 6;
/// Colour registers in the cube: `CUBE_LEVELS` cubed.
const CUBE_COLORS: usize = 216;
/// The percentage step between two cube levels (100 / 5).
const CUBE_STEP_PERCENT: u8 = 20;

/// Encode `png` resized to `width` × `height` pixels as a Sixel DCS sequence.
///
/// The sequence starts with `ESC P 0 ; 1 ; 0 q` (transparent background) and ends with `ESC \`.
/// Pixels whose alpha is zero are left unpainted, so the terminal background shows through them.
/// Returns `None` when the PNG cannot be decoded.
pub(crate) fn encode(png: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let decoded = image::load_from_memory(png).ok()?.to_rgba8();
    let width = width.max(1);
    let height = height.max(1);
    let resized = image::imageops::resize(
        &decoded,
        width,
        height,
        image::imageops::FilterType::Triangle,
    );
    Some(encode_rgba(&resized))
}

fn encode_rgba(image: &RgbaImage) -> Vec<u8> {
    let (width, height) = image.dimensions();
    let mut indices = Vec::with_capacity((width * height) as usize);
    let mut used = [false; CUBE_COLORS];
    for pixel in image.pixels() {
        let index = quantize(pixel.0);
        if let Some(index) = index {
            used[usize::from(index)] = true;
        }
        indices.push(index);
    }

    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"\x1bP0;1;0q");
    for index in 0..CUBE_COLORS as u8 {
        if !used[usize::from(index)] {
            continue;
        }
        let red = index / 36;
        let green = (index / 6) % CUBE_LEVELS;
        let blue = index % CUBE_LEVELS;
        bytes.extend_from_slice(
            format!(
                "#{index};2;{};{};{}",
                red * CUBE_STEP_PERCENT,
                green * CUBE_STEP_PERCENT,
                blue * CUBE_STEP_PERCENT
            )
            .as_bytes(),
        );
    }

    let bands = height.div_ceil(6);
    for band in 0..bands {
        let top = band * 6;
        let mut first_color = true;
        for color in 0..CUBE_COLORS as u8 {
            if !used[usize::from(color)] {
                continue;
            }
            let mut row = Vec::with_capacity(width as usize);
            for x in 0..width {
                let mut bits = 0u8;
                for offset in 0..6 {
                    let y = top + offset;
                    if y >= height {
                        break;
                    }
                    if indices[(y * width + x) as usize] == Some(color) {
                        bits |= 1 << offset;
                    }
                }
                row.push(if bits == 0 { b'?' } else { b'?' + bits });
            }
            while row.last() == Some(&b'?') {
                row.pop();
            }
            if row.is_empty() {
                continue;
            }
            if !first_color {
                bytes.push(b'$');
            }
            first_color = false;
            bytes.extend_from_slice(format!("#{color}").as_bytes());
            write_run_length(&mut bytes, &row);
        }
        if band + 1 < bands {
            bytes.push(b'-');
        }
    }
    bytes.extend_from_slice(b"\x1b\\");
    bytes
}

/// The cube register for one RGBA pixel, or `None` when it is fully transparent.
fn quantize(pixel: [u8; 4]) -> Option<u8> {
    if pixel[3] == 0 {
        return None;
    }
    let level = |channel: u8| -> u8 {
        ((u16::from(channel) * u16::from(CUBE_LEVELS - 1) + 127) / 255) as u8
    };
    Some(level(pixel[0]) * 36 + level(pixel[1]) * 6 + level(pixel[2]))
}

/// Sixel run-length encoding: a run of four or more identical characters becomes `!<count><char>`.
fn write_run_length(bytes: &mut Vec<u8>, row: &[u8]) {
    let mut index = 0;
    while index < row.len() {
        let character = row[index];
        let mut run = 1;
        while index + run < row.len() && row[index + run] == character && run < 255 {
            run += 1;
        }
        if run >= 4 {
            bytes.push(b'!');
            bytes.extend_from_slice(run.to_string().as_bytes());
            bytes.push(character);
        } else {
            bytes.extend(std::iter::repeat_n(character, run));
        }
        index += run;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgba(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> RgbaImage {
        let mut image = RgbaImage::new(width, height);
        for (x, y, out) in image.enumerate_pixels_mut() {
            *out = image::Rgba(pixel(x, y));
        }
        image
    }

    #[test]
    fn a_transparent_pixel_is_left_unpainted() {
        let image = rgba(2, 1, |x, _| {
            if x == 0 {
                [255, 0, 0, 0]
            } else {
                [255, 0, 0, 255]
            }
        });
        let bytes = encode_rgba(&image);
        let text = String::from_utf8(bytes).expect("sixel is ASCII");
        assert!(text.starts_with("\x1bP0;1;0q"), "{text:?}");
        assert!(text.ends_with("\x1b\\"), "{text:?}");
        assert!(
            text.contains("#180;2;100;0;0"),
            "the red register: {text:?}"
        );
        // Column 0 is '?' (empty), column 1 is '@' (one pixel in the first row).
        assert!(text.contains("#180?@"), "{text:?}");
    }

    #[test]
    fn a_solid_band_runs_are_length_encoded() {
        let image = rgba(8, 6, |_, _| [0, 255, 0, 255]);
        let text = String::from_utf8(encode_rgba(&image)).expect("sixel is ASCII");
        assert!(text.contains("#30;2;0;100;0"), "{text:?}");
        assert!(
            text.contains("#30!8~"),
            "eight columns with all six rows painted: {text:?}"
        );
        assert_eq!(
            text.matches('-').count(),
            0,
            "one band has no band separator"
        );
    }

    #[test]
    fn every_band_is_six_pixels_and_separated() {
        let image = rgba(1, 13, |_, _| [0, 0, 255, 255]);
        let text = String::from_utf8(encode_rgba(&image)).expect("sixel is ASCII");
        assert_eq!(
            text.matches('-').count(),
            2,
            "13 rows take three bands: {text:?}"
        );
        assert_eq!(
            text.matches("#5").count(),
            4,
            "one definition and three band uses"
        );
    }

    #[test]
    fn an_empty_image_is_still_a_complete_sequence() {
        let image = rgba(2, 2, |_, _| [0, 0, 0, 0]);
        let text = String::from_utf8(encode_rgba(&image)).expect("sixel is ASCII");
        assert_eq!(text, "\x1bP0;1;0q\x1b\\");
    }
}
