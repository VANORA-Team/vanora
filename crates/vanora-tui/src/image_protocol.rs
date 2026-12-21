//! The terminal's inline-image protocol: capability detection, sequence encoding, and the
//! placements one frame reports.
//!
//! Kitty and iTerm2 are detected from environment variables. Sixel is detected from the startup
//! query's DA1 reply (attribute 4) and needs the terminal's cell pixel size (`CSI 16 t` or the
//! window's pixel size) because Sixel draws pixels rather than cells. A terminal that reports
//! neither shows image labels, and [`OVERRIDE_ENV`] is the escape hatch for a terminal that
//! reports nothing useful. The frame code only asks whether the protocol is
//! [`ImageProtocol::Off`].

use std::{
    collections::hash_map::DefaultHasher,
    env,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ratatui::{Frame, buffer::CellDiffOption, layout::Rect};

/// The environment variable that overrides detection: `kitty`, `iterm`/`iterm2`, `sixel`, or `off`.
pub(crate) const OVERRIDE_ENV: &str = "VANORA_IMAGE_PROTOCOL";

/// What the startup query learned about the terminal's image support.
///
/// The query runs before the alternate screen and crossterm's event reader are set up, so the
/// replies cannot be confused with typed input. `cell_pixels` is the `(width, height)` of one
/// terminal cell in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TerminalImageSupport {
    pub(crate) sixel: bool,
    pub(crate) cell_pixels: Option<(u16, u16)>,
}

/// The support the startup query reported, if it ran and answered.
static TERMINAL_SUPPORT: OnceLock<TerminalImageSupport> = OnceLock::new();

/// Records the startup query's image capabilities; later calls leave the first answer in place.
pub(crate) fn record_terminal_support(support: TerminalImageSupport) {
    let _ = TERMINAL_SUPPORT.set(support);
}

fn terminal_support() -> Option<TerminalImageSupport> {
    TERMINAL_SUPPORT.get().copied()
}

/// The most base64 characters one Kitty graphics chunk carries.
///
/// The Kitty protocol caps a chunk at 4096 bytes, counted over the payload after the `;`; the
/// header keys of the first chunk do not count, and a longer payload is sent as several chunks
/// whose `m` key marks whether another one follows.
pub(crate) const KITTY_CHUNK_BASE64_BYTES: usize = 4096;

/// The graphics protocol an image is drawn with, derived from the environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ImageProtocol {
    /// Show image labels and send no graphics sequence.
    #[default]
    Off,
    /// The Kitty graphics protocol (`ESC _ G ... ESC \`).
    Kitty,
    /// iTerm2 inline images (`ESC ] 1337 ; File=... BEL`).
    Iterm2,
    /// DEC Sixel (`ESC P 0 ; 1 ; 0 q ... ESC \`).
    Sixel,
}

impl ImageProtocol {
    /// Detects the protocol of the running terminal from its environment and the startup query.
    ///
    /// The explicit override wins. Multiplexers take precedence over any inherited terminal
    /// identifiers because tmux and screen do not reliably forward the graphics sequences.
    pub(crate) fn detect() -> Self {
        Self::detect_with_support(|variable| env::var(variable).ok(), terminal_support())
    }

    /// The detection rules of [`ImageProtocol::detect`], reading the environment through
    /// `variable` so the table is testable without touching the process environment.
    #[cfg(test)]
    pub(crate) fn detect_with(variable: impl Fn(&str) -> Option<String>) -> Self {
        Self::detect_with_support(variable, None)
    }

