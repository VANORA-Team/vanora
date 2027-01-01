//! Keyboard and prompt-input handling shared by the TUI: key dispatch, transcript
//! search keys, alt-screen scrolling, selection-key remapping, and prompt
//! autocomplete extraction, ranking, and scheduling.

use crate::slash_commands::{
    ArgumentCompletion, ArgumentItems, COMMANDS, CommandAccess, PromptSubmission, find_command,
    slash_input,
};
use crate::*;

/// A view-only guest or an overlay that owns its keys keeps the prompt editor out of play.
fn prompt_overlay_open(app: &App) -> bool {
    app.search.is_some() || app.goal_confirmation.is_some() || request_covered(app)
}

/// Whether the keys pass by a request that waits for an answer: a view-only guest gives none, and
/// these panels take the keys before it. The transcript search and the question about a goal step
/// aside for a request instead.
fn request_covered(app: &App) -> bool {
    app.is_view_only()
        || app.access_panel.is_some()
        || app.tool_detail_focus.is_some()
        || app.login.is_some()
        || app.im_setup.is_some()
        || app.mcp_picker.is_some()
        || app.project_picker.is_some()
        || app.host_picker.is_some()
        || app.host_tasks.is_open()
        || app.model_picker.is_some()
        || app.role_model_picker.is_some()
        || app.theme_picker.is_some()
        || app.permission_preset_picker.is_some()
        || app.thinking_picker.is_some()
        || app.model_thinking_picker.is_some()
        || app.session_picker.is_some()
        || app.settings_picker.is_some()
        || app.warnings_picker.is_some()
        || app.trust_picker.is_some()
        || app.local_workspace_trust.is_some()
        || app.side_question_picker.is_some()
        || app.goal_input_owned()
        || app.compact_confirm.is_some()
        || app.bug_report_prompt.is_some()
        || app.branch_picker.is_some()
        || app.checkpoint_picker.is_some()
        || app.checkpoint_dialog.is_some()
        || app.branch_summary_picker.is_some()
        || app.branch_summary_editor.is_some()
        || app.tree_label_edit.is_some()
        || app.scoped_models_editor.is_some()
        || app.durable_panel.is_some()
}

pub(crate) fn prompt_editor_active(app: &App) -> bool {
    if app.sidebar_focused || prompt_overlay_open(app) {
        return false;
    }
    match app.state {
        RunState::Editing => true,
        RunState::Running => !app.has_prompt_blocking_session_operation(),
        RunState::AwaitingInteraction
        | RunState::Cancelling
        | RunState::Connecting
        | RunState::Uncertain
        | RunState::Unavailable => false,
    }
}

/// A single-line text editor shared by the transcript search and the picker query rows.
///
/// The value and its grapheme cursor are the edit point; the last edit kind and the last yank's
/// byte range are what a run of kills merges and what `Alt+Y` replaces. The pickers and the
/// search therefore edit their query one way and share the prompt editor's kill ring.
#[derive(Clone, Debug, Default)]
pub(crate) struct LineEditor {
    pub(crate) query: String,
    /// The cursor as a grapheme index into `query`: 0 sits before the first grapheme and the
    /// grapheme count sits after the last.
    pub(crate) cursor: usize,
    /// The kind of the last edit, so a run of kills merges into one ring entry and `Alt+Y` knows
    /// the yank it may replace.
    last_edit: SearchEdit,
    /// The byte range the last yank inserted into `query`.
    yank_range: Option<(usize, usize)>,
}

/// The editor reads as its query text, so a filtered list takes `&editor` as `&str`.
impl std::ops::Deref for LineEditor {
    type Target = str;

    fn deref(&self) -> &str {
        &self.query
    }
}

impl PartialEq<&str> for LineEditor {
    fn eq(&self, other: &&str) -> bool {
        self.query == *other
    }
}

/// The open transcript search: the query line, the query's occurrences in document order, and the
/// index of the current occurrence in `matches`.
#[derive(Default)]
pub(crate) struct TranscriptSearch {
    pub(crate) editor: LineEditor,
    pub(crate) matches: Vec<TranscriptSearchMatch>,
    pub(crate) current: usize,
    /// The corpus the last refresh searched, with the document text it was built from, so each
    /// keystroke over an unchanged document searches it again instead of rebuilding it.
    pub(crate) corpus: Option<CachedSearchCorpus>,
}

/// A search corpus and the document text it was built from.
pub(crate) struct CachedSearchCorpus {
    source: TranscriptText,
    corpus: SearchCorpus,
    query: String,
    offsets: Vec<(usize, usize)>,
}

/// The search reads as its query line: `search.query` and its editing methods are the editor's.
impl std::ops::Deref for TranscriptSearch {
    type Target = LineEditor;

    fn deref(&self) -> &LineEditor {
        &self.editor
    }
}

impl std::ops::DerefMut for TranscriptSearch {
    fn deref_mut(&mut self) -> &mut LineEditor {
        &mut self.editor
    }
}

/// One occurrence of the search query in the transcript.
///
/// An occurrence that matches across a line break covers a segment on each row it touches, so the
/// counter counts occurrences rather than rows and the painter can highlight every covered column.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptSearchMatch {
    pub(crate) segments: Vec<SearchSegment>,
}

/// The display columns one row of a search occurrence covers: `start..end`, half-open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SearchSegment {
    pub(crate) row: usize,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// The kind of the last transcript-search query edit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SearchEdit {
    #[default]
    Other,
    Kill,
    Yank,
}

impl TranscriptSearch {
    /// An empty search with the cursor at the end of the query.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The document row the current occurrence starts on, or `None` while nothing matches.
    pub(crate) fn current_row(&self) -> Option<usize> {
        self.matches
            .get(self.current)
            .and_then(|search_match| search_match.segments.first())
            .map(|segment| segment.row)
    }
}

impl LineEditor {
    /// An editor over `query` with the cursor at its end.
    pub(crate) fn at_end(query: impl Into<String>) -> Self {
        let query = query.into();
        Self {
            cursor: query.graphemes(true).count(),
            query,
            ..Self::default()
        }
    }

    /// An editor over `query` with the cursor at grapheme `cursor`, clamped to the query.
    #[cfg(test)]
    pub(crate) fn at(query: impl Into<String>, cursor: usize) -> Self {
        let mut editor = Self::at_end(query);
        editor.set_cursor(cursor);
        editor
    }

    /// The query text.
    pub(crate) fn as_str(&self) -> &str {
        &self.query
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.query.is_empty()
    }

    /// Empties the query and returns the cursor to its start.
    pub(crate) fn clear(&mut self) {
        self.query.clear();
        self.cursor = 0;
        self.last_edit = SearchEdit::Other;
        self.yank_range = None;
    }

    fn graphemes(&self) -> Vec<&str> {
        self.query.graphemes(true).collect()
    }

    /// The byte offset of the cursor in `query`.
    fn cursor_byte(&self) -> usize {
        self.grapheme_byte(self.cursor)
    }

    /// The byte offset of grapheme `index`, or the query length past its last grapheme.
    fn grapheme_byte(&self, index: usize) -> usize {
        self.query
            .grapheme_indices(true)
            .nth(index)
            .map_or(self.query.len(), |(byte, _)| byte)
    }

    pub(crate) fn set_cursor(&mut self, cursor: usize) {
        self.cursor = cursor.min(self.query.graphemes(true).count());
        self.last_edit = SearchEdit::Other;
        self.yank_range = None;
    }

    pub(crate) fn move_left(&mut self) {
        self.set_cursor(self.cursor.saturating_sub(1));
    }

    pub(crate) fn move_right(&mut self) {
        self.set_cursor(self.cursor.saturating_add(1));
    }

    pub(crate) fn move_word_left(&mut self) {
        let graphemes = self.graphemes();
        let cursor = prompt_word_cursor_left(&graphemes, self.cursor);
        self.set_cursor(cursor);
    }

    pub(crate) fn move_word_right(&mut self) {
        let graphemes = self.graphemes();
        let cursor = prompt_word_cursor_right(&graphemes, self.cursor);
        self.set_cursor(cursor);
    }

    pub(crate) fn insert(&mut self, text: &str) {
        let byte = self.cursor_byte();
        self.query.insert_str(byte, text);
        // Recompute the cursor instead of adding the pasted graphemes: a combining mark can join
        // the grapheme before it, so the count before the cursor is not the old count plus one.
        self.cursor = self.query[..byte + text.len()].graphemes(true).count();
        self.last_edit = SearchEdit::Other;
        self.yank_range = None;
    }

    /// Removes the grapheme before the cursor, reporting whether the query changed.
    pub(crate) fn delete_backward(&mut self) -> bool {
        let graphemes = self.graphemes();
        let cursor = self.cursor.min(graphemes.len());
        if cursor == 0 {
            return false;
        }
        let start = self.grapheme_byte(cursor - 1);
        let end = self.grapheme_byte(cursor);
        self.query.replace_range(start..end, "");
        self.cursor = cursor - 1;
        self.last_edit = SearchEdit::Other;
        self.yank_range = None;
        true
    }

    /// Removes the grapheme after the cursor, reporting whether the query changed.
    pub(crate) fn delete_forward(&mut self) -> bool {
        let graphemes = self.graphemes();
        let cursor = self.cursor.min(graphemes.len());
        if cursor == graphemes.len() {
            return false;
        }
        let start = self.grapheme_byte(cursor);
        let end = self.grapheme_byte(cursor + 1);
        self.query.replace_range(start..end, "");
        self.last_edit = SearchEdit::Other;
        self.yank_range = None;
        true
    }

    /// Deletes before the cursor without saving the removed text in the kill ring.
    pub(crate) fn delete_to_start(&mut self) -> bool {
        let end = self.cursor_byte();
        if end == 0 {
            return false;
        }
        self.query.drain(..end);
        self.set_cursor(0);
        true
    }

    /// Kills the grapheme range `start..end` into the prompt editor's kill ring, reporting whether
    /// the query changed.
    fn kill(&mut self, ring: &mut KillRing, start: usize, end: usize, prepend: bool) -> bool {
        let graphemes = self.graphemes();
        let start = start.min(graphemes.len());
        let end = end.min(graphemes.len());
        if start >= end {
            return false;
        }
        let byte_start = self.grapheme_byte(start);
        let byte_end = self.grapheme_byte(end);
        let killed = self.query[byte_start..byte_end].to_owned();
        let accumulate = self.last_edit == SearchEdit::Kill;
        ring.kill(&killed, prepend, accumulate);
        self.query.replace_range(byte_start..byte_end, "");
        self.cursor = start;
        self.last_edit = SearchEdit::Kill;
        self.yank_range = None;
        true
    }

    fn kill_word_backward(&mut self, ring: &mut KillRing) -> bool {
        let graphemes = self.graphemes();
        let cursor = self.cursor.min(graphemes.len());
        let start = prompt_word_cursor_left(&graphemes, cursor);
        self.kill(ring, start, cursor, true)
    }

    fn kill_word_forward(&mut self, ring: &mut KillRing) -> bool {
        let graphemes = self.graphemes();
        let cursor = self.cursor.min(graphemes.len());
        let end = prompt_word_cursor_right(&graphemes, cursor);
        self.kill(ring, cursor, end, false)
    }

    fn kill_to_line_start(&mut self, ring: &mut KillRing) -> bool {
        let cursor = self.cursor.min(self.query.graphemes(true).count());
        self.kill(ring, 0, cursor, true)
    }

    fn kill_to_line_end(&mut self, ring: &mut KillRing) -> bool {
        let end = self.query.graphemes(true).count();
        let cursor = self.cursor.min(end);
        self.kill(ring, cursor, end, false)
    }

    fn yank(&mut self, ring: &KillRing) -> bool {
        let Some(killed) = ring.newest().map(str::to_owned) else {
            return false;
        };
        let byte = self.cursor_byte();
        let byte_end = byte + killed.len();
        self.query.insert_str(byte, &killed);
        self.cursor = self.query[..byte_end].graphemes(true).count();
        self.last_edit = SearchEdit::Yank;
        self.yank_range = Some((byte, byte_end));
        true
    }

    fn yank_pop(&mut self, ring: &mut KillRing) -> bool {
        if self.last_edit != SearchEdit::Yank || ring.len() <= 1 {
            return false;
        }
        let Some((byte_start, byte_end)) = self.yank_range else {
            return false;
        };
        let Some(previous) = ring.newest().map(str::to_owned) else {
            return false;
        };
        if self.query.get(byte_start..byte_end) != Some(previous.as_str()) {
            return false;
        }
        self.query.replace_range(byte_start..byte_end, "");
        ring.rotate();
        let Some(next) = ring.newest().map(str::to_owned) else {
            return false;
        };
        self.query.insert_str(byte_start, &next);
        let byte_end = byte_start + next.len();
        self.cursor = self.query[..byte_end].graphemes(true).count();
        self.last_edit = SearchEdit::Yank;
        self.yank_range = Some((byte_start, byte_end));
        true
    }
}

/// A run of graphemes on one row with the same byte length and display width.
/// A long run, such as a tool card's border, needs only one source mapping.
struct SearchSpan {
    text_start: usize,
    text_end: usize,
    row: usize,
    column: usize,
    byte_stride: usize,
    column_stride: usize,
}

impl SearchSpan {
    /// Round a match that starts or ends inside a grapheme out to its whole cell.
    fn match_columns(&self, start: usize, end: usize) -> std::ops::Range<usize> {
        let first = (start.max(self.text_start) - self.text_start) / self.byte_stride;
        let last = (end.min(self.text_end) - self.text_start).div_ceil(self.byte_stride);
        self.column + first * self.column_stride..self.column + last * self.column_stride
    }
}

/// The searchable text of the transcript and where each byte of it came from.
struct SearchCorpus {
    text: String,
    /// `text` with its ASCII letters lowercased, so every byte offset is the same as in `text`.
    folded: String,
    /// The Kelvin sign is the only non-ASCII character that lowercases to ASCII.
    kelvin_signs: usize,
    spans: Vec<SearchSpan>,
}

/// The Kelvin sign, which lowercases to an ASCII `k`.
const KELVIN_SIGN: char = '\u{212a}';

/// Every occurrence of `query` in `lines`, in document order, ignoring case.
///
/// The corpus collapses each run of whitespace to one space, including the line break between two
/// rows, so a query with spaces matches text that wrapped or was laid out over several rows. An
/// empty query matches nothing, so a freshly opened search reports no matches instead of every
/// position.
///
/// [`refresh_transcript_search`] does the same over the corpus it keeps between keystrokes.
#[cfg(test)]
pub(crate) fn transcript_search_matches(
    query: &str,
    lines: &TranscriptText,
) -> Vec<TranscriptSearchMatch> {
    let query = normalize_search_query(query);
    if query.is_empty() {
        return Vec::new();
    }
    find_search_corpus_matches(&build_search_corpus(lines.lines()), &query)
}

/// The query with each run of whitespace collapsed to one space and the ends trimmed, matching
/// the form the corpus normalises the transcript into.
fn normalize_search_query(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The search corpus of `lines`, with the whitespace between words and rows collapsed to one
/// space each.
fn build_search_corpus<'a>(lines: impl Iterator<Item = &'a str>) -> SearchCorpus {
    let mut text = String::new();
    let mut spans = Vec::new();
    let mut pending_separator = false;
    for (row, line) in lines.enumerate() {
        let mut column = 0usize;
        // A run of one-byte, one-column graphemes shares one span, which keeps the span count
        // near the word count instead of the character count on a long transcript.
        let mut run: Option<(usize, usize)> = None;
        if line.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
            // Every grapheme of a printable ASCII row is one byte and one column, and the space is
            // its only whitespace, so the row is read a word at a time instead of a grapheme at a
            // time; the spans come out the same.
            let bytes = line.as_bytes();
            let mut index = 0usize;
            while index < bytes.len() {
                if bytes[index] == b' ' {
                    close_search_run(&mut spans, &text, &mut run, row);
                    if !text.is_empty() {
                        pending_separator = true;
                    }
                    index += 1;
                    continue;
                }
                let end = bytes[index..]
                    .iter()
                    .position(|byte| *byte == b' ')
                    .map_or(bytes.len(), |offset| index + offset);
                if pending_separator {
                    text.push(' ');
                    pending_separator = false;
                }
                if run.is_none() {
                    run = Some((text.len(), index));
                }
                text.push_str(&line[index..end]);
                index = end;
            }
            close_search_run(&mut spans, &text, &mut run, row);
            if !text.is_empty() {
                pending_separator = true;
            }
            continue;
        }
        for grapheme in line.graphemes(true) {
            let width = grapheme_width(grapheme);
            if grapheme.chars().all(char::is_whitespace) {
                close_search_run(&mut spans, &text, &mut run, row);
                if !text.is_empty() {
                    pending_separator = true;
                }
                column += width;
                continue;
            }
            if pending_separator {
                text.push(' ');
                pending_separator = false;
            }
            if grapheme.len() == 1 && width == 1 {
                if run.is_none() {
                    run = Some((text.len(), column));
                }
                text.push_str(grapheme);
            } else {
                close_search_run(&mut spans, &text, &mut run, row);
                let text_start = text.len();
                text.push_str(grapheme);
                let byte_stride = grapheme.len();
                if let Some(last) = spans.last_mut()
                    && last.row == row
                    && last.text_end == text_start
                    && last.byte_stride == byte_stride
                    && last.column_stride == width
                {
                    last.text_end = text.len();
                } else {
                    spans.push(SearchSpan {
                        text_start,
                        text_end: text.len(),
                        row,
                        column,
                        byte_stride,
                        column_stride: width,
                    });
                }
            }
            column += width;
        }
        close_search_run(&mut spans, &text, &mut run, row);
        if !text.is_empty() {
            pending_separator = true;
        }
    }
    SearchCorpus {
        folded: text.to_ascii_lowercase(),
        kelvin_signs: text.matches(KELVIN_SIGN).count(),
        text,
        spans,
    }
}

impl SearchCorpus {
    /// Rebuild the changed rows and return the byte length that stayed stable.
    fn replace_suffix(&mut self, source: &TranscriptText, stable_rows: usize) -> usize {
        let first_changed_span = self.spans.partition_point(|span| span.row < stable_rows);
        self.spans.truncate(first_changed_span);
        let stable_bytes = self.spans.last().map_or(0, |span| span.text_end);
        self.kelvin_signs -= self.text[stable_bytes..].matches(KELVIN_SIGN).count();
        self.text.truncate(stable_bytes);
        self.folded.truncate(stable_bytes);

        let suffix = build_search_corpus(source.lines_from(stable_rows));
        self.kelvin_signs += suffix.kelvin_signs;
        if !self.text.is_empty() && !suffix.text.is_empty() {
            self.text.push(' ');
            self.folded.push(' ');
        }
        let offset = self.text.len();
        self.text.push_str(&suffix.text);
        self.folded.push_str(&suffix.folded);
        self.spans.extend(suffix.spans.into_iter().map(|mut span| {
            span.text_start += offset;
            span.text_end += offset;
            span.row += stable_rows;
            span
        }));
        stable_bytes
    }
}

/// Closes the current run of single-byte, single-column graphemes.
fn close_search_run(
    spans: &mut Vec<SearchSpan>,
    text: &str,
    run: &mut Option<(usize, usize)>,
    row: usize,
) {
    let Some((text_start, column)) = run.take() else {
        return;
    };
    spans.push(SearchSpan {
        text_start,
        text_end: text.len(),
        row,
        column,
        byte_stride: 1,
        column_stride: 1,
    });
}

/// The non-overlapping occurrences of the normalised `query` in `corpus`.
#[cfg(test)]
fn find_search_corpus_matches(corpus: &SearchCorpus, query: &str) -> Vec<TranscriptSearchMatch> {
    let mut matches = Vec::new();
    search_corpus_from(corpus, query, 0, |_, _, found| matches.push(found));
    matches
}

fn search_corpus_from(
    corpus: &SearchCorpus,
    query: &str,
    mut from: usize,
    mut push: impl FnMut(usize, usize, TranscriptSearchMatch),
) {
    let mut span_index = corpus.spans.partition_point(|span| span.text_end <= from);
    // An ASCII query character only matches an ASCII character ignoring case, the Kelvin sign
    // aside, so without one in the corpus a plain search of the folded text finds the same
    // occurrences at the same offsets as comparing character by character.
    let folded_query =
        (query.is_ascii() && corpus.kelvin_signs == 0).then(|| query.to_ascii_lowercase());
    let next_match = |from: usize| match &folded_query {
        Some(needle) => corpus.folded[from..]
            .find(needle.as_str())
            .map(|offset| (from + offset, from + offset + needle.len())),
        None => find_ignore_case(&corpus.text, query, from),
    };
    while let Some((start, end)) = next_match(from) {
        while span_index < corpus.spans.len() && corpus.spans[span_index].text_end <= start {
            span_index += 1;
        }
        let mut segments: Vec<SearchSegment> = Vec::new();
        for span in &corpus.spans[span_index..] {
            if span.text_start >= end {
                break;
            }
            if span.text_end <= start {
                continue;
            }
            let columns = span.match_columns(start, end);
            if let Some(previous) = segments.last_mut()
                && previous.row == span.row
                && columns.start <= previous.end
            {
                previous.end = previous.end.max(columns.end);
            } else {
                segments.push(SearchSegment {
                    row: span.row,
                    start: columns.start,
                    end: columns.end,
                });
            }
        }
        while span_index < corpus.spans.len() && corpus.spans[span_index].text_end <= end {
            span_index += 1;
        }
        if !segments.is_empty() {
            push(start, end, TranscriptSearchMatch { segments });
        }
        from = end;
    }
}

/// The first occurrence of `needle` at or after byte `from` in `haystack`, ignoring case, as the
/// half-open byte range it covers.
fn find_ignore_case(haystack: &str, needle: &str, from: usize) -> Option<(usize, usize)> {
    for (offset, _) in haystack[from..].char_indices() {
        let start = from + offset;
        if let Some(end) = match_ignore_case_at(haystack, start, needle) {
            return Some((start, end));
        }
    }
    None
}

/// The byte offset just past `needle` when it matches `haystack` from byte `start`, ignoring case.
fn match_ignore_case_at(haystack: &str, start: usize, needle: &str) -> Option<usize> {
    let mut end = start;
    let mut haystack = haystack[start..].chars();
    for expected in needle.chars() {
        let actual = haystack.next()?;
        if actual != expected && !actual.to_lowercase().eq(expected.to_lowercase()) {
            return None;
        }
        end += actual.len_utf8();
    }
    Some(end)
}

/// Recomputes the open search's matches from the last painted transcript rows and moves the
/// transcript to the first occurrence.
pub(crate) fn refresh_transcript_search(app: &mut App) {
    if let Some(search) = app.search.as_mut() {
        update_search_matches(search, &app.last_transcript_text);
        search.current = 0;
        scroll_to_transcript_search_match(app);
    }
}

/// Refresh streaming or reflowed text without moving the reader to the first match.
pub(crate) fn refresh_transcript_search_document(app: &mut App) -> bool {
    let Some(search) = app.search.as_mut() else {
        return false;
    };
    if search.query.is_empty() {
        return false;
    }
    let changed = update_search_matches(search, &app.last_transcript_text);
    search.current = search.current.min(search.matches.len().saturating_sub(1));
    changed
}

fn update_search_matches(search: &mut TranscriptSearch, text: &TranscriptText) -> bool {
    let query = normalize_search_query(&search.query);
    if query.is_empty() {
        let changed = !search.matches.is_empty();
        search.matches.clear();
        search.corpus = None;
        return changed;
    }
    let cached = search.corpus.get_or_insert_with(|| CachedSearchCorpus {
        source: text.clone(),
        corpus: build_search_corpus(text.lines()),
        query: String::new(),
        offsets: Vec::new(),
    });
    let same_rows = cached.source.same_rows(text);
    if same_rows && cached.query == query {
        return false;
    }
    let stable_bytes = if same_rows {
        cached.corpus.text.len()
    } else {
        let stable_rows = cached.source.common_prefix_rows(text);
        let stable = cached.corpus.replace_suffix(text, stable_rows);
        cached.source = text.clone();
        stable
    };
    let from = if cached.query == query {
        // A match that crosses the first changed byte can start at most four
        // UTF-8 bytes per query character before it, including Unicode case folds.
        let mut scan = stable_bytes.saturating_sub(query.chars().count().saturating_mul(4));
        while !cached.corpus.text.is_char_boundary(scan) {
            scan -= 1;
        }
        let keep = cached.offsets.partition_point(|(start, _)| *start < scan);
        cached.offsets.truncate(keep);
        search.matches.truncate(keep);
        cached
            .offsets
            .last()
            .map_or(scan, |(_, end)| scan.max(*end))
    } else {
        cached.offsets.clear();
        search.matches.clear();
        cached.query = query.clone();
        0
    };
    search_corpus_from(&cached.corpus, &query, from, |start, end, found| {
        cached.offsets.push((start, end));
        search.matches.push(found);
    });
    true
}

