//! Server-sent event framing shared by the streaming adapters.
//!
//! The adapters follow their upstream SDKs, which disagree on edge cases:
//! which byte sequences end a line, whether a carriage return at the end of
//! the received bytes waits for a possible line feed, and where a byte order
//! mark is ignored. [`SseFramer`] implements those choices as options and
//! hands out each event's text without copying the buffered bytes.
//!
//! A frame is the text between two event delimiters. Events whose bytes
//! arrive split across chunks, including a UTF-8 character split between
//! chunks, are only decoded once the whole frame has arrived.

use std::borrow::Cow;

/// How a stream separates events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SseFraming {
    /// Two consecutive line endings, where a line ending is CRLF, LF, or a
    /// lone CR. A CR at the end of the received bytes counts as a line ending
    /// immediately, so a CRLF split across chunks ends the line at the CR.
    AnyLineEnding,
    /// Like [`Self::AnyLineEnding`], except that a CR at the end of the
    /// received bytes waits for the next chunk, which may complete a CRLF,
    /// unless the stream has ended.
    AnyLineEndingDeferredCr,
    /// Two consecutive line endings, where a line ending is CRLF or LF. A lone
    /// CR is ordinary data.
    LfOrCrlf,
    /// The first literal `\r\n\r\n` or `\n\n`.
    BlankLine,
}

/// The largest amount of undelimited bytes the framer buffers. Provider events
/// are JSON lines measured in kilobytes; a stream that never reaches a
/// delimiter is broken or hostile, and buffering it without a bound would
/// exhaust memory.
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

/// The furthest a delimiter starting at index `i` looks ahead (`i + 3`), so a
/// failed search only needs to revisit this many bytes once more arrive.
const MAX_DELIMITER_LOOKAHEAD: usize = 3;

const UTF8_BOM: &[u8] = "\u{feff}".as_bytes();

/// Buffers a byte stream and splits it into SSE frames.
///
/// Consumed bytes are skipped with a cursor instead of being shifted out of
/// the buffer for every frame, and a delimiter search resumes where the last
/// one stopped instead of rescanning the whole buffer for every chunk.
pub(super) struct SseFramer {
    framing: SseFraming,
    strip_first_bom: bool,
    buffer: Vec<u8>,
    /// Index of the first unconsumed byte.
    start: usize,
    /// Index the next delimiter search starts from. No delimiter starts
    /// between `start` and here.
    scan_from: usize,
    finished: bool,
    emitted_frame: bool,
}

impl SseFramer {
    pub(super) fn new(framing: SseFraming) -> Self {
        Self {
            framing,
            strip_first_bom: false,
            buffer: Vec::new(),
            start: 0,
            scan_from: 0,
            finished: false,
            emitted_frame: false,
        }
    }

    /// Ignore a byte order mark at the start of the stream's first frame.
    pub(super) fn strip_first_bom(mut self) -> Self {
        self.strip_first_bom = true;
        self
    }

