//! The terminal's inline-image protocol: capability detection, sequence encoding, and the
//! placements one frame reports.
//!
//! Detection reads environment variables only. Asking the terminal itself (a device-status or
//! graphics probe) is the accurate way, but the reply only arrives from a terminal that speaks
//! the protocol: everywhere else the read waits out its timeout before the first frame, and the
//! reply can be mistaken for typed input. Everything here therefore trusts what the terminal
//! ecosystem already exports about itself, an unrecognised terminal keeps the half-block
//! thumbnails, and [`OVERRIDE_ENV`] is the escape hatch for a terminal that reports nothing
//! useful. A runtime query can be added later behind [`ImageProtocol`] without touching the frame
//! code, which only asks whether the protocol is [`ImageProtocol::Off`].
//!
//! The encoder can send a raster thumbnail or reconstruct one from half-block colours. A
//! terminal that receives no sequence keeps the painted half-blocks.

use std::{
    borrow::Cow,
    collections::hash_map::DefaultHasher,
    env,
    hash::{Hash, Hasher},
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use ratatui::{
    layout::Rect,
    style::{Color, Style},
};

/// The environment variable that overrides detection: `kitty`, `iterm`/`iterm2`, or `off`.
pub(crate) const OVERRIDE_ENV: &str = "VANORA_IMAGE_PROTOCOL";

/// The most base64 characters one Kitty graphics chunk carries.
///
/// The Kitty protocol caps a chunk at 4096 bytes, counted over the payload after the `;`; the
/// header keys of the first chunk do not count, and a longer payload is sent as several chunks
/// whose `m` key marks whether another one follows.
pub(crate) const KITTY_CHUNK_BASE64_BYTES: usize = 4096;

/// The graphics protocol an image is drawn with, derived from the environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ImageProtocol {
    /// Draw the half-block thumbnail cells and send no graphics sequence.
    #[default]
    Off,
    /// The Kitty graphics protocol (`ESC _ G ... ESC \`).
    Kitty,
    /// iTerm2 inline images (`ESC ] 1337 ; File=... BEL`).
    Iterm2,
}

impl ImageProtocol {
    /// Detects the protocol of the running terminal from its environment variables.
    ///
    /// The rules, first match wins:
    ///
    /// | input | value | result |
    /// | --- | --- | --- |
    /// | `VANORA_IMAGE_PROTOCOL` | `kitty` | [`ImageProtocol::Kitty`] |
    /// | `VANORA_IMAGE_PROTOCOL` | `iterm`, `iterm2` | [`ImageProtocol::Iterm2`] |
    /// | `VANORA_IMAGE_PROTOCOL` | `off`, empty, or anything else | [`ImageProtocol::Off`] |
    /// | `KITTY_WINDOW_ID` | non-empty | [`ImageProtocol::Kitty`] |
    /// | `KONSOLE_VERSION` | non-empty | [`ImageProtocol::Kitty`] |
    /// | `TERM_PROGRAM` | `iTerm.app` | [`ImageProtocol::Iterm2`] |
    /// | `LC_TERMINAL` | `iTerm2` | [`ImageProtocol::Iterm2`] |
    /// | `TERM` | contains `kitty` | [`ImageProtocol::Kitty`] |
    /// | anything else | | [`ImageProtocol::Off`] |
    ///
    /// An override that names no known protocol turns images off instead of falling through to
    /// detection: it is the variable a user sets to silence the sequences, so a typo must not
    /// re-enable them.
    pub(crate) fn detect() -> Self {
        Self::detect_with(|variable| env::var(variable).ok())
    }