/// Scrolls the transcript so the current match sits in the middle of the window.
fn scroll_to_transcript_search_match(app: &mut App) {
    let offset = {
        let Some(search) = app.search.as_ref() else {
            return;
        };
        let Some(row) = search.current_row() else {
            return;
        };
        transcript_center_offset(app, row)
    };
    app.scroll_from_bottom = offset;
    app.freeze_transcript_scroll();
}

/// Scrolls the transcript so document row `row` sits in the middle of the window.
pub(crate) fn center_transcript_row(app: &mut App, row: usize) {
    app.scroll_from_bottom = transcript_center_offset(app, row);
    app.freeze_transcript_scroll();
}

/// The `scroll_from_bottom` that puts document row `row` in the middle of the transcript window.
fn transcript_center_offset(app: &App, row: usize) -> usize {
    let total = app.document_rows;
    let rows = app.transcript_rows.max(1);
    total
        .saturating_sub(1 + row + rows / 2)
        .min(total.saturating_sub(1))
}

/// The `scroll_from_bottom` that walks the transcript to the user prompt before or after the
/// prompt the window shows in its middle row.
///
/// `transcript_center_offset` leaves the centred row on the window's middle row, so the middle row
/// is what a prompt jump measures from: the same key walks the prompts one at a time, and a jump
/// with no prompt on that side of the middle keeps the offset it had.
fn adjacent_prompt_offset(app: &App, forward: bool) -> usize {
    let total = app.document_rows;
    let rows = app.transcript_rows.max(1);
    let top = total
        .saturating_sub(rows)
        .saturating_sub(app.scroll_from_bottom);
    let middle = top.saturating_add(rows.saturating_sub(1) / 2);
    let target = if forward {
        app.last_user_prompt_rows.iter().find(|row| **row > middle)
    } else {
        app.last_user_prompt_rows
            .iter()
            .rev()
            .find(|row| **row < middle)
    };
    target.map_or(app.scroll_from_bottom, |&row| {
        transcript_center_offset(app, row)
    })
}

/// Recomputes the matches of an open search when the last frame already reported the text.
///
/// A search that just opened has no reported text yet: the frame that paints it reports the rows
/// while the search is open, and the caller recomputes the matches right after that frame.
fn refresh_transcript_search_if_ready(app: &mut App) {
    if app.last_transcript_text.is_empty() {
        return;
    }
    refresh_transcript_search(app);
}

/// Opens the transcript search on `query`.
///
/// The text a search matches against is reported by the frame that paints it while the search is
/// open, so the first match set is computed right after that frame.
pub(crate) fn open_transcript_search(app: &mut App, query: &str) {
    let mut search = TranscriptSearch::new();
    search.editor = LineEditor::at_end(sanitize_single_line(query.trim()));
    app.search = Some(search);
    app.search_pending_refresh = true;
}

/// Makes match `index` of the open search the current one and brings it to the middle of the
/// window.
pub(crate) fn select_transcript_search_match(app: &mut App, index: usize) {
    if let Some(search) = app.search.as_mut() {
        if index >= search.matches.len() {
            return;
        }
        search.current = index;
    }
    scroll_to_transcript_search_match(app);
}

/// Moves the open search to the next match, wrapping at the ends.
pub(crate) fn step_transcript_search(app: &mut App, forward: bool) {
    if let Some(search) = app.search.as_mut() {
        let count = search.matches.len();
        if count == 0 {
            return;
        }
        search.current = if forward {
            (search.current + 1) % count
        } else {
            (search.current + count - 1) % count
        };
    }
    scroll_to_transcript_search_match(app);
}

/// Inserts a bracketed paste into the open search's query at the cursor.
///
/// The search box is a single line, so the paste's line breaks and control characters become
/// spaces; the grapheme cursor then stays valid.
pub(crate) fn insert_transcript_search_paste(app: &mut App, text: &str) {
    let pasted = normalize_bracketed_paste(text).replace('\n', " ");
    let pasted = sanitize_single_line(&pasted);
    let Some(search) = app.search.as_mut() else {
        return;
    };
    search.insert(&pasted);
    refresh_transcript_search(app);
}

/// Handles one key while the transcript search is open.
///
/// The search owns every key: it edits the query and walks the matches, and nothing types into the
/// prompt editor. The prompt keeps its draft for when the search closes. Reopening the search
/// closes it, so the search key toggles like pi's.
pub(crate) fn handle_transcript_search_key(
    app: &mut App,
    keymap: &keymap::Keymap,
    key: &KeyEvent,
) -> Action {
    if keymap.matches(key, keymap::ALT_SCREEN_SEARCH)
        || keymap.matches(key, keymap::ALT_SCREEN_SEARCH_CLOSE)
        || key.code == KeyCode::Esc
    {
        app.search = None;
        return Action::None;
    }
    if keymap.matches(key, keymap::ALT_SCREEN_SEARCH_PREVIOUS) {
        step_transcript_search(app, false);
        return Action::None;
    }
    if keymap.matches(key, keymap::ALT_SCREEN_SEARCH_NEXT) {
        step_transcript_search(app, true);
        return Action::None;
    }

    let changed = {
        let Some(search) = app.search.as_mut() else {
            return Action::None;
        };
        edit_query_line(search, &mut app.prompt_kill_ring, keymap, key)
    };
    // Only a query edit recomputes the matches; moving the cursor leaves them and the scroll where
    // they are. The text they match against is reported by the frame that paints it, so the first
    // keystrokes after opening wait for that frame.
    if changed {
        refresh_transcript_search_if_ready(app);
    }
    Action::None
}

/// Applies one editor key to a query line, reporting whether the query text changed.
///
/// The keys are the prompt editor's single-line subset, so the search and every picker query edit
/// text the way the prompt does and share its kill ring. Moving the cursor reports `false`, so a
/// caller only recomputes its filter or its matches for a real query change.
pub(crate) fn edit_query_line(
    line: &mut LineEditor,
    ring: &mut KillRing,
    keymap: &keymap::Keymap,
    key: &KeyEvent,
) -> bool {
    if keymap.matches(key, keymap::EDITOR_CURSOR_LEFT) {
        line.move_left();
        false
    } else if keymap.matches(key, keymap::EDITOR_CURSOR_RIGHT) {
        line.move_right();
        false
    } else if keymap.matches(key, keymap::EDITOR_CURSOR_LINE_START) {
        line.set_cursor(0);
        false
    } else if keymap.matches(key, keymap::EDITOR_CURSOR_LINE_END) {
        let end = line.query.graphemes(true).count();
        line.set_cursor(end);
        false
    } else if keymap.matches(key, keymap::EDITOR_CURSOR_WORD_LEFT) {
        line.move_word_left();
        false
    } else if keymap.matches(key, keymap::EDITOR_CURSOR_WORD_RIGHT) {
        line.move_word_right();
        false
    } else if editor_delete_char_backward(key, keymap)
        // Ctrl+Backspace stays a one-grapheme backspace in a query, the alias the prompt editor
        // keeps; the picker's own binding for it only fires while the query is empty.
        || (key.code == KeyCode::Backspace && key.modifiers.contains(KeyModifiers::CONTROL))
    {
        line.delete_backward()
    } else if keymap.matches(key, keymap::EDITOR_DELETE_CHAR_FORWARD) {
        line.delete_forward()
    } else if keymap.matches(key, keymap::EDITOR_DELETE_WORD_BACKWARD) {
        line.kill_word_backward(ring)
    } else if keymap.matches(key, keymap::EDITOR_DELETE_WORD_FORWARD) {
        line.kill_word_forward(ring)
    } else if keymap.matches(key, keymap::EDITOR_DELETE_TO_LINE_START) {
        line.kill_to_line_start(ring)
    } else if keymap.matches(key, keymap::EDITOR_DELETE_TO_LINE_END) {
        line.kill_to_line_end(ring)
    } else if keymap.matches(key, keymap::EDITOR_YANK) {
        line.yank(ring)
    } else if keymap.matches(key, keymap::EDITOR_YANK_POP) {
        line.yank_pop(ring)
    } else if let KeyCode::Char(character) = key.code
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        line.insert(&character.to_string());
        true
    } else {
        false
    }
}

/// Pi's alternate-screen transcript actions, translated to `App::scroll_from_bottom`.
///
/// The page steps use the transcript rows of the last painted frame with the four-row overlap pi
/// keeps, and the prompt jumps the user prompt rows of that frame; the search keys run their own
/// handler, which scrolls to the selected occurrence.
pub(crate) fn alt_screen_scroll(
    app: &App,
    keymap: &keymap::Keymap,
    key: &KeyEvent,
) -> Option<usize> {
    let rows = app.transcript_rows.max(1);
    let page = rows.saturating_sub(4).max(1);
    let scroll = app.scroll_from_bottom;
    if keymap.matches(key, keymap::ALT_SCREEN_PAGE_UP) {
        Some(scroll.saturating_add(page))
    } else if keymap.matches(key, keymap::ALT_SCREEN_PAGE_DOWN) {
        Some(scroll.saturating_sub(page))
    } else if keymap.matches(key, keymap::ALT_SCREEN_HALF_PAGE_UP) {
        Some(scroll.saturating_add((rows / 2).max(1)))
    } else if keymap.matches(key, keymap::ALT_SCREEN_HALF_PAGE_DOWN) {
        Some(scroll.saturating_sub((rows / 2).max(1)))
    } else if keymap.matches(key, keymap::ALT_SCREEN_LINE_UP) {
        Some(scroll.saturating_add(1))
    } else if keymap.matches(key, keymap::ALT_SCREEN_LINE_DOWN) {
        Some(scroll.saturating_sub(1))
    } else if keymap.matches(key, keymap::ALT_SCREEN_PREVIOUS_PROMPT) {
        Some(adjacent_prompt_offset(app, false))
    } else if keymap.matches(key, keymap::ALT_SCREEN_NEXT_PROMPT) {
        Some(adjacent_prompt_offset(app, true))
    } else if keymap.matches(key, keymap::ALT_SCREEN_TOP) {
        // The scroll setter clamps this to the first row of the document.
        Some(usize::MAX)
    } else if keymap.matches(key, keymap::ALT_SCREEN_BOTTOM) {
        Some(0)
    } else {
        None
    }
}

/// Translate configured Pi selection actions to the canonical keys handled by
/// pickers. Canonical selection keys that were remapped away become no-ops so a
/// user override fully replaces the old key instead of shadowing it.
pub(super) fn remap_selection_key(keymap: &keymap::Keymap, key: &KeyEvent) -> KeyEvent {
    let canonical = if keymap.matches(key, keymap::SELECT_UP) {
        Some(KeyCode::Up)
    } else if keymap.matches(key, keymap::SELECT_DOWN) {
        Some(KeyCode::Down)
    } else if keymap.matches(key, keymap::SELECT_PAGE_UP) {
        Some(KeyCode::PageUp)
    } else if keymap.matches(key, keymap::SELECT_PAGE_DOWN) {
        Some(KeyCode::PageDown)
    } else if keymap.matches(key, keymap::SELECT_CONFIRM) {
        Some(KeyCode::Enter)
    } else if keymap.matches(key, keymap::SELECT_CANCEL) {
        Some(KeyCode::Esc)
    } else {
        None
    };
    if let Some(canonical) = canonical {
        return KeyEvent::new(canonical, KeyModifiers::NONE);
    }
    if matches!(
        key.code,
        KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Enter
            | KeyCode::Esc
    ) {
        return KeyEvent::new(KeyCode::Null, KeyModifiers::NONE);
    }
    *key
}

/// Whether `key` deletes the character before the prompt cursor.
///
/// Pi also accepts Shift+Backspace here, so a terminal that reports the shifted pair instead of a
/// bare Backspace still deletes.
fn editor_delete_char_backward(key: &KeyEvent, keymap: &keymap::Keymap) -> bool {
    keymap.matches(key, keymap::EDITOR_DELETE_CHAR_BACKWARD)
        || (key.code == KeyCode::Backspace && key.modifiers == KeyModifiers::SHIFT)
}

/// Whether `key` deletes the character after the prompt cursor, Shift+Delete included.
fn editor_delete_char_forward(key: &KeyEvent, keymap: &keymap::Keymap) -> bool {
    keymap.matches(key, keymap::EDITOR_DELETE_CHAR_FORWARD)
        || (key.code == KeyCode::Delete && key.modifiers == KeyModifiers::SHIFT)
}

/// The copy a live mouse selection asks for: the prompt's screen selection, else a selection made
/// inside a card's viewport, else the transcript's drag selection, else `None` when nothing is
/// selected.
pub(crate) fn selection_copy_action(app: &App) -> Option<Action> {
    if app
        .prompt_selection
        .is_some_and(|selection| selection.dragged)
    {
        return Some(Action::CopyPromptSelection);
    }
    if app
        .card_selection
        .is_some_and(|selection| selection.dragged)
    {
        return Some(Action::CopyCardSelection);
    }
    if app
        .transcript_selection
        .is_some_and(|selection| selection.dragged)
    {
        return Some(Action::CopyTranscriptSelection);
    }
    if app.band_path_selection.is_some() {
        return Some(Action::CopyPathSelection);
    }
    None
}

fn prompt_jump_direction(key: &KeyEvent, keymap: &keymap::Keymap) -> Option<PromptJumpDirection> {
    if keymap.matches(key, keymap::EDITOR_JUMP_FORWARD) {
        Some(PromptJumpDirection::Forward)
    } else if keymap.matches(key, keymap::EDITOR_JUMP_BACKWARD) {
        Some(PromptJumpDirection::Backward)
    } else {
        None
    }
}

fn replace_backslash_enter_with_newline(app: &mut App) -> bool {
    let cursor = app.cursor.min(app.prompt.graphemes(true).count());
    if app.prompt.graphemes(true).take(cursor).last() != Some("\\") {
        return false;
    }

    app.delete_before_cursor();
    app.insert_char('\n');
    true
}

fn prompt_autocomplete_separator(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '，' | '．'
                | '：'
                | '；'
                | '！'
                | '？'
                | '（'
                | '）'
                | '［'
                | '］'
                | '｛'
                | '｝'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '…'
                | '—'
        )
}

fn prompt_path_delimiter(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '"' | '\'' | '=') || prompt_autocomplete_separator(ch)
}

fn prompt_is_wrapper(ch: char) -> bool {
    matches!(ch, '(' | '[' | '{' | '<' | '`')
}

fn prompt_autocomplete_token_start(text: &str, at_byte: usize) -> bool {
    let before_at = &text[..at_byte];
    let mut token_start = before_at.len();
    for (byte, ch) in before_at.char_indices().rev() {
        if prompt_is_wrapper(ch) {
            token_start = byte;
        } else {
            break;
        }
    }
    token_start == 0
        || before_at[..token_start]
            .chars()
            .next_back()
            .is_some_and(prompt_autocomplete_separator)
}

fn extract_prompt_at_prefix(prompt: &str, cursor_byte: usize) -> Option<PromptAutocompleteKey> {
    let prompt_before_cursor = prompt.get(..cursor_byte)?;
    let line_start = prompt_before_cursor
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let text = &prompt_before_cursor[line_start..];

    let mut open_quote = None;
    let mut in_quotes = false;
    for (byte, ch) in text.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
            open_quote = in_quotes.then_some(byte);
        }
    }
    if in_quotes
        && let Some(quote_byte) = open_quote
        && quote_byte > 0
        && text[..quote_byte].ends_with('@')
    {
        let at_byte = quote_byte - 1;
        if prompt_autocomplete_token_start(text, at_byte) {
            let prefix = &text[at_byte..];
            return Some(PromptAutocompleteKey {
                prefix: prefix.to_owned(),
                replacement_start: line_start + at_byte,
                cursor_byte,
                context: PromptAutocompleteContext::Path,
            });
        }
    }

    let mut token_start = 0;
    for (byte, ch) in text.char_indices() {
        if prompt_path_delimiter(ch) {
            token_start = byte + ch.len_utf8();
        }
    }
    while text[token_start..]
        .chars()
        .next()
        .is_some_and(prompt_is_wrapper)
    {
        token_start += text[token_start..].chars().next()?.len_utf8();
    }
    if !text[token_start..].starts_with('@') {
        return None;
    }

    Some(PromptAutocompleteKey {
        prefix: text[token_start..].to_owned(),
        replacement_start: line_start + token_start,
        cursor_byte,
        context: PromptAutocompleteContext::Path,
    })
}

pub(crate) fn prompt_model_autocomplete_item(
    provider: &str,
    model: &str,
    name: Option<&str>,
) -> PromptAutocompleteItem {
    let value = format!("{provider}/{model}");
    let description = name
        .filter(|name| !name.is_empty() && *name != model)
        .unwrap_or_default()
        .to_owned();
    // The menu names the model with its provider; completing it still inserts the
    // `provider/model` value the command takes.
    PromptAutocompleteItem {
        label: model_with_provider(provider, model),
        value,
        description,
        ..Default::default()
    }
}

impl From<&vanora_core::runtime::ModelRecord> for PromptAutocompleteItem {
    fn from(model: &vanora_core::runtime::ModelRecord) -> Self {
        Self {
            model_rank: model.rank(),
            model_label: model.label().map(str::to_owned),
            fast_description: model.fast_description().map(str::to_owned),
            ..prompt_model_autocomplete_item(&model.provider, &model.id, Some(&model.name))
        }
    }
}

pub(crate) fn remote_model_catalog(
    models: impl IntoIterator<Item = RemoteModel>,
) -> RemoteModelCatalog {
    let mut catalog = RemoteModelCatalog::default();
    let mut seen = HashSet::new();
    for model in models {
        let mut item = PromptAutocompleteItem {
            model_rank: model.rank,
            model_label: model.label.clone(),
            ..prompt_model_autocomplete_item(&model.provider, &model.id, Some(&model.name))
        };
        if seen.insert(item.value.clone()) {
            if model.supports_fast {
                item.fast_description = Some(
                    model
                        .fast_description
                        .unwrap_or_else(|| "increased usage".into()),
                );
            }
            catalog.items.push(item);
            catalog.scoped_options.push(ScopedModelOption {
                provider: model.provider,
                model_id: model.id,
                name: model.name,
                label: model.label,
            });
        }
    }
    catalog
}

