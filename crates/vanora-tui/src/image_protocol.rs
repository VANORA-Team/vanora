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
use ratatui::{
    Frame,
    backend::{Backend as _, CrosstermBackend},
    buffer::{Buffer, Cell, CellDiffOption, CellWidth as _},
    layout::Rect,
    style::Color,
};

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

/// Whether `cell` is still a blank preview slot that no later overlay painted over.
///
/// Leading terminal escape sequences (such as OSC 133 prompt zone markers at column 0 when output
/// padding is zero) carry no visible text and keep default styling, so they do not count as an
/// obscuring overlay.
fn is_unobscured_preview_cell(cell: &Cell) -> bool {
    if cell.fg != Color::Reset || cell.bg != Color::Reset || !cell.modifier.is_empty() {
        return false;
    }
    let mut rest = cell.symbol();
    while let Some(len) = vanora_tui_sdk::text::terminal_escape_sequence_len(rest) {
        rest = &rest[len..];
    }
    rest == " "
}

fn is_unobscured_preview_area(buffer: &Buffer, area: Rect) -> bool {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if !is_unobscured_preview_cell(&buffer[(x, y)]) {
                return false;
            }
        }
    }
    true
}

fn rect_contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.left() && x < rect.right() && y >= rect.top() && y < rect.bottom()
}

/// Match each placement in `next` that stayed at the exact same rectangle and digest as a
/// placement in `previous`.
///
/// For cell-attached protocols (iTerm2 and Sixel), clearing any moved or removed raster writes
/// spaces over its old rectangle; any stationary raster intersecting that cleared rectangle loses
/// pixels and is therefore unmatched so it is repainted and re-emitted.
fn unchanged_mask(
    previous: &[PlacedImage],
    next: &[ImagePlacement],
    cell_attached: bool,
) -> (Vec<bool>, Vec<Option<usize>>) {
    let mut matched_old = vec![false; previous.len()];
    let mut unchanged_new = vec![None; next.len()];
    for (new_idx, placement) in next.iter().enumerate() {
        let digest = placement.digest();
        if let Some((old_idx, _)) = previous.iter().enumerate().find(|(idx, old)| {
            !matched_old[*idx] && old.area == placement.area && old.digest == digest
        }) {
            matched_old[old_idx] = true;
            unchanged_new[new_idx] = Some(old_idx);
        }
    }
    if cell_attached {
        loop {
            let mut changed = false;
            for (new_idx, placement) in next.iter().enumerate() {
                let Some(old_idx) = unchanged_new[new_idx] else {
                    continue;
                };
                let overlapped = previous.iter().enumerate().any(|(other_idx, other)| {
                    !matched_old[other_idx] && !placement.area.intersection(other.area).is_empty()
                });
                if overlapped {
                    matched_old[old_idx] = false;
                    unchanged_new[new_idx] = None;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }
    (matched_old, unchanged_new)
}

/// Collect eligible single-column anchor cells on `row`, walking by grapheme cell width so
/// trailing columns of wide characters (such as CJK glyphs) are never selected.
fn row_anchor_candidates(
    buffer: &Buffer,
    placements: &[ImagePlacement],
    row: u16,
    out: &mut Vec<(u16, u16)>,
) {
    let bounds = buffer.area;
    if row < bounds.top() || row >= bounds.bottom() {
        return;
    }
    let mut x = bounds.left();
    while x < bounds.right() {
        let cell = &buffer[(x, row)];
        let width = cell.cell_width().max(1);
        let interior_col =
            bounds.width < 3 || (x > bounds.left() && x.saturating_add(1) < bounds.right());
        if width == 1
            && interior_col
            && !matches!(
                cell.diff_option,
                CellDiffOption::Skip | CellDiffOption::ForcedWidth(_)
            )
            && !cell.symbol().contains('\x1b')
            && !placements.iter().any(|p| rect_contains(p.area, x, row))
        {
            out.push((x, row));
        }
        x = x.saturating_add(width);
    }
}

struct AnchorSelection {
    first: Option<(u16, u16)>,
    second: Option<(u16, u16)>,
    strict: bool,
}

fn pick_anchor_pair(candidates: &[(u16, u16)], after_area: Rect) -> AnchorSelection {
    let strict_first = candidates.iter().copied().find(|&(x, y)| {
        y != after_area.y && y != after_area.y.saturating_add(1) && x.abs_diff(after_area.x) >= 2
    });
    let first = strict_first
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|&(x, y)| y != after_area.y && x != after_area.x)
        })
        .or_else(|| candidates.first().copied());
    let Some(first) = first else {
        return AnchorSelection {
            first: None,
            second: None,
            strict: false,
        };
    };
    let after_x1 = first.0.saturating_add(1);
    let strict_second = candidates.iter().copied().find(|&(x, y)| {
        (x, y) != first
            && y != first.1
            && y != first.1.saturating_add(1)
            && y.abs_diff(first.1) >= 2
            && x.abs_diff(after_x1) >= 2
    });
    let second = strict_second
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|&(x, y)| (x, y) != first && y != first.1 && x != after_x1)
        })
        .or_else(|| candidates.iter().copied().find(|&pos| pos != first));
    AnchorSelection {
        first: Some(first),
        second,
        strict: strict_first.is_some() && strict_second.is_some(),
    }
}

