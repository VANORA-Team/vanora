//! Main-screen renderer for `tuiMode=regular`.
//!
//! The fullscreen TUI paints into the alternate screen, where a whole frame can
//! be replaced cell by cell. The regular mode instead paints into the terminal's
//! main screen, so finished frames stay in scrollback. This module turns the
//! same ratatui frame into ANSI text lines and ports the differential writer of
//! pi's `TuiMainScreen`: only changed rows are rewritten, appended rows advance
//! with `\r\n` so the terminal scrolls them into scrollback, and a width or
//! height change clears the screen plus scrollback before repainting everything.

use std::fmt::Write as _;

use ratatui::{
    buffer::{Buffer, Cell, CellWidth},
    style::{Color, Modifier},
};

const SYNC_START: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";
/// Clear the screen, home the cursor, then clear the scrollback.
const CLEAR_SCREEN: &str = "\x1b[2J\x1b[H\x1b[3J";
const ERASE_LINE: &str = "\x1b[2K";
const RESET: &str = "\x1b[0m";

/// A buffer cell's painting attributes; wide-grapheme continuation cells are
/// skipped by the line writer instead of being encoded.
#[derive(Clone, Copy, Eq, PartialEq)]
struct CellStyle {
    fg: Color,
    bg: Color,
    modifier: Modifier,
}

impl Default for CellStyle {
    fn default() -> Self {
        Self {
            fg: Color::Reset,
            bg: Color::Reset,
            modifier: Modifier::empty(),
        }
    }
}

/// Convert a rendered ratatui buffer into one ANSI string per row.
pub(crate) fn buffer_to_lines(buffer: &Buffer) -> Vec<String> {
    let area = *buffer.area();
    (area.top()..area.bottom())
        .map(|y| line_to_ansi(buffer, y))
        .collect()
}

fn line_to_ansi(buffer: &Buffer, y: u16) -> String {
    let row = row_cells(buffer, y);
    let mut last_visible = None;
    let mut index = 0;
    while let Some(cell) = row.get(index) {
        if !is_blank(cell) {
            last_visible = Some(index);
        }
        index += cell_width(cell);
    }
    let Some(last_visible) = last_visible else {
        return String::new();
    };

    let mut line = String::new();
    let mut current = CellStyle::default();
    let mut index = 0;
    while index <= last_visible {
        let Some(cell) = row.get(index) else {
            break;
        };
        let style = CellStyle {
            fg: cell.fg,
            bg: cell.bg,
            modifier: cell.modifier,
        };
        if style != current {
            if style == CellStyle::default() {
                line.push_str(RESET);
            } else {
                push_sgr(&mut line, style);
            }
            current = style;
        }
        line.push_str(cell.symbol());
        // A wide grapheme owns the cells its symbol covers; the buffer leaves
        // them blank, and writing anything there would split the grapheme.
        index += cell_width(cell);
    }
    if current != CellStyle::default() {
        line.push_str(RESET);
    }
    line
}

fn cell_width(cell: &Cell) -> usize {
    usize::from(cell.cell_width().max(1))
}

fn row_cells(buffer: &Buffer, y: u16) -> &[Cell] {
    let area = *buffer.area();
    let width = usize::from(area.width);
    let start = usize::from(y.saturating_sub(area.top())) * width;
    &buffer.content()[start..start + width]
}

fn is_blank(cell: &Cell) -> bool {
    cell.symbol() == " "
        && cell.fg == Color::Reset
        && cell.bg == Color::Reset
        && cell.modifier.is_empty()
}

/// Emit a full reset followed by the codes for `style`, so a run can never
/// inherit attributes from the run before it.
fn push_sgr(out: &mut String, style: CellStyle) {
    out.push_str("\x1b[0");
    push_color(out, style.fg, true);
    push_color(out, style.bg, false);
    for (modifier, code) in [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::SLOW_BLINK, "5"),
        (Modifier::RAPID_BLINK, "6"),
        (Modifier::REVERSED, "7"),
        (Modifier::HIDDEN, "8"),
        (Modifier::CROSSED_OUT, "9"),
    ] {
        if style.modifier.contains(modifier) {
            push_code(out, code);
        }
    }
    out.push('m');
}

