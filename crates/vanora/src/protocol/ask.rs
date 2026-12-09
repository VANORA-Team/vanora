//! The questions an `ask` call puts to the user, and the answers a frontend
//! sends back.
//!
//! These types travel on the wire unchanged and are shared by every frontend,
//! so the checks and the plain-text reading of an answer live here too.

use serde::{Deserialize, Serialize};

/// The most questions one `ask` call may put to the user.
pub const MAX_QUESTIONS: usize = 8;

/// The most options one question may offer.
pub const MAX_OPTIONS: usize = 6;

/// One question in an `ask` form.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AskQuestion {
    /// The full question.
    pub question: String,
    /// A short label that names the question in a tab or a list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// The answers to pick from. Without options the question is answered in
    /// the user's own words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<AskOption>,
    /// Whether the user may pick several options.
    #[serde(default, skip_serializing_if = "is_false")]
    pub multi_select: bool,
}

/// One answer a question offers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AskOption {
    /// What the user picks; unique within its question.
    pub label: String,
    /// What the option means or implies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The user's answer to one question.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AskAnswer {
    /// The labels of the picked options, exactly as offered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<String>,
    /// An answer in the user's own words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl AskQuestion {
    /// A question answered in the user's own words.
    pub fn free_text(question: impl Into<String>) -> Self {
        Self {
            question: question.into(),
            header: None,
            options: Vec::new(),
            multi_select: false,
        }
    }

    /// A single-choice question offering `labels`, the shape of a question
    /// from a client that predates forms.
    pub fn with_choices(question: impl Into<String>, labels: &[String]) -> Self {
        Self {
            question: question.into(),
            header: None,
            options: labels
                .iter()
                .map(|label| AskOption {
                    label: label.clone(),
                    description: None,
                })
                .collect(),
            multi_select: false,
        }
    }

    /// The option labels in order.
    pub fn labels(&self) -> Vec<String> {
        self.options
            .iter()
            .map(|option| option.label.clone())
            .collect()
    }

    /// The offered label that `text` names, by its 1-based number or its
    /// label ignoring case.
    pub fn option_named(&self, text: &str) -> Option<&str> {
        let text = text.trim();
        if let Ok(number) = text.parse::<usize>()
            && let Some(index) = number.checked_sub(1)
            && let Some(option) = self.options.get(index)
        {
            return Some(&option.label);
        }
        self.options
            .iter()
            .find(|option| option.label.trim().eq_ignore_ascii_case(text))
            .map(|option| option.label.as_str())
    }
}

impl AskAnswer {
    /// An answer that picks one option.
    pub fn option(label: impl Into<String>) -> Self {
        Self {
            selected: vec![label.into()],
            text: None,
        }
    }

    /// An answer in the user's own words.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            selected: Vec::new(),
            text: Some(text.into()),
        }
    }

    /// The typed answer, when it holds anything but whitespace.
    pub fn typed(&self) -> Option<&str> {
        self.text.as_deref().filter(|text| !text.trim().is_empty())
    }

    /// Whether the user neither picked an option nor typed anything.
    pub fn is_empty(&self) -> bool {
        self.selected.is_empty() && self.typed().is_none()
    }

    /// The answer as the single string a sender that predates forms reads:
    /// the typed words when there are any, otherwise the picked labels.
    pub fn legacy_text(&self) -> String {
        match self.typed() {
            Some(text) => text.trim().to_owned(),
            None => self.selected.join(", "),
        }
    }

    /// The answer on one line for people and the model: the picked labels,
    /// then the typed words. An empty answer reads `(no answer)`.
    pub fn summary(&self) -> String {
        let picked = self.selected.join(", ");
        match (picked.is_empty(), self.typed()) {
            (true, None) => "(no answer)".to_owned(),
            (false, None) => picked,
            (true, Some(text)) => text.trim().to_owned(),
            (false, Some(text)) => format!("{picked}; in their own words: {}", text.trim()),
        }
    }
}

/// Check a form before it is put to the user.
pub fn validate_questions(questions: &[AskQuestion]) -> Result<(), String> {
    if questions.is_empty() {
        return Err("ask needs at least one question".to_owned());
    }
    if questions.len() > MAX_QUESTIONS {
        return Err(format!(
            "ask takes at most {MAX_QUESTIONS} questions; got {}",
            questions.len()
        ));
    }
    for (index, question) in questions.iter().enumerate() {
        let number = index + 1;
        if question.question.trim().is_empty() {
            return Err(format!("question {number} has no text"));
        }
        if question.options.len() > MAX_OPTIONS {
            return Err(format!(
                "question {number} offers {} options; the most is {MAX_OPTIONS}",
                question.options.len()
            ));
        }
        if question.multi_select && question.options.is_empty() {
            return Err(format!(
                "question {number} sets multi_select but offers no options"
            ));
        }
        for (option_index, option) in question.options.iter().enumerate() {
            if option.label.trim().is_empty() {
                return Err(format!(
                    "option {} of question {number} has an empty label",
                    option_index + 1
                ));
            }
            if question.options[..option_index].iter().any(|earlier| {
                earlier
                    .label
                    .trim()
                    .eq_ignore_ascii_case(option.label.trim())
            }) {
                return Err(format!(
                    "question {number} offers the label {:?} twice",
                    option.label
                ));
            }
        }
    }
    Ok(())
}