    /// The detection rules of [`ImageProtocol::detect`], reading the environment through
    /// `variable` so the table is testable without touching the process environment.
    pub(crate) fn detect_with(variable: impl Fn(&str) -> Option<String>) -> Self {
        let value = |name: &str| variable(name).unwrap_or_default();
        if let Some(override_value) = variable(OVERRIDE_ENV) {
            return match override_value.trim().to_ascii_lowercase().as_str() {
                "kitty" => Self::Kitty,
                "iterm" | "iterm2" => Self::Iterm2,
                _ => Self::Off,
            };
        }
        if !value("KITTY_WINDOW_ID").trim().is_empty()
            || !value("KONSOLE_VERSION").trim().is_empty()
        {
            return Self::Kitty;
        }
        let term_program = value("TERM_PROGRAM");
        if term_program.eq_ignore_ascii_case("iTerm.app") {
            return Self::Iterm2;
        }
        if value("LC_TERMINAL").eq_ignore_ascii_case("iTerm2") {
            return Self::Iterm2;
        }
        if value("TERM").to_ascii_lowercase().contains("kitty") {
            return Self::Kitty;
        }
        Self::Off
    }

    /// Whether the terminal takes graphics sequences at all.
    pub(crate) fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

/// One cell of an image preview: the pixel the half-block paints over it and the pixel below it.
///
/// The preview renders two thumbnail pixel rows per terminal row, so the upper pixel is the
/// foreground of the cell and the lower one its background. The last row of an odd-height
/// thumbnail has no lower pixel and leaves the background to the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PreviewCell {
    top: [u8; 3],
    bottom: Option<[u8; 3]>,
}

/// The pixels a half-block cell paints, when its style carries them.
pub(crate) fn preview_cell(style: &Style) -> Option<PreviewCell> {
    let top = rgb(style.fg)?;
    let bottom = match style.bg {
        Some(Color::Rgb(red, green, blue)) => Some([red, green, blue]),
        Some(Color::Reset) | None => None,
        Some(_) => return None,
    };
    Some(PreviewCell { top, bottom })
}

fn rgb(color: Option<Color>) -> Option<[u8; 3]> {
    match color {
        Some(Color::Rgb(red, green, blue)) => Some([red, green, blue]),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ImagePixels {
    /// One entry for each painted half-block, in row-major order.
    Cells(Vec<PreviewCell>),
    Png(Arc<[u8]>),
}

/// One image preview a frame painted and the screen rectangle it occupies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImagePlacement {
    /// The screen cells the thumbnail occupies, which is the rectangle the image fills.
    pub(crate) area: Rect,
    pub(crate) pixels: ImagePixels,
}

impl ImagePlacement {
    /// An identity for the thumbnail at its current size, even if its position changes.
    fn digest(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.area.width.hash(&mut hasher);
        self.area.height.hash(&mut hasher);
        self.pixels.hash(&mut hasher);
        hasher.finish()
    }

    /// Encode half-blocks at two pixels per terminal row or reuse the PNG from a raster thumbnail.
    pub(crate) fn png(&self) -> Cow<'_, [u8]> {
        let cells = match &self.pixels {
            ImagePixels::Cells(cells) => cells,
            ImagePixels::Png(png) => return Cow::Borrowed(png),
        };
        let columns = usize::from(self.area.width).max(1);
        let rows = usize::from(self.area.height).max(1);
        let last_row_has_bottom =
            ((rows - 1) * columns..rows * columns).any(|index| cells[index].bottom.is_some());
        let height = rows * 2 - usize::from(!last_row_has_bottom);
        let mut rgba = vec![0u8; columns * height * 4];
        for row in 0..rows {
            for column in 0..columns {
                let cell = cells[row * columns + column];
                let top = (row * 2) * columns + column;
                rgba[top * 4..top * 4 + 3].copy_from_slice(&cell.top);
                rgba[top * 4 + 3] = u8::MAX;
                if let Some(bottom) = cell.bottom {
                    let pixel = (row * 2 + 1) * columns + column;
                    if pixel < columns * height {
                        rgba[pixel * 4..pixel * 4 + 3].copy_from_slice(&bottom);
                        rgba[pixel * 4 + 3] = u8::MAX;
                    }
                }
            }
        }
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(
                &rgba,
                columns as u32,
                height as u32,
                ExtendedColorType::Rgba8,
            )
            .expect("a PNG written into memory cannot fail");
        Cow::Owned(png)
    }
}

