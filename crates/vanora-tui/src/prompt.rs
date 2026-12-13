//! Prompt editor state and helpers: undo snapshots, the kill ring, autocomplete types,
//! word motion, layout, and paste markers.

use super::*;

pub(crate) const MAX_PROMPT_UNDO_STEPS: usize = 100;

pub(crate) struct PromptSnapshot {
    pub(crate) prompt: String,
    pub(crate) cursor: usize,
    pub(crate) prompt_pastes: BTreeMap<u64, Arc<str>>,
    pub(crate) prompt_paste_counter: u64,
}

pub(crate) struct PromptHistoryDraft {
    pub(crate) prompt: String,
    pub(crate) cursor: usize,
    pub(crate) prompt_pastes: BTreeMap<u64, Arc<str>>,
    pub(crate) prompt_paste_counter: u64,
}

pub(crate) struct PromptPasteMarker {
    pub(crate) id: u64,
    pub(crate) byte_start: usize,
    pub(crate) byte_end: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptAction {
    Other,
    Kill,
    Yank,
}

/// The ring of killed text: `Ctrl+Y` yanks the newest entry and `Alt+Y` cycles to the entry before
/// it. The prompt editor and the transcript search share the ring, so a kill in one can be yanked
/// in the other.
#[derive(Default)]
pub(crate) struct KillRing {
    pub(crate) entries: VecDeque<String>,
}

impl KillRing {
    /// Records `killed`, merging it into the newest entry while a run of kills continues.
    pub(crate) fn kill(&mut self, killed: &str, prepend: bool, accumulate: bool) {
        if accumulate && let Some(last) = self.entries.back_mut() {
            if prepend {
                last.insert_str(0, killed);
            } else {
                last.push_str(killed);
            }
            return;
        }
        self.entries.push_back(killed.to_owned());
    }