    /// The detection rules, with the startup query's capabilities passed in so tests can cover
    /// Sixel without touching the process environment.
    pub(crate) fn detect_with_support(
        variable: impl Fn(&str) -> Option<String>,
        support: Option<TerminalImageSupport>,
    ) -> Self {
        let value = |name: &str| variable(name).unwrap_or_default();
        if let Some(override_value) = variable(OVERRIDE_ENV) {
            return match override_value.trim().to_ascii_lowercase().as_str() {
                "kitty" => Self::Kitty,
                "iterm" | "iterm2" => Self::Iterm2,
                "sixel" => Self::Sixel,
                _ => Self::Off,
            };
        }
        let term = value("TERM").to_ascii_lowercase();
        let program = value("TERM_PROGRAM").to_ascii_lowercase();
        let has_value = |name| !value(name).trim().is_empty();
        if has_value("TMUX") || term.starts_with("tmux") || term.starts_with("screen") {
            return Self::Off;
        }
        if matches!(
            program.as_str(),
            "kitty" | "ghostty" | "wezterm" | "warpterminal" | "herdr" | "rex"
        ) || (program == "orca" && value("ORCA_IMAGE_PROTOCOL").eq_ignore_ascii_case("kitty"))
            || [
                "KITTY_WINDOW_ID",
                "KONSOLE_VERSION",
                "GHOSTTY_RESOURCES_DIR",
                "WEZTERM_PANE",
                "WARP_SESSION_ID",
                "WARP_TERMINAL_SESSION_UUID",
            ]
            .into_iter()
            .any(has_value)
            || term.contains("ghostty")
        {
            return Self::Kitty;
        }
        if program == "iterm.app"
            || has_value("ITERM_SESSION_ID")
            || value("LC_TERMINAL").eq_ignore_ascii_case("iTerm2")
        {
            return Self::Iterm2;
        }
        if term.contains("kitty") {
            return Self::Kitty;
        }
        // Sixel draws pixels, so it needs a measured cell size as well as the DA1 attribute.
        if let Some(support) = support
            && support.sixel
            && support.cell_pixels.is_some()
        {
            return Self::Sixel;
        }
        Self::Off
    }

    /// Whether the terminal takes graphics sequences at all.
    pub(crate) fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

/// The pixel proportions of a terminal cell. Some terminals report only rows and columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImageCellSize {
    width: u16,
    height: u16,
}

impl Default for ImageCellSize {
    fn default() -> Self {
        Self {
            width: 1,
            height: 2,
        }
    }
}

impl ImageCellSize {
    pub(crate) fn detect() -> Self {
        if let Ok(window) = crossterm::terminal::window_size() {
            let width = window.width.checked_div(window.columns).unwrap_or(0);
            let height = window.height.checked_div(window.rows).unwrap_or(0);
            if width > 0 && height > 0 {
                return Self { width, height };
            }
        }
        if let Some((width, height)) = terminal_support().and_then(|support| support.cell_pixels) {
            return Self { width, height };
        }
        Self::default()
    }

    /// The pixel size of a rectangle of `columns` × `rows` cells.
    pub(crate) fn pixels(self, columns: u16, rows: u16) -> (u32, u32) {
        (
            u32::from(columns.max(1)) * u32::from(self.width.max(1)),
            u32::from(rows.max(1)) * u32::from(self.height.max(1)),
        )
    }

    /// Fit a raster within the available cells, rounding to a whole terminal row and column.
    pub(crate) fn fit(
        self,
        (width, height): (u32, u32),
        max_columns: u16,
        max_rows: u16,
    ) -> (u16, u16) {
        let columns_per_row =
            f64::from(width) * f64::from(self.height) / (f64::from(height) * f64::from(self.width));
        let columns = (f64::from(max_rows) * columns_per_row)
            .floor()
            .clamp(1.0, f64::from(max_columns.max(1))) as u16;
        let rows = (f64::from(columns) / columns_per_row)
            .ceil()
            .clamp(1.0, f64::from(max_rows.max(1))) as u16;
        (columns, rows)
    }
}

/// A PNG prepared once for placement. Its digest is reused during frame diffing.
#[derive(Debug)]
pub(crate) struct ImageRaster {
    pub(crate) png: Box<[u8]>,
    digest: u64,
    /// The last Sixel payload encoded from this raster, keyed by the pixel size it was drawn at.
    /// Moving or re-scrolling a preview re-emits the sequence without re-encoding the image.
    sixel: Mutex<Option<SixelPayload>>,
}

impl PartialEq for ImageRaster {
    fn eq(&self, other: &Self) -> bool {
        self.digest == other.digest && self.png == other.png
    }
}

impl Eq for ImageRaster {}

#[derive(Debug)]
struct SixelPayload {
    width: u32,
    height: u32,
    bytes: Arc<[u8]>,
}