    /// Append received bytes. Errors once a single event grows past
    /// [`MAX_PENDING_BYTES`] without a delimiter, so a broken or hostile
    /// stream cannot buffer without bound.
    pub(super) fn push(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        if self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
            self.scan_from = 0;
        } else if self.start > 0 && self.start >= self.buffer.len() / 2 {
            // Reclaim consumed space once it dominates the buffer, so the
            // buffer stays proportional to one event rather than the stream.
            self.buffer.drain(..self.start);
            self.scan_from -= self.start;
            self.start = 0;
        }
        let pending = self.buffer.len() - self.start;
        if pending + chunk.len() > MAX_PENDING_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "SSE event exceeded {} bytes without a delimiter",
                    MAX_PENDING_BYTES
                ),
            ));
        }
        self.buffer.extend_from_slice(chunk);
        Ok(())
    }

    /// Mark the end of the stream. With
    /// [`SseFraming::AnyLineEndingDeferredCr`] this lets a trailing CR end a
    /// line.
    pub(super) fn finish(&mut self) {
        self.finished = true;
        self.scan_from = self.rewind_point().min(self.scan_from);
    }

    pub(super) fn is_finished(&self) -> bool {
        self.finished
    }

    /// Bytes received after the last complete frame.
    pub(super) fn pending(&self) -> &[u8] {
        &self.buffer[self.start..]
    }

    /// The next complete frame, without its delimiter. Invalid UTF-8 is
    /// replaced the way `String::from_utf8_lossy` replaces it.
    pub(super) fn next_frame(&mut self) -> Option<Cow<'_, str>> {
        let Some((frame_end, delimiter_len)) = self.find_delimiter() else {
            self.scan_from = self.rewind_point();
            return None;
        };
        let frame_start = self.start;
        self.start = frame_end + delimiter_len;
        self.scan_from = self.start;
        Some(self.frame_text(frame_start, frame_end))
    }

    /// Consume the bytes after the last complete frame as a final frame, for
    /// a stream that ends without a closing delimiter. Returns `None` when no
    /// bytes remain.
    pub(super) fn take_remaining(&mut self) -> Option<Cow<'_, str>> {
        if self.start == self.buffer.len() {
            return None;
        }
        let frame_start = self.start;
        let frame_end = self.buffer.len();
        self.start = frame_end;
        self.scan_from = frame_end;
        Some(self.frame_text(frame_start, frame_end))
    }

    fn frame_text(&mut self, frame_start: usize, frame_end: usize) -> Cow<'_, str> {
        let mut frame = &self.buffer[frame_start..frame_end];
        if self.strip_first_bom && !self.emitted_frame {
            frame = frame.strip_prefix(UTF8_BOM).unwrap_or(frame);
        }
        self.emitted_frame = true;
        String::from_utf8_lossy(frame)
    }

    /// Where a later search must restart once more bytes arrive or the
    /// stream ends: delimiters starting earlier were judged on complete input.
    fn rewind_point(&self) -> usize {
        self.buffer
            .len()
            .saturating_sub(MAX_DELIMITER_LOOKAHEAD)
            .max(self.start)
    }

    /// Absolute index and length of the first delimiter at or after
    /// `scan_from`.
    fn find_delimiter(&self) -> Option<(usize, usize)> {
        let buffer = self.buffer.as_slice();
        let from = self.scan_from.max(self.start);
        match self.framing {
            SseFraming::BlankLine => (from..buffer.len()).find_map(|index| {
                let rest = &buffer[index..];
                if rest.starts_with(b"\r\n\r\n") {
                    Some((index, 4))
                } else if rest.starts_with(b"\n\n") {
                    Some((index, 2))
                } else {
                    None
                }
            }),
            framing => (from..buffer.len()).find_map(|index| {
                let first = line_ending_len(buffer, index, framing, self.finished)?;
                let second = line_ending_len(buffer, index + first, framing, self.finished)?;
                Some((index, first + second))
            }),
        }
    }
}

/// Length of the line ending starting at `index`, if one does.
fn line_ending_len(
    buffer: &[u8],
    index: usize,
    framing: SseFraming,
    finished: bool,
) -> Option<usize> {
    match (buffer.get(index), framing) {
        (Some(b'\n'), _) => Some(1),
        (Some(b'\r'), _) if buffer.get(index + 1) == Some(&b'\n') => Some(2),
        (Some(b'\r'), SseFraming::AnyLineEnding) => Some(1),
        (Some(b'\r'), SseFraming::AnyLineEndingDeferredCr)
            if index + 1 < buffer.len() || finished =>
        {
            Some(1)
        }
        _ => None,
    }
}

/// The values of a frame's `data:` lines, where any CR or LF separates lines.
/// Other fields, comments, and `data` lines without a colon are skipped.
pub(super) fn data_line_values(frame: &str) -> impl Iterator<Item = &str> {
    frame
        .split(['\r', '\n'])
        .filter_map(|line| line.strip_prefix("data:"))
}

/// Join values with LF, the way SSE joins multi-line data. Returns `None` when
/// there are no values.
pub(super) fn join_data_lines<'a>(mut values: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut data = values.next()?.to_owned();
    for value in values {
        data.push('\n');
        data.push_str(value);
    }
    Some(data)
}

/// Split a frame into lines at CRLF, LF, or a lone CR, without yielding an
/// empty line after a trailing line ending.
pub(super) fn frame_lines(frame: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(frame);
    std::iter::from_fn(move || {
        let current = rest?;
        match current.find(['\r', '\n']) {
            None => {
                rest = None;
                Some(current)
            }
            Some(index) => {
                let ending_len = if current[index..].starts_with("\r\n") {
                    2
                } else {
                    1
                };
                let next = index + ending_len;
                rest = (next < current.len()).then(|| &current[next..]);
                Some(&current[..index])
            }
        }
    })
}