/// The Core's prompt templates and skills as autocomplete items. Skills are
/// left out while the user turned skill commands off.
pub(crate) fn prompt_resource_commands_from_rpc_metadata(
    data: &Value,
    include_skills: bool,
) -> Vec<PromptAutocompleteItem> {
    data.get("commands")
        .and_then(Value::as_array)
        .map(|commands| {
            commands
                .iter()
                .filter_map(|command| {
                    let name = command.get("name").and_then(Value::as_str)?;
                    if name.is_empty() {
                        return None;
                    }
                    let source = command
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("prompt");
                    if source == "skill" && !include_skills {
                        return None;
                    }
                    let description = command
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let hint = command
                        .get("argumentHint")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let fallback = match source {
                        "skill" => "Skill",
                        "plugin" => "Plugin command",
                        _ => "Prompt template",
                    };
                    let description = match (hint.is_empty(), description.is_empty()) {
                        (false, false) => format!("{hint} · {description}"),
                        (false, true) => hint.to_owned(),
                        (true, false) => description.to_owned(),
                        (true, true) => fallback.to_owned(),
                    };
                    Some(PromptAutocompleteItem {
                        value: name.to_owned(),
                        label: format!("/{name}"),
                        description,
                        ..Default::default()
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn prompt_model_thinking_items(
    reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    supports_persistent: bool,
) -> Vec<PromptAutocompleteItem> {
    const LEVELS: &[&str] = &[
        "off",
        "minimal",
        "low",
        "medium",
        "high",
        "xhigh",
        "max",
        "persistent",
    ];
    if !reasoning {
        return vec![PromptAutocompleteItem {
            value: "off".to_owned(),
            label: "off".to_owned(),
            description: String::new(),
            ..Default::default()
        }];
    }

    LEVELS
        .iter()
        .filter_map(|level| {
            let mapped = thinking_level_map.and_then(|levels| levels.get(*level));
            let explicitly_unavailable = mapped.is_some_and(|value| value.is_none());
            let requires_explicit_mapping = matches!(*level, "xhigh" | "max");
            if explicitly_unavailable
                || (requires_explicit_mapping && mapped.is_none())
                || (*level == "persistent" && !supports_persistent)
            {
                return None;
            }

            Some(PromptAutocompleteItem {
                value: (*level).to_owned(),
                label: (*level).to_owned(),
                description: String::new(),
                ..Default::default()
            })
        })
        .collect()
}

fn extract_prompt_slash_key(
    prompt: &str,
    cursor_byte: usize,
    access: CommandAccess,
    app: Option<&App>,
) -> Option<PromptAutocompleteKey> {
    let before_cursor = prompt.get(..cursor_byte)?;
    let (name, name_end) = slash_input(before_cursor)?;
    if name_end == cursor_byte {
        return Some(PromptAutocompleteKey {
            prefix: name.to_owned(),
            replacement_start: name_end - name.len(),
            cursor_byte,
            context: PromptAutocompleteContext::SlashCommand,
        });
    }

    let arguments = &before_cursor[name_end..];
    let prefix = arguments
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or_default();
    let replacement_start = cursor_byte - prefix.len();
    let preceding = before_cursor[name_end..replacement_start].trim();
    let command = if let Some(command) = find_command(name) {
        if !command.is_suggested(access) {
            return None;
        }
        command.completion_for(preceding)?;
        command.name
    } else {
        if !access.allows_prompt_resources() || !tui_plugins::has_completion(app?, name) {
            return None;
        }
        name
    };
    Some(PromptAutocompleteKey {
        prefix: prefix.to_owned(),
        replacement_start,
        cursor_byte,
        context: PromptAutocompleteContext::CommandArgument {
            command: command.to_owned(),
            preceding: preceding.to_owned(),
        },
    })
}

fn extract_prompt_autocomplete_key(
    prompt: &str,
    cursor_byte: usize,
    access: CommandAccess,
    app: Option<&App>,
) -> Option<PromptAutocompleteKey> {
    extract_prompt_slash_key(prompt, cursor_byte, access, app)
        .or_else(|| extract_prompt_at_prefix(prompt, cursor_byte))
}

pub(crate) fn extract_prompt_tab_autocomplete_key(
    prompt: &str,
    cursor_byte: usize,
    access: impl Into<CommandAccess>,
    app: Option<&App>,
) -> Option<PromptAutocompleteKey> {
    if let Some(key) = extract_prompt_autocomplete_key(prompt, cursor_byte, access.into(), app) {
        return Some(key);
    }

    let prompt_before_cursor = prompt.get(..cursor_byte)?;
    let line_start = prompt_before_cursor
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let text = &prompt_before_cursor[line_start..];
    if prompt_before_cursor.trim_start().starts_with('/') {
        return None;
    }

    let mut open_quote = None;
    for (byte, ch) in text.char_indices() {
        if matches!(ch, '"' | '\'') {
            match open_quote {
                Some((_, quote)) if quote == ch => open_quote = None,
                None => open_quote = Some((byte, ch)),
                Some(_) => {}
            }
        }
    }
    if let Some((quote_byte, _)) = open_quote
        && prompt_autocomplete_token_start(text, quote_byte)
    {
        return Some(PromptAutocompleteKey {
            prefix: text[quote_byte..].to_owned(),
            replacement_start: line_start + quote_byte,
            cursor_byte,
            context: PromptAutocompleteContext::FilePath,
        });
    }

    let mut token_start = 0;
    for (byte, ch) in text.char_indices() {
        if prompt_path_delimiter(ch) {
            token_start = byte + ch.len_utf8();
        }
    }
    while text[token_start..]
        .chars()
        .next()
        .is_some_and(prompt_is_wrapper)
    {
        token_start += text[token_start..].chars().next()?.len_utf8();
    }

    Some(PromptAutocompleteKey {
        prefix: text[token_start..].to_owned(),
        replacement_start: line_start + token_start,
        cursor_byte,
        context: PromptAutocompleteContext::FilePath,
    })
}

pub(crate) fn autocomplete_fuzzy_score(candidate: &str, query: &str) -> Option<usize> {
    let candidate_lower = candidate.to_lowercase();
    let query_lower = query.to_lowercase();
    if query_lower.is_empty() {
        return Some(0);
    }

    let candidate_chars = candidate_lower.chars().collect::<Vec<_>>();
    let mut search_from = 0;
    let mut skipped = 0;
    for query_char in query_lower.chars() {
        let relative = candidate_chars[search_from..]
            .iter()
            .position(|candidate_char| *candidate_char == query_char)?;
        skipped += relative;
        search_from += relative + 1;
    }

    let prefix_penalty = usize::from(!candidate_lower.starts_with(&query_lower))
        .saturating_mul(candidate_chars.len().saturating_add(1));
    Some(prefix_penalty.saturating_add(skipped))
}

pub(crate) fn rank_prompt_autocomplete_items(
    prefix: &str,
    items: impl IntoIterator<Item = PromptAutocompleteItem>,
) -> Vec<PromptAutocompleteItem> {
    let mut matches = items
        .into_iter()
        .filter_map(|item| {
            autocomplete_fuzzy_score(&item.value, prefix)
                .map(|score| (score, item.value.to_lowercase(), item))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    matches.into_iter().map(|(_, _, item)| item).collect()
}

#[cfg(test)]
pub(crate) fn prompt_command_suggestions(
    prefix: &str,
    access: impl Into<CommandAccess>,
    resource_items: &[PromptAutocompleteItem],
) -> Vec<PromptAutocompleteItem> {
    prompt_command_suggestions_with_plugins(
        prefix,
        access.into(),
        resource_items,
        std::iter::empty(),
    )
}

fn prompt_command_suggestions_with_plugins(
    prefix: &str,
    access: CommandAccess,
    resource_items: &[PromptAutocompleteItem],
    plugins: impl Iterator<Item = PromptAutocompleteItem>,
) -> Vec<PromptAutocompleteItem> {
    let builtin_values = COMMANDS
        .iter()
        .flat_map(|command| command.names())
        .collect::<HashSet<_>>();
    let items = COMMANDS
        .iter()
        .filter(|command| command.is_suggested(access))
        .flat_map(|command| {
            command.names().map(move |name| {
                let description = if name == command.name {
                    command.description.to_owned()
                } else {
                    format!("Alias for /{}", command.name)
                };
                let description = if command.usage.is_empty() {
                    description
                } else {
                    format!("{} · {description}", command.usage)
                };
                PromptAutocompleteItem {
                    value: name.to_owned(),
                    label: format!("/{name}"),
                    description,
                    ..Default::default()
                }
            })
        })
        .chain(
            resource_items
                .iter()
                .filter(|item| {
                    access.allows_prompt_resources()
                        && !builtin_values.contains(item.value.as_str())
                })
                .cloned(),
        );
    rank_prompt_autocomplete_items(prefix, items.chain(plugins))
}

fn prompt_command_argument_suggestions(
    command: &str,
    preceding: &str,
    prefix: &str,
    app: &mut App,
) -> Vec<PromptAutocompleteItem> {
    match find_command(command).and_then(|command| command.completion_for(preceding)) {
        Some(ArgumentCompletion::Dynamic(complete)) => complete(
            prefix,
            &ArgumentItems {
                remote: app.remote_access.is_some(),
                models: &app.model_autocomplete_items,
                hosts: &app.host_autocomplete_items,
                thinking_levels: &app.thinking_autocomplete_items,
            },
        ),
        Some(ArgumentCompletion::Values(values)) => rank_prompt_autocomplete_items(
            prefix,
            values.iter().map(|value| PromptAutocompleteItem {
                value: (*value).to_owned(),
                label: (*value).to_owned(),
                description: String::new(),
                ..Default::default()
            }),
        ),
        None => tui_plugins::complete(app, command, preceding, prefix),
    }
}

#[derive(Clone)]
pub(crate) enum PathAutocompleteSource {
    Local(PathBuf),
    Remote {
        peer: RemotePeer,
        session_id: String,
    },
}

pub(crate) fn schedule_prompt_autocomplete(
    app: &mut App,
    tab_id: usize,
    path_source: Option<PathAutocompleteSource>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    explicit_tab: bool,
) {
    let access = CommandAccess::from(&*app);
    let key =
        if prompt_editor_active(app) && app.theme_picker.is_none() && !tui_plugins::is_open(app) {
            if explicit_tab {
                extract_prompt_tab_autocomplete_key(
                    &app.prompt,
                    app.prompt_cursor_byte(),
                    access,
                    Some(app),
                )
            } else {
                extract_prompt_autocomplete_key(
                    &app.prompt,
                    app.prompt_cursor_byte(),
                    access,
                    Some(app),
                )
            }
        } else {
            None
        };
    let Some(key) = key else {
        if app.prompt_autocomplete_request.is_some()
            || app.prompt_autocomplete_task.is_some()
            || app.prompt_autocomplete_menu.is_some()
        {
            app.cancel_prompt_autocomplete();
        }
        return;
    };
    if !explicit_tab && app.prompt_autocomplete_request.as_ref() == Some(&key) {
        return;
    }

    app.cancel_prompt_autocomplete();
    let items = match &key.context {
        PromptAutocompleteContext::SlashCommand => {
            let plugins =
                tui_plugins::available_commands(app).map(|command| PromptAutocompleteItem {
                    value: command.name.clone(),
                    label: format!("/{}", command.name),
                    description: tui_plugins::description(command),
                    ..Default::default()
                });
            prompt_command_suggestions_with_plugins(
                &key.prefix,
                access,
                &app.prompt_resource_items,
                plugins,
            )
        }
        PromptAutocompleteContext::CommandArgument { command, preceding } => {
            prompt_command_argument_suggestions(command, preceding, &key.prefix, app)
        }
        PromptAutocompleteContext::Path | PromptAutocompleteContext::FilePath => {
            if let Some(source) = path_source {
                schedule_prompt_path_autocomplete(app, tab_id, source, event_tx, explicit_tab, key);
            }
            return;
        }
    };
    // Command candidates are already in memory. Publish them before the frame can draw
    // an empty menu between the keystroke and its suggestions.
    app.prompt_autocomplete_request = Some(key.clone());
    app.apply_prompt_autocomplete_results(&key, items, explicit_tab);
}

fn schedule_prompt_path_autocomplete(
    app: &mut App,
    tab_id: usize,
    source: PathAutocompleteSource,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    explicit_tab: bool,
    key: PromptAutocompleteKey,
) {
    let request_id = app.prompt_autocomplete_request_id;
    app.prompt_autocomplete_request = Some(key.clone());
    let event_tx = event_tx.clone();
    let task = tokio::spawn(async move {
        if !explicit_tab {
            time::sleep(Duration::from_millis(20)).await;
        }
        let items = prompt_path_suggestions(&source, &key).await;
        let _ = event_tx.send((
            tab_id,
            UiEvent::PromptAutocompleteResults {
                request_id,
                key,
                items,
                explicit_tab,
            },
        ));
    });
    app.prompt_autocomplete_task = Some(task.abort_handle());
}

async fn prompt_path_suggestions(
    source: &PathAutocompleteSource,
    key: &PromptAutocompleteKey,
) -> Vec<PromptAutocompleteItem> {
    let (raw_query, is_quoted, at_prefix, quote) = match &key.context {
        PromptAutocompleteContext::Path => {
            if let Some(query) = key.prefix.strip_prefix("@\"") {
                (query, true, true, '"')
            } else if let Some(query) = key.prefix.strip_prefix('@') {
                (query, false, true, '"')
            } else {
                return Vec::new();
            }
        }
        PromptAutocompleteContext::FilePath => {
            if let Some(query) = key.prefix.strip_prefix('"') {
                (query, true, false, '"')
            } else if let Some(query) = key.prefix.strip_prefix('\'') {
                (query, true, false, '\'')
            } else {
                (key.prefix.as_str(), false, false, '"')
            }
        }
        PromptAutocompleteContext::SlashCommand
        | PromptAutocompleteContext::CommandArgument { .. } => return Vec::new(),
    };
    let candidates = match source {
        PathAutocompleteSource::Local(root) => {
            vanora_core::runtime::complete_workspace_paths(root, raw_query).await
        }
        PathAutocompleteSource::Remote { peer, session_id } => {
            peer.complete_workspace_paths(session_id, raw_query).await
        }
    };
    candidates
        .unwrap_or_default()
        .into_iter()
        .map(
            |vanora_core::protocol::WorkspacePathCompletion {
                 path: display_path,
                 is_directory,
             }| {
                let basename = display_path.rsplit('/').next().unwrap_or(&display_path);
                let completion_path = if is_directory {
                    format!("{display_path}/")
                } else {
                    display_path.clone()
                };
                let needs_quotes =
                    is_quoted || completion_path.chars().any(prompt_autocomplete_separator);
                let path_value = if needs_quotes {
                    format!("{quote}{completion_path}{quote}")
                } else {
                    completion_path
                };
                let value = if at_prefix {
                    format!("@{path_value}")
                } else {
                    path_value
                };
                PromptAutocompleteItem {
                    value,
                    label: if is_directory {
                        format!("{basename}/")
                    } else {
                        basename.to_owned()
                    },
                    description: display_path,
                    is_directory,
                    ..Default::default()
                }
            },
        )
        .collect()
}

pub(crate) fn handle_prompt_autocomplete_key(app: &mut App, key: KeyEvent) -> Option<Action> {
    if !prompt_editor_active(app) {
        if app.prompt_autocomplete_menu.is_some()
            || app.prompt_autocomplete_task.is_some()
            || app.prompt_autocomplete_request.is_some()
        {
            app.cancel_prompt_autocomplete();
        }
        return None;
    }
    app.prompt_autocomplete_menu.as_ref()?;
    // Pi keeps Ctrl+C for the app while the prompt is editable, so the clear-and-exit gesture
    // still works with the list open; Esc is what closes it. Remapping it to the selection
    // cancel would spend every press on the list and leave the user unable to exit.
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    let keymap = app.keymap.current();
    // Keep Alt+Enter (follow-up submit) from queuing half-typed text while
    // the autocomplete dropdown is open.
    if keymap.matches(&key, keymap::MESSAGE_FOLLOW_UP) {
        return Some(Action::None);
    }
    let tab = keymap.matches(&key, keymap::INPUT_TAB);
    let key = remap_selection_key(&keymap, &key);
    let key = if key.code == KeyCode::Tab {
        if tab {
            key
        } else {
            KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)
        }
    } else if tab {
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)
    } else {
        key
    };
    match key.code {
        KeyCode::Esc if key.modifiers.is_empty() => {
            app.cancel_prompt_autocomplete();
            Some(Action::None)
        }
        KeyCode::Up if key.modifiers.is_empty() => {
            if let Some(menu) = &mut app.prompt_autocomplete_menu {
                menu.selected = if menu.selected == 0 {
                    menu.items.len().saturating_sub(1)
                } else {
                    menu.selected - 1
                };
            }
            Some(Action::None)
        }
        KeyCode::Down if key.modifiers.is_empty() => {
            if let Some(menu) = &mut app.prompt_autocomplete_menu {
                menu.selected = if menu.selected + 1 >= menu.items.len() {
                    0
                } else {
                    menu.selected + 1
                };
            }
            Some(Action::None)
        }
        KeyCode::PageUp if key.modifiers.is_empty() => {
            if let Some(menu) = &mut app.prompt_autocomplete_menu {
                menu.selected = menu.selected.saturating_sub(5);
            }
            Some(Action::None)
        }
        KeyCode::PageDown if key.modifiers.is_empty() => {
            if let Some(menu) = &mut app.prompt_autocomplete_menu {
                menu.selected = (menu.selected + 5).min(menu.items.len().saturating_sub(1));
            }
            Some(Action::None)
        }
        KeyCode::Tab if key.modifiers.is_empty() => {
            let menu = app.prompt_autocomplete_menu.as_ref()?;
            let item = menu.items.get(menu.selected)?.clone();
            let key = app.prompt_autocomplete_request.clone()?;
            apply_prompt_autocomplete(app, &key, &item);
            app.cancel_prompt_autocomplete();
            Some(Action::None)
        }
        KeyCode::Enter if key.modifiers.is_empty() => {
            // Every partial goal argument is also a valid literal objective. Only Tab accepts
            // the suggestion; Enter must submit exactly what the user typed.
            if matches!(slash_input(&app.prompt), Some(("goal", _))) {
                app.cancel_prompt_autocomplete();
                return None;
            }
            let menu = app.prompt_autocomplete_menu.as_ref()?;
            let item = menu.items.get(menu.selected)?.clone();
            let completion_key = app.prompt_autocomplete_request.clone()?;
            let submits_command = match &completion_key.context {
                PromptAutocompleteContext::SlashCommand => true,
                PromptAutocompleteContext::CommandArgument { command, .. } => find_command(command)
                    .is_some_and(crate::slash_commands::SlashCommand::submits_argument_completion),
                _ => false,
            };
            apply_prompt_autocomplete(app, &completion_key, &item);
            app.cancel_prompt_autocomplete();
            if submits_command {
                None
            } else {
                Some(Action::None)
            }
        }
        _ => None,
    }
}

pub(crate) fn apply_prompt_autocomplete(
    app: &mut App,
    key: &PromptAutocompleteKey,
    item: &PromptAutocompleteItem,
) {
    let cursor_byte = key.cursor_byte.min(app.prompt.len());
    let after_cursor = &app.prompt[cursor_byte..];
    let next_paste_byte = prompt_paste_marker_spans(&app.prompt, &app.prompt_pastes)
        .into_iter()
        .find(|marker| marker.byte_start >= cursor_byte)
        .map(|marker| marker.byte_start - cursor_byte);
    let after_word = || {
        let word_end = after_cursor
            .find(char::is_whitespace)
            .unwrap_or(after_cursor.len());
        let end = next_paste_byte.map_or(word_end, |paste_start| word_end.min(paste_start));
        &after_cursor[end..]
    };
    let (replacement, cursor_offset) = match &key.context {
        PromptAutocompleteContext::Path | PromptAutocompleteContext::FilePath => {
            let quote = match &key.context {
                PromptAutocompleteContext::Path if item.value.starts_with("@\"") => Some('"'),
                PromptAutocompleteContext::FilePath if item.value.starts_with('"') => Some('"'),
                PromptAutocompleteContext::FilePath if item.value.starts_with('\'') => Some('\''),
                _ => None,
            };
            let after_cursor = if quote
                .is_some_and(|quote| item.value.ends_with(quote) && after_cursor.starts_with(quote))
            {
                &after_cursor[1..]
            } else {
                after_cursor
            };
            let suffix = if item.is_directory { "" } else { " " };
            let cursor_offset =
                if item.is_directory && quote.is_some_and(|quote| item.value.ends_with(quote)) {
                    item.value.len().saturating_sub(1)
                } else {
                    item.value.len()
                } + suffix.len();
            (
                format!("{}{suffix}{after_cursor}", item.value),
                cursor_offset,
            )
        }
        PromptAutocompleteContext::SlashCommand => {
            let rest = after_word();
            if let Some(separator) = rest.chars().next() {
                if separator.is_whitespace() {
                    (
                        format!("{}{rest}", item.value),
                        item.value.len() + separator.len_utf8(),
                    )
                } else {
                    (format!("{} {rest}", item.value), item.value.len() + 1)
                }
            } else {
                (format!("{} ", item.value), item.value.len() + 1)
            }
        }
        PromptAutocompleteContext::CommandArgument { .. } => {
            let rest = after_word();
            if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
                (format!("{} {rest}", item.value), item.value.len())
            } else {
                (format!("{}{rest}", item.value), item.value.len())
            }
        }
    };
    app.record_prompt_atomic_edit();
    app.exit_prompt_history_browsing();
    app.prompt
        .replace_range(key.replacement_start.., &replacement);
    app.discard_unused_prompt_pastes();
    app.cursor = app.prompt_cursor_at_byte(key.replacement_start + cursor_offset);
}

fn submit_prompt_action(app: &mut App) -> Action {
    if replace_backslash_enter_with_newline(app) {
        return Action::None;
    }
    let prompt = app.expanded_prompt().trim().to_owned();
    if !matches!(slash_input(&prompt), Some(("rename", _))) {
        app.rename_prefill = false;
    }
    if app.state == RunState::Editing
        && let Some(bash) = parse_bash_prompt(&prompt)
    {
        if app.is_view_only() {
            app.status = "Shell commands require write access".to_owned();
            return Action::None;
        }
        if app.bash_running {
            app.status = "Wait for the running command to finish".to_owned();
            return Action::None;
        }
        return match bash {
            Ok((command, exclude_from_context)) => Action::SubmitBash {
                command,
                exclude_from_context,
            },
            Err(message) => {
                app.status = message;
                Action::None
            }
        };
    }
    let submission = PromptSubmission::new(prompt);
    if let Some(action) = submission.immediate_action(CommandAccess::from(&*app)) {
        action
    } else if app.state == RunState::Running {
        // Pi's plain Enter while streaming steers the current turn; slash
        // commands keep their immediate command path.
        if submission.text.starts_with('/') || submission.text.starts_with('!') {
            Action::Submit(submission)
        } else {
            Action::QueueSteer
        }
    } else if submission.text.is_empty() && app.pending_images.is_empty() {
        app.status = "Enter a prompt before sending".to_owned();
        Action::None
    } else {
        Action::Submit(submission)
    }
}

/// What a mouse event over the docked picker did.
pub(crate) enum PickerMouseEvent {
    /// The pointer was not over a picker, so the links, the tab strip and the transcript keep the
    /// event.
    Ignored,
    /// The picker consumed the event and changed the row it selects.
    Handled,
    /// The picker consumed the event as the key that means the same thing. The caller runs it
    /// through the key path, so a mouse press and the keyboard share one activation.
    Key(KeyEvent),
}

/// Routes a mouse event over the docked picker, which is hit before the transcript and its links.
///
/// The wheel over the active panel moves its selection or scrolls its contents, a left press selects
/// the row it lands on, and a press on the row that is already selected hands back the picker's
/// confirm key. A row of a picker the keyboard does not own only selects, because the confirm key
/// runs the picker `handle_key` checks first.
pub(crate) fn handle_picker_mouse(
    app: &mut App,
    hits: &PickerMouseHits,
    mouse: MouseEvent,
) -> PickerMouseEvent {
    let owner = active_picker(app, hits);
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let (Some(owner), Some((_, row))) = (
                owner,
                hits.items.iter().find(|(row, item)| {
                    *row == mouse.row
                        && (!matches!(
                            owner,
                            Some(
                                PickerMouseTarget::Login
                                    | PickerMouseTarget::Hosts
                                    | PickerMouseTarget::Remote
                                    | PickerMouseTarget::PairedDevices
                                    | PickerMouseTarget::RemoteAdvanced
                                    | PickerMouseTarget::RemoteInterfaces
                            )
                        ) || Some(item.target) == owner)
                }),
            ) else {
                return PickerMouseEvent::Ignored;
            };
            let Some(already_selected) = select_picker_row(app, *row) else {
                return PickerMouseEvent::Handled;
            };
            if (row.activate == PickerMouseActivate::Immediate
                || (already_selected && row.activate != PickerMouseActivate::FocusField))
                && owner == row.target
            {
                return PickerMouseEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            }
            PickerMouseEvent::Handled
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let Some(owner) = owner else {
                return PickerMouseEvent::Ignored;
            };
            let over_panel = hits.panels.iter().any(|panel| {
                panel.target == owner && (panel.first..=panel.last).contains(&mouse.row)
            });
            if !over_panel {
                return PickerMouseEvent::Ignored;
            }
            let code = match mouse.kind {
                MouseEventKind::ScrollUp => KeyCode::Up,
                _ => KeyCode::Down,
            };
            PickerMouseEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
        }
        _ => PickerMouseEvent::Ignored,
    }
}

/// Previews the theme a selection moved to, the way pi's theme list does.
fn preview_theme_selection(app: &mut App, setting: &str) {
    match theme::preview_setting(setting) {
        Ok(name) => {
            app.status = format!(
                "Previewing {name} · Enter save · Esc cancel · /theme reload rescans files"
            );
        }
        Err(error) => {
            app.status = format!(
                "Could not preview theme: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
    app.scroll_from_bottom = 0;
}

/// The picker `handle_key` hands the confirm key to first, in the order it checks the panels.
///
/// `None` while something above the picker owns the keys: a login prompt, a tree label edit, or
/// the session picker's rename and delete-confirmation editors, whose Enter saves or deletes.
fn active_picker(app: &App, hits: &PickerMouseHits) -> Option<PickerMouseTarget> {
    match &app.host_picker {
        Some(hosts::HostPicker::List(_)) => return Some(PickerMouseTarget::Hosts),
        Some(hosts::HostPicker::RemoteMenu { .. }) => return Some(PickerMouseTarget::Remote),
        Some(hosts::HostPicker::PairedDevices(_)) => return Some(PickerMouseTarget::PairedDevices),
        Some(hosts::HostPicker::Advanced(form)) if form.interface_picker.is_some() => {
            return Some(PickerMouseTarget::RemoteInterfaces);
        }
        Some(hosts::HostPicker::Advanced(_)) => return Some(PickerMouseTarget::RemoteAdvanced),
        Some(_) => return None,
        None => {}
    }
    if let Some(login) = &app.login {
        return (login.picker_len().is_some() || hits.login_scroll.is_some())
            .then_some(PickerMouseTarget::Login);
    }
    if app.im_setup.is_some()
        || app.goal_input_owned()
        || app.tree_label_edit.is_some()
        || app.branch_summary_editor.is_some()
    {
        return None;
    }
    if app.branch_summary_picker.is_some() {
        return Some(PickerMouseTarget::BranchSummary);
    }
    if app.checkpoint_picker.is_some() {
        return Some(PickerMouseTarget::Checkpoint);
    }
    if let Some(picker) = &app.mcp_picker {
        return matches!(picker.page, mcp_picker::Page::List).then_some(PickerMouseTarget::Mcp);
    }
    if app.project_picker.is_some() {
        return Some(PickerMouseTarget::Project);
    }
    if app
        .session_picker
        .as_ref()
        .is_some_and(|picker| !matches!(picker.mode, SessionPickerMode::Browse))
    {
        return None;
    }
    if app.scoped_models_editor.is_some() {
        return Some(PickerMouseTarget::ScopedModels);
    }
    if app.model_picker.is_some() {
        return Some(PickerMouseTarget::Model);
    }
    if app.role_model_picker.is_some() {
        return Some(PickerMouseTarget::RoleModels);
    }
    if app.model_thinking_picker.is_some() {
        return Some(PickerMouseTarget::ModelThinking);
    }
    if app.warnings_picker.is_some() {
        return Some(PickerMouseTarget::Warnings);
    }
    if app.permission_preset_picker.is_some() {
        return Some(PickerMouseTarget::Permissions);
    }
    if app.settings_picker.is_some() && app.theme_picker.is_none() {
        return Some(PickerMouseTarget::Settings);
    }
    if app.trust_picker.is_some() {
        return Some(PickerMouseTarget::Trust);
    }
    if app.theme_picker.is_some() {
        return Some(PickerMouseTarget::Theme);
    }
    if app.thinking_picker.is_some() {
        return Some(PickerMouseTarget::Thinking);
    }
    if app.side_question_picker.is_some() {
        return Some(PickerMouseTarget::SideQuestions);
    }
    if app.bug_report_prompt.is_some() {
        return Some(PickerMouseTarget::BugReport);
    }
    if app.goal_confirmation.is_some() && app.state != RunState::AwaitingInteraction {
        return Some(PickerMouseTarget::GoalConfirmation);
    }
    if app.compact_confirm.is_some() {
        return Some(PickerMouseTarget::CompactConfirm);
    }
    if app.session_picker.is_some() {
        return Some(PickerMouseTarget::Session);
    }
    match app.branch_picker.as_ref().map(|picker| picker.kind) {
        Some(BranchPickerKind::Fork) => Some(PickerMouseTarget::Fork),
        Some(BranchPickerKind::Tree) => Some(PickerMouseTarget::Tree),
        None => None,
    }
}

/// The row the picker selects, `None` when it is not open.
fn picker_selection(app: &mut App, target: PickerMouseTarget) -> Option<&mut usize> {
    match target {
        PickerMouseTarget::Hosts => match app.host_picker.as_mut()? {
            hosts::HostPicker::List(list) => Some(&mut list.selected),
            _ => None,
        },
        PickerMouseTarget::PairedDevices => match app.host_picker.as_mut()? {
            hosts::HostPicker::PairedDevices(list) if list.can_select() => Some(&mut list.selected),
            _ => None,
        },
        PickerMouseTarget::Remote => match app.host_picker.as_mut()? {
            hosts::HostPicker::RemoteMenu { selected, .. } => Some(selected),
            _ => None,
        },
        PickerMouseTarget::RemoteAdvanced => match app.host_picker.as_mut()? {
            hosts::HostPicker::Advanced(form) if form.interface_picker.is_none() => {
                Some(&mut form.selected)
            }
            _ => None,
        },
        PickerMouseTarget::RemoteInterfaces => match app.host_picker.as_mut()? {
            hosts::HostPicker::Advanced(form) => {
                Some(&mut form.interface_picker.as_mut()?.selected)
            }
            _ => None,
        },
        PickerMouseTarget::Login => app.login.as_mut()?.picker_selection(),
        PickerMouseTarget::Thinking => app
            .thinking_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::Theme | PickerMouseTarget::PluginSettings => None,
        PickerMouseTarget::Permissions => app
            .permission_preset_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::Mcp => app.mcp_picker.as_mut().map(|picker| &mut picker.selected),
        PickerMouseTarget::Project => app
            .project_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::Session => app
            .session_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::Tree | PickerMouseTarget::Fork => app
            .branch_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::Settings => app
            .settings_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::Trust => app.trust_picker.as_mut().map(|picker| &mut picker.selected),
        PickerMouseTarget::Model => {
            let picker = app.model_picker.as_mut()?;
            Some(match picker.speed.as_mut() {
                Some(speed) => &mut speed.selected,
                None => &mut picker.selected,
            })
        }
        PickerMouseTarget::RoleModels => app
            .role_model_picker
            .as_mut()
            .map(|picker| &mut picker.choices_mut().selected),
        PickerMouseTarget::ScopedModels => app
            .scoped_models_editor
            .as_mut()
            .map(|editor| &mut editor.selected),
        PickerMouseTarget::SideQuestions => app
            .side_question_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::CompactConfirm => app.compact_confirm.as_mut(),
        PickerMouseTarget::GoalConfirmation => Some(&mut app.goal_confirmation.as_mut()?.selected),
        PickerMouseTarget::BugReport => app
            .bug_report_prompt
            .as_mut()
            .map(|prompt| &mut prompt.selected),
        PickerMouseTarget::Warnings => app
            .warnings_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::ModelThinking => app
            .model_thinking_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::BranchSummary => app
            .branch_summary_picker
            .as_mut()
            .map(|picker| &mut picker.selected),
        PickerMouseTarget::Checkpoint => Some(app.checkpoint_picker.as_mut()?.selection()),
    }
}

/// How many rows the picker's `selected` index counts, `None` when it is not open.
fn picker_rows(app: &App, target: PickerMouseTarget) -> Option<usize> {
    match target {
        PickerMouseTarget::Hosts => match app.host_picker.as_ref()? {
            hosts::HostPicker::List(list) => Some(list.len()),
            _ => None,
        },
        PickerMouseTarget::PairedDevices => match app.host_picker.as_ref()? {
            hosts::HostPicker::PairedDevices(list) => Some(list.len()),
            _ => None,
        },
        PickerMouseTarget::Remote => Some(hosts::REMOTE_ADVANCED + 1),
        PickerMouseTarget::RemoteAdvanced => Some(hosts::Advanced::SAVE + 1),
        PickerMouseTarget::RemoteInterfaces => match app.host_picker.as_ref()? {
            hosts::HostPicker::Advanced(form) => {
                Some(form.interface_picker.as_ref()?.interfaces.len() + 1)
            }
            _ => None,
        },
        PickerMouseTarget::Login => app.login.as_ref()?.picker_len(),
        PickerMouseTarget::Thinking => app
            .thinking_picker
            .as_ref()
            .map(|picker| picker.items.len()),
        PickerMouseTarget::Theme => app.theme_picker.as_ref().map(|picker| picker.items.len()),
        PickerMouseTarget::PluginSettings => None,
        PickerMouseTarget::Permissions => app
            .permission_preset_picker
            .as_ref()
            .map(PermissionPresetPicker::len),
        PickerMouseTarget::Mcp => app.mcp_picker.as_ref().map(mcp_picker::McpPicker::list_len),
        PickerMouseTarget::Project => app
            .project_picker
            .as_ref()
            .map(project_picker::ProjectPicker::list_len),
        PickerMouseTarget::Session => Some(app.session_picker.as_ref()?.filtered.len()),
        PickerMouseTarget::Tree | PickerMouseTarget::Fork => {
            app.branch_picker.as_ref().map(|picker| picker.items.len())
        }
        PickerMouseTarget::Settings => app
            .settings_picker
            .as_ref()
            .map(|picker| picker.filtered.len()),
        PickerMouseTarget::Trust => app
            .trust_picker
            .as_ref()
            .map(|_| TRUST_PICKER_OPTIONS.len()),
        PickerMouseTarget::Model => {
            let picker = app.model_picker.as_ref()?;
            Some(if picker.speed.is_some() {
                2
            } else {
                picker.filtered.len()
            })
        }
        PickerMouseTarget::RoleModels => app
            .role_model_picker
            .as_ref()
            .map(|picker| picker.choices().filtered.len()),
        PickerMouseTarget::ScopedModels => app.scoped_models_editor.as_ref().map(|editor| {
            filtered_scoped_models_indices(&editor.items, &app.scoped_models_query).len()
        }),
        PickerMouseTarget::SideQuestions => app
            .side_question_picker
            .as_ref()
            .map(|_| app.side_questions.len()),
        PickerMouseTarget::CompactConfirm => app.compact_confirm.map(|_| 2),
        PickerMouseTarget::GoalConfirmation => app.goal_confirmation.as_ref().map(|_| 2),
        PickerMouseTarget::BugReport => app
            .bug_report_prompt
            .as_ref()
            .map(|prompt| prompt.choices().len()),
        PickerMouseTarget::Warnings => app.warnings_picker.as_ref().map(|_| 1),
        PickerMouseTarget::ModelThinking => {
            let picker = app.model_thinking_picker.as_ref()?;
            Some(match &picker.stage {
                ModelThinkingStage::Models => picker.models.len(),
                ModelThinkingStage::Levels { model } => {
                    model_thinking_level_choices(model, &picker.overrides).len()
                }
            })
        }
        PickerMouseTarget::BranchSummary => app
            .branch_summary_picker
            .as_ref()
            .map(|_| BRANCH_SUMMARY_OPTIONS.len()),
        PickerMouseTarget::Checkpoint => Some(app.checkpoint_picker.as_ref()?.rows()),
    }
}

/// Selects the row a press landed on, taking the preview a keyboard selection change takes.
///
/// Reports whether the row already was the selection. A row the picker's list no longer has, which
/// a list that shrank since the frame recording the hits leaves behind, reports `None`.
fn select_picker_row(app: &mut App, row: PickerMouseRow) -> Option<bool> {
    if row.target == PickerMouseTarget::Theme {
        let picker = app.theme_picker.as_mut()?;
        let index = picker.selection().at(row.item)?;
        let already_selected = picker.selection().is_selected(index);
        if !already_selected && picker.select(index) {
            let setting = picker.items[index].clone();
            preview_theme_selection(app, &setting);
        }
        return Some(already_selected);
    }
    let rows = picker_rows(app, row.target)?;
    if row.item >= rows {
        return None;
    }
    let selected = picker_selection(app, row.target)?;
    let already_selected = *selected == row.item;
    *selected = row.item;
    if !already_selected && row.target == PickerMouseTarget::Fork {
        app.follow_output();
    }
    Some(already_selected)
}

/// Inserts `inserted` at grapheme index `*cursor` in `text`, recomputing `*cursor` from the
/// resulting grapheme clusters so combining marks that merge with the previous cluster never push
/// `*cursor` past the grapheme count.
pub(crate) fn insert_grapheme_str(text: &mut String, cursor: &mut usize, inserted: &str) {
    let count = text.graphemes(true).count();
    let clamped = (*cursor).min(count);
    let byte = text
        .grapheme_indices(true)
        .nth(clamped)
        .map_or(text.len(), |(byte, _)| byte);
    text.insert_str(byte, inserted);
    let end = byte + inserted.len();
    *cursor = text[..end]
        .graphemes(true)
        .count()
        .min(text.graphemes(true).count());
}

fn backspace_grapheme(text: &mut String, cursor: &mut usize) {
    let count = text.graphemes(true).count();
    let clamped = (*cursor).min(count);
    if clamped == 0 {
        *cursor = 0;
        return;
    }
    let Some((byte_start, _)) = text.grapheme_indices(true).nth(clamped - 1) else {
        *cursor = 0;
        return;
    };
    let byte_end = text
        .grapheme_indices(true)
        .nth(clamped)
        .map_or(text.len(), |(byte, _)| byte);
    text.replace_range(byte_start..byte_end, "");
    *cursor = clamped - 1;
}

fn delete_grapheme(text: &mut String, cursor: &mut usize) {
    let count = text.graphemes(true).count();
    let clamped = (*cursor).min(count);
    if clamped >= count {
        *cursor = clamped;
        return;
    }
    let Some((byte_start, _)) = text.grapheme_indices(true).nth(clamped) else {
        *cursor = clamped;
        return;
    };
    let byte_end = text
        .grapheme_indices(true)
        .nth(clamped + 1)
        .map_or(text.len(), |(byte, _)| byte);
    text.replace_range(byte_start..byte_end, "");
    *cursor = clamped;
}

/// Whether an open transcript search currently owns keyboard input.
///
/// Higher-priority modals, pickers, workspace trust prompts, and pending user interactions take
/// precedence over an underlying search bar so asynchronous prompts remain answerable.
pub(crate) fn search_owns_input(app: &App) -> bool {
    app.search.is_some()
        && app.state != RunState::AwaitingInteraction
        && app.access_panel.is_none()
        && app.login.is_none()
        && app.im_setup.is_none()
        && app.mcp_picker.is_none()
        && app.host_picker.is_none()
        && !app.host_tasks.is_open()
        && app.model_picker.is_none()
        && app.role_model_picker.is_none()
        && app.theme_picker.is_none()
        && app.permission_preset_picker.is_none()
        && app.thinking_picker.is_none()
        && app.model_thinking_picker.is_none()
        && app.session_picker.is_none()
        && app.settings_picker.is_none()
        && app.warnings_picker.is_none()
        && app.trust_picker.is_none()
        && app.local_workspace_trust.is_none()
        && app.side_question_picker.is_none()
        && !app.goal_input_owned()
        && app.goal_confirmation.is_none()
        && app.compact_confirm.is_none()
        && app.bug_report_prompt.is_none()
        && app.branch_picker.is_none()
        && app.checkpoint_picker.is_none()
        && app.checkpoint_dialog.is_none()
        && app.branch_summary_picker.is_none()
        && app.branch_summary_editor.is_none()
        && app.tree_label_edit.is_none()
        && app.scoped_models_editor.is_none()
        && app.durable_panel.is_none()
        && !tui_plugins::is_open(app)
}

/// How long the keys have to rest before one of them answers a request.
const TYPING_REST: Duration = Duration::from_secs(1);
/// How long a request has to be on screen before a key can be meant for it. Nobody reads and
/// reacts faster, so an earlier key was already on its way.
const REACTION_TIME: Duration = Duration::from_millis(250);

/// A request that waits for an answer, by its tab and its ID there.
type RequestKey = (usize, u64);

/// What a key was for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyTarget {
    /// The prompt, or a panel that covered the request.
    Prompt,
    /// The words of an answer to this question.
    Words(RequestKey),
    /// A choice in a request.
    Choice,
}

/// Tells a key that answers a request from one that was typed for something else.
///
/// A single letter or Enter gives an approval, and a request takes the keys the moment it arrives,
/// which can be in the middle of a word. So a key counts as an answer only while the request is on
/// screen and the typing has rested. Until then text goes on in the draft.
#[derive(Default)]
pub(crate) struct RequestGuard {
    last_key: Option<(KeyTarget, Instant)>,
    /// The request on screen, and when a frame first showed it.
    shown: Option<(RequestKey, Instant)>,
}

impl RequestGuard {
    /// Takes in the request that a frame painted at `now` shows.
    pub(crate) fn painted(&mut self, request: Option<RequestKey>, now: Instant) {
        if self.shown.map(|(shown, _)| shown) != request {
            self.shown = request.map(|request| (request, now));
        }
    }

    /// Whether `key` stays away from the request that tab `tab_id` waits on. Text that was typed
    /// for the prompt is in the draft then.
    pub(crate) fn holds_back(
        &mut self,
        tab_id: usize,
        app: &mut App,
        key: &KeyEvent,
        now: Instant,
    ) -> bool {
        let writes = match key.code {
            KeyCode::Char(_)
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                return false;
            }
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Enter => true,
            KeyCode::Delete
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End => false,
            // Esc, the page keys and the shortcuts answer nothing.
            _ => return false,
        };
        let request = app.current_interaction().filter(|request| {
            app.state == RunState::AwaitingInteraction
                && !request_covered(app)
                && app.can_answer_interaction(request.kind())
        });
        let Some(request) = request else {
            self.last_key = Some((KeyTarget::Prompt, now));
            return false;
        };
        let question = matches!(request.kind(), InteractionKind::Question { .. });
        let request = (tab_id, request.id());
        let last = self
            .last_key
            .filter(|(_, at)| now.saturating_duration_since(*at) < TYPING_REST)
            .map(|(target, _)| target);
        let typing = match last {
            Some(KeyTarget::Prompt) => true,
            Some(KeyTarget::Words(answered)) => answered != request,
            Some(KeyTarget::Choice) | None => false,
        };
        // With an unsent draft, the request may have appeared in the pause between two words.
        let pause = if last.is_none() && !app.prompt.is_empty() {
            TYPING_REST
        } else {
            REACTION_TIME
        };
        let on_screen = self.shown.is_some_and(|(shown, since)| {
            shown == request && now.saturating_duration_since(since) >= pause
        });
        if on_screen && !typing {
            let words = question
                && writes
                && (key.code != KeyCode::Enter || !app.interaction_input.is_empty());
            let target = if words {
                KeyTarget::Words(request)
            } else {
                KeyTarget::Choice
            };
            self.last_key = Some((target, now));
            // Holding a key down must not answer the next request too.
            return key.kind == KeyEventKind::Repeat
                && writes
                && (!question || key.code == KeyCode::Enter);
        }

        // A key that follows an answer was still meant for the request before this one.
        if last == Some(KeyTarget::Choice) {
            return true;
        }
        let target = last.unwrap_or(KeyTarget::Prompt);
        if writes {
            self.last_key = Some((target, now));
        }
        let drafting = target == KeyTarget::Prompt
            && !prompt_overlay_open(app)
            && !app.sidebar_focused
            && !app.show_team
            && !app.show_todos
            && !app.show_info_page
            && !app.has_prompt_blocking_session_operation();
        if !drafting {
            app.status = "Pause a moment to answer the request".to_owned();
            return true;
        }
        let new_line = app.keymap.current().matches(key, keymap::INPUT_NEW_LINE)
            || (key.modifiers.contains(KeyModifiers::CONTROL)
                && keymap::ctrl_enter_inserts_newline());
        app.cancel_prompt_autocomplete();
        match key.code {
            KeyCode::Char(character) => app.insert_char(character),
            KeyCode::Backspace => app.delete_before_cursor(),
            KeyCode::Enter if new_line => app.insert_char('\n'),
            _ => {}
        }
        app.status =
            "Typing goes on in your draft · pause a moment to answer the request".to_owned();
        true
    }
}

fn tab_shortcut(keymap: &keymap::Keymap, key: &KeyEvent) -> Option<Action> {
    if keymap.matches(key, keymap::TAB_NEXT) {
        Some(Action::NextTab)
    } else if keymap.matches(key, keymap::TAB_PREVIOUS) {
        Some(Action::PreviousTab)
    } else if keymap.matches(key, keymap::TAB_NEW) {
        Some(Action::NewTab)
    } else if keymap.matches(key, keymap::TAB_CLOSE) {
        Some(Action::CloseTab)
    } else {
        None
    }
}

pub(crate) fn handle_key(app: &mut App, key: KeyEvent, input_width: usize) -> Action {
    let keymap = app.keymap.current();
    if app.goal_creation_request.is_some() {
        return Action::None;
    }
    if app.goal_input_owned() {
        if key.code == KeyCode::Esc || keymap.matches(&key, keymap::APP_CLEAR) {
            app.goal_editor = None;
            app.loading_goal_objective = None;
            app.status = "Closed goal editor".to_owned();
            return Action::None;
        }
        if let Some(editor) = app.goal_editor.as_mut()
            && app.goal_edit_request.is_none()
        {
            if keymap.matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) {
                return Action::PasteClipboard;
            }
            if keymap.matches(&key, keymap::INPUT_NEW_LINE) {
                editor.text.insert("\n");
            } else if keymap.matches(&key, keymap::INPUT_SUBMIT) {
                return Action::SaveGoalEdit;
            } else if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                let layout =
                    layout_prompt_input(&editor.text.query, editor.text.cursor, input_width);
                let target = if key.code == KeyCode::Up {
                    layout.cursor_row.saturating_sub(1)
                } else {
                    layout.cursor_row + 1
                };
                if let Some((index, _)) = layout
                    .cursor_positions
                    .iter()
                    .enumerate()
                    .filter(|(_, (row, _))| *row == target)
                    .min_by_key(|(_, (_, col))| col.abs_diff(layout.cursor_column))
                {
                    editor.text.set_cursor(index);
                }
            } else {
                edit_query_line(&mut editor.text, &mut app.prompt_kill_ring, &keymap, &key);
            }
        }
        return Action::None;
    }
    // Edits and navigation clear the prompt highlight. The explicit copy key needs it to read
    // the selected range, regardless of whether the mouse release already copied it.
    let copies_prompt_selection = app.prompt_selection.is_some()
        && prompt_editor_active(app)
        && keymap.matches(&key, keymap::MESSAGE_COPY);
    if !copies_prompt_selection {
        app.prompt_selection = None;
    }
    // Ctrl+C is the app's exit gesture, so it is counted before any panel, picker, or search
    // can consume it: the first press does what the state below decides (close the panel, clear
    // the draft, abort the command), and the second press inside the window quits. Nothing can
    // leave Ctrl+C without a way out.
    if key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::SHIFT)
    {
        let now = Instant::now();
        if app
            .last_ctrl_c
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(500))
        {
            app.last_ctrl_c = None;
            return Action::Quit;
        }
        app.last_ctrl_c = Some(now);
    }
    let is_ctrl_c = keymap.matches(&key, keymap::APP_CLEAR)
        || (key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::SHIFT));
    // Modals that hide the prompt box own Ctrl+C (closing themselves instead of silently wiping
    // the hidden prompt draft and pending images) and Ctrl+V clipboard paste.
    if app.login.is_some() {
        if is_ctrl_c {
            login::cancel(app);
            return Action::None;
        }
        if keymap.matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) {
            return if login::accepts_paste(app) {
                Action::PasteClipboard
            } else {
                Action::None
            };
        }
    }
    if app.im_setup.is_some() {
        if is_ctrl_c {
            im_setup::cancel(app);
            return Action::None;
        }
        if keymap.matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) {
            return if im_setup::accepts_paste(app) {
                Action::PasteClipboard
            } else {
                Action::None
            };
        }
    }
    if is_ctrl_c && app.host_tasks.is_open() {
        return Action::HostTask(host_tasks::TaskAction::Dismiss);
    }
    if is_ctrl_c && tui_plugins::is_open(app) {
        tui_plugins::cancel(app);
        return Action::None;
    }
    // An open transcript search owns keys unless a higher-priority modal, picker, or pending
    // interaction sits above it.
    if search_owns_input(app) {
        return handle_transcript_search_key(app, &keymap, &key);
    }
    if mcp_picker::handle_key(app, &key) {
        return Action::None;
    }
    if project_picker::handle_key(app, &key) {
        return Action::None;
    }
    // Esc takes the focus from a focused card before it does anything else; the card stays open
    // where it was scrolled.
    if key.code == KeyCode::Esc && key.modifiers.is_empty() && app.blur_card() {
        app.card_selection = None;
        app.status = "Card unfocused · click it to scroll again".to_owned();
        return Action::None;
    }
    // Pi opens the transcript search from the plain editor and its scroll panels, but a picker or
    // an interruption panel keeps the key for itself.
    if prompt_editor_active(app) && keymap.matches(&key, keymap::ALT_SCREEN_SEARCH) {
        open_transcript_search(app, "");
        return Action::None;
    }
    // Ctrl+B moves the keys between the composer and the agents sidebar, opening the sidebar
    // when it was closed; leaving it lets the sidebar hide again once no run is going.
    if key.code == KeyCode::Char('b') && key.modifiers.contains(KeyModifiers::CONTROL) {
        if app.sidebar_focused {
            app.blur_agents();
            app.sidebar_forced = false;
            app.status = "Sidebar unfocused".to_owned();
            return Action::None;
        }
        return app.focus_agents().unwrap_or(Action::None);
    }
    // The sidebar, the agent page and the full-screen panels below take every key while they are
    // open, except while the session waits on the reader: an approval or a question holds the
    // run, and its panel stays in the dock under any page, so it takes the keys first. Once it is
    // answered the keys go back to the sidebar or the page the reader was on.
    let awaiting_reader = app.state == RunState::AwaitingInteraction;
    if app.sidebar_focused && !awaiting_reader {
        if let Some(action) = tab_shortcut(&keymap, &key) {
            return action;
        }
        return app.handle_agents_key(key);
    }
    if app.subagent_steer.is_some() && key.code == KeyCode::Esc {
        app.subagent_steer = None;
        // A message started from the agent page returns the keys to it.
        if app.agent_view.is_some() {
            app.sidebar_focused = true;
        }
        app.status = "Steer cancelled".to_owned();
        return Action::None;
    }
    if app.show_team && !awaiting_reader {
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            app.show_team = false;
            app.team_scroll_from_bottom = 0;
            app.status = "Closed team view".to_owned();
            return Action::None;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.team_scroll_from_bottom = app.team_scroll_from_bottom.saturating_add(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.team_scroll_from_bottom = app.team_scroll_from_bottom.saturating_sub(1);
            }
            KeyCode::PageUp => {
                app.team_scroll_from_bottom = app.team_scroll_from_bottom.saturating_add(5);
            }
            KeyCode::PageDown => {
                app.team_scroll_from_bottom = app.team_scroll_from_bottom.saturating_sub(5);
            }
            KeyCode::Home => app.team_scroll_from_bottom = usize::MAX,
            KeyCode::End => app.team_scroll_from_bottom = 0,
            _ => {}
        }
        return Action::None;
    }
    if app.show_todos && !awaiting_reader {
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            app.show_todos = false;
            app.todos_scroll_from_bottom = 0;
            app.status = "Closed TODO list".to_owned();
            return Action::None;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.todos_scroll_from_bottom = app.todos_scroll_from_bottom.saturating_add(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.todos_scroll_from_bottom = app.todos_scroll_from_bottom.saturating_sub(1);
            }
            KeyCode::PageUp => {
                app.todos_scroll_from_bottom = app.todos_scroll_from_bottom.saturating_add(5);
            }
            KeyCode::PageDown => {
                app.todos_scroll_from_bottom = app.todos_scroll_from_bottom.saturating_sub(5);
            }
            KeyCode::Home => app.todos_scroll_from_bottom = usize::MAX,
            KeyCode::End => app.todos_scroll_from_bottom = 0,
            _ => {}
        }
        return Action::None;
    }
    if app.show_info_page && !awaiting_reader {
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            app.show_info_page = false;
            app.info_page_scroll_from_bottom = 0;
            app.status = "Closed session".to_owned();
            return Action::None;
        }
        let scroll = &mut app.info_page_scroll_from_bottom;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_add(1),
            KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_sub(1),
            KeyCode::PageUp => *scroll = scroll.saturating_add(5),
            KeyCode::PageDown => *scroll = scroll.saturating_sub(5),
            KeyCode::Home => *scroll = usize::MAX,
            KeyCode::End => *scroll = 0,
            _ => {}
        }
        return Action::None;
    }
    // The preview sits above the picker: it either confirms the restore it describes or, for a
    // conflict, closes back to the list with nothing to run.
    if let Some(mut dialog) = app.checkpoint_dialog.take() {
        let key = remap_selection_key(&keymap, &key);
        let unmodified = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                app.status = "Checkpoint restore cancelled".to_owned();
                return Action::None;
            }
            KeyCode::Enter => {
                if let Some(token) = dialog.confirmation
                    && let CheckpointRequest::Restore { confirmation, .. } = &mut dialog.request
                {
                    *confirmation = Some(token);
                    app.status = "Restoring checkpoint…".to_owned();
                    return Action::Checkpoint(dialog.request);
                }
                app.status = "Checkpoint restore closed".to_owned();
                return Action::None;
            }
            KeyCode::Up | KeyCode::Char('k') if unmodified => dialog.scroll_by(-1),
            KeyCode::Down | KeyCode::Char('j') if unmodified => dialog.scroll_by(1),
            KeyCode::PageUp => dialog.scroll_by(-(crate::checkpoint::PREVIEW_ROWS as isize)),
            KeyCode::PageDown => dialog.scroll_by(crate::checkpoint::PREVIEW_ROWS as isize),
            _ => {}
        }
        app.checkpoint_dialog = Some(dialog);
        return Action::None;
    }

    if let Some(mut picker) = app.checkpoint_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        let unmodified = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                // The scope rows step back to the point list before the picker closes.
                if picker.scope.take().is_none() {
                    app.status = "Checkpoint restore closed".to_owned();
                    return Action::None;
                }
            }
            KeyCode::Up | KeyCode::Char('k') if unmodified => {
                let selected = picker.selection();
                *selected = selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') if unmodified => {
                let max = picker.rows().saturating_sub(1);
                let selected = picker.selection();
                *selected = (*selected + 1).min(max);
            }
            KeyCode::Enter => {
                if let Some(point) = picker.point() {
                    if let Some(row) = picker.scope {
                        app.status = "Previewing checkpoint…".to_owned();
                        return Action::Checkpoint(CheckpointRequest::Restore {
                            target_id: point.id.clone(),
                            scope: picker.choices()[row],
                            confirmation: None,
                        });
                    }
                    picker.scope = Some(0);
                }
            }
            _ => {}
        }
        app.checkpoint_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.branch_summary_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        let unmodified = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Up => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Char('k') if unmodified => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Down => {
                picker.selected = (picker.selected + 1).min(BRANCH_SUMMARY_OPTIONS.len() - 1);
            }
            KeyCode::Char('j') if unmodified => {
                picker.selected = (picker.selected + 1).min(BRANCH_SUMMARY_OPTIONS.len() - 1);
            }
            KeyCode::Esc => {
                app.status = "Session tree".to_owned();
                return Action::None;
            }
            KeyCode::Enter => match picker.selected {
                0 => {
                    app.branch_picker = None;
                    return Action::NavigateTree {
                        target: picker.target,
                        summarize: false,
                        custom_instructions: None,
                    };
                }
                1 => {
                    app.branch_picker = None;
                    return Action::NavigateTree {
                        target: picker.target,
                        summarize: true,
                        custom_instructions: None,
                    };
                }
                _ => {
                    app.branch_summary_editor = Some(BranchSummaryEditor {
                        target: picker.target,
                        text: String::new(),
                        cursor: 0,
                    });
                    app.status = "Custom summarization instructions".to_owned();
                    return Action::None;
                }
            },
            _ => {}
        }
        app.branch_summary_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut editor) = app.branch_summary_editor.take() {
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Esc => {
                app.branch_summary_picker = Some(BranchSummaryPicker {
                    target: editor.target,
                    selected: 2,
                });
                app.status = "Summarize branch?".to_owned();
                return Action::None;
            }
            KeyCode::Enter => {
                let instructions = editor.text.trim().to_owned();
                app.branch_picker = None;
                return Action::NavigateTree {
                    target: editor.target,
                    summarize: true,
                    custom_instructions: Some(instructions),
                };
            }
            KeyCode::Backspace => backspace_grapheme(&mut editor.text, &mut editor.cursor),
            KeyCode::Delete => delete_grapheme(&mut editor.text, &mut editor.cursor),
            KeyCode::Left => {
                editor.cursor = editor
                    .cursor
                    .min(editor.text.graphemes(true).count())
                    .saturating_sub(1);
            }
            KeyCode::Right => {
                editor.cursor = (editor.cursor + 1).min(editor.text.graphemes(true).count());
            }
            KeyCode::Home => editor.cursor = 0,
            KeyCode::End => editor.cursor = editor.text.graphemes(true).count(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                editor.text.clear();
                editor.cursor = 0;
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let mut utf8 = [0u8; 4];
                insert_grapheme_str(
                    &mut editor.text,
                    &mut editor.cursor,
                    character.encode_utf8(&mut utf8),
                );
            }
            _ => {}
        }
        app.branch_summary_editor = Some(editor);
        return Action::None;
    }

    if let Some(mut editor) = app.tree_label_edit.take() {
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Esc => {
                app.status = "Tree label edit cancelled".to_owned();
                return Action::None;
            }
            KeyCode::Enter => {
                let label = editor.text.trim().to_owned();
                app.status = if label.is_empty() {
                    "Clearing tree label…".to_owned()
                } else {
                    "Saving tree label…".to_owned()
                };
                return Action::SetTreeLabel {
                    target: editor.target,
                    label: (!label.is_empty()).then_some(label),
                };
            }
            KeyCode::Backspace => backspace_grapheme(&mut editor.text, &mut editor.cursor),
            KeyCode::Delete => delete_grapheme(&mut editor.text, &mut editor.cursor),
            KeyCode::Left => {
                editor.cursor = editor
                    .cursor
                    .min(editor.text.graphemes(true).count())
                    .saturating_sub(1);
            }
            KeyCode::Right => {
                editor.cursor = (editor.cursor + 1).min(editor.text.graphemes(true).count());
            }
            KeyCode::Home => editor.cursor = 0,
            KeyCode::End => editor.cursor = editor.text.graphemes(true).count(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                editor.text.clear();
                editor.cursor = 0;
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let mut utf8 = [0u8; 4];
                insert_grapheme_str(
                    &mut editor.text,
                    &mut editor.cursor,
                    character.encode_utf8(&mut utf8),
                );
            }
            _ => {}
        }
        app.tree_label_edit = Some(editor);
        return Action::None;
    }

    if let Some(mut editor) = app.scoped_models_editor.take() {
        // The scope actions match the key before the selection remap: Alt+Up/Down are modified
        // arrows, and the remap drops arrows that no selection action claims.
        let action_key = key;
        let key = remap_selection_key(&keymap, &key);
        let row_ids = editor
            .items
            .iter()
            .map(|item| item.key.clone())
            .collect::<Vec<_>>();
        let filtered = filtered_scoped_models_indices(&editor.items, &app.scoped_models_query);

        let switching_to_all_keeps_scope = app
            .scoped_model_pins
            .iter()
            .any(|model| model.thinking_level.is_some())
            || !app
                .scoped_model_options
                .iter()
                .map(ScopedModelOption::key)
                .eq(row_ids.iter().cloned());

        if keymap.matches(&action_key, keymap::MODELS_SAVE) {
            let save = scoped_models_save_action(
                editor.enabled_ids.as_deref(),
                &app.scoped_model_options,
                &app.scoped_model_pins,
            );
            app.scoped_models_editor = Some(editor);
            return Action::SaveScopedModels(save);
        }
        if keymap.matches(&action_key, keymap::MODELS_ENABLE_ALL) {
            editor.enabled_ids = None;
            editor.dirty = true;
            app.scoped_models.clear();
            app.status = format!("Model scope · all {} enabled", row_ids.len());
            app.scoped_models_editor = Some(editor);
            return Action::ApplyScopedModels(Vec::new());
        }
        if keymap.matches(&action_key, keymap::MODELS_CLEAR_ALL) {
            editor.enabled_ids = Some(Vec::new());
            editor.dirty = true;
            app.scoped_models.clear();
            app.status = "Model scope · none selected · all models remain available".to_owned();
            app.scoped_models_editor = Some(editor);
            return Action::ApplyScopedModels(Vec::new());
        }
        if keymap.matches(&action_key, keymap::MODELS_TOGGLE_PROVIDER) {
            let provider = filtered
                .get(editor.selected)
                .and_then(|index| editor.items.get(*index))
                .map(|item| item.provider.clone());
            if let Some(provider) = provider {
                let provider_ids = editor
                    .items
                    .iter()
                    .filter(|item| item.provider == provider)
                    .map(|item| item.key.clone())
                    .collect::<Vec<_>>();
                let toggle =
                    scoped_provider_toggle(editor.enabled_ids.as_deref(), &row_ids, &provider_ids);
                editor.enabled_ids = toggle
                    .enabled_ids
                    .or_else(|| switching_to_all_keeps_scope.then(|| row_ids.clone()));
                editor.dirty = true;
                let scope = scoped_scope_from_selection(
                    editor.enabled_ids.as_deref(),
                    &app.scoped_model_options,
                    &app.scoped_model_pins,
                );
                app.scoped_models = scope.clone();
                app.status = format!(
                    "Model scope · {provider} {} · {}",
                    if toggle.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    scoped_selection_label(editor.enabled_ids.as_deref(), row_ids.len())
                );
                app.scoped_models_editor = Some(editor);
                return Action::ApplyScopedModels(scope);
            }
        }
        let reorder = if keymap.matches(&action_key, keymap::MODELS_REORDER_UP) {
            Some(true)
        } else if keymap.matches(&action_key, keymap::MODELS_REORDER_DOWN) {
            Some(false)
        } else {
            None
        };
        if let Some(up) = reorder {
            let target = if up {
                editor.selected.checked_sub(1)
            } else {
                (editor.selected + 1 < filtered.len()).then_some(editor.selected + 1)
            };
            let from = filtered.get(editor.selected).copied();
            let to = target.and_then(|target| filtered.get(target).copied());
            if let (Some(from), Some(to), Some(target)) = (from, to, target) {
                editor.items.swap(from, to);
                editor.selected = target;
                // The rows are the order the save and the session cycle use, so the picks follow
                // the rows; an implicit "all enabled" selection becomes the explicit row list.
                let row_ids = editor
                    .items
                    .iter()
                    .map(|item| item.key.clone())
                    .collect::<Vec<_>>();
                editor.enabled_ids = Some(scoped_selection_in_row_order(
                    editor.enabled_ids.as_deref(),
                    &row_ids,
                ));
                editor.dirty = true;
                let scope = scoped_scope_from_selection(
                    editor.enabled_ids.as_deref(),
                    &app.scoped_model_options,
                    &app.scoped_model_pins,
                );
                app.scoped_models = scope.clone();
                app.status = format!(
                    "Model scope · {} moved {} · {}",
                    editor.items[to].model_id,
                    if up { "up" } else { "down" },
                    scoped_selection_label(editor.enabled_ids.as_deref(), row_ids.len())
                );
                app.scoped_models_editor = Some(editor);
                return Action::ApplyScopedModels(scope);
            }
        }
        match key.code {
            KeyCode::Esc => {
                app.scoped_models_query.clear();
                app.status = if editor.dirty && app.can_save_model_scope() {
                    format!(
                        "Closed model scope editor · session changes are active but not saved with {}",
                        keymap.display_keys(keymap::MODELS_SAVE)
                    )
                } else {
                    "Closed model scope editor".to_owned()
                };
                return Action::None;
            }
            KeyCode::Up if !filtered.is_empty() => {
                editor.selected = if editor.selected == 0 {
                    filtered.len() - 1
                } else {
                    editor.selected - 1
                };
            }
            KeyCode::Down if !filtered.is_empty() => {
                editor.selected = (editor.selected + 1) % filtered.len();
            }
            KeyCode::PageUp => {
                editor.selected = editor.selected.saturating_sub(SCOPED_MODELS_VISIBLE);
            }
            KeyCode::PageDown => {
                editor.selected =
                    (editor.selected + SCOPED_MODELS_VISIBLE).min(filtered.len().saturating_sub(1));
            }
            KeyCode::Enter => {
                let Some(item_index) = filtered.get(editor.selected).copied() else {
                    app.scoped_models_editor = Some(editor);
                    return Action::None;
                };
                let key = editor.items[item_index].key.clone();
                editor.enabled_ids =
                    scoped_editor_toggle(editor.enabled_ids.as_deref(), &row_ids, &key)
                        .or_else(|| switching_to_all_keeps_scope.then(|| row_ids.clone()));
                editor.dirty = true;
                let scope = scoped_scope_from_selection(
                    editor.enabled_ids.as_deref(),
                    &app.scoped_model_options,
                    &app.scoped_model_pins,
                );
                app.scoped_models = scope.clone();
                app.status = format!(
                    "Model scope · {}",
                    scoped_selection_label(editor.enabled_ids.as_deref(), row_ids.len())
                );
                app.scoped_models_editor = Some(editor);
                return Action::ApplyScopedModels(scope);
            }
            _ => {
                // Every other key edits the search row: typing, Left/Right, Home/End,
                // Backspace/Delete and the kill keys, exactly as the prompt editor runs them.
                if edit_query_line(
                    &mut app.scoped_models_query,
                    &mut app.prompt_kill_ring,
                    &keymap,
                    &key,
                ) {
                    let filtered =
                        filtered_scoped_models_indices(&editor.items, &app.scoped_models_query);
                    editor.selected = editor.selected.min(filtered.len().saturating_sub(1));
                }
            }
        }
        app.scoped_models_editor = Some(editor);
        return Action::None;
    }

    if let Some(mut panel) = app.durable_panel.take() {
        let key = remap_selection_key(&keymap, &key);
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if panel.detail.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    panel.detail = None;
                    app.scroll_from_bottom = 0;
                    app.status = "Durable tasks · read-only".to_owned();
                }
                KeyCode::Char('r') if plain => {
                    let task_id = panel.detail.as_ref().map(|detail| detail.task.id);
                    if let (Some(detail), Some(task_id)) = (panel.detail.as_mut(), task_id) {
                        detail.loading = true;
                        app.status = format!("Reloading Durable task #{task_id}…");
                        app.durable_panel = Some(panel);
                        return Action::Durable(DurableAction::OpenDetail(task_id));
                    }
                }
                KeyCode::Char('n') if plain => {
                    let detail = panel.detail.as_mut().expect("detail checked above");
                    if detail.loading {
                        app.status = "Durable transcript page is already loading".to_owned();
                    } else if let Some(after) = durable_detail_begin_next_page(detail) {
                        let task_id = detail.task.id;
                        let conversation_id = detail.task.conversation_id;
                        app.status = format!("Loading Durable transcript after entry #{after}…");
                        app.durable_panel = Some(panel);
                        return Action::Durable(DurableAction::LoadNextPage {
                            task_id,
                            conversation_id,
                            after,
                        });
                    } else {
                        app.status = "No more Durable transcript entries".to_owned();
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(1);
                }
                KeyCode::PageUp => {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                }
                KeyCode::PageDown => {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                }
                KeyCode::Home => app.scroll_from_bottom = usize::MAX,
                KeyCode::End => app.scroll_from_bottom = 0,
                _ => {}
            }
            app.durable_panel = Some(panel);
            return Action::None;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                app.status = "Closed Durable task panel".to_owned();
                return Action::None;
            }
            KeyCode::Up | KeyCode::Char('k') if !panel.tasks.is_empty() => {
                panel.selected = if panel.selected == 0 {
                    panel.tasks.len() - 1
                } else {
                    panel.selected - 1
                };
            }
            KeyCode::Down | KeyCode::Char('j') if !panel.tasks.is_empty() => {
                panel.selected = (panel.selected + 1) % panel.tasks.len();
            }
            KeyCode::PageUp => panel.selected = panel.selected.saturating_sub(10),
            KeyCode::PageDown => {
                panel.selected = (panel.selected + 10).min(panel.tasks.len().saturating_sub(1));
            }
            KeyCode::Home => panel.selected = 0,
            KeyCode::End => panel.selected = panel.tasks.len().saturating_sub(1),
            KeyCode::Char('r') if plain => {
                panel.loading = true;
                app.status = "Refreshing Durable tasks…".to_owned();
                app.durable_panel = Some(panel);
                return Action::Durable(DurableAction::Refresh);
            }
            KeyCode::Enter if !panel.tasks.is_empty() => {
                let task = panel.tasks[panel.selected].clone();
                let task_id = task.id;
                panel.detail = Some(DurableTaskDetail {
                    task,
                    entries: Vec::new(),
                    next_after: None,
                    loading: true,
                });
                app.scroll_from_bottom = 0;
                app.status = format!("Loading Durable task #{task_id}…");
                app.durable_panel = Some(panel);
                return Action::Durable(DurableAction::OpenDetail(task_id));
            }
            _ => {}
        }
        app.durable_panel = Some(panel);
        return Action::None;
    }

    if trust_prompt::handle_workspace_key(app, key) {
        return Action::None;
    }

    if let Some(mut picker) = app.trust_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(TRUST_PICKER_OPTIONS.len() - 1);
            }
            KeyCode::Home => picker.selected = 0,
            KeyCode::End => picker.selected = TRUST_PICKER_OPTIONS.len() - 1,
            KeyCode::Enter => {
                if picker.selected == 0
                    && !picker.signatures.values().any(|status| {
                        matches!(
                            status,
                            vanora_core::protocol::PluginSignatureStatus::Verified { .. }
                        )
                    })
                {
                    app.status = "No project plugin has a verified signature from a trusted signer"
                        .to_owned();
                    app.trust_picker = Some(picker);
                    return Action::None;
                }
                app.scroll_from_bottom = 0;
                return Action::SaveRemoteProjectPluginTrust(picker.update());
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                app.status = "Project trust unchanged".to_owned();
                app.scroll_from_bottom = 0;
                return Action::None;
            }
            _ => {
                app.trust_picker = Some(picker);
                return Action::None;
            }
        }
        app.trust_picker = Some(picker);
        return Action::None;
    }

    if app.role_model_picker.is_some() {
        return role_models::handle_key(app, &keymap, remap_selection_key(&keymap, &key));
    }
    if let Some(mut picker) = app.model_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        if let Some(mut speed) = picker.speed.take() {
            match key.code {
                KeyCode::Up | KeyCode::Down => speed.selected = 1 - speed.selected,
                KeyCode::Enter => {
                    return Action::SelectModel {
                        value: speed.value,
                        speed: ModelSpeed::from_fast(speed.selected == 1),
                    };
                }
                // Opened from a model, Esc steps back to the model list; opened on its own from
                // the status band, it leaves the speed as it was.
                KeyCode::Esc if speed.standalone => {
                    app.cancel_model_catalog_refresh();
                    app.status = "Speed unchanged".to_owned();
                    return Action::None;
                }
                KeyCode::Esc => {
                    app.model_picker = Some(picker);
                    return Action::None;
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.status = "Model selection cancelled".to_owned();
                    return Action::None;
                }
                _ => {}
            }
            picker.speed = Some(speed);
            app.model_picker = Some(picker);
            return Action::None;
        }
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            app.status = "Model selection cancelled".to_owned();
            app.cancel_model_catalog_refresh();
            return Action::None;
        }
        if key.code == KeyCode::Tab {
            if !app.scoped_models.is_empty() {
                app.model_picker_scope = app.model_picker_scope.toggle();
                picker.refilter(
                    app.model_picker_scope,
                    &app.scoped_models,
                    app.current_model_value.as_deref(),
                    app.default_model_value.as_deref(),
                );
                picker.focus_preferred_model(app);
            }
            app.model_picker = Some(picker);
            return Action::None;
        }
        if key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL) {
            let value = picker
                .filtered_item(picker.selected)
                .map(|item| item.value.clone());
            match value {
                Some(value) => {
                    save_default_model_value(app, &theme::settings_path(), &value);
                    // The saved default reorders the rows and answers a `default` query.
                    picker.refilter(
                        app.model_picker_scope,
                        &app.scoped_models,
                        app.current_model_value.as_deref(),
                        app.default_model_value.as_deref(),
                    );
                    picker.selected = picker.filtered_position(&value).unwrap_or_else(|| {
                        picker.selected.min(picker.filtered.len().saturating_sub(1))
                    });
                }
                None => app.status = "No matching models".to_owned(),
            }
            app.model_picker = Some(picker);
            return Action::None;
        }
        match key.code {
            KeyCode::Up => {
                picker.selected = if picker.selected == 0 {
                    picker.filtered.len().saturating_sub(1)
                } else {
                    picker.selected - 1
                };
            }
            KeyCode::Down => {
                picker.selected = if picker.filtered.is_empty() {
                    0
                } else {
                    (picker.selected + 1) % picker.filtered.len()
                };
            }
            KeyCode::PageUp => picker.selected = picker.selected.saturating_sub(10),
            KeyCode::PageDown => {
                picker.selected =
                    (picker.selected + 10).min(picker.filtered.len().saturating_sub(1));
            }
            KeyCode::Enter => {
                if let Some(item) = picker.filtered_item(picker.selected) {
                    let value = item.value.clone();
                    app.cancel_model_catalog_refresh();
                    if item.fast_description.is_some() {
                        picker.speed = Some(ModelSpeedPicker {
                            value,
                            selected: 0,
                            standalone: false,
                        });
                        app.model_picker = Some(picker);
                        return Action::None;
                    }
                    return Action::SelectModel {
                        value,
                        speed: ModelSpeed::Standard,
                    };
                }
                app.model_picker = Some(picker);
                app.status = "No matching models".to_owned();
                return Action::None;
            }
            _ => picker.edit_query(
                app.model_picker_scope,
                &app.scoped_models,
                app.current_model_value.as_deref(),
                app.default_model_value.as_deref(),
                |query| edit_query_line(query, &mut app.prompt_kill_ring, &keymap, &key),
            ),
        }
        app.model_picker = Some(picker);
        return Action::None;
    }

    // The per-model thinking picker opens from /settings and leaves the settings list underneath,
    // so it must receive keys until it steps back to the model list or closes to settings.
    if let Some(mut picker) = app.model_thinking_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        match picker.stage.clone() {
            ModelThinkingStage::Models => {
                let len = picker.models.len();
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                        picker.selected = if picker.selected == 0 {
                            len - 1
                        } else {
                            picker.selected - 1
                        };
                    }
                    KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                        picker.selected = (picker.selected + 1) % len;
                    }
                    KeyCode::PageUp => {
                        picker.selected = picker.selected.saturating_sub(10);
                    }
                    KeyCode::PageDown => {
                        picker.selected = (picker.selected + 10).min(len.saturating_sub(1));
                    }
                    KeyCode::Home => picker.selected = 0,
                    KeyCode::End => picker.selected = len.saturating_sub(1),
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        if let Some(model) = picker.models.get(picker.selected) {
                            let selected = picker
                                .overrides
                                .get(&model.value)
                                .and_then(|override_level| {
                                    MODEL_THINKING_LEVEL_NAMES.iter().position(|name| {
                                        parse_thinking_level_name(name) == Some(*override_level)
                                    })
                                })
                                .unwrap_or(0);
                            picker.stage = ModelThinkingStage::Levels {
                                model: model.value.clone(),
                            };
                            picker.selected = selected;
                        } else {
                            app.status = "No models available".to_owned();
                        }
                    }
                    KeyCode::Esc | KeyCode::Char('q') => {
                        app.status = "Settings".to_owned();
                        return Action::None;
                    }
                    _ => {}
                }
            }
            ModelThinkingStage::Levels { model } => {
                let choices = model_thinking_level_choices(&model, &picker.overrides);
                let len = choices.len();
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                        picker.selected = if picker.selected == 0 {
                            len - 1
                        } else {
                            picker.selected - 1
                        };
                    }
                    KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                        picker.selected = (picker.selected + 1) % len;
                    }
                    KeyCode::PageUp => {
                        picker.selected = picker.selected.saturating_sub(10);
                    }
                    KeyCode::PageDown => {
                        picker.selected = (picker.selected + 10).min(len.saturating_sub(1));
                    }
                    KeyCode::Home => picker.selected = 0,
                    KeyCode::End => picker.selected = len.saturating_sub(1),
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        let Some(choice) = choices.get(picker.selected).copied() else {
                            app.model_thinking_picker = Some(picker);
                            return Action::None;
                        };
                        let selection = match choice {
                            ModelThinkingLevelChoice::Level(selection) => Some(selection),
                            ModelThinkingLevelChoice::ClearOverride => None,
                        };
                        match vanora_core::runtime::persist_model_thinking_level_at(
                            &picker.settings_path,
                            &model,
                            selection,
                        ) {
                            Ok(()) => {
                                match selection {
                                    Some(selection) => {
                                        picker.overrides.insert(model.clone(), selection);
                                    }
                                    None => {
                                        picker.overrides.remove(&model);
                                    }
                                }
                                app.model_thinking_levels = picker.overrides.clone();
                                let selected = picker
                                    .models
                                    .iter()
                                    .position(|item| item.value == model)
                                    .unwrap_or(0);
                                picker.stage = ModelThinkingStage::Models;
                                picker.selected = selected;
                                app.status = match selection {
                                    Some(selection) => format!(
                                        "Default thinking level for {model}: {}",
                                        thinking_selection_label(selection)
                                    ),
                                    None => {
                                        format!("Cleared thinking level override for {model}")
                                    }
                                };
                            }
                            Err(error) => {
                                app.status = format!(
                                    "Could not save thinking level for {model}: {}",
                                    sanitize_terminal_text(&format!("{error:#}"))
                                );
                                app.model_thinking_picker = Some(picker);
                                return Action::None;
                            }
                        }
                    }
                    KeyCode::Esc | KeyCode::Char('q') => {
                        let selected = picker
                            .models
                            .iter()
                            .position(|item| item.value == model)
                            .unwrap_or(0);
                        picker.stage = ModelThinkingStage::Models;
                        picker.selected = selected;
                    }
                    _ => {}
                }
            }
        }
        app.model_thinking_picker = Some(picker);
        return Action::None;
    }

    // The `Warnings` submenu opens from /settings and leaves the settings list underneath, so
    // it receives keys until Escape returns to the list.
    if app.theme_picker.is_none()
        && let Some(picker) = app.warnings_picker.take()
    {
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Enter | KeyCode::Char(' ') => {
                let enabled = !app.anthropic_extra_usage_warning;
                match vanora_core::runtime::persist_anthropic_extra_usage_warning_at(
                    &picker.settings_path,
                    Some(enabled),
                ) {
                    Ok(()) => {
                        app.anthropic_extra_usage_warning = enabled;
                        app.status = format!(
                            "Anthropic extra usage warning: {}",
                            if enabled { "enabled" } else { "disabled" }
                        );
                    }
                    Err(error) => {
                        app.status = format!(
                            "Anthropic extra usage warning: could not save: {}",
                            sanitize_terminal_text(&format!("{error:#}"))
                        );
                    }
                }
                app.warnings_picker = Some(picker);
                return Action::None;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                app.status = "Settings".to_owned();
                return Action::None;
            }
            _ => {
                app.warnings_picker = Some(picker);
                return Action::None;
            }
        }
    }

    // Leave the settings list underneath its submenus until they return control.
    if app.theme_picker.is_none()
        && app.permission_preset_picker.is_none()
        && let Some(picker) = app.settings_picker.as_mut()
    {
        let key = remap_selection_key(&keymap, &key);
        if let Some(draft) = app.frame_margins_draft.as_mut() {
            match key.code {
                KeyCode::Left => draft.adjust_size(false),
                KeyCode::Right => draft.adjust_size(true),
                KeyCode::Enter => return Action::SaveFrameMargins(*draft),
                KeyCode::Esc => {
                    app.frame_margins_draft = None;
                    app.status = "Settings".to_owned();
                }
                _ => {}
            }
            return Action::None;
        }
        if let Some(draft) = app.compaction_threshold_draft.as_mut() {
            match key.code {
                KeyCode::Left => draft.adjust(-1),
                KeyCode::Right => draft.adjust(1),
                KeyCode::PageDown => draft.adjust(-10),
                KeyCode::PageUp => draft.adjust(10),
                KeyCode::Home => draft.percent = None,
                KeyCode::End => draft.percent = Some(100),
                KeyCode::Enter | KeyCode::Char(' ') => {
                    return Action::SaveCompactionThreshold(draft.percent);
                }
                KeyCode::Esc => {
                    app.compaction_threshold_draft = None;
                    app.status = "Settings".to_owned();
                }
                _ => {}
            }
            return Action::None;
        }
        let len = picker.filtered.len();
        // Space changes a setting until the user starts typing a multi-word query.
        let code = match key.code {
            KeyCode::Char(' ') if picker.query.is_empty() && key.modifiers.is_empty() => {
                KeyCode::Enter
            }
            code => code,
        };
        if let Some(selected) =
            settings_selection(code, picker.selected, len, picker.query.is_empty())
        {
            picker.selected = selected;
            return Action::None;
        }
        match code {
            KeyCode::Enter => {
                if let Some(row) = picker.filtered.get(picker.selected).copied() {
                    match row {
                        SettingsRow::Model => open_model_picker(app),
                        SettingsRow::Theme => {
                            handle_tui_theme_command(app, "/theme");
                        }
                        SettingsRow::ModelThinking => open_model_thinking_picker(app),
                        SettingsRow::Warnings => open_warnings_picker(app),
                        SettingsRow::DefaultPermissions => open_default_permissions_picker(app),
                        _ => return Action::Settings(row),
                    }
                }
            }
            KeyCode::Esc => {
                app.settings_picker = None;
                app.status = "Settings closed".to_owned();
            }
            _ => picker.edit_query(|query| {
                edit_query_line(query, &mut app.prompt_kill_ring, &keymap, &key)
            }),
        }
        return Action::None;
    }

    if let Some(mut picker) = app.permission_preset_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(picker.len() - 1);
            }
            KeyCode::Home => picker.selected = 0,
            KeyCode::End => picker.selected = picker.len() - 1,
            KeyCode::Enter => {
                let preset = PermissionPreset::ALL.get(picker.selected).copied();
                let setting_tx = match &picker.target {
                    PermissionPickerTarget::Default(path) => {
                        match preferences::set_default_permissions(path, preset) {
                            Ok(()) => {
                                let label =
                                    preset.map_or("System default", permission_preset_label);
                                app.status = format!("New local sessions will use {label}");
                            }
                            Err(error) => {
                                app.status = format!(
                                    "Could not save default permissions · {}",
                                    sanitize_terminal_text(&format!("{error:#}"))
                                );
                                app.permission_preset_picker = Some(picker);
                            }
                        }
                        return Action::None;
                    }
                    PermissionPickerTarget::Session(tx) => tx,
                };
                let (Some(setting_tx), Some(preset)) = (setting_tx, preset) else {
                    app.status = "Permission changes are unavailable in this tab".to_owned();
                    app.permission_preset_picker = Some(picker);
                    return Action::None;
                };
                match setting_tx.send(SessionSettingRequest::PermissionPreset(preset)) {
                    Ok(()) => {
                        app.status = format!("Applying {}…", permission_preset_label(preset));
                        return Action::None;
                    }
                    Err(_) => {
                        app.status =
                            "Permission changes are unavailable; the session worker is not running"
                                .to_owned();
                        app.permission_preset_picker = Some(picker);
                        return Action::None;
                    }
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                app.status = if picker.is_default() {
                    "Settings"
                } else {
                    "Permissions closed"
                }
                .to_owned();
                return Action::None;
            }
            _ => {}
        }
        app.permission_preset_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.theme_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        let changed = match key.code {
            code @ (KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Char('k' | 'j')) => {
                let code = match code {
                    KeyCode::Char('k') => KeyCode::Up,
                    KeyCode::Char('j') => KeyCode::Down,
                    code => code,
                };
                picker.move_selection(code);
                true
            }
            KeyCode::Enter => {
                if let Some(setting) = picker
                    .selection()
                    .selected()
                    .and_then(|index| picker.items.get(index))
                {
                    match theme::save_setting(setting) {
                        Ok(name) => {
                            app.status = format!("Theme set to {name}");
                            app.scroll_from_bottom = 0;
                        }
                        Err(error) => {
                            app.status = format!(
                                "Could not save theme: {}",
                                sanitize_terminal_text(&format!("{error:#}"))
                            );
                            app.theme_picker = Some(picker);
                        }
                    }
                }
                return Action::None;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                match theme::restore_active_setting() {
                    Ok(name) => app.status = format!("Theme selection cancelled · restored {name}"),
                    Err(error) => {
                        app.status = format!(
                            "Could not restore theme: {}",
                            sanitize_terminal_text(&format!("{error:#}"))
                        );
                    }
                }
                app.scroll_from_bottom = 0;
                return Action::None;
            }
            _ => {
                app.theme_picker = Some(picker);
                return Action::None;
            }
        };
        if changed
            && let Some(setting) = picker
                .selection()
                .selected()
                .and_then(|index| picker.items.get(index))
        {
            preview_theme_selection(app, setting);
        }
        app.theme_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut prompt) = app.bug_report_prompt.take() {
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => prompt.selected = prompt.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                prompt.selected = (prompt.selected + 1).min(prompt.choices().len() - 1)
            }
            KeyCode::Enter => {
                prompt.submit(app);
                return Action::None;
            }
            KeyCode::Esc => {
                app.status = "Bug report canceled".to_owned();
                return Action::None;
            }
            _ => {}
        }
        app.bug_report_prompt = Some(prompt);
        return Action::None;
    }

    if !awaiting_reader && let Some(confirmation) = app.goal_confirmation.as_mut() {
        let key = remap_selection_key(&keymap, &key);
        match if is_ctrl_c { KeyCode::Esc } else { key.code } {
            KeyCode::Up | KeyCode::Down | KeyCode::Char('k' | 'j') => {
                confirmation.selected = 1 - confirmation.selected.min(1);
            }
            KeyCode::Enter if confirmation.selected == 0 => return Action::ConfirmGoal,
            KeyCode::Char('y' | 'Y') => return Action::ConfirmGoal,
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char('n' | 'N' | 'q') => {
                app.goal_confirmation = None;
                app.status = "Kept the current goal".to_owned();
            }
            _ => {}
        }
        return Action::None;
    }

    // "Compact the context?" from the band's compaction icon: compacting is the first choice, and
    // Y and N answer it straight away.
    if let Some(mut selected) = app.compact_confirm.take() {
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Up | KeyCode::Down | KeyCode::Char('k') | KeyCode::Char('j') => {
                selected = 1 - selected.min(1);
            }
            KeyCode::Char('y') | KeyCode::Char('Y') => return Action::RunCommand("/compact"),
            KeyCode::Enter if selected == 0 => return Action::RunCommand("/compact"),
            KeyCode::Enter
            | KeyCode::Esc
            | KeyCode::Char('n')
            | KeyCode::Char('N')
            | KeyCode::Char('q') => {
                app.status = "Context left as it is".to_owned();
                return Action::None;
            }
            _ => {}
        }
        app.compact_confirm = Some(selected);
        return Action::None;
    }

    // The `/btw` list walks the tab's side questions, newest first, and reopens one in the card.
    if let Some(mut picker) = app.side_question_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        let last = app.side_questions.len().saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => picker.selected = picker.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => picker.selected = (picker.selected + 1).min(last),
            KeyCode::PageUp => picker.selected = picker.selected.saturating_sub(5),
            KeyCode::PageDown => picker.selected = (picker.selected + 5).min(last),
            KeyCode::Home => picker.selected = 0,
            KeyCode::End => picker.selected = last,
            KeyCode::Enter => {
                app.side_question_picker = Some(picker);
                app.confirm_side_question_picker();
                return Action::None;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                app.status = "Closed side questions".to_owned();
                return Action::None;
            }
            _ => {}
        }
        app.side_question_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.thinking_picker.take() {
        if keymap.matches(&key, keymap::THINKING_SAVE) {
            let selection = picker
                .items
                .get(picker.selected)
                .and_then(|item| parse_thinking_level_name(&item.value));
            app.thinking_picker = Some(picker);
            return selection.map_or(Action::None, Action::SaveThinkingLevel);
        }
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(picker.items.len().saturating_sub(1));
            }
            KeyCode::Home => picker.selected = 0,
            KeyCode::End => picker.selected = picker.items.len().saturating_sub(1),
            KeyCode::Enter => {
                if let Some(item) = picker.items.get(picker.selected)
                    && let Some(selection) = parse_thinking_level_name(&item.value)
                {
                    return Action::SetThinking(selection);
                }
                app.thinking_picker = Some(picker);
                return Action::None;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                close_thinking_picker(app);
                return Action::None;
            }
            _ => {
                app.thinking_picker = Some(picker);
                return Action::None;
            }
        }
        app.thinking_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.session_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        if let SessionPickerMode::Rename(rename) = &mut picker.mode {
            let action = match key.code {
                _ if keymap.matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) => Action::PasteClipboard,
                KeyCode::Esc => {
                    app.status = "Session rename cancelled".to_owned();
                    picker.mode = SessionPickerMode::Browse;
                    Action::None
                }
                KeyCode::Enter => {
                    let name = rename.name.trim().to_owned();
                    if name.is_empty() {
                        app.status = "Session name cannot be empty · Esc cancels".to_owned();
                        Action::None
                    } else {
                        Action::RenameSession {
                            session_id: rename.session_id,
                            name,
                        }
                    }
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    rename.name.clear();
                    Action::None
                }
                _ => {
                    edit_query_line(&mut rename.name, &mut app.prompt_kill_ring, &keymap, &key);
                    Action::None
                }
            };
            app.session_picker = Some(picker);
            return action;
        }
        if let SessionPickerMode::ConfirmDelete(session_id) = picker.mode {
            let plain_n = key.code == KeyCode::Char('n')
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
            match key.code {
                KeyCode::Enter => {
                    picker.mode = SessionPickerMode::Browse;
                    app.session_picker = Some(picker);
                    app.status = format!("Deleting session {session_id}…");
                    return Action::DeleteSession(session_id);
                }
                KeyCode::Esc => {
                    picker.mode = SessionPickerMode::Browse;
                    app.status = "Session deletion cancelled".to_owned();
                }
                _ if plain_n => {
                    picker.mode = SessionPickerMode::Browse;
                    app.status = "Session deletion cancelled".to_owned();
                }
                _ => {}
            }
            app.session_picker = Some(picker);
            return Action::None;
        }
        if picker.can_manage
            && !picker.mutation_pending
            && keymap.matches(&key, keymap::SESSION_RENAME)
        {
            if let Some(item) = picker.filtered_item(picker.selected) {
                let current_name = if item.name == "(unnamed)" {
                    String::new()
                } else {
                    item.name.clone()
                };
                picker.mode = SessionPickerMode::Rename(SessionRenameEditor {
                    session_id: item.id,
                    name: LineEditor::at_end(current_name),
                });
                app.status = "Rename session".to_owned();
            } else {
                app.status = "No session selected to rename".to_owned();
            }
            app.session_picker = Some(picker);
            return Action::None;
        }
        if keymap.matches(&key, keymap::SESSION_TOGGLE_SORT) {
            picker.toggle_sort();
            picker.refilter();
            picker.selected = 0;
            app.status = format!("Sorting sessions by {}", picker.sort.label());
            app.session_picker = Some(picker);
            return Action::None;
        }
        if !picker.remote && keymap.matches(&key, keymap::SESSION_TOGGLE_PATH) {
            picker.show_path = !picker.show_path;
            app.status = if picker.show_path {
                "Showing session paths".to_owned()
            } else {
                "Showing session ages".to_owned()
            };
            app.session_picker = Some(picker);
            return Action::None;
        }
        if keymap.matches(&key, keymap::SESSION_TOGGLE_NAMED_FILTER) {
            picker.named_only = !picker.named_only;
            picker.refilter();
            picker.selected = 0;
            let named = picker.items.iter().filter(|item| item.is_named()).count();
            app.status = if !picker.named_only {
                "Showing every session".to_owned()
            } else if named == 0 {
                "No named sessions".to_owned()
            } else {
                format!(
                    "Showing {named} named session{}",
                    if named == 1 { "" } else { "s" }
                )
            };
            app.session_picker = Some(picker);
            return Action::None;
        }
        // Ctrl+Backspace is Pi's non-invasive alias: it deletes only while the query is empty, so
        // a search with text keeps the key as a backspace.
        if picker.can_manage
            && !picker.mutation_pending
            && (keymap.matches(&key, keymap::SESSION_DELETE)
                || (keymap.matches(&key, keymap::SESSION_DELETE_NONINVASIVE)
                    && picker.query.is_empty()))
        {
            if let Some(item) = picker.filtered_item(picker.selected) {
                picker.mode = SessionPickerMode::ConfirmDelete(item.id);
                app.status = "Delete session? Enter confirm · Esc cancel".to_owned();
            } else {
                app.status = "No session selected to delete".to_owned();
            }
            app.session_picker = Some(picker);
            return Action::None;
        }
        match key.code {
            KeyCode::Up => picker.selected = picker.selected.saturating_sub(1),
            KeyCode::Down => {
                picker.selected =
                    (picker.selected + 1).min(picker.filtered.len().saturating_sub(1));
            }
            KeyCode::PageUp => picker.selected = picker.selected.saturating_sub(10),
            KeyCode::PageDown => {
                picker.selected =
                    (picker.selected + 10).min(picker.filtered.len().saturating_sub(1));
            }
            KeyCode::Tab if !picker.remote => {
                picker.scope = picker.scope.toggle();
                picker.refilter();
                picker.selected = 0;
            }
            KeyCode::Enter => {
                if let Some(item) = picker.filtered_item(picker.selected) {
                    app.status = format!("Resuming session {}…", item.id);
                    return Action::ResumeTab(item.id);
                }
            }
            KeyCode::Esc => {
                app.status = "Resume cancelled".to_owned();
                return Action::None;
            }
            _ => picker.edit_query(|query| {
                edit_query_line(query, &mut app.prompt_kill_ring, &keymap, &key)
            }),
        }
        app.session_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.branch_picker.take() {
        let is_tree = matches!(picker.kind, BranchPickerKind::Tree);
        if !is_tree
            && key.modifiers == KeyModifiers::SHIFT
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            page_transcript(app, key.code == KeyCode::PageUp);
            app.branch_picker = Some(picker);
            return Action::None;
        }
        if is_tree {
            if keymap.matches(&key, keymap::TREE_EDIT_LABEL) {
                if app.is_view_only() {
                    app.status = "Tree labels require write access".to_owned();
                    app.branch_picker = Some(picker);
                    return Action::None;
                }
                if let Some(id) = picker
                    .items
                    .get(picker.selected)
                    .and_then(|item| item.entry_id)
                {
                    let current_label = picker
                        .tree
                        .as_ref()
                        .and_then(|tree| tree.nodes.get(&id))
                        .and_then(|node| node.label.clone())
                        .unwrap_or_default();
                    app.tree_label_edit = Some(TreeLabelEditor {
                        target: id,
                        cursor: current_label.graphemes(true).count(),
                        text: current_label,
                    });
                    app.status =
                        "Edit tree label · Enter save · empty clears · Esc cancel".to_owned();
                }
                app.branch_picker = Some(picker);
                return Action::None;
            }
            if keymap.matches(&key, keymap::TREE_TOGGLE_LABEL_TIMESTAMP) {
                let mut enabled = false;
                if let Some(tree) = picker.tree.as_mut() {
                    enabled = !tree.show_label_timestamps;
                    tree.show_label_timestamps = enabled;
                }
                refresh_branch_picker_tree(&mut picker);
                app.status = format!(
                    "Session tree · label timestamps {}",
                    if enabled { "on" } else { "off" }
                );
                app.branch_picker = Some(picker);
                return Action::None;
            }
            let filter = if keymap.matches(&key, keymap::TREE_FILTER_DEFAULT) {
                Some(SessionTreeFilter::Default)
            } else if keymap.matches(&key, keymap::TREE_FILTER_NO_TOOLS) {
                let current = picker.tree.as_ref().map(|tree| tree.filter);
                Some(if current == Some(SessionTreeFilter::NoTools) {
                    SessionTreeFilter::Default
                } else {
                    SessionTreeFilter::NoTools
                })
            } else if keymap.matches(&key, keymap::TREE_FILTER_USER_ONLY) {
                let current = picker.tree.as_ref().map(|tree| tree.filter);
                Some(if current == Some(SessionTreeFilter::UserOnly) {
                    SessionTreeFilter::Default
                } else {
                    SessionTreeFilter::UserOnly
                })
            } else if keymap.matches(&key, keymap::TREE_FILTER_LABELED_ONLY) {
                let current = picker.tree.as_ref().map(|tree| tree.filter);
                Some(if current == Some(SessionTreeFilter::LabeledOnly) {
                    SessionTreeFilter::Default
                } else {
                    SessionTreeFilter::LabeledOnly
                })
            } else if keymap.matches(&key, keymap::TREE_FILTER_ALL) {
                let current = picker.tree.as_ref().map(|tree| tree.filter);
                Some(if current == Some(SessionTreeFilter::All) {
                    SessionTreeFilter::Default
                } else {
                    SessionTreeFilter::All
                })
            } else if keymap.matches(&key, keymap::TREE_FILTER_CYCLE_FORWARD) {
                picker.tree.as_ref().map(|tree| tree.filter.next())
            } else if keymap.matches(&key, keymap::TREE_FILTER_CYCLE_BACKWARD) {
                picker.tree.as_ref().map(|tree| tree.filter.previous())
            } else {
                None
            };
            if let Some(filter) = filter {
                if let Some(tree) = picker.tree.as_mut() {
                    tree.filter = filter;
                    tree.folded.clear();
                }
                refresh_branch_picker_tree(&mut picker);
                app.status = format!(
                    "Session tree · filter: {}{}{}",
                    filter.label(),
                    if picker
                        .tree
                        .as_ref()
                        .is_some_and(|tree| !tree.search_query.is_empty())
                    {
                        " · search: "
                    } else {
                        ""
                    },
                    picker
                        .tree
                        .as_ref()
                        .map(|tree| sanitize_single_line(&tree.search_query))
                        .unwrap_or_default()
                );
                app.branch_picker = Some(picker);
                return Action::None;
            }
            if keymap.matches(&key, keymap::TREE_FOLD_OR_UP) {
                session_tree_fold_or_up(&mut picker);
                app.branch_picker = Some(picker);
                return Action::None;
            }
            if keymap.matches(&key, keymap::TREE_UNFOLD_OR_DOWN) {
                session_tree_unfold_or_down(&mut picker);
                app.branch_picker = Some(picker);
                return Action::None;
            }
        }

        let cancelled = keymap.matches(&key, keymap::SELECT_CANCEL)
            || (key.code == KeyCode::Char('q')
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT));
        if cancelled {
            let has_query = picker
                .tree
                .as_ref()
                .is_some_and(|tree| !tree.search_query.is_empty());
            if is_tree && has_query {
                if let Some(tree) = picker.tree.as_mut() {
                    tree.search_query.clear();
                    tree.folded.clear();
                }
                refresh_branch_picker_tree(&mut picker);
                app.status = "Session tree search cleared".to_owned();
                app.branch_picker = Some(picker);
                return Action::None;
            }
            app.status = "Branch selection cancelled".to_owned();
            return Action::None;
        }

        let previous = picker.selected;
        let len = picker.items.len();
        if keymap.matches(&key, keymap::SELECT_UP) || (!is_tree && key.code == KeyCode::Char('k')) {
            picker.selected = if picker.selected == 0 {
                len.saturating_sub(1)
            } else {
                picker.selected - 1
            };
        } else if keymap.matches(&key, keymap::SELECT_DOWN)
            || (!is_tree && key.code == KeyCode::Char('j'))
        {
            picker.selected = if picker.selected + 1 >= len {
                0
            } else {
                picker.selected + 1
            };
        } else if keymap.matches(&key, keymap::SELECT_PAGE_UP)
            || (is_tree && keymap.matches(&key, keymap::EDITOR_CURSOR_LEFT))
        {
            picker.selected = picker.selected.saturating_sub(10);
        } else if keymap.matches(&key, keymap::SELECT_PAGE_DOWN)
            || (is_tree && keymap.matches(&key, keymap::EDITOR_CURSOR_RIGHT))
        {
            picker.selected = (picker.selected + 10).min(len.saturating_sub(1));
        } else if !is_tree && key.code == KeyCode::Home {
            picker.selected = 0;
        } else if !is_tree && key.code == KeyCode::End {
            picker.selected = picker.items.len().saturating_sub(1);
        } else if keymap.matches(&key, keymap::SELECT_CONFIRM) {
            if let Some(item) = picker.items.get(picker.selected) {
                if is_tree
                    && let Some(tree) = &picker.tree
                    && let Some(id) = item.entry_id
                    && tree.leaf == Some(id)
                    && tree.nodes.get(&id).is_none_or(|node| !node.user_prompt)
                {
                    app.status =
                        "Already at the current session leaf · choose another entry to navigate to"
                            .to_owned();
                    app.branch_picker = Some(picker);
                    return Action::None;
                }
                if is_tree && app.is_view_only() {
                    app.status = "Tree navigation requires write access".to_owned();
                    app.branch_picker = Some(picker);
                    return Action::None;
                }
                // The tree picker navigates inside the open session, the way pi's does: it moves
                // the leaf and keeps the session file. Copying the session into a new tab is the
                // fork picker's job, so a tree entry never writes a `parentSession` record.
                if is_tree && let Some(target) = item.entry_id {
                    if app.branch_summary_skip_prompt {
                        app.branch_picker = None;
                        return Action::NavigateTree {
                            target,
                            summarize: false,
                            custom_instructions: None,
                        };
                    }
                    app.branch_picker = Some(picker);
                    app.branch_summary_picker = Some(BranchSummaryPicker {
                        target,
                        selected: 0,
                    });
                    app.status = "Summarize branch?".to_owned();
                    return Action::None;
                }
                if !is_tree && let Some(target) = item.entry_id {
                    app.pending_branch = Some((picker.session_id, BranchPoint::Before(target)));
                    app.status = "Opening branch…".to_owned();
                    return Action::None;
                }
            }
            app.branch_picker = Some(picker);
            return Action::None;
        } else if is_tree && key.code == KeyCode::Tab {
            if let Some(id) = picker
                .items
                .get(picker.selected)
                .and_then(|item| item.entry_id)
                && let Some(tree) = picker.tree.as_mut()
            {
                if !tree.folded.remove(&id) {
                    tree.folded.insert(id);
                }
                refresh_branch_picker_tree(&mut picker);
            }
        } else if is_tree {
            let changed = match picker.tree.as_mut() {
                Some(tree) => edit_query_line(
                    &mut tree.search_query,
                    &mut app.prompt_kill_ring,
                    &keymap,
                    &key,
                ),
                None => false,
            };
            // Only a query edit rebuilds the tree; moving the query cursor keeps the rows.
            if changed {
                if let Some(tree) = picker.tree.as_mut() {
                    tree.folded.clear();
                }
                refresh_branch_picker_tree(&mut picker);
            }
        }
        if !is_tree && previous != picker.selected {
            app.follow_output();
        }
        app.branch_picker = Some(picker);
        return Action::None;
    }

    if let Some(direction) = app.prompt_jump {
        if !prompt_editor_active(app) {
            app.prompt_jump = None;
        } else if prompt_jump_direction(&key, &keymap).is_some() {
            app.prompt_jump = None;
            return Action::None;
        } else if let KeyCode::Char(character) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            app.prompt_jump = None;
            app.jump_prompt_to_char(&character.to_string(), direction);
            return Action::None;
        } else {
            app.prompt_jump = None;
        }
    }

    // An open `/btw` card with more answer than it shows takes the page keys, the way it takes
    // Esc: it is what the reader is looking at. A card whose answer fits leaves them to the
    // transcript.
    if !prompt_overlay_open(app)
        && let Some(page) = app.side_question_page()
    {
        let page = isize::try_from(page).unwrap_or(isize::MAX);
        if keymap.matches(&key, keymap::ALT_SCREEN_PAGE_UP) {
            app.scroll_side_question(-page);
            return Action::None;
        }
        if keymap.matches(&key, keymap::ALT_SCREEN_PAGE_DOWN) {
            app.scroll_side_question(page);
            return Action::None;
        }
    }

    // Tab and global shortcuts only apply to the base prompt editor. Panels,
    // pickers, login, and interactions handle their own keys below.
    if prompt_editor_active(app) {
        if let Some(scrolled) = alt_screen_scroll(app, &keymap, &key) {
            app.set_transcript_scroll(scrolled);
            return Action::None;
        }
        if let Some(action) = tab_shortcut(&keymap, &key) {
            return action;
        }
        if keymap.matches(&key, keymap::TOOLS_EXPAND) {
            return Action::ToggleToolDetails;
        }
        if keymap.matches(&key, keymap::THINKING_TOGGLE) {
            return Action::ToggleThinkingBlocks;
        }
        if keymap.matches(&key, keymap::MODEL_SELECT) {
            return Action::OpenModelPicker;
        }
        if keymap.matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) {
            return Action::PasteClipboard;
        }
        if keymap.matches(&key, keymap::MESSAGE_COPY) {
            if !app.copy_on_select
                && let Some(action) = selection_copy_action(app)
            {
                return action;
            }
            return Action::CopyLastMessage;
        }
        if keymap.matches(&key, keymap::THINKING_SAVE) {
            return Action::SaveThinkingLevel(app.thinking_selection);
        }
        if keymap.matches(&key, keymap::PROGRESS_TOGGLE) {
            return Action::ToggleProgressDetails;
        }
        if keymap.matches(&key, keymap::SUSPEND) {
            return Action::Suspend;
        }
        if keymap.matches(&key, keymap::MESSAGE_FOLLOW_UP) {
            if app.prompt_autocomplete_menu.is_some() {
                return Action::None;
            }
            // Pi queues the follow-up while a run is streaming and otherwise treats the key
            // like Enter, so an idle press submits instead of waiting for the next run.
            return if app.state == RunState::Running {
                Action::QueueFollowUp
            } else {
                submit_prompt_action(app)
            };
        }
        if keymap.matches(&key, keymap::MESSAGE_DEQUEUE) {
            return Action::Dequeue;
        }
        if keymap.matches(&key, keymap::EDITOR_EXTERNAL) {
            return Action::ExternalEditor;
        }
        if keymap.matches(&key, keymap::ACCESS_TOGGLE) {
            return if app.access_panel.is_some() {
                Action::Access(AccessAction::Close)
            } else {
                Action::ToggleAccess
            };
        }
        if keymap.matches(&key, keymap::SESSION_NEW) {
            return Action::NewTab;
        }
        if keymap.matches(&key, keymap::SESSION_TREE) {
            return Action::OpenTree;
        }
        if keymap.matches(&key, keymap::SESSION_FORK) {
            return Action::OpenFork;
        }
        if keymap.matches(&key, keymap::SESSION_RESUME) {
            return Action::OpenResume;
        }
        if keymap.matches(&key, keymap::SESSION_RENAME) {
            open_session_rename(app);
            return Action::None;
        }
    }

    if let Some(panel) = app.access_panel.as_ref() {
        let unmodified = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if panel.naming.is_some() {
            return match key.code {
                KeyCode::Esc => Action::Access(AccessAction::CancelName),
                KeyCode::Enter => Action::Access(AccessAction::SubmitName),
                KeyCode::Backspace => Action::Access(AccessAction::NameBackspace),
                KeyCode::Char(ch) if unmodified => Action::Access(AccessAction::NameChar(ch)),
                _ => Action::None,
            };
        }
        if key.code == KeyCode::Esc
            || key.code == KeyCode::Char('q')
            || keymap.matches(&key, keymap::ACCESS_TOGGLE)
        {
            return Action::Access(AccessAction::Close);
        }
        if let Some(confirmation) = &panel.confirmation {
            return match (confirmation, key.code) {
                (_, KeyCode::Char('y')) if unmodified => Action::Access(AccessAction::Confirm),
                (AccessConfirmation::Revoke(_), KeyCode::Enter) => {
                    Action::Access(AccessAction::Confirm)
                }
                (_, KeyCode::Char('n')) if unmodified => {
                    Action::Access(AccessAction::CancelConfirmation)
                }
                _ => Action::None,
            };
        }
        if unmodified && panel.created_token.is_some() && key.code == KeyCode::Char('c') {
            return Action::Access(AccessAction::AcknowledgeToken);
        }
        if matches!(&panel.identity, RemoteAccess::Owner) {
            return match key.code {
                KeyCode::Char('r') if unmodified => Action::Access(AccessAction::Refresh),
                KeyCode::Char('v') if unmodified => {
                    Action::Access(AccessAction::Create(RemoteGrantPermission::View))
                }
                KeyCode::Char('m') if unmodified => Action::Access(AccessAction::BeginNamedCreate(
                    RemoteGrantPermission::Message,
                )),
                KeyCode::Char('f') if unmodified => {
                    Action::Access(AccessAction::Create(RemoteGrantPermission::Full))
                }
                KeyCode::Up => Action::Access(AccessAction::MoveUp),
                KeyCode::Down => Action::Access(AccessAction::MoveDown),
                KeyCode::Char('d') if unmodified => Action::Access(AccessAction::BeginRevoke),
                _ => Action::None,
            };
        }
        return Action::None;
    }

    if app.tool_detail_focus.is_some() {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::F(4) => {
                return Action::ExitToolDetailFocus;
            }
            KeyCode::Up | KeyCode::Char('k') => return Action::MoveToolDetailFocus(-1),
            KeyCode::Down | KeyCode::Char('j') => return Action::MoveToolDetailFocus(1),
            KeyCode::Enter => return Action::ToggleFocusedToolDetail,
            KeyCode::Left => return Action::CollapseFocusedToolDetail,
            KeyCode::Right => return Action::ExpandFocusedToolDetail,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                app.reveal_focused_tool_detail = false;
                return Action::None;
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                app.reveal_focused_tool_detail = false;
                return Action::None;
            }
            _ => return Action::None,
        }
    }

    if prompt_editor_active(app)
        && let Some(direction) = prompt_jump_direction(&key, &keymap)
    {
        app.prompt_jump = Some(direction);
        return Action::None;
    }

    if key.code == KeyCode::F(4) && app.state != RunState::AwaitingInteraction {
        return Action::FocusToolDetails;
    }

    if app.is_view_only() {
        if keymap.matches(&key, keymap::ACCESS_TOGGLE) {
            return Action::ToggleAccess;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return match app.state {
                RunState::Editing => Action::Quit,
                RunState::Connecting | RunState::Uncertain | RunState::Unavailable => {
                    Action::CloseTab
                }
                _ => {
                    app.status = "View-only guest · cancellation is disabled".to_owned();
                    Action::None
                }
            };
        }
        return match (app.state, key.code) {
            (RunState::Editing, KeyCode::Esc) => Action::Quit,
            (RunState::Editing, KeyCode::PageUp)
            | (RunState::Running, KeyCode::PageUp)
            | (RunState::AwaitingInteraction, KeyCode::PageUp)
            | (RunState::Cancelling, KeyCode::PageUp)
            | (RunState::Connecting, KeyCode::PageUp)
            | (RunState::Uncertain, KeyCode::PageUp)
            | (RunState::Unavailable, KeyCode::PageUp) => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                app.freeze_transcript_scroll();
                Action::None
            }
            (RunState::Editing, KeyCode::PageDown)
            | (RunState::Running, KeyCode::PageDown)
            | (RunState::AwaitingInteraction, KeyCode::PageDown)
            | (RunState::Cancelling, KeyCode::PageDown)
            | (RunState::Connecting, KeyCode::PageDown)
            | (RunState::Uncertain, KeyCode::PageDown)
            | (RunState::Unavailable, KeyCode::PageDown) => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                app.freeze_while_away_from_bottom();
                Action::None
            }
            (
                RunState::Running
                | RunState::AwaitingInteraction
                | RunState::Cancelling
                | RunState::Uncertain,
                KeyCode::Esc,
            ) => Action::CloseTab,
            (
                RunState::Connecting | RunState::Unavailable,
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter,
            ) => Action::CloseTab,
            (RunState::Editing, KeyCode::Enter) => {
                let submission = PromptSubmission::new(app.expanded_prompt().trim().to_owned());
                if submission.allowed_in_view_only() {
                    Action::Submit(submission)
                } else {
                    app.status = "View-only guest · prompts are disabled".to_owned();
                    Action::None
                }
            }
            _ => Action::None,
        };
    }

    if keymap.matches(&key, keymap::APP_CLEAR) {
        // While the state of the turn is unknown the status row names this key as the way out.
        if app.state == RunState::Uncertain {
            return Action::Cancel;
        }
        // Pi's Ctrl+C is the exit gesture, not an interrupt: the first press only clears the
        // draft, whatever the session is doing, and Esc (APP_INTERRUPT) is what cancels. Nothing
        // is written to the status row, so the run or the open interaction keeps its own message;
        // the double press counted above is the only way this key ends the app.
        app.clear_prompt_draft();
        return Action::None;
    }

    if prompt_editor_active(app) && app.can_control_session() {
        if keymap.matches(&key, keymap::THINKING_CYCLE) {
            return Action::CycleThinkingLevel;
        }
        if keymap.matches(&key, keymap::MODEL_CYCLE_FORWARD) {
            return Action::CycleModel(ModelCycleDirection::Forward);
        }
        if keymap.matches(&key, keymap::MODEL_CYCLE_BACKWARD) {
            return Action::CycleModel(ModelCycleDirection::Backward);
        }
    }

    // An open `/btw` card takes the interrupt key before the run does, the way the topmost thing
    // closes first: the first press closes the card (stopping an answer still being written), the
    // next one interrupts the agent.
    if keymap.matches(&key, keymap::APP_INTERRUPT)
        && !prompt_overlay_open(app)
        && app.close_side_question()
    {
        app.status = "Closed side question".to_owned();
        return Action::None;
    }

    if app.state == RunState::Running && app.has_prompt_blocking_session_operation() {
        if keymap.matches(&key, keymap::APP_INTERRUPT) {
            return Action::Cancel;
        }
        // Keep queue shortcuts available while a pending operation owns the editor.
        if !prompt_overlay_open(app) {
            if keymap.matches(&key, keymap::MESSAGE_FOLLOW_UP) {
                return if app.prompt_autocomplete_menu.is_some() {
                    Action::None
                } else {
                    Action::QueueFollowUp
                };
            }
            if keymap.matches(&key, keymap::MESSAGE_DEQUEUE) {
                return Action::Dequeue;
            }
            if keymap.matches(&key, keymap::INPUT_SUBMIT) {
                return submit_prompt_action(app);
            }
        }
        if keymap.matches(&key, keymap::EDITOR_PAGE_UP) {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
            app.freeze_transcript_scroll();
        } else if keymap.matches(&key, keymap::EDITOR_PAGE_DOWN) {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
            app.freeze_while_away_from_bottom();
        }
        return Action::None;
    }

    match app.state {
        RunState::Editing | RunState::Running => {
            if keymap.matches(&key, keymap::APP_INTERRUPT)
                && (app.state == RunState::Running || app.bash_running)
            {
                if app.is_message_only() {
                    app.status = "Message-only guest · cancellation is disabled".to_owned();
                    return Action::None;
                }
                return Action::Cancel;
            }
            if keymap.matches(&key, keymap::INPUT_NEW_LINE)
                || (key.code == KeyCode::Enter
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && keymap::ctrl_enter_inserts_newline())
            {
                app.insert_char('\n');
                return Action::None;
            }
            if keymap.matches(&key, keymap::INPUT_SUBMIT) {
                return submit_prompt_action(app);
            }
            if keymap.matches(&key, keymap::APP_EXIT)
                && app.prompt.is_empty()
                && app.pending_images.is_empty()
            {
                return Action::Quit;
            }
            if keymap.matches(&key, keymap::EDITOR_UNDO) {
                app.undo_prompt();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_REDO) {
                app.redo_prompt();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_TO_LINE_START) {
                app.delete_prompt_to_line_start();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_TO_LINE_END) {
                app.delete_prompt_to_line_end();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_YANK) {
                app.yank_prompt_kill();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_YANK_POP) {
                app.yank_pop_prompt_kill();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_WORD_BACKWARD) {
                app.delete_prompt_word_before_cursor();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_WORD_FORWARD) {
                app.delete_prompt_word_after_cursor();
                return Action::None;
            }
            if editor_delete_char_backward(&key, &keymap) {
                app.delete_before_cursor();
                return Action::None;
            }
            if editor_delete_char_forward(&key, &keymap) {
                app.delete_at_cursor();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_WORD_LEFT) {
                app.move_prompt_cursor_word_left();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_WORD_RIGHT) {
                app.move_prompt_cursor_word_right();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_LINE_START) {
                app.move_prompt_cursor_to_line_start();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_LINE_END) {
                app.move_prompt_cursor_to_line_end();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_LEFT) {
                app.move_prompt_cursor_left();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_RIGHT) {
                app.move_prompt_cursor_right();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_HISTORY_PREVIOUS) {
                app.navigate_prompt_history(-1);
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_HISTORY_NEXT) {
                app.navigate_prompt_history(1);
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_PAGE_UP) {
                page_transcript(app, true);
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_PAGE_DOWN) {
                page_transcript(app, false);
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_UP) {
                let layout = layout_prompt_input(&app.prompt, app.cursor, input_width);
                if layout.cursor_row == 0 {
                    if app.prompt_history_index.is_some()
                        || app.prompt.is_empty()
                        || layout.cursor_column == 0
                    {
                        app.navigate_prompt_history(-1);
                    } else {
                        let cursor = layout
                            .cursor_positions
                            .iter()
                            .position(|(row, _)| *row == 0)
                            .unwrap_or(0);
                        app.cursor = app.snap_prompt_cursor_to_paste_marker(cursor, -1);
                        app.prompt_vertical_column = None;
                        app.last_prompt_edit_was_word = false;
                        app.reset_prompt_action();
                    }
                } else {
                    app.move_prompt_cursor_to_visual_row(&layout, -1);
                }
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_DOWN) {
                let layout = layout_prompt_input(&app.prompt, app.cursor, input_width);
                if layout.cursor_row + 1 >= layout.lines.len() {
                    if app.prompt_history_index.is_some() {
                        app.navigate_prompt_history(1);
                    } else {
                        if let Some((index, _)) = layout
                            .cursor_positions
                            .iter()
                            .enumerate()
                            .rfind(|(_, (row, _))| *row == layout.cursor_row)
                        {
                            app.cursor = app.snap_prompt_cursor_to_paste_marker(index, 1);
                        }
                        app.prompt_vertical_column = None;
                        app.last_prompt_edit_was_word = false;
                        app.reset_prompt_action();
                    }
                } else {
                    app.move_prompt_cursor_to_visual_row(&layout, 1);
                }
                return Action::None;
            }
            match key.code {
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.insert_char(ch);
                    Action::None
                }
                KeyCode::Esc => {
                    if app.state == RunState::Running || app.bash_running {
                        return Action::None;
                    }
                    if app.rename_prefill {
                        app.clear_prompt_draft();
                        app.status = "Session rename cancelled".to_owned();
                        return Action::None;
                    }
                    // A tab the history search opened goes back to the search from its root view:
                    // every panel, picker and search box above it took Esc before this point, no
                    // run is going, and there is no draft to lose.
                    if app.return_to_search.is_some()
                        && app.prompt.is_empty()
                        && app.pending_images.is_empty()
                    {
                        return Action::ReturnToSearch;
                    }
                    if app.prompt.is_empty() && app.pending_images.is_empty() {
                        let now = Instant::now();
                        if app.last_escape.is_some_and(|last| {
                            now.duration_since(last) < Duration::from_millis(500)
                        }) {
                            app.last_escape = None;
                            return match app.double_escape_action {
                                preferences::DoubleEscapeAction::Disabled => Action::None,
                                preferences::DoubleEscapeAction::Tree => Action::OpenTree,
                                preferences::DoubleEscapeAction::Fork => Action::OpenFork,
                            };
                        }
                        app.last_escape = Some(now);
                    }
                    Action::None
                }
                _ => Action::None,
            }
        }
        RunState::Uncertain => match key.code {
            _ if keymap.matches(&key, keymap::APP_INTERRUPT) => Action::Cancel,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                app.freeze_transcript_scroll();
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                app.freeze_while_away_from_bottom();
                Action::None
            }
            _ => Action::None,
        },
        RunState::AwaitingInteraction => {
            let can_answer = app
                .current_interaction()
                .is_none_or(|req| app.can_answer_interaction(req.kind()));
            if !can_answer {
                return match key.code {
                    KeyCode::PageUp => {
                        app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                        Action::None
                    }
                    KeyCode::PageDown => {
                        app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                        Action::None
                    }
                    _ => {
                        app.status = match app.current_interaction().map(UiInteractionRequest::kind)
                        {
                            Some(InteractionKind::Question {
                                target: Some(target),
                                ..
                            }) => format!(
                                "Waiting for {} to answer",
                                sanitize_single_line(&target.participant_name)
                            ),
                            _ => "Waiting for Host Owner approval".to_owned(),
                        };
                        Action::None
                    }
                };
            }
            let cancels = keymap.matches(&key, keymap::SELECT_CANCEL)
                || keymap.matches(&key, keymap::APP_INTERRUPT);
            // A non-blocking question holds no run, and there may be none to interrupt, so the
            // key closes the question first, the way the topmost thing closes first; the next
            // press interrupts a turn that is still running.
            if cancels
                && app
                    .current_interaction()
                    .is_some_and(UiInteractionRequest::is_deferred)
            {
                app.dismiss_deferred_question();
                return Action::None;
            }
            if cancels {
                return Action::Cancel;
            }
            if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                page_transcript(app, key.code == KeyCode::PageUp);
                return Action::None;
            }
            let kind = app.current_interaction().map(UiInteractionRequest::kind);
            // The card of the call holds what a permission request only names, such as the new
            // text of a file.
            if matches!(kind, Some(InteractionKind::Permission { .. }))
                && keymap.matches(&key, keymap::TOOLS_EXPAND)
            {
                return Action::ToggleToolDetails;
            }
            match kind {
                Some(InteractionKind::Question { .. }) => {
                    handle_question_key(app, key, &keymap, input_width)
                }
                Some(request @ InteractionKind::Permission { prefix_rule, .. }) => {
                    use PermissionDecision::*;
                    let choices: &[PermissionDecision] = if request.is_resource_request() {
                        &[AllowTurn, AllowResourcesSession, Deny]
                    } else if request.is_scoped_permission() {
                        &[AllowScopedOnce, Deny]
                    } else if !request.allows_session() {
                        &[AllowOnce, Deny]
                    } else if prefix_rule.is_some() {
                        &[AllowOnce, AllowSession, Deny, AllowPrefix]
                    } else {
                        &[AllowOnce, AllowSession, Deny]
                    };
                    let last_choice = choices.len() - 1;
                    let unmodified = !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                    let selected = match key.code {
                        KeyCode::Char('p') | KeyCode::Char('4') if unmodified => {
                            choices.iter().position(|choice| *choice == AllowPrefix)
                        }
                        KeyCode::Char('a') | KeyCode::Char('1') if unmodified => Some(0),
                        KeyCode::Char('s') | KeyCode::Char('2') if unmodified => {
                            choices.iter().position(|choice| {
                                matches!(choice, AllowSession | AllowResourcesSession)
                            })
                        }
                        KeyCode::Char('d') | KeyCode::Char('3') if unmodified => {
                            choices.iter().position(|choice| *choice == Deny)
                        }
                        KeyCode::Up => Some(app.interaction_choice.saturating_sub(1)),
                        KeyCode::Down => Some((app.interaction_choice + 1).min(last_choice)),
                        _ => None,
                    };
                    if let Some(choice) = selected {
                        if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                            app.interaction_choice = choice;
                            return Action::None;
                        }
                        return Action::Respond(InteractionResponse::Permission(choices[choice]));
                    }
                    match key.code {
                        KeyCode::Enter => Action::Respond(InteractionResponse::Permission(
                            choices[app.interaction_choice.min(last_choice)],
                        )),
                        _ => Action::None,
                    }
                }
                Some(InteractionKind::PlanApproval { .. }) => {
                    let last_choice = PLAN_APPROVAL_CHOICES.len() - 1;
                    let unmodified = !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                    let selected = match key.code {
                        KeyCode::Char(ch @ '1'..='3') if unmodified => {
                            Some(ch as usize - '1' as usize)
                        }
                        KeyCode::Up => Some(app.interaction_choice.saturating_sub(1)),
                        KeyCode::Down => Some((app.interaction_choice + 1).min(last_choice)),
                        _ => None,
                    };
                    if let Some(choice) = selected {
                        if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                            app.interaction_choice = choice;
                            return Action::None;
                        }
                        return Action::Respond(InteractionResponse::Plan(plan_approval_decision(
                            choice,
                        )));
                    }
                    match key.code {
                        KeyCode::Enter => Action::Respond(InteractionResponse::Plan(
                            plan_approval_decision(app.interaction_choice),
                        )),
                        _ => Action::None,
                    }
                }
                Some(InteractionKind::HostCoordination { .. }) | None => Action::None,
            }
        }
        RunState::Cancelling => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Action::Quit,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                app.freeze_transcript_scroll();
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                app.freeze_while_away_from_bottom();
                Action::None
            }
            _ => Action::None,
        },
        RunState::Connecting | RunState::Unavailable => match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => Action::CloseTab,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                app.freeze_transcript_scroll();
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                app.freeze_while_away_from_bottom();
                Action::None
            }
            _ => Action::None,
        },
    }
}