impl ImageRaster {
    pub(crate) fn new(png: Vec<u8>) -> Arc<Self> {
        let mut hasher = DefaultHasher::new();
        png.hash(&mut hasher);
        Arc::new(Self {
            png: png.into_boxed_slice(),
            digest: hasher.finish(),
            sixel: Mutex::new(None),
        })
    }

    /// The DCS Sixel payload for this raster at `width` × `height` pixels, encoded once.
    fn sixel_payload(&self, width: u32, height: u32) -> Option<Arc<[u8]>> {
        let mut cache = self.sixel.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(payload) = cache.as_ref()
            && payload.width == width
            && payload.height == height
        {
            return Some(Arc::clone(&payload.bytes));
        }
        let bytes: Arc<[u8]> = crate::sixel::encode(&self.png, width, height)?.into();
        *cache = Some(SixelPayload {
            width,
            height,
            bytes: Arc::clone(&bytes),
        });
        Some(bytes)
    }
}

/// One raster preview and the rectangle it occupies in the frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImagePlacement {
    pub(crate) area: Rect,
    pub(crate) raster: Arc<ImageRaster>,
    /// The pixel size the rectangle covers on the terminal's cell grid; Sixel draws pixels, so
    /// it sizes the encoded image from it.
    pub(crate) pixel_size: (u32, u32),
}

impl ImagePlacement {
    /// An identity for the image at its current size, even if its position changes.
    fn digest(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.area.width.hash(&mut hasher);
        self.area.height.hash(&mut hasher);
        self.pixel_size.hash(&mut hasher);
        self.raster.digest.hash(&mut hasher);
        hasher.finish()
    }
}

/// iTerm2 and Sixel attach their images to the cells they were written over, and remove them
/// when those cells are repainted. Force out any blank cells that the ordinary text diff would
/// otherwise skip when a placement moves or disappears.
pub(crate) fn repaint_raster_cells(
    frame: &mut Frame<'_>,
    previous: &[ImagePlacement],
    next: &[ImagePlacement],
) {
    if previous.len() == next.len()
        && previous
            .iter()
            .zip(next)
            .all(|(old, new)| old.area == new.area && old.digest() == new.digest())
    {
        return;
    }
    let buffer = frame.buffer_mut();
    for placement in previous {
        let area = placement.area.intersection(buffer.area);
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                let cell = &mut buffer[(x, y)];
                if cell.symbol() == " " {
                    cell.set_diff_option(CellDiffOption::AlwaysUpdate);
                }
            }
        }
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
/// moved or disappeared is deleted explicitly under Kitty. A move within the viewport reuses
/// Kitty's stored image data. iTerm2 and Sixel repaint their cells after the old image is
/// cleared, so a changed placement is written again over the blank cells.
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
        let cells_redrawn = matches!(self.protocol, ImageProtocol::Iterm2 | ImageProtocol::Sixel)
            && (previous.len() != placements.len()
                || previous
                    .iter()
                    .zip(placements)
                    .any(|(old, new)| old.area != new.area || old.digest != new.digest()));
        let redraw_iterm2 = self.protocol == ImageProtocol::Iterm2 && cells_redrawn;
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
                if redraw_iterm2 {
                    bytes.extend(iterm2_sequence(placement.area, &placement.raster.png));
                }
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
                    previous[index].image_id
                }
                None => self.next_image_id(),
            };
            if moved.is_some() && self.protocol == ImageProtocol::Kitty {
                bytes.extend(kitty_move_sequence(image_id, placement.area));
            } else {
                bytes.extend(place_sequence(self.protocol, image_id, placement));
            }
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

fn place_sequence(protocol: ImageProtocol, image_id: u32, placement: &ImagePlacement) -> Vec<u8> {
    match protocol {
        ImageProtocol::Off => Vec::new(),
        ImageProtocol::Kitty => kitty_sequence(image_id, placement.area, &placement.raster.png),
        ImageProtocol::Iterm2 => iterm2_sequence(placement.area, &placement.raster.png),
        ImageProtocol::Sixel => sixel_sequence(placement),
    }
}

