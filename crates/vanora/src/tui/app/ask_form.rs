//! The reader's answers to an `ask` form: which question shows, and what each question holds.
//!
//! The question on screen keeps its typed text, cursor and highlighted option in the
//! interaction editor fields every interaction shares; the form keeps the rest, and the other
//! questions' drafts. A form put aside while another interaction shows first, such as a
//! permission prompt that arrives while a non-blocking question waits, is kept until its request
//! shows again or goes away, so a half-written answer survives the interruption.

use std::borrow::Cow;

use super::*;
use crate::runtime::{AskAnswer, AskQuestion};

/// The interaction a form belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InteractionKey {
    Local(u64),
    Remote(u64),
}

impl UiInteractionRequest {
    pub(crate) fn key(&self) -> InteractionKey {
        match (self.local_id(), self.remote_id()) {
            (Some(id), _) => InteractionKey::Local(id),
            (None, id) => InteractionKey::Remote(id.unwrap_or_default()),
        }
    }
}

/// What the reader entered for one question.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct QuestionDraft {
    pub(crate) text: String,
    pub(crate) cursor: usize,
    pub(crate) highlighted: usize,
    /// The checked options of a multi-select question, by index, in option order.
    pub(crate) checked: Vec<usize>,
    /// Whether Enter confirmed this question's answer.
    pub(crate) confirmed: bool,
}

/// The reader's progress through one form.
#[derive(Clone, Debug, Default)]
pub(crate) struct AskForm {
    /// The interaction this form answers; `None` while no question shows.
    pub(crate) owner: Option<InteractionKey>,
    /// The question on screen.
    pub(crate) current: usize,
    /// One draft per question. The current question's text, cursor and highlight live in the
    /// interaction editor fields while it shows; its checks and confirmation live here.
    pub(crate) drafts: Vec<QuestionDraft>,
}

impl AskForm {
    /// The draft for question `index`, empty until the reader touches it.
    pub(crate) fn draft(&self, index: usize) -> Cow<'_, QuestionDraft> {
        self.drafts
            .get(index)
            .map_or_else(|| Cow::Owned(QuestionDraft::default()), Cow::Borrowed)
    }
}

/// The row after a question's options that stands for an answer in the reader's own words. Every
/// question has it, so a question without options has only this row.
pub(crate) fn own_answer_row(question: &AskQuestion) -> usize {
    question.options.len()
}

/// The answer a draft gives to `question`, or why it gives none.
///
/// The picked options are the checked ones of a multi-select question, or else the highlighted
/// option, so Enter alone picks it. Typed words always join them, which lets the reader pick an
/// option and add their own words; with the highlight on the own-answer row and nothing checked,
/// the words answer alone, and without words that row is no answer at all.
pub(crate) fn draft_answer(
    question: &AskQuestion,
    draft: &QuestionDraft,
) -> Result<AskAnswer, &'static str> {
    let typed = (!draft.text.trim().is_empty()).then(|| draft.text.trim().to_owned());
    let mut selected = if question.multi_select {
        question
            .options
            .iter()
            .enumerate()
            .filter(|(index, _)| draft.checked.contains(index))
            .map(|(_, option)| option.label.clone())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if selected.is_empty()
        && let Some(option) = question.options.get(draft.highlighted)
    {
        selected.push(option.label.clone());
    }
    if selected.is_empty() && typed.is_none() {
        return Err(if question.multi_select {
            "Check an option or type an answer"
        } else {
            "Type an answer"
        });
    }
    Ok(AskAnswer {
        selected,
        text: typed,
    })
}