fn page_transcript(app: &mut App, older: bool) {
    let page = app.transcript_rows.clamp(1, 5);
    let offset = if older {
        app.scroll_from_bottom.saturating_add(page)
    } else {
        app.scroll_from_bottom.saturating_sub(page)
    };
    app.set_transcript_scroll(offset);
}

/// A key while an `ask` form waits for answers, whether the agent waits on it or keeps working.
///
/// ↑/↓ move the highlight while nothing is typed and move through typed lines otherwise; Space
/// checks a multi-select option while nothing is typed; Tab and Shift+Tab move between questions;
/// Enter confirms the question and sends the form once every question has an answer.
fn handle_question_key(
    app: &mut App,
    key: KeyEvent,
    keymap: &keymap::Keymap,
    input_width: usize,
) -> Action {
    app.sync_ask_form();
    let Some(questions) = app.current_questions().map(std::borrow::Cow::into_owned) else {
        return Action::None;
    };
    let Some(question) = questions.get(app.ask_form.current) else {
        return Action::None;
    };
    // The typed answer belongs to the own-answer row: a key that types moves the highlight there,
    // and one that edits or moves through words already typed does too. ↑/↓ and Space keep the
    // options in reach while words are typed, so the reader can pick options and add their own.
    let own_row = own_answer_row(question);
    let on_options = app.interaction_choice < own_row;
    let has_text = !app.interaction_input.is_empty();
    let text_layout = |app: &App| {
        layout_prompt_input(
            &app.interaction_input,
            app.interaction_cursor,
            input_width.saturating_sub(display_width("? ")).max(1),
        )
    };
    match key.code {
        KeyCode::Enter
            if keymap.matches(&key, keymap::INPUT_NEW_LINE)
                || (key.modifiers.contains(KeyModifiers::CONTROL)
                    && keymap::ctrl_enter_inserts_newline()) =>
        {
            app.interaction_choice = own_row;
            app.insert_interaction_char('\n');
            Action::None
        }
        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.interaction_choice = own_row;
            app.insert_interaction_char('\n');
            Action::None
        }
        KeyCode::Enter => match app.confirm_question(&questions) {
            Ok(Some(answers)) => Action::Respond(InteractionResponse::Answers(answers)),
            Ok(None) => Action::None,
            Err(message) => {
                app.status = message.to_owned();
                Action::None
            }
        },
        KeyCode::Tab if questions.len() > 1 => {
            app.step_question(1);
            Action::None
        }
        KeyCode::BackTab if questions.len() > 1 => {
            app.step_question(-1);
            Action::None
        }
        // Space checks a multi-select option; a single-choice option is already picked by the
        // highlight, so Space leaves it as it is.
        KeyCode::Char(' ') if on_options => {
            if question.multi_select {
                app.toggle_highlighted_option();
            }
            Action::None
        }
        KeyCode::Up if on_options => {
            app.interaction_choice = app.interaction_choice.saturating_sub(1);
            Action::None
        }
        KeyCode::Down if on_options => {
            app.interaction_choice += 1;
            Action::None
        }
        // On the own-answer row ↑/↓ walk the typed lines, and ↑ past the first one returns to the
        // options with the words kept.
        KeyCode::Up => {
            let layout = text_layout(app);
            if layout.cursor_row == 0 {
                app.interaction_choice = own_row.saturating_sub(1);
            } else {
                app.move_interaction_cursor_to_visual_row(&layout, -1);
            }
            Action::None
        }
        KeyCode::Down => {
            let layout = text_layout(app);
            app.move_interaction_cursor_to_visual_row(&layout, 1);
            Action::None
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if has_text {
                app.interaction_choice = own_row;
            }
            app.interaction_input.clear();
            app.interaction_cursor = 0;
            app.interaction_vertical_column = None;
            Action::None
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.interaction_choice = own_row;
            app.insert_interaction_char(ch);
            Action::None
        }
        KeyCode::Backspace
        | KeyCode::Delete
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End => {
            if has_text {
                app.interaction_choice = own_row;
            }
            match key.code {
                KeyCode::Backspace => app.delete_interaction_before_cursor(),
                KeyCode::Delete => app.delete_interaction_at_cursor(),
                KeyCode::Left => {
                    app.interaction_cursor = app.interaction_cursor.saturating_sub(1);
                    app.interaction_vertical_column = None;
                }
                KeyCode::Right => {
                    app.interaction_cursor = (app.interaction_cursor + 1)
                        .min(app.interaction_input.graphemes(true).count());
                    app.interaction_vertical_column = None;
                }
                KeyCode::Home => app.move_interaction_cursor_to_line_boundary(true),
                _ => app.move_interaction_cursor_to_line_boundary(false),
            }
            Action::None
        }
        _ => Action::None,
    }
}

