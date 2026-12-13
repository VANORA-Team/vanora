//! `/btw`: side questions about the conversation, answered in a card above the editor without
//! joining the conversation. The question is asked off the event loop with what the session
//! worker last offered, so it works while a turn runs.
//!
//! Every answered question stays in the tab's history, which the session also keeps, so `/btw`
//! alone lists them and reopens any of them in the card. Esc closes the card; closing it while
//! the answer is still being written stops that answer and drops the question.

use super::*;

/// Where a side question's answer stands.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SideQuestionStatus {
    /// Asked; the answer, if any, is still arriving.
    Asking,
    /// Answered, with what the answer cost when the provider said.
    Answered {
        tokens: Option<u64>,
        cost: Option<f64>,
    },
    Failed(String),
}

/// One side question and its answer.
#[derive(Clone, Debug)]
pub(crate) struct SideQuestion {
    pub(crate) id: u64,
    pub(crate) question: String,
    pub(crate) answer: String,
    pub(crate) status: SideQuestionStatus,
    /// When it was asked (or, for one the session kept, recorded), in Unix milliseconds.
    pub(crate) asked_at_ms: u64,
    /// Answer rows scrolled past at the top of the card; `None` follows the newest rows, the way
    /// the transcript follows a reply as it streams, until the card is scrolled.
    pub(crate) scroll: Option<usize>,
    /// The most rows the card can scroll past, and the answer rows it showed, as last painted.
    pub(crate) max_scroll: std::cell::Cell<usize>,
    pub(crate) page_rows: std::cell::Cell<usize>,
    pub(crate) cancellation: CancellationToken,
}

/// The `/btw` history list: the selected row, counting from the newest question.
#[derive(Clone, Debug, Default)]
pub(crate) struct SideQuestionPicker {
    pub(crate) selected: usize,
}