/// The image one frame placed, so the next frame can tell what it has to rewrite.
struct PlacedImage {
    digest: u64,
    area: Rect,
    image_id: u32,
}

/// Keeps the terminal's images in step with the placements each frame reports.
///
/// A preview whose cells and rectangle did not change keeps the image the previous frame placed:
/// the frame's diff repaints none of its cells, so the terminal still shows it. A preview that
/// moved (scrolled, resized, re-wrapped) and one that disappeared are deleted first, which is
/// what keeps stale images from surviving a scroll; the Kitty protocol draws images independent
/// of the cells, so only an explicit delete removes them.
pub(crate) struct ImagePainter {
    protocol: ImageProtocol,
    placed: Vec<PlacedImage>,
    next_image_id: u32,
}

impl ImagePainter {
    pub(crate) fn new(protocol: ImageProtocol) -> Self {
        Self {
            protocol,
            placed: Vec::new(),
            next_image_id: 1,
        }
    }

    /// Forgets the placements without sending anything, for when the terminal dropped them with
    /// the alternate screen (suspend, external editor); the next frame places every image again.
    pub(crate) fn forget(&mut self) {
        self.placed.clear();
    }

    /// The bytes that put `placements` over the frame that was just drawn.
    pub(crate) fn frame(&mut self, placements: &[ImagePlacement]) -> Vec<u8> {
        if !self.protocol.is_enabled() {
            self.placed.clear();
            return Vec::new();
        }
        let previous = std::mem::take(&mut self.placed);
        let mut kept = vec![false; previous.len()];
        let mut placed = Vec::with_capacity(placements.len());
        let mut bytes = Vec::new();
        for placement in placements {
            let digest = placement.digest();
            let mut unchanged_id = None;
            let mut moved = None;
            for (index, image) in previous.iter().enumerate() {
                if kept[index] || image.digest != digest {
                    continue;
                }
                if image.area == placement.area {
                    kept[index] = true;
                    unchanged_id = Some(image.image_id);
                    break;
                }
                moved = moved.or(Some(index));
            }
            if let Some(image_id) = unchanged_id {
                placed.push(PlacedImage {
                    digest,
                    area: placement.area,
                    image_id,
                });
                continue;
            }
            let image_id = match moved {
                Some(index) => {
                    kept[index] = true;
                    // The copy at the rows this frame no longer covers goes away first.
                    bytes.extend(
                        delete_sequence(self.protocol, previous[index].image_id)
                            .unwrap_or_default(),
                    );
                    previous[index].image_id
                }
                None => self.next_image_id(),
            };
            bytes.extend(place_sequence(
                self.protocol,
                image_id,
                placement.area,
                &placement.png(),
            ));
            placed.push(PlacedImage {
                digest,
                area: placement.area,
                image_id,
            });
        }
        for (index, image) in previous.iter().enumerate() {
            if kept[index] {
                continue;
            }
            if let Some(sequence) = delete_sequence(self.protocol, image.image_id) {
                bytes.extend(sequence);
            }
        }
        self.placed = placed;
        bytes
    }

    fn next_image_id(&mut self) -> u32 {
        let image_id = self.next_image_id;
        self.next_image_id = self.next_image_id.wrapping_add(1).max(1);
        image_id
    }
}

fn place_sequence(protocol: ImageProtocol, image_id: u32, area: Rect, png: &[u8]) -> Vec<u8> {
    match protocol {
        ImageProtocol::Off => Vec::new(),
        ImageProtocol::Kitty => kitty_sequence(image_id, area, png),
        ImageProtocol::Iterm2 => iterm2_sequence(area, png),
    }
}