#[cfg(test)]
mod path_suggestion_tests {
    use super::*;

    #[tokio::test]
    async fn path_completion_preserves_quoted_mentions_and_directory_suffixes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        std::fs::create_dir(root.join("notes folder"))?;
        let source = PathAutocompleteSource::Local(root);
        let prompt = "@\"notes ";
        let key = extract_prompt_at_prefix(prompt, prompt.len()).expect("quoted path mention");
        let items = prompt_path_suggestions(&source, &key).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].value, "@\"notes folder/\"");
        assert_eq!(items[0].label, "notes folder/");
        assert!(items[0].is_directory);
        Ok(())
    }
}

#[cfg(test)]
mod search_corpus_tests {
    use super::*;

    fn corpus(rows: &[&str]) -> SearchCorpus {
        build_search_corpus(rows.iter().copied())
    }

    #[test]
    fn an_ascii_query_still_matches_the_kelvin_sign() {
        let corpus = corpus(&["\u{212a}elvin kelvin KELVIN"]);
        assert_eq!(corpus.kelvin_signs, 1);
        assert_eq!(find_search_corpus_matches(&corpus, "kelvin").len(), 3);
    }

    #[test]
    fn searching_wide_tool_cards_keeps_a_compact_index() {
        crate::widgets::init_test_theme();
        let mut tab = crate::widgets::equivalence::test_tab(0, "search", RunState::Editing);
        for index in 0..32 {
            let id = format!("call-{index}");
            tab.app.transcript.record_tool_start(
                id.clone(),
                "bash".to_owned(),
                json!({"command": "echo output"}),
            );
            tab.app.transcript.record_tool_end(
                &id,
                "界界界 a\u{301}b\u{301}c\u{301}".to_owned(),
                false,
                None,
                None,
            );
        }
        open_transcript_search(&mut tab.app, "\u{301}B");
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(160, 30)).unwrap();
        let mut frame = terminal.get_frame();
        let mut rows = draw(
            &tab.app,
            std::slice::from_ref(&tab),
            0,
            &mut frame,
            ImageProtocol::Off,
        );
        conversation::after_frame(&mut tab.app, &mut rows, &mut Default::default());