/// Check that `answers` answers `questions`: one answer per question, and
/// only labels the question offered, at most one unless it is multi-select.
pub fn validate_answers(questions: &[AskQuestion], answers: &[AskAnswer]) -> Result<(), String> {
    if answers.len() != questions.len() {
        return Err(format!(
            "expected {} answer(s), got {}",
            questions.len(),
            answers.len()
        ));
    }
    for (index, (question, answer)) in questions.iter().zip(answers).enumerate() {
        let number = index + 1;
        if !question.multi_select && answer.selected.len() > 1 {
            return Err(format!("question {number} takes a single option"));
        }
        for (picked_index, label) in answer.selected.iter().enumerate() {
            if !question.options.iter().any(|option| &option.label == label) {
                return Err(format!(
                    "question {number} does not offer the option {label:?}"
                ));
            }
            if answer.selected[..picked_index].contains(label) {
                return Err(format!("question {number} picks {label:?} twice"));
            }
        }
    }
    Ok(())
}

/// Read a typed reply to one question.
///
/// A reply that only names options (by number or label, comma-separated for
/// a multi-select question) picks them; anything else is the user's own
/// words. An empty reply is an empty answer.
pub fn parse_text_answer(question: &AskQuestion, reply: &str) -> AskAnswer {
    let reply = reply.trim();
    if reply.is_empty() {
        return AskAnswer::default();
    }
    if let Some(label) = question.option_named(reply) {
        return AskAnswer::option(label);
    }
    if question.multi_select && reply.contains(',') {
        let mut selected: Vec<String> = Vec::new();
        for part in reply
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            let Some(label) = question.option_named(part) else {
                return AskAnswer::text(reply);
            };
            if !selected.iter().any(|picked| picked == label) {
                selected.push(label.to_owned());
            }
        }
        if !selected.is_empty() {
            return AskAnswer {
                selected,
                text: None,
            };
        }
    }
    AskAnswer::text(reply)
}

/// Read a typed reply to a whole form: the whole reply answers a single
/// question, and a form with several questions needs one line per question.
pub fn parse_text_reply(questions: &[AskQuestion], reply: &str) -> Result<Vec<AskAnswer>, String> {
    if let [question] = questions {
        return Ok(vec![parse_text_answer(question, reply)]);
    }
    let lines = reply
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if lines.len() != questions.len() {
        return Err(format!(
            "answer each of the {} questions on its own line, in order; got {} line(s)",
            questions.len(),
            lines.len()
        ));
    }
    Ok(questions
        .iter()
        .zip(lines)
        .map(|(question, line)| parse_text_answer(question, line))
        .collect())
}