/// The Kitty transmission that displays `png` over `area`.
///
/// `a=T` transmits and displays in one step, `f=100` marks the payload as a PNG file and `q=2`
/// suppresses every reply: an answer would land in the key reader, which never asks for one. The
/// cursor is saved, moved to the rectangle, and restored, so the escape sequences leave no trace
/// in the cell cursor ratatui tracks.
fn kitty_sequence(image_id: u32, area: Rect, png: &[u8]) -> Vec<u8> {
    let payload = STANDARD.encode(png);
    let mut bytes = Vec::with_capacity(payload.len() + 128);
    bytes.extend_from_slice(b"\x1b7");
    bytes.extend_from_slice(cursor_to(area).as_bytes());
    let chunk_count = payload.len().div_ceil(KITTY_CHUNK_BASE64_BYTES).max(1);
    for index in 0..chunk_count {
        let start = (index * KITTY_CHUNK_BASE64_BYTES).min(payload.len());
        let end = (start + KITTY_CHUNK_BASE64_BYTES).min(payload.len());
        let chunk = &payload[start..end];
        let more = usize::from(index + 1 < chunk_count);
        let header = if index == 0 {
            format!(
                "f=100,a=T,C=1,q=2,i={image_id},c={},r={},m={more}",
                area.width.max(1),
                area.height.max(1)
            )
        } else {
            format!("m={more}")
        };
        bytes.extend_from_slice(b"\x1b_G");
        bytes.extend_from_slice(header.as_bytes());
        bytes.push(b';');
        bytes.extend_from_slice(chunk.as_bytes());
        bytes.extend_from_slice(b"\x1b\\");
    }
    bytes.extend_from_slice(b"\x1b8");
    bytes
}

/// The iTerm2 inline-image sequence for `png` over `area`.
///
/// `width`/`height` are cell counts, `preserveAspectRatio` keeps the pixels square in a rectangle
/// measured in cells, and `size` is the length of the file the payload decodes to.
fn iterm2_sequence(area: Rect, png: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(png.len() * 4 / 3 + 128);
    bytes.extend_from_slice(b"\x1b7");
    bytes.extend_from_slice(cursor_to(area).as_bytes());
    bytes.extend_from_slice(
        format!(
            "\x1b]1337;File=inline=1;width={};height={};preserveAspectRatio=1;size={}:",
            area.width.max(1),
            area.height.max(1),
            png.len()
        )
        .as_bytes(),
    );
    bytes.extend_from_slice(STANDARD.encode(png).as_bytes());
    bytes.push(0x07);
    bytes.extend_from_slice(b"\x1b8");
    bytes
}