        let search = tab.app.search.as_ref().unwrap();
        assert_eq!(search.matches.len(), 32);
        for found in &search.matches {
            let [segment] = found.segments.as_slice() else {
                panic!("expected one highlight, got {:?}", found.segments);
            };
            // The rail, the three wide glyphs and the space take nine columns.
            // A query starting and ending inside graphemes highlights both whole cells.
            assert_eq!(segment.start..segment.end, 9..11);
        }
        let corpus = &search.corpus.as_ref().unwrap().corpus;
        let geometry_bytes = corpus.spans.capacity() * std::mem::size_of::<SearchSpan>();
        assert!(
            geometry_bytes <= 2 * corpus.text.len(),
            "{} bytes of search text retained {geometry_bytes} bytes of geometry",
            corpus.text.len(),
        );
    }

    fn search_for(app: &mut App, query: &str) -> usize {
        app.search
            .as_mut()
            .expect("the search is open")
            .editor
            .query = query.to_owned();
        refresh_transcript_search(app);
        app.search
            .as_ref()
            .expect("the search is open")
            .matches
            .len()
    }

    #[test]
    fn a_refresh_keeps_the_corpus_until_the_document_changes() {
        crate::widgets::init_test_theme();
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        app.last_transcript_text =
            TranscriptText::from_rows(vec!["alpha beta".to_owned(), "gamma".to_owned()]);
        app.search = Some(TranscriptSearch::new());

        assert_eq!(search_for(&mut app, "beta"), 1);
        assert_eq!(search_for(&mut app, "gamma"), 1);

        app.last_transcript_text = TranscriptText::from_rows(vec!["delta".to_owned()]);
        assert_eq!(search_for(&mut app, "gamma"), 0, "the old rows are gone");
        assert_eq!(
            search_for(&mut app, "delta"),
            1,
            "the new rows are searched"
        );
    }

    #[test]
    fn streaming_search_matches_equal_a_full_scan_without_restarting_at_the_first_hit() {
        let mut search = TranscriptSearch::new();
        search.editor.query = "kelvin kelvin".to_owned();
        let initial = TranscriptText::from_rows(vec![
            "\u{212a}elvin kelvin".to_owned(),
            "kelvin kelvin".to_owned(),
            "kelvin kel".to_owned(),
        ]);
        assert!(update_search_matches(&mut search, &initial));
        let stable = search.matches[1].clone();
        search.current = 1;
        let streamed = TranscriptText::from_rows(vec![
            "\u{212a}elvin kelvin".to_owned(),
            "kelvin kelvin".to_owned(),
            "kelvin kelvin".to_owned(),
            "kelvin".to_owned(),
            "kelvin".to_owned(),
        ]);
        assert!(update_search_matches(&mut search, &streamed));
        assert_eq!(
            search.matches,
            transcript_search_matches(&search.query, &streamed)
        );
        assert_eq!(search.matches[search.current], stable);
        let reflowed = TranscriptText::from_rows(vec![
            "not a match".to_owned(),
            "kelvin".to_owned(),
            "kelvin kelvin".to_owned(),
        ]);
        assert!(update_search_matches(&mut search, &reflowed));
        assert_eq!(
            search.matches,
            transcript_search_matches(&search.query, &reflowed)
        );
        assert!(!update_search_matches(&mut search, &reflowed));
    }
}