/// One `- question → answer` line per question, the way the model reads the
/// answers. A typed answer that spans lines keeps them, indented under its
/// question, so the lines also read as a Markdown list.
pub fn answer_lines(questions: &[AskQuestion], answers: &[AskAnswer]) -> String {
    questions
        .iter()
        .zip(answers)
        .map(|(question, answer)| {
            let question = question.question.split_whitespace().collect::<Vec<_>>();
            format!(
                "- {} → {}",
                question.join(" "),
                answer.summary().replace('\n', "\n  ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

const DEFERRED_ANSWER_PREFIX: &str = "The user answered your earlier question (questionId ";

/// The user message that brings the answers to a non-blocking `ask` back to
/// the session: a heading naming the `questionId` the call returned, then
/// [`answer_lines`].
pub fn deferred_answer_message(
    id: u64,
    questions: &[AskQuestion],
    answers: &[AskAnswer],
) -> String {
    format!(
        "{DEFERRED_ANSWER_PREFIX}{id}):\n{}",
        answer_lines(questions, answers)
    )
}

/// The `questionId` and answer lines of a message [`deferred_answer_message`]
/// wrote, so a frontend can show it as the user's answers instead of the text
/// written for the model.
pub fn parse_deferred_answer_message(text: &str) -> Option<(u64, &str)> {
    let rest = text.strip_prefix(DEFERRED_ANSWER_PREFIX)?;
    let (id, lines) = rest.split_once("):\n")?;
    let id = id.parse().ok()?;
    lines.starts_with("- ").then_some((id, lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deferred_answer_message_reads_back() {
        let questions = [
            choice("Which database?", &["Postgres", "SQLite"], false),
            AskQuestion::free_text("Anything  else?"),
        ];
        let answers = [AskAnswer::option("SQLite"), AskAnswer::text("one\ntwo")];
        let message = deferred_answer_message(7, &questions, &answers);
        assert_eq!(
            message,
            "The user answered your earlier question (questionId 7):\n\
             - Which database? → SQLite\n\
             - Anything else? → one\n  two"
        );
        assert_eq!(
            parse_deferred_answer_message(&message),
            Some((
                7,
                "- Which database? → SQLite\n- Anything else? → one\n  two"
            ))
        );
        assert_eq!(parse_deferred_answer_message("Please fix the build"), None);
        assert_eq!(
            parse_deferred_answer_message(
                "The user answered your earlier question (questionId x):\n- a → b"
            ),
            None
        );
    }

    fn choice(question: &str, labels: &[&str], multi_select: bool) -> AskQuestion {
        AskQuestion {
            question: question.to_owned(),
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

    #[test]
    fn a_form_serializes_without_its_empty_fields() {
        let question = AskQuestion::free_text("Anything else?");
        assert_eq!(
            serde_json::to_value(&question).unwrap(),
            serde_json::json!({"question": "Anything else?"})
        );
        let parsed: AskQuestion = serde_json::from_value(serde_json::json!({
            "question": "Which?",
            "options": [{"label": "A", "description": "first"}],
            "multi_select": true
        }))
        .unwrap();
        assert!(parsed.multi_select);
        assert_eq!(parsed.options[0].description.as_deref(), Some("first"));
        assert_eq!(
            serde_json::to_value(AskAnswer::option("A")).unwrap(),
            serde_json::json!({"selected": ["A"]})
        );
    }

    #[test]
    fn validation_rejects_malformed_forms() {
        assert!(validate_questions(&[]).is_err());
        assert!(validate_questions(&vec![AskQuestion::free_text("Q?"); MAX_QUESTIONS]).is_ok());
        assert!(
            validate_questions(&vec![AskQuestion::free_text("Q?"); MAX_QUESTIONS + 1]).is_err()
        );
        assert!(validate_questions(&[AskQuestion::free_text("  ")]).is_err());
        assert!(validate_questions(&[choice("Q?", &["A", "a"], false)]).is_err());
        assert!(validate_questions(&[choice("Q?", &["A", " "], false)]).is_err());
        assert!(validate_questions(&[choice("Q?", &[], true)]).is_err());
        assert!(
            validate_questions(&[choice("Q?", &["1", "2", "3", "4", "5", "6", "7"], false)])
                .is_err()
        );
        assert!(validate_questions(&[choice("Q?", &["A", "B"], true)]).is_ok());
    }

    #[test]
    fn validation_checks_answers_against_their_questions() {
        let questions = [
            choice("One?", &["A", "B"], false),
            choice("Many?", &["X", "Y"], true),
        ];
        let ok = [
            AskAnswer::option("A"),
            AskAnswer {
                selected: vec!["X".to_owned(), "Y".to_owned()],
                text: Some("and Z".to_owned()),
            },
        ];
        assert!(validate_answers(&questions, &ok).is_ok());
        assert!(validate_answers(&questions, &ok[..1]).is_err());
        let two_for_single = [
            AskAnswer {
                selected: vec!["A".to_owned(), "B".to_owned()],
                text: None,
            },
            AskAnswer::default(),
        ];
        assert!(validate_answers(&questions, &two_for_single).is_err());
        let unknown = [AskAnswer::option("C"), AskAnswer::default()];
        assert!(validate_answers(&questions, &unknown).is_err());
        let wrong_case = [AskAnswer::option("a"), AskAnswer::default()];
        assert!(validate_answers(&questions, &wrong_case).is_err());
    }

    #[test]
    fn typed_replies_pick_options_by_number_or_label() {
        let years = choice("Which year?", &[" 2024 ", "2025"], false);
        assert_eq!(
            parse_text_answer(&years, "2024"),
            AskAnswer::option(" 2024 ")
        );
        assert_eq!(parse_text_answer(&years, "2"), AskAnswer::option("2025"));
        let duplicate = choice("Which?", &["Yes", " yes "], false);
        assert!(validate_questions(&[duplicate]).is_err());

        let single = choice("Which?", &["Postgres", "SQLite"], false);
        assert_eq!(parse_text_answer(&single, "2"), AskAnswer::option("SQLite"));
        assert_eq!(
            parse_text_answer(&single, " postgres "),
            AskAnswer::option("Postgres")
        );
        assert_eq!(parse_text_answer(&single, "3"), AskAnswer::text("3"));
        assert_eq!(
            parse_text_answer(&single, "1, 2"),
            AskAnswer::text("1, 2"),
            "a single-choice question reads a list as words"
        );
        assert_eq!(parse_text_answer(&single, ""), AskAnswer::default());

        let many = choice("Which?", &["Auth", "Audit log", "Webhooks"], true);
        assert_eq!(
            parse_text_answer(&many, "1, webhooks,1"),
            AskAnswer {
                selected: vec!["Auth".to_owned(), "Webhooks".to_owned()],
                text: None,
            }
        );
        assert_eq!(
            parse_text_answer(&many, "auth, and exports"),
            AskAnswer::text("auth, and exports")
        );
    }

    #[test]
    fn a_reply_to_several_questions_needs_a_line_each() {
        let questions = [
            choice("One?", &["A", "B"], false),
            AskQuestion::free_text("Why?"),
        ];
        assert_eq!(
            parse_text_reply(&questions, "b\n\nbecause\n").unwrap(),
            vec![AskAnswer::option("B"), AskAnswer::text("because")]
        );
        assert!(parse_text_reply(&questions, "b").is_err());
        assert_eq!(
            parse_text_reply(&questions[1..], "line one\nline two").unwrap(),
            vec![AskAnswer::text("line one\nline two")]
        );
    }

    #[test]
    fn question_requests_stay_readable_by_older_clients() {
        let kind = crate::protocol::InteractionKind::ask(vec![
            choice("Which?", &["A", "B"], false),
            AskQuestion::free_text("Why?"),
        ]);
        let value = serde_json::to_value(&kind).unwrap();
        assert_eq!(value["type"], "question");
        assert_eq!(value["question"], "Which?");
        assert_eq!(value["choices"], serde_json::json!(["A", "B"]));
        assert_eq!(value["questions"].as_array().unwrap().len(), 2);
        assert_eq!(kind.questions().unwrap().len(), 2);

        let legacy: crate::protocol::InteractionKind = serde_json::from_value(serde_json::json!({
            "type": "question",
            "question": "Continue?",
            "choices": ["yes"]
        }))
        .unwrap();
        assert_eq!(
            legacy.questions().unwrap().as_ref(),
            [AskQuestion::with_choices("Continue?", &["yes".to_owned()])]
        );
        assert_eq!(
            serde_json::to_value(&legacy).unwrap(),
            serde_json::json!({"type": "question", "question": "Continue?", "choices": ["yes"]})
        );
        assert!(legacy.is_legacy_question());
        assert!(!kind.is_legacy_question());

        // A reply to an older sender goes back as the text it reads.
        let picked = crate::protocol::InteractionResponse::Answers(vec![AskAnswer::option("yes")]);
        assert_eq!(
            picked.clone().for_request(&legacy),
            crate::protocol::InteractionResponse::Answer("yes".to_owned())
        );
        assert_eq!(
            crate::protocol::InteractionResponse::Answers(vec![AskAnswer::text(" later ")])
                .for_request(&legacy),
            crate::protocol::InteractionResponse::Answer("later".to_owned())
        );
        assert_eq!(picked.clone().for_request(&kind), picked);
    }

    #[test]
    fn replies_answer_a_form_structured_or_typed() {
        use crate::protocol::InteractionResponse;
        let questions = [
            choice("Which?", &["A", "B"], false),
            AskQuestion::free_text("Why?"),
        ];
        let structured =
            InteractionResponse::Answers(vec![AskAnswer::option("B"), AskAnswer::text("because")]);
        assert_eq!(
            serde_json::to_value(&structured).unwrap(),
            serde_json::json!({"type": "answers", "value": [{"selected": ["B"]}, {"text": "because"}]})
        );
        assert_eq!(
            structured.answers_to(&questions).unwrap(),
            [AskAnswer::option("B"), AskAnswer::text("because")]
        );
        assert_eq!(
            InteractionResponse::Answer("2\nbecause".to_owned())
                .answers_to(&questions)
                .unwrap(),
            [AskAnswer::option("B"), AskAnswer::text("because")]
        );
        assert!(
            InteractionResponse::Answers(vec![AskAnswer::option("C"), AskAnswer::default()])
                .answers_to(&questions)
                .is_err()
        );
        assert!(
            InteractionResponse::Plan(crate::protocol::PlanDecision::Deny)
                .answers_to(&questions)
                .is_err()
        );
    }

    #[test]
    fn summaries_read_picked_labels_then_typed_words() {
        assert_eq!(AskAnswer::default().summary(), "(no answer)");
        assert_eq!(AskAnswer::text("  ").summary(), "(no answer)");
        assert_eq!(AskAnswer::option("A").summary(), "A");
        assert_eq!(
            AskAnswer {
                selected: vec!["A".to_owned(), "B".to_owned()],
                text: Some("and C".to_owned()),
            }
            .summary(),
            "A, B; in their own words: and C"
        );
    }
}