/// The sequence that removes one placed image, when the protocol has one.
///
/// Kitty draws an image independently of the cells below it, so a scrolled image has to be
/// deleted by id. iTerm2 attaches the image to the cells it was written over and removes it when
/// they are repainted, which every frame does before placing again.
fn delete_sequence(protocol: ImageProtocol, image_id: u32) -> Option<Vec<u8>> {
    match protocol {
        ImageProtocol::Kitty => Some(format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\").into_bytes()),
        ImageProtocol::Off | ImageProtocol::Iterm2 => None,
    }
}

/// The cursor address of the top-left cell of `area`, as a 1-based CSI sequence.
fn cursor_to(area: Rect) -> String {
    format!(
        "\x1b[{};{}H",
        area.y.saturating_add(1),
        area.x.saturating_add(1)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 40x10 RGBA PNG: a colour gradient whose alpha varies, so the thumbnail rows carry
    /// distinct foreground and background colours.
    const PREVIEW_PNG: &[u8] = include_bytes!("../tests/fixtures/preview.png");

    /// One detection case: a label, the environment it reads, and the protocol it must report.
    type Case = (
        &'static str,
        Vec<(&'static str, &'static str)>,
        ImageProtocol,
    );

    fn environment(variables: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let variables = variables
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<Vec<_>>();
        move |name| {
            variables
                .iter()
                .find(|(variable, _)| variable == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn detection_reads_only_the_terminal_environment() {
        let cases: &[Case] = &[
            ("bare environment", vec![], ImageProtocol::Off),
            (
                "an ordinary xterm reports nothing",
                vec![
                    ("TERM", "xterm-256color"),
                    ("TERM_PROGRAM", "Apple_Terminal"),
                ],
                ImageProtocol::Off,
            ),
            (
                "kitty exports its window id",
                vec![("TERM", "xterm-kitty"), ("KITTY_WINDOW_ID", "1")],
                ImageProtocol::Kitty,
            ),
            (
                "the window id alone is enough",
                vec![("KITTY_WINDOW_ID", "3")],
                ImageProtocol::Kitty,
            ),
            (
                "Konsole supports the Kitty graphics protocol",
                vec![("KONSOLE_VERSION", "240802")],
                ImageProtocol::Kitty,
            ),
            (
                "TERM names the kitty protocol",
                vec![("TERM", "xterm-kitty")],
                ImageProtocol::Kitty,
            ),
            (
                "iTerm2 reports its program",
                vec![("TERM_PROGRAM", "iTerm.app")],
                ImageProtocol::Iterm2,
            ),
            (
                "iTerm2 shell integration reports itself",
                vec![("LC_TERMINAL", "iTerm2")],
                ImageProtocol::Iterm2,
            ),
            (
                "an empty variable is not a report",
                vec![("KITTY_WINDOW_ID", " "), ("TERM", "xterm")],
                ImageProtocol::Off,
            ),
        ];
        for (case, variables, expected) in cases {
            assert_eq!(
                ImageProtocol::detect_with(environment(variables)),
                *expected,
                "{case}"
            );
        }
    }

    #[test]
    fn the_override_wins_over_detection() {
        let cases: &[Case] = &[
            (
                "kitty in an iTerm2 environment",
                vec![
                    ("TERM_PROGRAM", "iTerm.app"),
                    (OVERRIDE_ENV, "kitty"),
                    ("KITTY_WINDOW_ID", "1"),
                ],
                ImageProtocol::Kitty,
            ),
            (
                "iTerm2 under a kitty TERM",
                vec![("TERM", "xterm-kitty"), (OVERRIDE_ENV, "iterm2")],
                ImageProtocol::Iterm2,
            ),
            (
                "iterm is the same protocol",
                vec![("TERM", "xterm-kitty"), (OVERRIDE_ENV, "iterm")],
                ImageProtocol::Iterm2,
            ),
            (
                "off silences a capable terminal",
                vec![("TERM", "xterm-kitty"), (OVERRIDE_ENV, "off")],
                ImageProtocol::Off,
            ),
            (
                "an unknown override keeps the thumbnails",
                vec![("TERM", "xterm-kitty"), (OVERRIDE_ENV, "sixel")],
                ImageProtocol::Off,
            ),
            (
                "an empty override keeps the thumbnails",
                vec![("TERM", "xterm-kitty"), (OVERRIDE_ENV, "")],
                ImageProtocol::Off,
            ),
            (
                "the value is trimmed and case-folded",
                vec![(OVERRIDE_ENV, "  KITTY ")],
                ImageProtocol::Kitty,
            ),
        ];
        for (case, variables, expected) in cases {
            assert_eq!(
                ImageProtocol::detect_with(environment(variables)),
                *expected,
                "{case}"
            );
        }
    }

    #[test]
    fn kitty_writes_the_small_fixture_as_one_chunk() {
        let area = Rect::new(3, 5, 6, 3);
        let sequence =
            String::from_utf8(place_sequence(ImageProtocol::Kitty, 7, area, PREVIEW_PNG))
                .expect("the kitty sequence is text");

        assert_eq!(
            sequence,
            format!(
                "\x1b7\x1b[6;4H\x1b_Gf=100,a=T,C=1,q=2,i=7,c=6,r=3,m=0;{}\x1b\\\x1b8",
                STANDARD.encode(PREVIEW_PNG)
            )
        );
    }

    #[test]
    fn kitty_chunks_a_payload_over_the_limit() {
        // A payload whose base64 text is two full chunks plus one short chunk.
        let payload = vec![0xABu8; KITTY_CHUNK_BASE64_BYTES * 2];
        let area = Rect::new(0, 0, 4, 2);
        let sequence =
            String::from_utf8(place_sequence(ImageProtocol::Kitty, 1, area, &payload)).unwrap();

        let encoded = STANDARD.encode(&payload);
        let chunks = encoded
            .as_bytes()
            .chunks(KITTY_CHUNK_BASE64_BYTES)
            .map(str::from_utf8)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(chunks.len(), 3, "three chunks: {}", chunks.len());
        assert!(
            chunks[..chunks.len() - 1]
                .iter()
                .all(|chunk| chunk.len() == KITTY_CHUNK_BASE64_BYTES)
        );

        let expected = format!(
            "\x1b7\x1b[1;1H\
             \x1b_Gf=100,a=T,C=1,q=2,i=1,c=4,r=2,m=1;{}\x1b\\\
             \x1b_Gm=1;{}\x1b\\\
             \x1b_Gm=0;{}\x1b\\\
             \x1b8",
            chunks[0], chunks[1], chunks[2]
        );
        assert_eq!(sequence, expected);
        // Every chunk after the first carries only its more flag, so the payloads join back into
        // the base64 text the first chunk announced.
        let payloads = sequence
            .split("\x1b_G")
            .skip(1)
            .map(|frame| frame.split_once(';').expect("a chunk carries a payload").1)
            .map(|payload| payload.split_once("\x1b\\").expect("a chunk ends in ST").0)
            .collect::<String>();
        assert_eq!(payloads, encoded);
    }

    #[test]
    fn iterm2_writes_the_small_fixture_inline() {
        let area = Rect::new(0, 2, 6, 3);
        let sequence =
            String::from_utf8(place_sequence(ImageProtocol::Iterm2, 1, area, PREVIEW_PNG))
                .expect("the iTerm2 sequence is text");

        assert_eq!(
            sequence,
            format!(
                "\x1b7\x1b[3;1H\x1b]1337;File=inline=1;width=6;height=3;preserveAspectRatio=1;size={}:{}\x07\x1b8",
                PREVIEW_PNG.len(),
                STANDARD.encode(PREVIEW_PNG)
            )
        );
    }

    #[test]
    fn the_thumbnails_of_an_off_terminal_send_nothing() {
        let area = Rect::new(0, 0, 6, 3);
        assert!(place_sequence(ImageProtocol::Off, 1, area, PREVIEW_PNG).is_empty());
        assert_eq!(delete_sequence(ImageProtocol::Off, 1), None);
        assert_eq!(delete_sequence(ImageProtocol::Iterm2, 1), None);
        assert_eq!(
            delete_sequence(ImageProtocol::Kitty, 1).map(String::from_utf8),
            Some(Ok("\x1b_Ga=d,d=I,i=1,q=2\x1b\\".to_owned()))
        );
    }

    fn placement(area: Rect, cells: Vec<PreviewCell>) -> ImagePlacement {
        ImagePlacement {
            area,
            pixels: ImagePixels::Cells(cells),
        }
    }

    fn thumbnail(row: u8) -> ImagePlacement {
        placement(
            Rect::new(2, 4, 2, 1),
            vec![
                PreviewCell {
                    top: [row, 0, 0],
                    bottom: Some([0, row, 0]),
                },
                PreviewCell {
                    top: [0, 0, row],
                    bottom: Some([row, row, row]),
                },
            ],
        )
    }

    #[test]
    fn a_steady_frame_writes_no_sequence() {
        let mut painter = ImagePainter::new(ImageProtocol::Kitty);
        let image = thumbnail(1);

        let first = painter.frame(std::slice::from_ref(&image));
        assert!(!first.is_empty(), "the first frame places the image");
        assert_eq!(
            painter.frame(std::slice::from_ref(&image)),
            Vec::<u8>::new(),
            "unchanged cells keep the image the frame before placed"
        );
    }

    #[test]
    fn a_scrolled_image_is_deleted_and_placed_again() {
        let mut painter = ImagePainter::new(ImageProtocol::Kitty);
        let image = thumbnail(1);
        painter.frame(std::slice::from_ref(&image));
        let mut moved = image.clone();
        moved.area.y = 3;

        let sequence = String::from_utf8(painter.frame(std::slice::from_ref(&moved))).unwrap();

        assert!(
            sequence.starts_with("\x1b_Ga=d,d=I,i=1,q=2\x1b\\"),
            "the placement at the old rows is deleted first: {sequence:?}"
        );
        assert!(sequence.contains("\x1b[4;3H"), "the image moves up a row");
        assert!(sequence.contains("i=1,c=2,r=1"));
    }

    #[test]
    fn an_image_that_left_the_screen_is_deleted() {
        let mut painter = ImagePainter::new(ImageProtocol::Kitty);
        painter.frame([thumbnail(1), thumbnail(2)].as_slice());

        let sequence = String::from_utf8(painter.frame([thumbnail(2)].as_slice())).unwrap();

        assert_eq!(sequence, "\x1b_Ga=d,d=I,i=1,q=2\x1b\\");
        assert_eq!(
            painter.frame(&[]),
            "\x1b_Ga=d,d=I,i=2,q=2\x1b\\".as_bytes(),
            "the last image is deleted with the one before it"
        );
    }

    #[test]
    fn forgetting_places_every_image_again_without_deleting() {
        let mut painter = ImagePainter::new(ImageProtocol::Kitty);
        let image = thumbnail(1);
        painter.frame(std::slice::from_ref(&image));

        painter.forget();
        let sequence = String::from_utf8(painter.frame(std::slice::from_ref(&image))).unwrap();

        assert!(!sequence.contains("a=d"), "the terminal dropped the image");
        assert!(sequence.contains("a=T"));
    }

    #[test]
    fn an_off_terminal_never_writes_a_sequence() {
        let mut painter = ImagePainter::new(ImageProtocol::Off);

        assert!(painter.frame([thumbnail(1)].as_slice()).is_empty());
        assert!(painter.frame(&[]).is_empty());
    }

    #[test]
    fn the_placed_png_rebuilds_the_pixels_the_cells_painted() {
        let image = placement(
            Rect::new(0, 0, 2, 2),
            vec![
                PreviewCell {
                    top: [1, 2, 3],
                    bottom: Some([4, 5, 6]),
                },
                PreviewCell {
                    top: [7, 8, 9],
                    bottom: Some([10, 11, 12]),
                },
                PreviewCell {
                    top: [13, 14, 15],
                    bottom: None,
                },
                PreviewCell {
                    top: [16, 17, 18],
                    bottom: None,
                },
            ],
        );

        let png = image.png();
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("the placement encodes a readable PNG")
            .to_rgba8();

        assert_eq!(
            decoded.dimensions(),
            (2, 3),
            "the odd bottom row is dropped"
        );
        assert_eq!(decoded.get_pixel(0, 0).0, [1, 2, 3, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [7, 8, 9, 255]);
        assert_eq!(decoded.get_pixel(0, 1).0, [4, 5, 6, 255]);
        assert_eq!(decoded.get_pixel(0, 2).0, [13, 14, 15, 255]);
    }

    #[test]
    fn preview_cells_carry_the_half_block_colours() {
        let cell = Style::new().fg(Color::Rgb(1, 2, 3)).bg(Color::Rgb(4, 5, 6));
        assert_eq!(
            preview_cell(&cell),
            Some(PreviewCell {
                top: [1, 2, 3],
                bottom: Some([4, 5, 6]),
            })
        );
        let last_row = Style::new().fg(Color::Rgb(1, 2, 3)).bg(Color::Reset);
        assert_eq!(
            preview_cell(&last_row),
            Some(PreviewCell {
                top: [1, 2, 3],
                bottom: None,
            })
        );
        assert_eq!(
            preview_cell(&Style::new().fg(Color::Rgb(1, 2, 3))).and_then(|cell| cell.bottom),
            None
        );
        assert_eq!(preview_cell(&Style::new().fg(Color::Red)), None);
    }
}
