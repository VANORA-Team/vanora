//! Blank separators between transcript and dock blocks.

use crate::tui::widgets::text;
use ratatui::text::Line;
use std::iter;

/// Appends the rows of one block, leaving out its leading separator blank row once rows are
/// already present.
pub(super) fn push_block(lines: &mut Vec<Line<'static>>, block: Vec<Line<'static>>) {
    let skip = usize::from(!lines.is_empty());
    lines.extend(block.into_iter().skip(skip));
}

/// `rows` framed by the separator blank row and the blank row of the block's trailing newline.
pub(super) fn block(rows: impl IntoIterator<Item = Line<'static>>) -> Vec<Line<'static>> {
    let rows = rows.into_iter().collect::<Vec<_>>();
    if rows.is_empty() {
        return Vec::new();
    }
    iter::once(blank_row())
        .chain(rows)
        .chain(iter::once(blank_row()))
        .collect()
}

/// A row that paints nothing, like the empty lines the overlay newlines wrapped into.
pub(super) fn blank_row() -> Line<'static> {
    text::line(Vec::new())
}