#[cfg(test)]
mod authorization_key_tests {
    use super::*;

    fn app_with_permission_prompt(
        tool_name: &str,
        input: serde_json::Value,
        once_only: bool,
    ) -> App {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        app.handle_worker_event(UiEvent::Interaction(UiInteractionRequest::Remote {
            id: 1,
            kind: InteractionKind::Permission {
                tool_name: tool_name.to_owned(),
                input,
                reason: None,
                prefix_rule: (!once_only && tool_name == "bash").then(|| vec!["echo".to_owned()]),
                requested_by: None,
                owner_only: false,
                once_only,
            },
            deferred: false,
        }));
        app
    }

    fn owner_access_panel() -> AccessPanel {
        AccessPanel {
            identity: RemoteAccess::Owner,
            session_id: "session".to_owned(),
            grants: Vec::new(),
            participants: Vec::new(),
            selected: 0,
            created_token: None,
            naming: None,
            confirmation: None,
            status: String::new(),
        }
    }

    #[test]
    fn modified_keys_do_not_auto_approve_permission_prompts() {
        let ordinary =
            || app_with_permission_prompt("bash", serde_json::json!({"command": "echo hi"}), false);
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            for ch in ['a', 's', 'd', 'p', '1', '2', '3', '4'] {
                let mut app = ordinary();
                let action = handle_key(&mut app, KeyEvent::new(KeyCode::Char(ch), modifiers), 80);
                assert!(
                    matches!(action, Action::None),
                    "expected {modifiers:?}+{ch:?} not to respond to permission prompt"
                );
            }
        }