/// The tokens and cost a provider reported for an answer.
fn usage_summary(usage: Option<&vanora_core::runtime::ProviderUsage>) -> SideQuestionStatus {
    SideQuestionStatus::Answered {
        tokens: usage.map(|usage| {
            if usage.total_tokens > 0 {
                usage.total_tokens
            } else {
                usage.input_tokens
                    + usage.output_tokens
                    + usage.cache_read_tokens
                    + usage.cache_write_tokens
            }
        }),
        cost: usage
            .and_then(|usage| usage.cost.as_ref())
            .map(|cost| cost.total),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

impl App {
    /// The side question the card shows.
    pub(crate) fn shown_side_question(&self) -> Option<&SideQuestion> {
        let id = self.shown_side_question_id?;
        self.side_questions
            .iter()
            .find(|question| question.id == id)
    }

    fn side_question_mut(&mut self, id: u64) -> Option<&mut SideQuestion> {
        self.side_questions
            .iter_mut()
            .find(|question| question.id == id)
    }

    /// Stops the question still being answered, if any, and drops it: it has no answer to keep.
    fn stop_unanswered_side_question(&mut self) {
        self.side_questions.retain(|question| {
            let asking = question.status == SideQuestionStatus::Asking;
            if asking {
                question.cancellation.cancel();
            }
            !asking
        });
        if self
            .shown_side_question_id
            .is_some_and(|id| self.side_questions.iter().all(|question| question.id != id))
        {
            self.shown_side_question_id = None;
        }
    }

    /// Adds `question` to the history as asked and shows it in the card, stopping one still being
    /// answered, and returns its ID and the token that stops it.
    pub(crate) fn open_side_question(&mut self, question: &str) -> (u64, CancellationToken) {
        self.stop_unanswered_side_question();
        self.next_side_question_id = self.next_side_question_id.wrapping_add(1);
        let id = self.next_side_question_id;
        let cancellation = CancellationToken::new();
        self.side_questions.push(SideQuestion {
            id,
            question: sanitize_single_line(question.trim()),
            answer: String::new(),
            status: SideQuestionStatus::Asking,
            asked_at_ms: now_ms(),
            scroll: None,
            max_scroll: std::cell::Cell::new(0),
            page_rows: std::cell::Cell::new(0),
            cancellation: cancellation.clone(),
        });
        self.shown_side_question_id = Some(id);
        (id, cancellation)
    }

    /// Closes the card. An answer still being written stops, and its question leaves the history.
    /// Reports whether the card was open.
    pub(crate) fn close_side_question(&mut self) -> bool {
        let Some(id) = self.shown_side_question_id.take() else {
            return false;
        };
        if self
            .side_questions
            .iter()
            .any(|question| question.id == id && question.status == SideQuestionStatus::Asking)
        {
            self.stop_unanswered_side_question();
        }
        true
    }

    /// Shows question `id` from the history in the card, from the top of its answer.
    pub(crate) fn reopen_side_question(&mut self, id: u64) -> bool {
        let Some(question) = self.side_question_mut(id) else {
            return false;
        };
        if question.status != SideQuestionStatus::Asking {
            question.scroll = Some(0);
        }
        self.shown_side_question_id = Some(id);
        true
    }

    pub(crate) fn push_side_question_text(&mut self, id: u64, text: &str) {
        if let Some(question) = self.side_question_mut(id) {
            question.answer.push_str(text);
        }
    }

    pub(crate) fn finish_side_question(
        &mut self,
        id: u64,
        result: std::result::Result<Option<vanora_core::runtime::SideAnswer>, String>,
    ) {
        let Some(question) = self.side_question_mut(id) else {
            return;
        };
        question.status = match result {
            Ok(Some(answer)) => {
                // A provider that sent the text only at the end streamed nothing.
                if question.answer.trim().is_empty() {
                    question.answer = answer.text;
                }
                usage_summary(answer.usage.as_ref())
            }
            // Only closing the card or asking another question stops one, and both drop it.
            Ok(None) => return,
            Err(error) => SideQuestionStatus::Failed(sanitize_terminal_text(&error)),
        };
    }

    /// Takes the side questions session `session` kept, when they are another session's than the
    /// tab holds: a tab opening or resuming a session starts from what it saved. The tab's own
    /// history of the same session is newer than the record, so it stays.
    pub(crate) fn load_side_question_history(
        &mut self,
        session: Option<String>,
        records: Vec<vanora_core::runtime::SideQuestionRecord>,
    ) {
        if self.side_question_history_session == session {
            return;
        }
        self.side_question_history_session = session;
        for question in &self.side_questions {
            question.cancellation.cancel();
        }
        self.side_questions.clear();
        self.shown_side_question_id = None;
        self.side_question_picker = None;
        for record in records {
            self.next_side_question_id = self.next_side_question_id.wrapping_add(1);
            self.side_questions.push(SideQuestion {
                id: self.next_side_question_id,
                question: sanitize_single_line(&record.question),
                answer: record.answer,
                status: usage_summary(record.usage.as_ref()),
                asked_at_ms: record.recorded_at_ms,
                scroll: Some(0),
                max_scroll: std::cell::Cell::new(0),
                page_rows: std::cell::Cell::new(0),
                cancellation: CancellationToken::new(),
            });
        }
    }

    /// Scrolls the card's answer by `rows`, up when negative, within what was last painted.
    /// Reaching the bottom follows the newest rows again. Reports whether the card moved.
    pub(crate) fn scroll_side_question(&mut self, rows: isize) -> bool {
        let Some(id) = self.shown_side_question_id else {
            return false;
        };
        let Some(question) = self.side_question_mut(id) else {
            return false;
        };
        let max = question.max_scroll.get();
        let current = question.scroll.unwrap_or(max).min(max);
        let next = current.saturating_add_signed(rows).min(max);
        let scroll = (next < max).then_some(next);
        let moved = scroll != question.scroll;
        question.scroll = scroll;
        moved
    }

    /// The rows a page key moves the card by: the answer rows it shows, less one kept for
    /// context. `None` when the card is closed or its answer fits, so the key keeps its usual
    /// job of paging the transcript.
    pub(crate) fn side_question_page(&self) -> Option<usize> {
        let question = self.shown_side_question()?;
        (question.max_scroll.get() > 0).then(|| question.page_rows.get().saturating_sub(1).max(1))
    }

    /// The history newest first, the order the `/btw` list shows it in.
    pub(crate) fn side_questions_newest_first(&self) -> impl Iterator<Item = &SideQuestion> {
        self.side_questions.iter().rev()
    }

    /// Opens the `/btw` history list on the question the card shows, else the newest. `false`
    /// when there is no question to list.
    pub(crate) fn open_side_question_picker(&mut self) -> bool {
        if self.side_questions.is_empty() {
            return false;
        }
        let selected = self
            .shown_side_question_id
            .and_then(|id| {
                self.side_questions_newest_first()
                    .position(|question| question.id == id)
            })
            .unwrap_or(0);
        self.side_question_picker = Some(SideQuestionPicker { selected });
        self.cancel_prompt_autocomplete();
        true
    }

    /// Reopens the question the `/btw` list selected and closes the list.
    pub(crate) fn confirm_side_question_picker(&mut self) {
        let Some(picker) = self.side_question_picker.take() else {
            return;
        };
        let id = self
            .side_questions_newest_first()
            .nth(picker.selected)
            .map(|question| question.id);
        if let Some(id) = id {
            self.reopen_side_question(id);
            self.status = "Side question · Esc close".to_owned();
        }
    }
}

/// Asks `question` with what the session worker last offered, showing it in the card. The answer
/// streams back to tab `tab_id` as events; once answered, the worker records it with the session.
/// Reports why it could not ask, when it could not.
pub(crate) fn ask_side_question(
    app: &mut App,
    tab_id: usize,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    question: &str,
) -> std::result::Result<(), &'static str> {
    let Some(source) = app.side_question_source.clone() else {
        return Err("/btw is not ready yet: the session is still starting");
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return Err("/btw needs the session runtime");
    };
    let (id, cancellation) = app.open_side_question(question);
    let question = question.trim().to_owned();
    let setting_tx = setting_tx.clone();
    let event_tx = event_tx.clone();
    runtime.spawn(async move {
        let text_tx = event_tx.clone();
        let mut on_text = |text: &str| {
            let _ = text_tx.send((
                tab_id,
                UiEvent::SideQuestionText {
                    id,
                    text: text.to_owned(),
                },
            ));
        };
        let result = match source.ask(&question, &cancellation, &mut on_text).await {
            Ok(answer) => {
                if let Some(answer) = &answer {
                    let _ =
                        setting_tx.send(SessionSettingRequest::RecordSideQuestion(answer.clone()));
                }
                Ok(answer)
            }
            Err(error) => Err(format!("{error:#}")),
        };
        let _ = event_tx.send((tab_id, UiEvent::SideQuestionFinished { id, result }));
    });
    Ok(())
}