/// Split an SSE field line into its name and value, removing one space after
/// the colon. A line without a colon is a field with an empty value. Returns
/// `None` for empty lines and comments.
pub(super) fn field(line: &str) -> Option<(&str, &str)> {
    if line.is_empty() || line.starts_with(':') {
        return None;
    }
    Some(match line.split_once(':') {
        Some((name, value)) => (name, value.strip_prefix(' ').unwrap_or(value)),
        None => (line, ""),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `chunks`, then end the stream, collecting every frame including a
    /// final undelimited one.
    fn frames(framing: SseFraming, strip_bom: bool, chunks: &[&[u8]]) -> Vec<String> {
        let mut framer = SseFramer::new(framing);
        if strip_bom {
            framer = framer.strip_first_bom();
        }
        let mut frames = Vec::new();
        for chunk in chunks {
            framer.push(chunk).unwrap();
            while let Some(frame) = framer.next_frame() {
                frames.push(frame.into_owned());
            }
        }
        framer.finish();
        while let Some(frame) = framer.next_frame() {
            frames.push(frame.into_owned());
        }
        if let Some(frame) = framer.take_remaining() {
            frames.push(frame.into_owned());
        }
        frames
    }

    /// Every way to cut `input` into two chunks yields the same frames.
    fn assert_split_invariant(framing: SseFraming, input: &[u8]) -> Vec<String> {
        let whole = frames(framing, false, &[input]);
        for cut in 0..=input.len() {
            assert_eq!(
                frames(framing, false, &[&input[..cut], &input[cut..]]),
                whole,
                "{framing:?} split at {cut} of {:?}",
                String::from_utf8_lossy(input)
            );
        }
        whole
    }

    #[test]
    fn any_line_ending_accepts_lf_crlf_and_cr_delimiters() {
        let input = b"data: a\n\ndata: b\r\n\r\ndata: c\r\rdata: d\n\r\ndata: e";
        let whole = frames(SseFraming::AnyLineEnding, false, &[input]);
        assert_eq!(
            whole,
            ["data: a", "data: b", "data: c", "data: d", "data: e"]
        );
    }

    #[test]
    fn any_line_ending_ends_a_line_at_a_cr_that_ends_a_chunk() {
        // The CR closes the line before the LF arrives, so the LF starts the
        // next frame. This matches the readers this framing replaced.
        assert_eq!(
            frames(
                SseFraming::AnyLineEnding,
                false,
                &[b"data: a\r\n\r", b"\ndata: b\n\n"]
            ),
            ["data: a", "\ndata: b"]
        );
    }

    #[test]
    fn deferred_cr_waits_for_a_possible_crlf() {
        let input = b"data: a\r\n\r\ndata: b\r\rdata: c\r";
        let frames = assert_split_invariant(SseFraming::AnyLineEndingDeferredCr, input);
        assert_eq!(frames, ["data: a", "data: b", "data: c\r"]);
    }

    #[test]
    fn deferred_cr_lets_a_trailing_cr_end_a_line_after_the_stream_ends() {
        assert_eq!(
            frames(
                SseFraming::AnyLineEndingDeferredCr,
                false,
                &[b"data: a\r\r"]
            ),
            ["data: a"]
        );
    }

    #[test]
    fn lf_or_crlf_treats_a_lone_cr_as_data() {
        let input = b"data: a\r\rdata: b\r\n\ndata: c\n\n";
        let frames = assert_split_invariant(SseFraming::LfOrCrlf, input);
        assert_eq!(frames, ["data: a\r\rdata: b", "data: c"]);
    }

    #[test]
    fn blank_line_framing_only_accepts_literal_blank_lines() {
        let input = b"data: a\r\n\r\ndata: b\r\rdata: c\r\n\ndata: d\n\n";
        let frames = assert_split_invariant(SseFraming::BlankLine, input);
        assert_eq!(frames, ["data: a", "data: b\r\rdata: c\r", "data: d"]);
    }

    #[test]
    fn frames_are_identical_however_the_stream_is_chunked() {
        let input =
            "data: one\r\n\r\n: comment\nevent: x\ndata: two\ndata: \u{e9}\u{1F600}\n\ndata: tail"
                .as_bytes();
        for framing in [
            SseFraming::AnyLineEndingDeferredCr,
            SseFraming::LfOrCrlf,
            SseFraming::BlankLine,
        ] {
            let frames = assert_split_invariant(framing, input);
            assert_eq!(frames.last().map(String::as_str), Some("data: tail"));
        }
        // An eager CR makes chunking visible around CRLFs by design, so check
        // the eager framing with LF line endings.
        let lf_input = "data: one\n\n: comment\ndata: two\ndata: \u{e9}\n\ndata: tail".as_bytes();
        let byte_at_a_time = lf_input
            .iter()
            .map(std::slice::from_ref)
            .collect::<Vec<_>>();
        assert_eq!(
            frames(SseFraming::AnyLineEnding, false, &byte_at_a_time),
            frames(SseFraming::AnyLineEnding, false, &[lf_input])
        );
    }

    #[test]
    fn a_utf8_character_split_across_chunks_is_decoded_whole() {
        let input = "data: \u{1F600}\n\n".as_bytes();
        assert_eq!(
            frames(
                SseFraming::AnyLineEnding,
                false,
                &[&input[..8], &input[8..]]
            ),
            ["data: \u{1F600}"]
        );
    }

    #[test]
    fn the_bom_is_only_stripped_from_the_first_frame() {
        let input = "\u{feff}data: a\n\n\u{feff}data: b\n\n".as_bytes();
        assert_eq!(
            frames(SseFraming::AnyLineEnding, true, &[input]),
            ["data: a", "\u{feff}data: b"]
        );
        assert_eq!(
            frames(SseFraming::AnyLineEnding, false, &[input]),
            ["\u{feff}data: a", "\u{feff}data: b"]
        );
        // An empty first frame still counts as the first frame.
        assert_eq!(
            frames(
                SseFraming::AnyLineEnding,
                true,
                &["\n\n\u{feff}data: a".as_bytes()]
            ),
            ["", "\u{feff}data: a"]
        );
    }

    #[test]
    fn pending_bytes_are_kept_until_their_frame_completes() {
        let mut framer = SseFramer::new(SseFraming::AnyLineEnding);
        framer.push(b"data: a\n\ndata: b").unwrap();
        assert_eq!(framer.next_frame().as_deref(), Some("data: a"));
        assert!(framer.next_frame().is_none());
        assert_eq!(framer.pending(), b"data: b");
        framer.push(b"c\n\n").unwrap();
        assert_eq!(framer.next_frame().as_deref(), Some("data: bc"));
        assert!(framer.pending().is_empty());
        assert!(framer.take_remaining().is_none());
    }

    #[test]
    fn data_lines_are_extracted_and_joined() {
        let frame = "event: message\r\ndata: one\r\n: comment\rdata:two\ndata";
        assert_eq!(
            join_data_lines(data_line_values(frame)).as_deref(),
            Some(" one\ntwo")
        );
        assert_eq!(join_data_lines(data_line_values("event: ping")), None);
    }

    #[test]
    fn frame_lines_split_at_every_line_ending_kind() {
        assert_eq!(
            frame_lines("a\r\nb\rc\nd").collect::<Vec<_>>(),
            ["a", "b", "c", "d"]
        );
        assert_eq!(frame_lines("a\r").collect::<Vec<_>>(), ["a"]);
        assert_eq!(frame_lines("").collect::<Vec<_>>(), [""]);
        assert_eq!(frame_lines("\na").collect::<Vec<_>>(), ["", "a"]);
    }

    #[test]
    fn fields_follow_the_sse_line_grammar() {
        assert_eq!(field("data: value"), Some(("data", "value")));
        assert_eq!(field("data:  two spaces"), Some(("data", " two spaces")));
        assert_eq!(field("event:x"), Some(("event", "x")));
        assert_eq!(field("data"), Some(("data", "")));
        assert_eq!(field(": comment"), None);
        assert_eq!(field(""), None);
    }
    #[test]
    fn an_undelimited_event_stops_growing_at_the_cap() {
        let mut framer = SseFramer::new(SseFraming::LfOrCrlf);
        let chunk = vec![b'x'; 1024];
        for _ in 0..(MAX_PENDING_BYTES / 1024) {
            framer
                .push(&chunk)
                .expect("frames under the cap keep buffering");
        }
        let error = framer
            .push(&chunk)
            .expect_err("an event without a delimiter is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("without a delimiter"));
    }
}