        let mut app = ordinary();
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
                80
            ),
            Action::Respond(InteractionResponse::Permission(
                PermissionDecision::AllowOnce
            ))
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
                80
            ),
            Action::Respond(InteractionResponse::Permission(
                PermissionDecision::AllowPrefix
            ))
        ));

        let mut scoped = app_with_permission_prompt(
            "bash",
            serde_json::json!({
                "command": "echo hi",
                "sandboxPermissions": "with_additional_permissions",
                "additionalPermissions": {"fileSystem":{"readRoots":["/sdk"]}}
            }),
            false,
        );
        for key in ['s', 'p', '2', '4'] {
            assert!(matches!(
                handle_key(
                    &mut scoped,
                    KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE),
                    80
                ),
                Action::None
            ));
        }
        assert!(matches!(
            handle_key(
                &mut scoped,
                KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
                80
            ),
            Action::Respond(InteractionResponse::Permission(
                PermissionDecision::AllowScopedOnce
            ))
        ));
    }

    #[test]
    fn permission_shortcuts_and_selection_honor_the_offered_duration() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut once =
            app_with_permission_prompt("bash", serde_json::json!({"command":"echo hi"}), true);
        for ch in ['s', '2'] {
            assert!(matches!(
                handle_key(&mut once, key(KeyCode::Char(ch)), 80),
                Action::None
            ));
        }
        handle_key(&mut once, key(KeyCode::Down), 80);
        assert!(matches!(
            handle_key(&mut once, key(KeyCode::Enter), 80),
            Action::Respond(InteractionResponse::Permission(PermissionDecision::Deny))
        ));

        let mut resources = app_with_permission_prompt(
            "request_permissions",
            serde_json::json!({
                "additionalPermissions":{"fileSystem":{"readRoots":["/sdk"]}}
            }),
            false,
        );
        for (ch, expected) in [
            ('a', PermissionDecision::AllowTurn),
            ('s', PermissionDecision::AllowResourcesSession),
            ('d', PermissionDecision::Deny),
        ] {
            let action = handle_key(&mut resources, key(KeyCode::Char(ch)), 80);
            assert!(
                matches!(action, Action::Respond(InteractionResponse::Permission(got)) if got == expected)
            );
        }
    }

    #[test]
    fn modified_keys_do_not_trigger_access_panel_authorization_actions() {
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            for ch in ['f', 'v', 'd', 'r'] {
                let mut app = App::new("test-provider", None, "test-model", String::new(), None);
                app.access_panel = Some(owner_access_panel());
                let action = handle_key(&mut app, KeyEvent::new(KeyCode::Char(ch), modifiers), 80);
                assert!(
                    matches!(action, Action::None),
                    "expected {modifiers:?}+{ch:?} not to trigger access panel action"
                );
            }

            let mut app = App::new("test-provider", None, "test-model", String::new(), None);
            let mut panel = owner_access_panel();
            panel.created_token = Some(RemoteCreatedGrant {
                grant: RemoteSessionGrant {
                    grant_id: "g1".to_owned(),
                    session_id: "session".to_owned(),
                    permission: RemoteGrantPermission::View,
                    created_at_ms: 0,
                    expires_at_ms: None,
                    revoked_at_ms: None,
                    participant_name: None,
                },
                bearer_token: "secret".to_owned(),
            });
            app.access_panel = Some(panel);
            let action = handle_key(&mut app, KeyEvent::new(KeyCode::Char('c'), modifiers), 80);
            assert!(
                matches!(action, Action::None),
                "expected {modifiers:?}+'c' not to acknowledge created token"
            );

            let mut app = App::new("test-provider", None, "test-model", String::new(), None);
            let mut panel = owner_access_panel();
            panel.confirmation = Some(AccessConfirmation::SharePersonalDesktopHistory(
                RemoteGrantPermission::Full,
                None,
            ));
            app.access_panel = Some(panel);
            let action = handle_key(&mut app, KeyEvent::new(KeyCode::Char('y'), modifiers), 80);
            assert!(
                matches!(action, Action::None),
                "expected {modifiers:?}+'y' not to confirm access panel action"
            );
        }

        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        app.access_panel = Some(owner_access_panel());
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE),
                80
            ),
            Action::Access(AccessAction::Create(RemoteGrantPermission::Full))
        ));
    }
}

#[cfg(test)]
mod modal_ctrl_c_and_paste_tests {
    use super::*;

    fn test_image() -> RawImageContent {
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(1, 1))
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .expect("encode 1x1 png");
        RawImageContent::from_image_bytes(&png).expect("valid png image")
    }

    fn app_with_draft_and_image() -> App {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        app.set_prompt("keep this draft".to_owned());
        app.pending_images.push(test_image());
        app
    }

    #[test]
    fn backspace_removes_pending_images_before_text() {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        app.pending_images.push(test_image());
        app.pending_image_source_bytes = app.pending_images[0].as_bytes().len();
        app.delete_before_cursor();
        assert!(app.pending_images.is_empty());
        assert_eq!(app.pending_image_source_bytes, 0);

        // At the start of a draft the attachments sit before the cursor.
        app.set_prompt("hello".to_owned());
        app.cursor = 0;
        app.pending_images.push(test_image());
        app.delete_before_cursor();
        assert!(app.pending_images.is_empty());
        assert_eq!(app.prompt, "hello", "the text is untouched");

        // Inside the draft Backspace still edits text.
        app.cursor = 1;
        app.pending_images.push(test_image());
        app.delete_before_cursor();
        assert_eq!(app.prompt, "ello");
        assert_eq!(app.pending_images.len(), 1);
    }

    #[test]
    fn ctrl_c_in_modal_overlays_closes_modal_and_preserves_prompt_and_images() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        // /login modal
        let mut app = app_with_draft_and_image();
        login::open_test_auth_type_panel(&mut app);
        assert!(
            !login::handle_key(&mut app, ctrl_c, &PickerMouseHits::default()),
            "login delegates Ctrl+C to input::handle_key"
        );
        assert!(matches!(handle_key(&mut app, ctrl_c, 80), Action::None));
        assert!(app.login.is_none(), "Ctrl+C closes the /login modal");
        assert_eq!(app.prompt, "keep this draft");
        assert_eq!(app.pending_images.len(), 1);
        assert!(
            matches!(handle_key(&mut app, ctrl_c, 80), Action::Quit),
            "second Ctrl+C inside the window still quits"
        );

        // /im modal
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = app_with_draft_and_image();
        im_setup::open_for_test(&mut app, dir.path().join("im.json"));
        assert!(!im_setup::handle_key(&mut app, ctrl_c));
        assert!(matches!(handle_key(&mut app, ctrl_c, 80), Action::None));
        assert!(app.im_setup.is_none(), "Ctrl+C closes the /im modal");
        assert_eq!(app.prompt, "keep this draft");
        assert_eq!(app.pending_images.len(), 1);
        assert!(matches!(handle_key(&mut app, ctrl_c, 80), Action::Quit));

        // host_tasks modal
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let (prompt_tx, _prompt_rx) = mpsc::unbounded_channel();
        let (queue_tx, _queue_rx) = mpsc::unbounded_channel();
        let (dequeue_tx, _dequeue_rx) = mpsc::unbounded_channel();
        let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
        let (cancel_tx, _cancel_rx) = tokio::sync::watch::channel(CancelCommand::Idle);
        let tab = Tab {
            id: 1,
            title: "Session 1".to_owned(),
            app: app_with_draft_and_image(),
            host: None,
            remote_workspace: None,
            session_id: None,
            remote_session_id: None,
            autocomplete_root: None,
            git_branch: None,
            prompt_tx: Some(prompt_tx),
            queue_tx,
            dequeue_tx,
            setting_tx,
            cancel_tx,
            remote_interaction_tx: None,
            worker: None,
            interaction_worker: None,
            private_core: false,
            history_search_tab: false,
        };
        let mode = RemoteSessionMode {
            host: None,
            peer: RemotePeer::new("http://127.0.0.1:1", "test-owner").unwrap(),
            access: RemoteAccess::Owner,
            model_catalog: Default::default(),
            keymap: keymap::KeymapCell::default(),
            local: None,
        };
        let mut hosts = hosts::Hosts::new(BTreeMap::new(), &tab, mode);
        let mut tabs = vec![tab];
        let mut active_tab = 0;
        let mut next_tab_id = 2;
        host_tasks::perform(
            host_tasks::TaskAction::Details,
            &mut tabs,
            &mut active_tab,
            &mut next_tab_id,
            &mut hosts,
            &event_tx,
        );
        let app = &mut tabs[0].app;
        assert!(app.host_tasks.is_open());
        assert!(host_tasks::handle_key(app, ctrl_c).is_none());
        assert!(matches!(
            handle_key(app, ctrl_c, 80),
            Action::HostTask(host_tasks::TaskAction::Dismiss)
        ));
        assert_eq!(app.prompt, "keep this draft");
        assert_eq!(app.pending_images.len(), 1);
    }

    #[test]
    fn ctrl_v_routes_clipboard_paste_into_login_and_im_setup() {
        let ctrl_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL);

        // /login: AuthType does not accept paste; Providers query does.
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        login::open_test_auth_type_panel(&mut app);
        assert!(!login::handle_key(
            &mut app,
            ctrl_v,
            &PickerMouseHits::default()
        ));
        assert!(matches!(handle_key(&mut app, ctrl_v, 80), Action::None));
        assert_eq!(clipboard_paste_target(&app), None);

        // Move into provider search, which `/logout` opens once the Core answers.
        app.login = None;
        login::open_test_provider_panel(&mut app);
        assert!(!login::handle_key(
            &mut app,
            ctrl_v,
            &PickerMouseHits::default()
        ));
        assert!(matches!(
            handle_key(&mut app, ctrl_v, 80),
            Action::PasteClipboard
        ));
        assert_eq!(
            clipboard_paste_target(&app),
            Some(ClipboardPasteTarget::Login(0))
        );
        assert!(!apply_clipboard_paste(
            &mut app,
            ClipboardPasteTarget::Login(0),
            ClipboardPayload::Text("openai".to_owned()),
        ));
        assert!(app.prompt.is_empty());

        // /im: Step::Credentials accepts Ctrl+V clipboard paste.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        im_setup::open_for_test(&mut app, dir.path().join("im.json"));
        // Choose Telegram -> Guide -> Credentials
        im_setup::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        im_setup::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!im_setup::handle_key(&mut app, ctrl_v));
        assert!(matches!(
            handle_key(&mut app, ctrl_v, 80),
            Action::PasteClipboard
        ));
        assert_eq!(
            clipboard_paste_target(&app),
            Some(ClipboardPasteTarget::ImSetup(0))
        );
        assert!(!apply_clipboard_paste(
            &mut app,
            ClipboardPasteTarget::ImSetup(0),
            ClipboardPayload::Text("123456:secret".to_owned()),
        ));
        assert!(app.prompt.is_empty());
    }
}