fn push_color(out: &mut String, color: Color, foreground: bool) {
    let base = if foreground { 30 } else { 40 };
    let code = match color {
        Color::Reset => return,
        Color::Black => base,
        Color::Red => base + 1,
        Color::Green => base + 2,
        Color::Yellow => base + 3,
        Color::Blue => base + 4,
        Color::Magenta => base + 5,
        Color::Cyan => base + 6,
        Color::Gray => base + 7,
        Color::DarkGray => base + 60,
        Color::LightRed => base + 61,
        Color::LightGreen => base + 62,
        Color::LightYellow => base + 63,
        Color::LightBlue => base + 64,
        Color::LightMagenta => base + 65,
        Color::LightCyan => base + 66,
        Color::White => base + 67,
        Color::Indexed(index) => {
            let extended = if foreground { 38 } else { 48 };
            push_code(out, &format!("{extended};5;{index}"));
            return;
        }
        Color::Rgb(red, green, blue) => {
            let extended = if foreground { 38 } else { 48 };
            push_code(out, &format!("{extended};2;{red};{green};{blue}"));
            return;
        }
    };
    push_code(out, &code.to_string());
}

fn push_code(out: &mut String, code: &str) {
    out.push(';');
    out.push_str(code);
}

/// Writes full frames and row-level differences into the main screen.
///
/// The public surface is `render` (returns the escape sequence for one frame)
/// and `finish` (returns the sequence that leaves the shell prompt below the
/// last rendered row). Terminal state is tracked here rather than read from the
/// terminal, which keeps the writer testable without a real TTY.
#[derive(Default)]
pub(crate) struct MainScreenRenderer {
    previous_lines: Vec<String>,
    previous_width: usize,
    previous_height: usize,
    /// The logical line the hardware cursor sits on after the last write.
    hardware_cursor_row: usize,
    previous_viewport_top: usize,
    /// `terminal.clearOnShrink`: erase the rows a shrunk frame dropped instead
    /// of leaving them untouched.
    clear_on_shrink: bool,
}

impl MainScreenRenderer {
    /// Forget what the terminal currently shows; the next frame is painted as
    /// a first frame at the cursor.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Set whether a shrunk frame erases the rows it dropped.
    pub(crate) fn set_clear_on_shrink(&mut self, enabled: bool) {
        self.clear_on_shrink = enabled;
    }

    /// Move the cursor past the last rendered row so later output (a shell
    /// prompt, the external editor banner) starts below the TUI.
    pub(crate) fn finish(&self) -> String {
        if self.previous_lines.is_empty() {
            return String::new();
        }
        "\r\n".to_owned()
    }