/// The Sixel sequence that draws `placement`'s image over its rectangle.
///
/// Sixel has no cell-count header: the terminal paints the pixels at the cursor and they cover
/// the cells the raster's pixel size spans. The cursor is saved, moved to the rectangle, and
/// restored, like the other protocols. The payload is cached on the raster, so moving a preview
/// does not encode the image again.
fn sixel_sequence(placement: &ImagePlacement) -> Vec<u8> {
    let (width, height) = placement.pixel_size;
    let Some(payload) = placement.raster.sixel_payload(width, height) else {
        return Vec::new();
    };
    let mut bytes = Vec::with_capacity(payload.len() + 32);
    bytes.extend_from_slice(b"\x1b7");
    bytes.extend_from_slice(cursor_to(placement.area).as_bytes());
    bytes.extend_from_slice(&payload);
    bytes.extend_from_slice(b"\x1b8");
    bytes
}

fn kitty_move_sequence(image_id: u32, area: Rect) -> Vec<u8> {
    format!(
        "\x1b_Ga=d,d=i,i={image_id},q=2\x1b\\\x1b7{}\x1b_Ga=p,C=1,q=2,i={image_id},c={},r={}\x1b\\\x1b8",
        cursor_to(area),
        area.width,
        area.height,
    )
    .into_bytes()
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
/// deleted by id. iTerm2 and Sixel attach the image to the cells it was written over and remove
/// it when they are repainted, which every frame does before placing again.
fn delete_sequence(protocol: ImageProtocol, image_id: u32) -> Option<Vec<u8>> {
    match protocol {
        ImageProtocol::Kitty => Some(format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\").into_bytes()),
        ImageProtocol::Off | ImageProtocol::Iterm2 | ImageProtocol::Sixel => None,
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

    /// A 40×10 RGBA PNG with a color gradient and varying alpha.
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
                "Ghostty advertises its own TERM",
                vec![("TERM", "xterm-ghostty")],
                ImageProtocol::Kitty,
            ),
            (
                "WezTerm exports its pane ID",
                vec![("WEZTERM_PANE", "0")],
                ImageProtocol::Kitty,
            ),
            (
                "Orca explicitly advertises graphics support",
                vec![("TERM_PROGRAM", "Orca"), ("ORCA_IMAGE_PROTOCOL", "kitty")],
                ImageProtocol::Kitty,
            ),
            (
                "tmux takes precedence over inherited Kitty variables",
                vec![("TERM", "tmux-256color"), ("KITTY_WINDOW_ID", "1")],
                ImageProtocol::Off,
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
    fn sixel_comes_from_the_override_or_the_startup_query() {
        let support = TerminalImageSupport {
            sixel: true,
            cell_pixels: Some((10, 20)),
        };
        let windows_terminal = environment(&[("WT_SESSION", "{guid}"), ("TERM", "xterm-256color")]);
        assert_eq!(
            ImageProtocol::detect_with_support(windows_terminal, Some(support)),
            ImageProtocol::Sixel,
            "a DA1 reply with attribute 4 enables Sixel when the cell size is known"
        );
        let unknown_cells = TerminalImageSupport {
            sixel: true,
            cell_pixels: None,
        };
        assert_eq!(
            ImageProtocol::detect_with_support(environment(&[]), Some(unknown_cells)),
            ImageProtocol::Off,
            "Sixel needs the cell pixel size to draw the image over its cells"
        );
        assert_eq!(
            ImageProtocol::detect_with(environment(&[(OVERRIDE_ENV, "sixel")])),
            ImageProtocol::Sixel
        );
        assert_eq!(
            ImageProtocol::detect_with_support(
                environment(&[("TERM", "tmux-256color")]),
                Some(support)
            ),
            ImageProtocol::Off,
            "tmux still hides Sixel behind its passthrough settings"
        );
    }

    fn placement(area: Rect, png: &[u8]) -> ImagePlacement {
        ImagePlacement {
            area,
            raster: ImageRaster::new(png.to_vec()),
            pixel_size: (60, 30),
        }
    }

    #[test]
    fn kitty_writes_the_small_fixture_as_one_chunk() {
        let area = Rect::new(3, 5, 6, 3);
        let sequence = String::from_utf8(place_sequence(
            ImageProtocol::Kitty,
            7,
            &placement(area, PREVIEW_PNG),
        ))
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
    fn iterm2_writes_the_small_fixture_inline() {
        let area = Rect::new(0, 2, 6, 3);
        let sequence = String::from_utf8(place_sequence(
            ImageProtocol::Iterm2,
            1,
            &placement(area, PREVIEW_PNG),
        ))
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
    fn sixel_writes_the_raster_at_the_reserved_pixel_size() {
        let area = Rect::new(0, 2, 6, 3);
        let sequence = place_sequence(ImageProtocol::Sixel, 1, &placement(area, PREVIEW_PNG));
        let text = String::from_utf8(sequence).expect("the sixel sequence is ASCII");
        assert!(text.starts_with("\x1b7\x1b[3;1H\x1bP0;1;0q"), "{text:?}");
        assert!(text.ends_with("\x1b\\\x1b8"), "{text:?}");
        assert!(!text.contains("\x1b_G"), "no Kitty sequence leaks in");
    }

    #[test]
    fn an_off_terminal_sends_no_graphics_sequences() {
        let area = Rect::new(0, 0, 6, 3);
        assert!(place_sequence(ImageProtocol::Off, 1, &placement(area, PREVIEW_PNG)).is_empty());
        assert_eq!(delete_sequence(ImageProtocol::Off, 1), None);
        assert_eq!(delete_sequence(ImageProtocol::Iterm2, 1), None);
        assert_eq!(delete_sequence(ImageProtocol::Sixel, 1), None);
        assert_eq!(
            delete_sequence(ImageProtocol::Kitty, 1).map(String::from_utf8),
            Some(Ok("\x1b_Ga=d,d=I,i=1,q=2\x1b\\".to_owned()))
        );
    }

    fn thumbnail(variant: u8) -> ImagePlacement {
        let mut png = PREVIEW_PNG.to_vec();
        png.push(variant);
        ImagePlacement {
            area: Rect::new(2, 4, 2, 1),
            raster: ImageRaster::new(png),
            pixel_size: (20, 20),
        }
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
    fn a_scrolled_sixel_preview_is_written_again_without_encoding_twice() {
        let mut painter = ImagePainter::new(ImageProtocol::Sixel);
        let image = thumbnail(1);
        let first = painter.frame(std::slice::from_ref(&image));
        assert!(!first.is_empty(), "the first frame places the image");
        assert!(painter.frame(std::slice::from_ref(&image)).is_empty());

        let mut moved = image.clone();
        moved.area.y = 3;
        let second = painter.frame(std::slice::from_ref(&moved));
        assert!(
            second.windows(4).any(|window| window == b"\x1bP0;"),
            "the moved preview is drawn again"
        );
        assert!(
            second.windows(6).any(|window| window == b"\x1b[4;3H"),
            "at its new rectangle"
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
            sequence.starts_with("\x1b_Ga=d,d=i,i=1,q=2\x1b\\"),
            "the placement at the old rows is deleted first: {sequence:?}"
        );
        assert!(sequence.contains("\x1b[4;3H"), "the image moves up a row");
        assert!(sequence.contains("i=1,c=2,r=1"));
        assert!(sequence.contains("a=p"));
        assert!(!sequence.contains("a=T"));
    }

    #[test]
    fn iterm2_repaints_blank_cells_when_an_image_leaves() {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(10, 8))
            .expect("test terminal");
        let mut frame = terminal.get_frame();
        let previous = frame.buffer_mut().clone();
        repaint_raster_cells(&mut frame, &[thumbnail(1)], &[]);
        let changed = previous.diff(frame.buffer_mut());
        assert_eq!(changed.len(), 2);
        assert_eq!((changed[0].0, changed[0].1), (2, 4));
        assert_eq!((changed[1].0, changed[1].1), (3, 4));
    }

    #[test]
    fn image_geometry_fits_inside_the_available_cells() {
        let cells = ImageCellSize {
            width: 8,
            height: 16,
        };
        assert_eq!(cells.fit((1920, 1080), 36, 9), (32, 9));
        assert_eq!(cells.fit((1080, 1920), 36, 9), (10, 9));
        assert_eq!(cells.fit((1920, 1080), 14, 9), (14, 4));
        assert_eq!(cells.pixels(32, 9), (256, 144));
    }
}
