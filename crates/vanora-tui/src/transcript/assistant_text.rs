//! Recording assistant text blocks that can start with a tagged reasoning summary.

use super::Transcript;

const OPEN: &str = "<thinking>";
const CLOSE: &str = "</thinking>";

#[derive(Clone, Copy, Default, PartialEq)]
enum Section {
    #[default]
    Prefix,
    Thinking,
    Reply,
}

enum Fragment<'a> {
    Body(Section, &'a str),
    End(Section),
}

/// Only an opening tag at the start of a block (or after a tagged summary) changes its meaning.
#[derive(Default)]
struct ThinkingTags {
    section: Section,
    pending: String,
}

impl ThinkingTags {
    fn read(&mut self, delta: &str, mut emit: impl FnMut(Fragment<'_>)) {
        let mut buffered;
        let mut text = if self.pending.is_empty() {
            delta
        } else {
            buffered = std::mem::take(&mut self.pending);
            buffered.push_str(delta);
            &buffered
        };
        while !text.is_empty() {
            match self.section {
                Section::Prefix => {
                    let trimmed = text.trim_start();
                    if trimmed.len() < text.len() {
                        emit(Fragment::Body(
                            Section::Reply,
                            &text[..text.len() - trimmed.len()],
                        ));
                        text = trimmed;
                    }
                    if let Some(body) = text.strip_prefix(OPEN) {
                        self.section = Section::Thinking;
                        text = body;
                    } else if OPEN.starts_with(text) {
                        self.pending.push_str(text);
                        break;
                    } else {
                        self.section = Section::Reply;
                    }
                }
                Section::Thinking => {
                    if let Some((body, after)) = text.split_once(CLOSE) {
                        emit(Fragment::Body(Section::Thinking, body));
                        emit(Fragment::End(Section::Thinking));
                        self.section = Section::Prefix;
                        text = after;
                    } else {
                        let end = text.rfind('<').filter(|&i| CLOSE.starts_with(&text[i..]));
                        let (body, pending) = text.split_at(end.unwrap_or(text.len()));
                        emit(Fragment::Body(Section::Thinking, body));
                        self.pending.push_str(pending);
                        break;
                    }
                }
                Section::Reply => {
                    emit(Fragment::Body(Section::Reply, text));
                    break;
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct AssistantText {
    tags: ThinkingTags,
    body_open: bool,
    body_start: Option<usize>,
}

impl AssistantText {
    pub(crate) fn append(&mut self, transcript: &mut Transcript, spacer: &mut bool, delta: &str) {
        self.tags.read(delta, |fragment| {
            fragment.record(
                transcript,
                spacer,
                &mut self.body_open,
                &mut self.body_start,
            );
        });
    }

    pub(crate) fn finish(
        mut self,
        transcript: &mut Transcript,
        spacer: &mut bool,
    ) -> Option<usize> {
        let section = self.tags.section;
        Fragment::Body(section, &self.tags.pending).record(
            transcript,
            spacer,
            &mut self.body_open,
            &mut self.body_start,
        );
        Fragment::End(section).record(
            transcript,
            spacer,
            &mut self.body_open,
            &mut self.body_start,
        );
        self.body_start
    }

    /// The byte where the body's opening markers begin, past any separator row.
    pub(crate) fn body_start(&self) -> Option<usize> {
        self.body_start
    }
}

impl Fragment<'_> {
    fn record(
        self,
        transcript: &mut Transcript,
        spacer: &mut bool,
        body_open: &mut bool,
        body_start: &mut Option<usize>,
    ) {
        match self {
            Self::Body(section, mut text) => {
                if text.is_empty() {
                    return;
                }
                if !*body_open {
                    text = text.trim_start();
                    if text.is_empty() {
                        return;
                    }
                    transcript.start_assistant_block(spacer);
                    *body_start = Some(transcript.text.len());
                    if section == Section::Thinking {
                        transcript.begin_theme_style("thinkingText", None);
                        transcript.begin_thinking();
                    } else {
                        transcript.begin_markdown();
                    }
                    *body_open = true;
                }
                transcript.push_str(text);
            }
            Self::End(section) if std::mem::take(body_open) => {
                transcript.truncate_text(transcript.text.trim_end().len());
                if section == Section::Thinking {
                    transcript.push('\n');
                    transcript.end_thinking();
                    transcript.end_theme_style();
                    *spacer = true;
                } else {
                    transcript.end_markdown();
                }
            }
            Self::End(_) => {}
        }
    }
}