    /// Render `lines` (one per terminal row, already style-encoded) for a
    /// `width`x`height` terminal and return the bytes to write.
    pub(crate) fn render(&mut self, lines: Vec<String>, width: usize, height: usize) -> String {
        let width = width.max(1);
        let height = height.max(1);
        let width_changed = self.previous_width != 0 && self.previous_width != width;
        let height_changed = self.previous_height != 0 && self.previous_height != height;

        // First frame: assume a clean screen at the cursor and write everything.
        if self.previous_lines.is_empty() && !width_changed && !height_changed {
            return self.full_render(lines, width, height, false);
        }
        // Wrapping changes with the width and the visible viewport shifts with
        // the height, so both need the screen and scrollback cleared.
        if width_changed || height_changed {
            return self.full_render(lines, width, height, true);
        }

        let mut prev_viewport_top = self.previous_viewport_top;
        let mut viewport_top = prev_viewport_top;
        let mut hardware_cursor_row = self.hardware_cursor_row;

        let mut first_changed = None;
        let mut last_changed = 0usize;
        let max_lines = lines.len().max(self.previous_lines.len());
        for index in 0..max_lines {
            let old = self
                .previous_lines
                .get(index)
                .map(String::as_str)
                .unwrap_or("");
            let new = lines.get(index).map(String::as_str).unwrap_or("");
            if old != new {
                first_changed.get_or_insert(index);
                last_changed = index;
            }
        }
        let appended = lines.len() > self.previous_lines.len();
        if appended {
            if first_changed.is_none() {
                first_changed = Some(self.previous_lines.len());
            }
            last_changed = lines.len() - 1;
        }
        let Some(first_changed) = first_changed else {
            self.previous_viewport_top = prev_viewport_top;
            self.previous_height = height;
            return String::new();
        };
        let append_start =
            appended && first_changed == self.previous_lines.len() && first_changed > 0;

        // Nothing new to paint: move to the new end of content and erase the
        // rows the previous frame left behind. Under the range scan above this
        // only happens when the previous frame had more lines, so the removed
        // count is positive.
        if first_changed >= lines.len() {
            debug_assert!(self.previous_lines.len() > lines.len());
            let target_row = lines.len().saturating_sub(1);
            let extra_lines = self.previous_lines.len() - lines.len();
            if target_row < prev_viewport_top || extra_lines > height {
                return self.full_render(lines, width, height, true);
            }
            let mut output = String::from(SYNC_START);
            push_vertical(
                &mut output,
                line_diff(
                    hardware_cursor_row,
                    prev_viewport_top,
                    viewport_top,
                    target_row,
                ),
            );
            output.push('\r');
            // Without `clearOnShrink` the dropped rows stay as they are; the
            // cursor still moves to the new end of content and the tracked
            // state below keeps later growth and diffs correct.
            if self.clear_on_shrink {
                let clear_start_offset = usize::from(!lines.is_empty());
                if clear_start_offset > 0 {
                    push_move_down(&mut output, clear_start_offset);
                }
                for index in 0..extra_lines {
                    output.push('\r');
                    output.push_str(ERASE_LINE);
                    if index + 1 < extra_lines {
                        push_move_down(&mut output, 1);
                    }
                }
                push_move_up(
                    &mut output,
                    (extra_lines + clear_start_offset).saturating_sub(1),
                );
            }
            output.push_str(SYNC_END);
            self.hardware_cursor_row = target_row;
            self.previous_lines = lines;
            self.previous_width = width;
            self.previous_height = height;
            self.previous_viewport_top = prev_viewport_top;
            return output;
        }

        // A difference above the rows the terminal still shows cannot be
        // patched without rewinding scrollback, so repaint from the top.
        if first_changed < prev_viewport_top {
            return self.full_render(lines, width, height, true);
        }

        let mut output = String::from(SYNC_START);
        let prev_viewport_bottom = prev_viewport_top + height - 1;
        let move_target_row = if append_start {
            first_changed - 1
        } else {
            first_changed
        };
        // Grow the working area by scrolling the lines below the viewport into
        // scrollback, exactly as the terminal would if the content were printed.
        if move_target_row > prev_viewport_bottom {
            let current_screen_row = hardware_cursor_row
                .saturating_sub(prev_viewport_top)
                .min(height - 1);
            push_move_down(&mut output, height - 1 - current_screen_row);
            let scroll = move_target_row - prev_viewport_bottom;
            for _ in 0..scroll {
                output.push_str("\r\n");
            }
            prev_viewport_top += scroll;
            viewport_top += scroll;
            hardware_cursor_row = move_target_row;
        }
        push_vertical(
            &mut output,
            line_diff(
                hardware_cursor_row,
                prev_viewport_top,
                viewport_top,
                move_target_row,
            ),
        );
        output.push_str(if append_start { "\r\n" } else { "\r" });

        let render_end = last_changed.min(lines.len() - 1);
        for (offset, line) in lines[first_changed..=render_end].iter().enumerate() {
            if offset > 0 {
                output.push_str("\r\n");
            }
            output.push_str(ERASE_LINE);
            output.push_str(line);
        }
        let mut final_cursor_row = render_end;
        if self.previous_lines.len() > lines.len() {
            // Clear the rows the shorter content no longer covers.
            if render_end + 1 < lines.len() {
                push_move_down(&mut output, lines.len() - 1 - render_end);
                final_cursor_row = lines.len() - 1;
            }
            let extra_lines = self.previous_lines.len() - lines.len();
            for _ in lines.len()..self.previous_lines.len() {
                output.push_str("\r\n");
                output.push_str(ERASE_LINE);
            }
            push_move_up(&mut output, extra_lines);
        }
        output.push_str(SYNC_END);

        self.hardware_cursor_row = final_cursor_row;
        self.previous_viewport_top =
            prev_viewport_top.max((final_cursor_row + 1).saturating_sub(height));
        self.previous_lines = lines;
        self.previous_width = width;
        self.previous_height = height;
        output
    }