    /// The text `Ctrl+Y` yanks.
    pub(crate) fn newest(&self) -> Option<&str> {
        self.entries.back().map(String::as_str)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Moves the newest entry to the front, exposing the entry before it as the newest.
    pub(crate) fn rotate(&mut self) {
        if let Some(newest) = self.entries.pop_back() {
            self.entries.push_front(newest);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PromptJumpDirection {
    Forward,
    Backward,
}

#[derive(Clone)]
pub(crate) struct TuiPrompt {
    pub(crate) text: String,
    pub(crate) images: Vec<RawImageContent>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PromptAutocompleteKey {
    pub(crate) prefix: String,
    pub(crate) replacement_start: usize,
    pub(crate) cursor_byte: usize,
    pub(crate) context: PromptAutocompleteContext,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PromptAutocompleteContext {
    Path,
    FilePath,
    SlashCommand,
    CommandArgument { command: String, preceding: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PromptAutocompleteItem {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) description: String,
    pub(crate) is_directory: bool,
    pub(crate) model_rank: i64,
    pub(crate) model_label: Option<String>,
    /// What Fast buys on this model, for model items whose model offers Fast.
    /// Cached with the item so rendering a picker never loads model config.
    pub(crate) fast_description: Option<String>,
}

pub(crate) struct PromptAutocompleteMenu {
    pub(crate) items: Vec<PromptAutocompleteItem>,
    pub(crate) selected: usize,
}

fn prompt_segment_is_whitespace(segment: &str) -> bool {
    segment
        .chars()
        .all(|character| character.is_whitespace() || character == '\u{feff}')
}

pub(crate) fn prompt_segment_is_word_like(segment: &str) -> bool {
    segment.unicode_words().next().is_some()
}

fn prompt_grapheme_is_pi_punctuation(grapheme: &str) -> bool {
    grapheme
        .chars()
        .any(|character| "(){}[]<>.,;:'\"!?+-=*/\\|&%^$#@~`".contains(character))
}

pub(crate) fn prompt_line_bounds(graphemes: &[&str], cursor: usize) -> (usize, usize) {
    let cursor = cursor.min(graphemes.len());
    let line_start = graphemes[..cursor]
        .iter()
        .rposition(|grapheme| *grapheme == "\n")
        .map_or(0, |newline| newline + 1);
    let line_end = graphemes[cursor..]
        .iter()
        .position(|grapheme| *grapheme == "\n")
        .map_or(graphemes.len(), |offset| cursor + offset);
    (line_start, line_end)
}

/// One word back from `cursor` in the whole prompt: the newline after a line start counts as
/// whitespace, so a single step skips it and the word before it, like Pi's editor.
pub(crate) fn prompt_word_cursor_left(graphemes: &[&str], cursor: usize) -> usize {
    let cursor = cursor.min(graphemes.len());
    let text_before_cursor = graphemes[..cursor].concat();
    let mut segments = text_before_cursor.split_word_bounds().collect::<Vec<_>>();
    let mut consumed = 0;

    while segments
        .last()
        .is_some_and(|segment| prompt_segment_is_whitespace(segment))
    {
        consumed += segments
            .pop()
            .map_or(0, |segment| segment.graphemes(true).count());
    }

    if let Some(segment) = segments.pop() {
        let segment_graphemes = segment.graphemes(true).collect::<Vec<_>>();
        if prompt_segment_is_word_like(segment) {
            let trailing = segment_graphemes
                .iter()
                .rposition(|grapheme| prompt_grapheme_is_pi_punctuation(grapheme))
                .map_or(segment_graphemes.len(), |punctuation| {
                    segment_graphemes.len() - punctuation - 1
                });
            consumed += trailing;
        } else {
            consumed += segment_graphemes.len();
            while segments.last().is_some_and(|segment| {
                !prompt_segment_is_word_like(segment) && !prompt_segment_is_whitespace(segment)
            }) {
                consumed += segments
                    .pop()
                    .map_or(0, |segment| segment.graphemes(true).count());
            }
        }
    }

    cursor.saturating_sub(consumed)
}

/// One word forward from `cursor` in the whole prompt: the newline ending a line counts as
/// whitespace, so a single step skips it and stops at the word on the next line.
pub(crate) fn prompt_word_cursor_right(graphemes: &[&str], cursor: usize) -> usize {
    let cursor = cursor.min(graphemes.len());
    let text_after_cursor = graphemes[cursor..].concat();
    let mut segments = text_after_cursor.split_word_bounds().peekable();
    let mut consumed = 0;

    while segments
        .peek()
        .is_some_and(|segment| prompt_segment_is_whitespace(segment))
    {
        consumed += segments
            .next()
            .map_or(0, |segment| segment.graphemes(true).count());
    }

    if let Some(segment) = segments.next() {
        let segment_graphemes = segment.graphemes(true).collect::<Vec<_>>();
        if prompt_segment_is_word_like(segment) {
            consumed += segment_graphemes
                .iter()
                .position(|grapheme| prompt_grapheme_is_pi_punctuation(grapheme))
                .unwrap_or(segment_graphemes.len());
        } else {
            consumed += segment_graphemes.len();
            while segments.peek().is_some_and(|segment| {
                !prompt_segment_is_word_like(segment) && !prompt_segment_is_whitespace(segment)
            }) {
                consumed += segments
                    .next()
                    .map_or(0, |segment| segment.graphemes(true).count());
            }
        }
    }

    cursor + consumed
}

pub(crate) struct PromptLayout {
    pub(crate) lines: Vec<String>,
    pub(crate) cursor_row: usize,
    pub(crate) cursor_column: usize,
    pub(crate) cursor_positions: Vec<(usize, usize)>,
}

/// Display column width of one prompt grapheme matching `widgets::composer`'s
/// `sanitize_single_line` rendering, where `\t` and other control characters occupy 1 cell as `' '`.
fn prompt_grapheme_width(grapheme: &str) -> usize {
    if grapheme == "\t" || grapheme.chars().any(char::is_control) {
        crate::display_width(&sanitize_single_line(grapheme))
    } else {
        crate::grapheme_width(grapheme)
    }
}

pub(crate) fn layout_prompt_input(prompt: &str, cursor: usize, width: usize) -> PromptLayout {
    let width = width.max(1);
    let graphemes = prompt.graphemes(true).collect::<Vec<_>>();
    let cursor = cursor.min(graphemes.len());
    let mut lines = vec![String::new()];
    let mut line_width = 0usize;
    let mut cursor_positions = Vec::with_capacity(graphemes.len() + 1);

    for grapheme in graphemes.iter().copied() {
        if grapheme == "\n" {
            cursor_positions.push(if line_width >= width {
                (lines.len(), 0)
            } else {
                (lines.len() - 1, line_width)
            });
            lines.push(String::new());
            line_width = 0;
            continue;
        }

        let grapheme_width = prompt_grapheme_width(grapheme);
        if line_width > 0 && line_width.saturating_add(grapheme_width) > width {
            lines.push(String::new());
            line_width = 0;
        }
        cursor_positions.push((lines.len() - 1, line_width));
        lines
            .last_mut()
            .expect("prompt layout has an input line")
            .push_str(grapheme);
        line_width = line_width.saturating_add(grapheme_width);
    }

    if line_width >= width {
        lines.push(String::new());
        cursor_positions.push((lines.len() - 1, 0));
    } else {
        cursor_positions.push((lines.len() - 1, line_width));
    }
    let (cursor_row, cursor_column) = cursor_positions[cursor];
    PromptLayout {
        lines,
        cursor_row,
        cursor_column,
        cursor_positions,
    }
}

/// The grapheme boundary of `layout` nearest the input cell `mouse` points at.
///
/// The row and column are clamped to the painted input rows, so a drag that leaves the editor
/// still maps to its nearest edge instead of the layout's last row.
pub(crate) fn prompt_grapheme_at(
    layout: &PromptLayout,
    hit: EditorInputHit,
    mouse: MouseEvent,
) -> usize {
    let visible_row =
        usize::from(mouse.row.saturating_sub(hit.first_row)).min(hit.rows.saturating_sub(1));
    let line_index = (hit.scroll + visible_row).min(layout.lines.len().saturating_sub(1));
    let target = usize::from(mouse.column).saturating_sub(hit.padding);
    let target = layout.lines.get(line_index).map_or(0, |line| {
        target.min(display_width(&sanitize_single_line(line)))
    });
    layout
        .cursor_positions
        .iter()
        .enumerate()
        .filter(|(_, (row, _))| *row == line_index)
        .min_by_key(|(_, (_, column))| column.abs_diff(target))
        .map(|(index, _)| index)
        .unwrap_or_else(|| layout.cursor_positions.len().saturating_sub(1))
}

/// The display-column range, inclusive, that `selection` covers on one layout row, or `None` when
/// the row carries none of the selected graphemes.
///
/// `cursor_positions` maps every grapheme to its row and start column, so the range follows the
/// editor's own wrapping; zero-width graphemes and newlines mark no cell.
pub(crate) fn prompt_selection_columns(
    prompt: &str,
    layout: &PromptLayout,
    selection: &PromptSelection,
    line_index: usize,
) -> Option<(usize, usize)> {
    let graphemes = prompt.graphemes(true).collect::<Vec<_>>();
    let (first, last) = selection.ordered();
    let last = last.min(graphemes.len());
    let first = first.min(last);
    let mut start: Option<usize> = None;
    let mut end = 0usize;
    for (index, grapheme) in graphemes.iter().enumerate().take(last).skip(first) {
        let Some(&(row, column)) = layout.cursor_positions.get(index) else {
            continue;
        };
        if row != line_index {
            continue;
        }
        let width = prompt_grapheme_width(grapheme);
        if width == 0 {
            continue;
        }
        start = Some(start.map_or(column, |start| start.min(column)));
        end = end.max(column + width);
    }
    start.map(|start| (start, end.saturating_sub(1)))
}

pub(crate) fn normalize_prompt_newlines(prompt: String) -> String {
    prompt.replace("\r\n", "\n").replace('\r', "\n")
}

pub(crate) fn is_ascii_word_character(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn parse_prompt_paste_marker(text: &str, start: usize) -> Option<(u64, usize, usize)> {
    const PREFIX: &str = "[paste #";
    if !text.get(start..)?.starts_with(PREFIX) {
        return None;
    }

    let bytes = text.as_bytes();
    let id_start = start + PREFIX.len();
    let mut id_end = id_start;
    while bytes.get(id_end).is_some_and(u8::is_ascii_digit) {
        id_end += 1;
    }
    if id_end == id_start {
        return None;
    }
    let id = text.get(id_start..id_end)?.parse::<u64>().ok()?;

    let mut end = id_end;
    match *bytes.get(end)? {
        b']' => end += 1,
        b' ' => {
            end += 1;
            let has_line_prefix = bytes.get(end) == Some(&b'+');
            if has_line_prefix {
                end += 1;
            }
            let count_start = end;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end == count_start {
                return None;
            }
            let suffix: &[u8] = if has_line_prefix {
                b" lines]"
            } else {
                b" chars]"
            };
            if bytes.get(end..end + suffix.len())? != suffix {
                return None;
            }
            end += suffix.len();
        }
        _ => return None,
    }

    Some((id, id_end, end))
}

pub(crate) fn prompt_paste_marker_spans(
    text: &str,
    pastes: &BTreeMap<u64, Arc<str>>,
) -> Vec<PromptPasteMarker> {
    const PREFIX: &str = "[paste #";
    let mut markers = Vec::new();
    let mut search_from = 0;
    while let Some(offset) = text.get(search_from..).and_then(|tail| tail.find(PREFIX)) {
        let start = search_from + offset;
        if let Some((id, _, end)) = parse_prompt_paste_marker(text, start)
            && pastes.contains_key(&id)
        {
            markers.push(PromptPasteMarker {
                id,
                byte_start: start,
                byte_end: end,
            });
            search_from = end;
            continue;
        }
        search_from = start + PREFIX.len();
    }
    markers
}

/// Expand only markers in the editor buffer. Pasted contents may themselves quote a marker.
pub(crate) fn expand_prompt_pastes(text: &str, pastes: &BTreeMap<u64, Arc<str>>) -> String {
    if pastes.is_empty() {
        return text.to_owned();
    }
    let mut output = String::with_capacity(text.len());
    let mut copied_through = 0;
    for marker in prompt_paste_marker_spans(text, pastes) {
        output.push_str(&text[copied_through..marker.byte_start]);
        output.push_str(&pastes[&marker.id]);
        copied_through = marker.byte_end;
    }
    output.push_str(&text[copied_through..]);
    output
}

pub(crate) fn renumber_prompt_paste_markers(text: &str, removed_id: u64) -> String {
    const PREFIX: &str = "[paste #";
    let mut output = String::with_capacity(text.len());
    let mut copied_through = 0;
    let mut search_from = 0;
    while let Some(offset) = text.get(search_from..).and_then(|tail| tail.find(PREFIX)) {
        let start = search_from + offset;
        if let Some((id, id_end, end)) = parse_prompt_paste_marker(text, start) {
            if id > removed_id {
                output.push_str(&text[copied_through..start]);
                output.push_str(&format!("[paste #{}", id - 1));
                output.push_str(&text[id_end..end]);
                copied_through = end;
            }
            search_from = end;
            continue;
        }
        search_from = start + PREFIX.len();
    }
    output.push_str(&text[copied_through..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_before_cjk_aligns_cursor_columns_with_sanitized_composer_rows() {
        crate::widgets::init_test_theme();
        let tabs = vec![crate::widgets::equivalence::test_tab(
            1,
            "Session 1",
            RunState::Editing,
        )];
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        app.state = RunState::Editing;
        // The caret's cell starts a whole grapheme: the Tab takes one cell, the CJK
        // characters two each, and the ZWJ family emoji one.
        for (prompt, cursor, under) in [
            ("\t日本", 1, "日"),
            ("\t日本", 2, "本"),
            ("\t日本", 3, " "),
            ("👨‍👩‍👧‍👦x", 1, "x"),
        ] {
            app.set_prompt(prompt.to_owned());
            app.cursor = cursor;
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("test terminal");
            let mut frame = terminal.get_frame();
            let drawn = draw(&app, &tabs, 0, &mut frame, ImageProtocol::Off);
            let (column, row) = drawn.caret.expect("the editor takes typing");
            let cell = &frame.buffer_mut()[(column, row)];
            assert!(
                cell.modifier.contains(Modifier::REVERSED),
                "prompt={prompt:?} cursor={cursor}: the caret is the block cursor"
            );
            assert_eq!(
                cell.symbol(),
                under,
                "prompt={prompt:?} cursor={cursor}: the caret starts a grapheme"
            );
        }
    }
}