/// Reprint up to two already-matching single-column cells outside all image placements so a PTY
/// translator (such as Windows ConPTY after passing through Sixel DCS) is forced to emit an
/// absolute 2D `CUP` sequence and resynchronize its tracked cursor with the terminal emulator.
///
/// Printing the first anchor deterministically places the PTY's tracked cursor at `(x1 + 1, y1)`
/// regardless of prior cursor state. Printing the second anchor at a different non-adjacent row
/// and a non-zero column other than `x1 + 1` leaves no 1D or relative cursor optimization
/// available, forcing an absolute `CSI row ; col H`.
fn cursor_resync_bytes(
    buffer: &Buffer,
    placements: &[ImagePlacement],
    after_area: Rect,
) -> Vec<u8> {
    let bounds = buffer.area;
    if bounds.width == 0 || bounds.height == 0 {
        return Vec::new();
    }
    let fast_rows = [
        bounds.top(),
        bounds.bottom().saturating_sub(1),
        bounds.top().saturating_add(2),
        bounds.bottom().saturating_sub(3),
        bounds.top().saturating_add(4),
    ];
    let mut probed = Vec::with_capacity(fast_rows.len());
    let mut candidates = Vec::new();
    for row in fast_rows {
        if row >= bounds.top() && row < bounds.bottom() && !probed.contains(&row) {
            probed.push(row);
            row_anchor_candidates(buffer, placements, row, &mut candidates);
        }
    }
    let mut selection = pick_anchor_pair(&candidates, after_area);
    if !selection.strict {
        for row in bounds.top()..bounds.bottom() {
            if !probed.contains(&row) {
                row_anchor_candidates(buffer, placements, row, &mut candidates);
            }
        }
        selection = pick_anchor_pair(&candidates, after_area);
    }
    let mut chosen = Vec::with_capacity(2);
    if let Some(pos) = selection.first {
        chosen.push(pos);
    }
    if let Some(pos) = selection.second {
        chosen.push(pos);
    }
    if chosen.is_empty() {
        return Vec::new();
    }
    let mut bytes = Vec::with_capacity(64);
    bytes.extend_from_slice(b"\x1b[0m");
    let _ = CrosstermBackend::new(&mut bytes)
        .draw(chosen.into_iter().map(|(x, y)| (x, y, &buffer[(x, y)])));
    bytes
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
/// `prepare_frame` marks unchanged cell-attached rectangles `Skip` so the frame diff repaints none
/// of their cells, and clears vacated blank cells with `AlwaysUpdate` so old pixels disappear. A
/// preview that moved or disappeared is deleted explicitly under Kitty, while a move within the
/// viewport reuses Kitty's stored image data.
pub(crate) struct ImagePainter {
    protocol: ImageProtocol,
    placed: Vec<PlacedImage>,
    pending_deletes: Vec<u32>,
    resync_anchors: Vec<(Rect, Vec<u8>)>,
    viewport: Option<Rect>,
    next_image_id: u32,
}

impl ImagePainter {
    pub(crate) fn new(protocol: ImageProtocol) -> Self {
        Self {
            protocol,
            placed: Vec::new(),
            pending_deletes: Vec::new(),
            resync_anchors: Vec::new(),
            viewport: None,
            next_image_id: 1,
        }
    }

    /// Forgets the placements without sending anything, for when the terminal dropped them with
    /// the alternate screen (suspend, external editor); the next frame places every image again.
    pub(crate) fn forget(&mut self) {
        self.placed.clear();
        self.pending_deletes.clear();
        self.resync_anchors.clear();
        self.viewport = None;
    }

    /// Prepares the frame buffer before Ratatui diffs it against the previous frame.
    ///
    /// Drops placements that fall outside the buffer or were painted over by an overlay, resets
    /// tracked placements across viewport resizes (after Ratatui's clear), protects unchanged
    /// cell-attached rasters with `Skip`, forces vacated blank cells to repaint with
    /// `AlwaysUpdate`, and captures cursor-resync anchor cells for protocols that can desync
    /// ConPTY's cursor tracker.
    pub(crate) fn prepare_frame(
        &mut self,
        frame: &mut Frame<'_>,
        placements: &mut Vec<ImagePlacement>,
    ) {
        if !self.protocol.is_enabled() {
            placements.clear();
            self.forget();
            return;
        }
        let area = frame.area();
        if self.viewport.is_some_and(|previous| previous != area) {
            if self.protocol == ImageProtocol::Kitty {
                self.pending_deletes
                    .extend(self.placed.drain(..).map(|image| image.image_id));
            } else {
                self.placed.clear();
            }
        }
        self.viewport = Some(area);
        self.resync_anchors.clear();

        let buffer = frame.buffer_mut();
        let bounds = buffer.area;
        placements.retain(|placement| {
            placement.area.width > 0
                && placement.area.height > 0
                && placement.area.left() >= bounds.left()
                && placement.area.top() >= bounds.top()
                && placement.area.right() <= bounds.right()
                && placement.area.bottom() <= bounds.bottom()
                && is_unobscured_preview_area(buffer, placement.area)
        });

        let cell_attached = matches!(self.protocol, ImageProtocol::Iterm2 | ImageProtocol::Sixel);
        let (matched_old, unchanged_new) = unchanged_mask(&self.placed, placements, cell_attached);

        if cell_attached {
            for (new_idx, placement) in placements.iter().enumerate() {
                if unchanged_new[new_idx].is_none() {
                    continue;
                }
                let area = placement.area.intersection(bounds);
                for y in area.top()..area.bottom() {
                    for x in area.left()..area.right() {
                        buffer[(x, y)].set_diff_option(CellDiffOption::Skip);
                    }
                }
            }
            for (old_idx, old) in self.placed.iter().enumerate() {
                if matched_old[old_idx] {
                    continue;
                }
                let area = old.area.intersection(bounds);
                for y in area.top()..area.bottom() {
                    for x in area.left()..area.right() {
                        let cell = &mut buffer[(x, y)];
                        if !matches!(
                            cell.diff_option,
                            CellDiffOption::Skip | CellDiffOption::ForcedWidth(_)
                        ) && cell.symbol() == " "
                        {
                            cell.set_diff_option(CellDiffOption::AlwaysUpdate);
                        }
                    }
                }
            }
        }

        if self.protocol == ImageProtocol::Sixel || cfg!(windows) {
            for (new_idx, placement) in placements.iter().enumerate() {
                if unchanged_new[new_idx].is_some() {
                    continue;
                }
                let resync = cursor_resync_bytes(buffer, placements, placement.area);
                if !resync.is_empty() {
                    self.resync_anchors.push((placement.area, resync));
                }
            }
        }
    }

    /// The bytes that put `placements` over the frame that was just drawn.
    pub(crate) fn frame(&mut self, placements: &[ImagePlacement]) -> Vec<u8> {
        let mut resync_anchors = std::mem::take(&mut self.resync_anchors);
        let pending_deletes = std::mem::take(&mut self.pending_deletes);
        if !self.protocol.is_enabled() {
            self.placed.clear();
            return Vec::new();
        }
        let previous = std::mem::take(&mut self.placed);
        let cell_attached = matches!(self.protocol, ImageProtocol::Iterm2 | ImageProtocol::Sixel);
        let (mut kept, unchanged_new) = unchanged_mask(&previous, placements, cell_attached);
        let mut placed = Vec::with_capacity(placements.len());
        let mut bytes = Vec::new();
        for image_id in pending_deletes {
            if let Some(sequence) = delete_sequence(self.protocol, image_id) {
                bytes.extend(sequence);
            }
        }
        for (new_idx, placement) in placements.iter().enumerate() {
            let digest = placement.digest();
            if let Some(old_idx) = unchanged_new[new_idx] {
                placed.push(PlacedImage {
                    digest,
                    area: placement.area,
                    image_id: previous[old_idx].image_id,
                });
                continue;
            }
            let moved = previous
                .iter()
                .enumerate()
                .find(|(index, image)| !kept[*index] && image.digest == digest)
                .map(|(index, _)| index);
            let image_id = match moved {
                Some(index) => {
                    kept[index] = true;
                    previous[index].image_id
                }
                None => self.next_image_id(),
            };
            let sequence = if moved.is_some() && self.protocol == ImageProtocol::Kitty {
                kitty_move_sequence(image_id, placement.area)
            } else {
                place_sequence(self.protocol, image_id, placement)
            };
            let emitted = !sequence.is_empty();
            bytes.extend(sequence);
            if emitted
                && let Some(pos) = resync_anchors
                    .iter()
                    .position(|(area, _)| *area == placement.area)
            {
                let (_, anchor_bytes) = resync_anchors.remove(pos);
                bytes.extend(anchor_bytes);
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

    fn cup_coordinates(text: &str) -> Vec<(u16, u16)> {
        let mut coords = Vec::new();
        for part in text.split("\x1b[").skip(1) {
            let Some(end) = part.find('H') else {
                continue;
            };
            let params = &part[..end];
            let Some((row, col)) = params.split_once(';') else {
                continue;
            };
            if let (Ok(row), Ok(col)) = (row.parse::<u16>(), col.parse::<u16>())
                && row > 0
                && col > 0
            {
                coords.push((col - 1, row - 1));
            }
        }
        coords
    }

    #[test]
    fn a_scrolled_sixel_preview_is_written_again_without_encoding_twice() {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(16, 10))
            .expect("test terminal");
        let mut painter = ImagePainter::new(ImageProtocol::Sixel);
        let image = thumbnail(1);

        let draw_with = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
                         painter: &mut ImagePainter,
                         mut placements: Vec<ImagePlacement>| {
            terminal
                .draw(|frame| {
                    // Place a wide CJK glyph on row 0 (`x = 1..=2`) so column 2 is its trailing
                    // blank cell; cursor resync must skip it instead of splitting the glyph.
                    frame
                        .buffer_mut()
                        .set_string(1, 0, "立", ratatui::style::Style::default());
                    painter.prepare_frame(frame, &mut placements);
                })
                .expect("draw frame");
            painter.frame(&placements)
        };

        let first = draw_with(&mut terminal, &mut painter, vec![image.clone()]);
        assert!(!first.is_empty(), "the first frame places the image");
        assert!(
            draw_with(&mut terminal, &mut painter, vec![image.clone()]).is_empty(),
            "a steady frame emits no graphics or resync bytes"
        );

        let mut moved = image.clone();
        moved.area.y = 3;
        let second = draw_with(&mut terminal, &mut painter, vec![moved.clone()]);
        let second_text = String::from_utf8(second).expect("sixel and resync are UTF-8");
        assert!(
            second_text.contains("\x1bP0;"),
            "the moved preview is drawn again: {second_text:?}"
        );
        assert!(
            second_text.contains("\x1b[4;3H"),
            "at its new rectangle: {second_text:?}"
        );

        // After the Sixel DCS terminates (`ESC \ ESC 8`), ConPTY resync writes two interior
        // single-column cells outside the image and wide trailing cells so the second CUP cannot
        // be elided or turned into a relative move.
        let (_, tail) = second_text
            .split_once("\x1b\\\x1b8")
            .expect("sixel sequence ends with ST + DECRC");
        let anchors = cup_coordinates(tail);
        assert_eq!(
            anchors.len(),
            2,
            "two anchor CUP sequences resync ConPTY cursor: {tail:?}"
        );
        let [(x1, y1), (x2, y2)] = [anchors[0], anchors[1]];
        for (x, y) in anchors {
            assert!(
                !rect_contains(moved.area, x, y),
                "anchor ({x}, {y}) must lie outside image area {:?}",
                moved.area
            );
            assert!(
                x > 0 && x < 15,
                "anchor ({x}, {y}) must avoid column 0 and rightmost pending-wrap column"
            );
            assert_ne!(
                (x, y),
                (2, 0),
                "anchor must not overwrite the trailing cell of wide glyph '立'"
            );
        }
        assert_ne!(y2, y1, "second anchor must be on a distinct row");
        assert_ne!(
            y2,
            y1 + 1,
            "second anchor must avoid 1-row relative LF optimization"
        );
        assert_ne!(
            x2,
            x1 + 1,
            "second anchor must avoid same-column relative CUU/CUD optimization"
        );

        // A terminal resize clears the screen; a preview staying at the same rectangle must be
        // re-emitted on the resized frame.
        terminal.backend_mut().resize(18, 10);
        let after_resize = draw_with(&mut terminal, &mut painter, vec![moved]);
        assert!(
            after_resize.windows(4).any(|window| window == b"\x1bP0;"),
            "a resize clears cell-attached rasters so the preview must redraw"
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
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(16, 12))
            .expect("test terminal");
        let mut painter = ImagePainter::new(ImageProtocol::Sixel);
        let mut prev_buffer = Buffer::empty(Rect::new(0, 0, 16, 12));

        let mut draw_step = |painter: &mut ImagePainter,
                             mut placements: Vec<ImagePlacement>,
                             paint: &dyn Fn(&mut Frame<'_>)|
         -> (Vec<(u16, u16)>, Vec<ImagePlacement>, Vec<u8>) {
            let mut diff_coords = Vec::new();
            let completed = terminal
                .draw(|frame| {
                    paint(frame);
                    painter.prepare_frame(frame, &mut placements);
                    diff_coords = prev_buffer
                        .diff(frame.buffer_mut())
                        .into_iter()
                        .map(|(x, y, _)| (x, y))
                        .collect();
                })
                .expect("draw frame");
            prev_buffer = completed.buffer.clone();
            let bytes = painter.frame(&placements);
            (diff_coords, placements, bytes)
        };

        let make_image = |variant: u8, area: Rect| ImagePlacement {
            area,
            raster: ImageRaster::new({
                let mut png = PREVIEW_PNG.to_vec();
                png.push(variant);
                png
            }),
            pixel_size: (u32::from(area.width) * 10, u32::from(area.height) * 20),
        };

        // Frame 1: place a 3×4 raster at (2, 2).
        let img_a = make_image(1, Rect::new(2, 2, 3, 4));
        let (_, _, bytes) = draw_step(&mut painter, vec![img_a], &|_| {});
        assert!(!bytes.is_empty());

        // Frame 2: scroll up by 1 row into an overlapping rectangle (2, 1, 3, 4).
        // Vacated row y=5 must repaint to clear the old bottom band, and Sixel redraws at (2, 1).
        let img_b = make_image(1, Rect::new(2, 1, 3, 4));
        let (diff, _, bytes) = draw_step(&mut painter, vec![img_b.clone()], &|_| {});
        for x in 2..5 {
            assert!(
                diff.contains(&(x, 5)),
                "vacated cell ({x}, 5) must repaint to erase old raster: {diff:?}"
            );
        }
        assert!(
            bytes.windows(6).any(|window| window == b"\x1b[2;3H"),
            "scrolled image redraws at new top-left (2, 1)"
        );

        // Frame 3: steady frame after an overlapping scroll while an unrelated spinner cell ticks.
        // `Skip` protects `img_b` from the `AlwaysUpdate` left in `prev_buffer` on Frame 2.
        let (diff, _, bytes) = draw_step(&mut painter, vec![img_b.clone()], &|frame| {
            frame.buffer_mut()[(0, 0)].set_symbol("*");
        });
        assert!(
            diff.contains(&(0, 0)),
            "unrelated spinner cell still updates"
        );
        for &(x, y) in &diff {
            assert!(
                !rect_contains(img_b.area, x, y),
                "steady frame must not overwrite active raster cell ({x}, {y}): {diff:?}"
            );
        }
        assert!(bytes.is_empty(), "steady frame emits no graphics bytes");

        // Frame 4: an overlay paints over one cell inside `img_b`. The obscured placement is
        // dropped and the remaining blank cells of `img_b` repaint so no raster leaks behind it.
        let (diff, kept, bytes) = draw_step(&mut painter, vec![img_b.clone()], &|frame| {
            frame.buffer_mut()[(3, 2)].set_symbol("X");
        });
        assert!(kept.is_empty(), "obscured placement must be suppressed");
        assert!(bytes.is_empty());
        for y in img_b.area.top()..img_b.area.bottom() {
            for x in img_b.area.left()..img_b.area.right() {
                assert!(
                    diff.contains(&(x, y)),
                    "cell ({x}, {y}) under obscured raster must repaint: {diff:?}"
                );
            }
        }

        // Frames 5-6: two non-overlapping Sixel images; moving P2 must not wipe stationary P1.
        let p1 = make_image(2, Rect::new(2, 1, 2, 2));
        let p2 = make_image(3, Rect::new(8, 2, 2, 2));
        let (_, _, bytes) = draw_step(&mut painter, vec![p1.clone(), p2], &|_| {});
        assert!(!bytes.is_empty());

        let p2_moved = make_image(3, Rect::new(8, 3, 2, 2));
        let (diff, _, bytes) = draw_step(&mut painter, vec![p1.clone(), p2_moved.clone()], &|_| {});
        for &(x, y) in &diff {
            assert!(
                !rect_contains(p1.area, x, y),
                "stationary non-overlapping P1 cell ({x}, {y}) must not be wiped: {diff:?}"
            );
        }
        assert!(diff.contains(&(8, 2)) && diff.contains(&(9, 2)));
        let text = String::from_utf8(bytes).expect("sixel is UTF-8");
        assert!(
            !text.contains("\x1b[2;3H"),
            "stationary P1 is not re-emitted"
        );
        assert!(text.contains("\x1b[4;9H"), "moved P2 is emitted at (8, 3)");

        // Frames 7-8: when a moved placement's vacated clear intersects stationary P1, P1 must be
        // re-emitted alongside the moved placement.
        let p2_overlapping = make_image(3, Rect::new(3, 2, 2, 2));
        let _ = draw_step(&mut painter, vec![p1.clone(), p2_overlapping], &|_| {});
        let (_, _, bytes) = draw_step(&mut painter, vec![p1.clone(), p2_moved.clone()], &|_| {});
        let text = String::from_utf8(bytes).expect("sixel is UTF-8");
        assert!(
            text.contains("\x1b[2;3H") && text.contains("\x1b[4;9H"),
            "overlapping clear must re-emit both stationary P1 and moved P2: {text:?}"
        );

        // Frame 9: both images leave; every blank cell under them repaints.
        let (diff, _, bytes) = draw_step(&mut painter, Vec::new(), &|_| {});
        assert!(bytes.is_empty());
        for area in [p1.area, p2_moved.area] {
            for y in area.top()..area.bottom() {
                for x in area.left()..area.right() {
                    assert!(
                        diff.contains(&(x, y)),
                        "vacated cell ({x}, {y}) must repaint when image leaves: {diff:?}"
                    );
                }
            }
        }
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