    fn full_render(
        &mut self,
        lines: Vec<String>,
        width: usize,
        height: usize,
        clear: bool,
    ) -> String {
        let mut output = String::from(SYNC_START);
        if clear {
            output.push_str(CLEAR_SCREEN);
        }
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                output.push_str("\r\n");
            }
            output.push_str(line);
        }
        output.push_str(SYNC_END);

        self.hardware_cursor_row = lines.len().saturating_sub(1);
        self.previous_viewport_top = height.max(lines.len()) - height;
        self.previous_lines = lines;
        self.previous_width = width;
        self.previous_height = height;
        output
    }
}

/// The row delta that moves the hardware cursor from its tracked row to
/// `target_row`, measured in screen rows for the current viewport.
fn line_diff(
    hardware_cursor_row: usize,
    prev_viewport_top: usize,
    viewport_top: usize,
    target_row: usize,
) -> isize {
    let current_screen_row = hardware_cursor_row as isize - prev_viewport_top as isize;
    let target_screen_row = target_row as isize - viewport_top as isize;
    target_screen_row - current_screen_row
}

fn push_vertical(output: &mut String, delta: isize) {
    if delta > 0 {
        push_move_down(output, delta as usize);
    } else if delta < 0 {
        push_move_up(output, (-delta) as usize);
    }
}

fn push_move_down(output: &mut String, rows: usize) {
    if rows > 0 {
        let _ = write!(output, "\x1b[{rows}B");
    }
}

