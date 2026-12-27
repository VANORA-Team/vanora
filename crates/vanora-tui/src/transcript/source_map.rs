//! Source positions shared by transcript painting, pointer selection, and scrolling.

use std::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SourceRevision {
    document: u64,
    revision: u64,
}

/// The original source covered by one selected glyph, including a wide glyph
/// or a representation of a transformed source fragment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptSourcePoint {
    pub(crate) revision: SourceRevision,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

pub(crate) struct SourceEdit {
    pub(crate) revision: u64,
    pub(crate) removed: Range<usize>,
    pub(crate) inserted: usize,
}

pub(super) fn next_document_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Transcript {
    pub(crate) fn source_revision(&self) -> SourceRevision {
        SourceRevision {
            document: self.source_id,
            revision: self.text_revision,
        }
    }

    pub(crate) fn resolve_source(
        &self,
        revision: SourceRevision,
        mut range: Range<usize>,
    ) -> Option<Range<usize>> {
        if revision.document != self.source_id {
            return None;
        }
        let first = self
            .source_edits
            .partition_point(|edit| edit.revision <= revision.revision);
        for edit in &self.source_edits[first..] {
            if range.end <= edit.removed.start {
                continue;
            }
            if range.start < edit.removed.end {
                return None;
            }
            range = range.start - edit.removed.len() + edit.inserted
                ..range.end - edit.removed.len() + edit.inserted;
        }
        self.text.get(range.clone())?;
        Some(range)
    }

    /// Use the last layout the pointer could have seen. Autoscroll can move
    /// the pointer onto a row just beyond the painted viewport.
    pub(crate) fn source_at(
        &self,
        rows: &TranscriptRows,
        cell: TranscriptCell,
    ) -> Option<TranscriptSourcePoint> {
        let revision = rows.source_revision?;
        let index = cell.document_row.checked_sub(rows.prefix_rows)?;
        let column = usize::from(cell.column.checked_sub(rows.pad_for(cell.document_row))?);
        let cache = self.layout.borrow();
        let cache = cache.as_ref()?;
        if cache.text_revision != revision.revision {
            return None;
        }
        let (block_index, local) = block_index_at(cache.blocks.len(), &cache.line_starts, index)?;
        let mat = self.materialize_block(cache, block_index);
        point_at(&mat, local, column, revision)
    }
}

fn block_index_at(block_count: usize, starts: &[usize], row: usize) -> Option<(usize, usize)> {
    let index = starts
        .partition_point(|&start| start <= row)
        .checked_sub(1)?;
    (index < block_count).then_some((index, row - starts[index]))
}

fn point_at(
    block: &MaterializedBlock,
    row: usize,
    column: usize,
    revision: SourceRevision,
) -> Option<TranscriptSourcePoint> {
    let (view, map) = block.row_mapping(row)?;
    let span = view.glyph_at(map, column).filter(|span| span.copy)?;
    (!span.source.is_empty()).then_some(TranscriptSourcePoint {
        revision,
        start: span.source.start,
        end: span.source.end,
    })
}

impl RenderedTranscript<'_> {
    pub(crate) fn project_selection(
        &self,
        transcript: &Transcript,
        mut selection: TranscriptSelection,
        prefix_rows: usize,
        text_column: u16,
    ) -> Option<TranscriptSelection> {
        let [anchor, cursor] = selection.source;
        if let (Some(anchor), Some(cursor)) = (anchor, cursor)
            && anchor.revision == cursor.revision
        {
            transcript.resolve_source(
                anchor.revision,
                anchor.start.min(cursor.start)..anchor.end.max(cursor.end),
            )?;
        }
        let forward = selection.ordered().0 == selection.anchor;
        for (cell, point, end) in [
            (&mut selection.anchor, anchor, !forward),
            (&mut selection.cursor, cursor, forward),
        ] {
            if let Some(point) = point {
                let source = transcript.resolve_source(point.revision, point.start..point.end)?;
                // A transformed source fragment can have several painted glyphs. Preserve
                // the particular glyph the reader selected while it is still at this cell.
                let unchanged = cell
                    .document_row
                    .checked_sub(prefix_rows)
                    .zip(cell.column.checked_sub(text_column).map(usize::from))
                    .filter(|&(row, column)| {
                        block_index_at(self.blocks.len(), self.line_starts, row)
                            .and_then(|(block_index, local)| {
                                let mat = self.materialize_block(block_index);
                                point_at(&mat, local, column, self.source_revision)
                            })
                            .is_some_and(|point| {
                                point.start == source.start && point.end == source.end
                            })
                    });
                let (row, column) = unchanged.or_else(|| self.find_source(source, end))?;
                cell.document_row = prefix_rows + row;
                cell.column = text_column.saturating_add(column as u16);
            }
        }
        Some(selection)
    }

    pub(crate) fn reading_source_at(&self, row: usize) -> Option<TranscriptSourcePoint> {
        let (block_index, local) = block_index_at(self.blocks.len(), self.line_starts, row)?;
        let mat = self.materialize_block(block_index);
        let (view, map) = mat.row_mapping(local)?;
        let span = view
            .spans(map)
            .find(|span| span.copy && !span.source.is_empty())?;
        let span = span.glyph_at(span.columns.start)?;
        Some(TranscriptSourcePoint {
            revision: self.source_revision,
            start: span.source.start,
            end: span.source.end,
        })
    }

    pub(crate) fn find_source(&self, source: Range<usize>, end: bool) -> Option<(usize, usize)> {
        let first = self
            .blocks
            .partition_point(|block| block.text_end <= source.start);
        let mut found = None;
        for (index, block) in self.blocks.iter().enumerate().skip(first) {
            if block.text_start >= source.end {
                break;
            }
            let mat = self.materialize_block(index);
            for row in 0..mat.mappings.len() {
                let Some((view, map)) = mat.row_mapping(row) else {
                    continue;
                };
                for span in view
                    .spans(map)
                    .filter(|span| span.copy)
                    .filter_map(|span| span.clip_source(&source))
                {
                    let column = if end {
                        span.columns.end.saturating_sub(1)
                    } else {
                        span.columns.start
                    };
                    let point = (self.line_starts[index] + row, view.visual_column(column));
                    if !end {
                        return Some(point);
                    }
                    found = Some(point);
                }
            }
        }
        found
    }
}