impl App {
    /// Show the answers a user message brings back to a non-blocking `ask` where the agent
    /// receives them, returning whether `message` carried such answers.
    pub(crate) fn show_deferred_answers(&mut self, message: &serde_json::Value) -> bool {
        use serde_json::Value;
        if message.get("role").and_then(Value::as_str) != Some("user") {
            return false;
        }
        let text = match message.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => return false,
        };
        let sanitized = sanitize_terminal_text(&text);
        if crate::protocol::ask::parse_deferred_answer_message(&sanitized).is_none() {
            return false;
        }
        self.finish_streaming_thinking();
        self.finish_assistant_markdown();
        self.assistant_needs_spacer = true;
        let appended = append_deferred_answers(&mut self.transcript, &sanitized);
        if appended {
            self.follow_stream_output();
        }
        appended
    }

    /// The questions the interaction on screen asks, when it is a question.
    pub(crate) fn current_questions(&self) -> Option<Cow<'_, [AskQuestion]>> {
        self.current_interaction()
            .and_then(|request| request.kind().questions())
    }

    pub(crate) fn paste_question_answer(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.sync_ask_form();
        let Some(row) = self
            .current_questions()
            .and_then(|questions| questions.get(self.ask_form.current).map(own_answer_row))
        else {
            return;
        };
        self.interaction_choice = row;
        insert_grapheme_str(
            &mut self.interaction_input,
            &mut self.interaction_cursor,
            text,
        );
        self.interaction_vertical_column = None;
    }

    /// Point the form at the interaction on screen: put the previous form aside while its request
    /// still waits, and bring back the new one's form, or start it empty.
    pub(crate) fn sync_ask_form(&mut self) {
        let key = self
            .current_interaction()
            .filter(|request| matches!(request.kind(), InteractionKind::Question { .. }))
            .map(UiInteractionRequest::key);
        if self.ask_form.owner == key {
            return;
        }
        if let Some(previous) = self.ask_form.owner
            && self
                .pending_interactions
                .iter()
                .any(|request| request.key() == previous)
        {
            self.store_question_draft();
            let form = std::mem::take(&mut self.ask_form);
            self.stashed_ask_forms.push(form);
        }
        let pending = self
            .pending_interactions
            .iter()
            .map(UiInteractionRequest::key)
            .collect::<Vec<_>>();
        self.stashed_ask_forms
            .retain(|form| form.owner.is_some_and(|owner| pending.contains(&owner)));
        let form = key
            .and_then(|key| {
                self.stashed_ask_forms
                    .iter()
                    .position(|form| form.owner == Some(key))
            })
            .map(|index| self.stashed_ask_forms.remove(index))
            .unwrap_or_else(|| AskForm {
                owner: key,
                ..AskForm::default()
            });
        let current = form.current;
        self.ask_form = form;
        self.load_question_draft(current);
    }

    /// Copy the editor fields into the current question's draft.
    fn store_question_draft(&mut self) {
        let current = self.ask_form.current;
        if self.ask_form.drafts.len() <= current {
            self.ask_form
                .drafts
                .resize_with(current + 1, QuestionDraft::default);
        }
        let draft = &mut self.ask_form.drafts[current];
        draft.text = self.interaction_input.clone();
        draft.cursor = self.interaction_cursor;
        draft.highlighted = self.interaction_choice;
    }

    /// Show question `index`: load its draft into the editor fields.
    fn load_question_draft(&mut self, index: usize) {
        self.ask_form.current = index;
        let draft = self.ask_form.draft(index).into_owned();
        self.interaction_input = draft.text;
        self.interaction_cursor = draft.cursor;
        self.interaction_choice = draft.highlighted;
        self.interaction_vertical_column = None;
    }

    /// Move to the question `step` places away, wrapping, keeping every draft.
    pub(crate) fn step_question(&mut self, step: isize) {
        let Some(count) = self.current_questions().map(|questions| questions.len()) else {
            return;
        };
        if count < 2 {
            return;
        }
        self.store_question_draft();
        let next = (self.ask_form.current as isize + step).rem_euclid(count as isize) as usize;
        self.load_question_draft(next);
    }

    /// Check or uncheck the highlighted option of the current multi-select question.
    pub(crate) fn toggle_highlighted_option(&mut self) {
        self.store_question_draft();
        let choice = self.interaction_choice;
        let draft = &mut self.ask_form.drafts[self.ask_form.current];
        match draft.checked.binary_search(&choice) {
            Ok(position) => {
                draft.checked.remove(position);
            }
            Err(position) => draft.checked.insert(position, choice),
        }
    }

    /// Confirm the current question's answer. Returns every answer once each question has one,
    /// and otherwise moves on to the next unanswered question.
    pub(crate) fn confirm_question(
        &mut self,
        questions: &[AskQuestion],
    ) -> Result<Option<Vec<AskAnswer>>, &'static str> {
        self.store_question_draft();
        let current = self.ask_form.current;
        let Some(question) = questions.get(current) else {
            return Ok(None);
        };
        draft_answer(question, &self.ask_form.drafts[current])?;
        self.ask_form.drafts[current].confirmed = true;
        let next = (1..questions.len())
            .map(|step| (current + step) % questions.len())
            .find(|index| !self.ask_form.draft(*index).confirmed);
        if let Some(next) = next {
            self.load_question_draft(next);
            return Ok(None);
        }
        // A confirmed answer can have been emptied since; send the reader back to it.
        let mut answers = Vec::with_capacity(questions.len());
        for (index, question) in questions.iter().enumerate() {
            match draft_answer(question, &self.ask_form.draft(index)) {
                Ok(answer) => answers.push(answer),
                Err(message) => {
                    if let Some(draft) = self.ask_form.drafts.get_mut(index) {
                        draft.confirmed = false;
                    }
                    self.load_question_draft(index);
                    return Err(message);
                }
            }
        }
        Ok(Some(answers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::AskOption;

    fn question(labels: &[&str], multi_select: bool) -> AskQuestion {
        AskQuestion {
            question: "Which?".to_owned(),
            header: None,
            options: labels
                .iter()
                .map(|label| AskOption {
                    label: (*label).to_owned(),
                    description: None,
                })
                .collect(),
            multi_select,
        }
    }

    fn draft(text: &str, highlighted: usize, checked: &[usize]) -> QuestionDraft {
        QuestionDraft {
            text: text.to_owned(),
            highlighted,
            checked: checked.to_vec(),
            ..QuestionDraft::default()
        }
    }

    #[test]
    fn a_single_choice_takes_the_highlight_and_adds_typed_words() {
        let single = question(&["A", "B"], false);
        assert_eq!(
            draft_answer(&single, &draft("", 1, &[])),
            Ok(AskAnswer::option("B"))
        );
        assert_eq!(
            draft_answer(&single, &draft(" mine ", 1, &[])),
            Ok(AskAnswer {
                selected: vec!["B".to_owned()],
                text: Some("mine".to_owned()),
            })
        );
        // The own-answer row picks nothing, so it needs words.
        let own = own_answer_row(&single);
        assert_eq!(own, 2);
        assert_eq!(
            draft_answer(&single, &draft("", own, &[])),
            Err("Type an answer")
        );
        assert_eq!(
            draft_answer(&single, &draft("mine", own, &[])),
            Ok(AskAnswer::text("mine"))
        );
    }

    #[test]
    fn a_multi_select_joins_checks_and_words_or_takes_the_highlight() {
        let multi = question(&["A", "B", "C"], true);
        assert_eq!(
            draft_answer(&multi, &draft("", 2, &[])),
            Ok(AskAnswer::option("C"))
        );
        assert_eq!(
            draft_answer(&multi, &draft("and D", 0, &[2, 0])),
            Ok(AskAnswer {
                selected: vec!["A".to_owned(), "C".to_owned()],
                text: Some("and D".to_owned()),
            })
        );
        let own = own_answer_row(&multi);
        assert_eq!(
            draft_answer(&multi, &draft("", own, &[])),
            Err("Check an option or type an answer")
        );
        assert_eq!(
            draft_answer(&multi, &draft("only mine", own, &[])),
            Ok(AskAnswer::text("only mine"))
        );
    }

    #[test]
    fn a_free_text_question_needs_words() {
        let open = AskQuestion::free_text("Why?");
        assert!(draft_answer(&open, &draft("  ", 0, &[])).is_err());
        assert_eq!(
            draft_answer(&open, &draft("because", 0, &[])),
            Ok(AskAnswer::text("because"))
        );
    }
}