fn push_move_up(output: &mut String, rows: usize) {
    if rows > 0 {
        let _ = write!(output, "\x1b[{rows}A");
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Modifier, Style},
    };

    use super::*;

    fn lines(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn buffer_to_lines_keeps_styles_and_trims_blank_cells() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 3));
        buffer.set_string(
            0,
            0,
            "hi",
            Style::new()
                .fg(Color::Red)
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        );
        buffer.set_string(1, 1, "x", Style::new().fg(Color::Rgb(1, 2, 3)));

        assert_eq!(
            buffer_to_lines(&buffer),
            lines(&[
                "\x1b[0;31;44;1mhi\x1b[0m",
                " \x1b[0;38;2;1;2;3mx\x1b[0m",
                "",
            ])
        );
    }

    #[test]
    fn buffer_to_lines_keeps_indexed_colors_and_flags_each_run() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        buffer.set_string(0, 0, "ab", Style::new().fg(Color::Indexed(200)));
        buffer.set_string(2, 0, "c", Style::new().bg(Color::LightGreen));

        assert_eq!(
            buffer_to_lines(&buffer),
            lines(&["\x1b[0;38;5;200mab\x1b[0;102mc\x1b[0m"])
        );
    }

    #[test]
    fn buffer_to_lines_writes_wide_graphemes_once_per_cell() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        buffer.set_string(0, 0, "日本", Style::default());

        assert_eq!(buffer_to_lines(&buffer), lines(&["日本"]));
    }

    #[test]
    fn buffer_to_lines_keeps_a_styled_wide_grapheme_whole() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        buffer.set_string(0, 0, "日", Style::new().fg(Color::Cyan));
        buffer.set_string(2, 0, "x", Style::default());

        assert_eq!(buffer_to_lines(&buffer), lines(&["\x1b[0;36m日\x1b[0mx"]));
    }

    #[test]
    fn first_frame_writes_every_line_without_clearing() {
        let mut renderer = MainScreenRenderer::default();
        let output = renderer.render(lines(&["a", "b"]), 10, 5);

        assert_eq!(output, format!("{SYNC_START}a\r\nb{SYNC_END}"));
    }

    #[test]
    fn appended_rows_only_write_the_new_lines() {
        let mut renderer = MainScreenRenderer::default();
        renderer.render(lines(&["a", "b"]), 10, 5);

        let output = renderer.render(lines(&["a", "b", "c"]), 10, 5);

        assert_eq!(output, format!("{SYNC_START}\r\n{ERASE_LINE}c{SYNC_END}"));
    }

    #[test]
    fn changed_rows_rewrite_from_the_first_change() {
        let mut renderer = MainScreenRenderer::default();
        renderer.render(lines(&["a", "b"]), 10, 5);

        let output = renderer.render(lines(&["a", "X"]), 10, 5);

        assert_eq!(output, format!("{SYNC_START}\r{ERASE_LINE}X{SYNC_END}"));
    }

    #[test]
    fn unchanged_rows_write_nothing() {
        let mut renderer = MainScreenRenderer::default();
        renderer.render(lines(&["a", "b"]), 10, 5);

        assert_eq!(renderer.render(lines(&["a", "b"]), 10, 5), "");
    }

    #[test]
    fn shrinking_content_with_clear_on_shrink_erases_the_rows_it_dropped() {
        let mut renderer = MainScreenRenderer::default();
        renderer.set_clear_on_shrink(true);
        renderer.render(lines(&["a", "b", "c"]), 10, 5);

        let output = renderer.render(lines(&["a"]), 10, 5);

        assert_eq!(
            output,
            format!(
                "{SYNC_START}\x1b[2A\r\x1b[1B\r{ERASE_LINE}\x1b[1B\r{ERASE_LINE}\x1b[2A{SYNC_END}"
            )
        );
        assert_eq!(renderer.render(lines(&["a"]), 10, 5), "");
        assert_eq!(
            renderer.render(lines(&["a", "b"]), 10, 5),
            format!("{SYNC_START}\r\n{ERASE_LINE}b{SYNC_END}")
        );
    }

    #[test]
    fn shrinking_content_without_clear_on_shrink_leaves_the_dropped_rows_alone() {
        let mut renderer = MainScreenRenderer::default();
        renderer.render(lines(&["a", "b", "c"]), 10, 5);

        let output = renderer.render(lines(&["a"]), 10, 5);

        assert!(!output.contains(ERASE_LINE));
        assert!(!output.contains(CLEAR_SCREEN));
        assert_eq!(output, format!("{SYNC_START}\x1b[2A\r{SYNC_END}"));
        // The shortened frame is remembered, so repeating it writes nothing and
        // growing again only paints the new row.
        assert_eq!(renderer.render(lines(&["a"]), 10, 5), "");
        assert_eq!(
            renderer.render(lines(&["a", "b"]), 10, 5),
            format!("{SYNC_START}\r\n{ERASE_LINE}b{SYNC_END}")
        );
    }

    #[test]
    fn width_changes_clear_the_screen_and_scrollback_before_repainting() {
        let mut renderer = MainScreenRenderer::default();
        renderer.render(lines(&["a", "b"]), 10, 5);

        let output = renderer.render(lines(&["a", "b"]), 12, 5);

        assert_eq!(
            output,
            format!("{SYNC_START}{CLEAR_SCREEN}a\r\nb{SYNC_END}")
        );
    }

    #[test]
    fn height_changes_clear_the_screen_and_scrollback_before_repainting() {
        let mut renderer = MainScreenRenderer::default();
        renderer.render(lines(&["a", "b"]), 10, 5);

        let output = renderer.render(lines(&["a", "b"]), 10, 6);

        assert_eq!(
            output,
            format!("{SYNC_START}{CLEAR_SCREEN}a\r\nb{SYNC_END}")
        );
    }

    #[test]
    fn changes_above_the_viewport_repaint_everything() {
        let mut renderer = MainScreenRenderer::default();
        renderer.render(lines(&["a", "b", "c", "d", "e", "f"]), 10, 4);

        let output = renderer.render(lines(&["A", "b", "c", "d", "e", "f"]), 10, 4);

        assert_eq!(
            output,
            format!("{SYNC_START}{CLEAR_SCREEN}A\r\nb\r\nc\r\nd\r\ne\r\nf{SYNC_END}")
        );
    }

    #[test]
    fn appended_rows_below_the_viewport_scroll_into_scrollback() {
        let mut renderer = MainScreenRenderer::default();
        renderer.render(lines(&["a", "b", "c"]), 10, 3);

        let output = renderer.render(lines(&["a", "b", "c", "d"]), 10, 3);

        // The cursor starts on the bottom row, so the leading `\r\n` scrolls
        // the frame up and the new row is painted on the scrolled-in line.
        assert_eq!(output, format!("{SYNC_START}\r\n{ERASE_LINE}d{SYNC_END}"));
    }

    #[test]
    fn finish_moves_past_the_last_row_only_when_something_was_drawn() {
        let mut renderer = MainScreenRenderer::default();
        assert_eq!(renderer.finish(), "");

        renderer.render(lines(&["a"]), 10, 5);

        assert_eq!(renderer.finish(), "\r\n");
    }
}
