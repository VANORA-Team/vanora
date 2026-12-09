//! The `ask` tool: questions the agent puts to the user.
//!
//! One call carries a form of up to eight questions. By default the questions
//! are posted and the call returns at once, and the answers reach the session
//! later as a user message; `blocking` waits for them inside the call instead.

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::{Value, json};
use vanora_protocol::ask::{MAX_OPTIONS, MAX_QUESTIONS, answer_lines, validate_questions};

use super::ToolResult;
use crate::runtime::interaction::{
    AskAnswer, AskOption, AskQuestion, InteractionClient, InteractionKind,
};

pub(super) fn description() -> String {
    format!(
        "Ask the user up to {MAX_QUESTIONS} related questions together. If you need a decision \
         or clarification before proceeding with part of the task, call this tool before ending \
         the turn to wait for a reply. By default the questions \
         are posted and you keep working on whatever does not depend on them; the answers arrive \
         later as a user message naming the returned questionId. Set blocking to true when no \
         meaningful work can proceed without the answers, and they return as this call's result. \
         Ask only what the user has to decide. A question can offer up to {MAX_OPTIONS} options, \
         each a short label with an optional description; put the option you recommend first and \
         say so in its description. The user can always answer in their own words, so never add \
         an \"Other\" option. Set multi_select when several options can apply, and give each \
         question a header of a word or two. In a multi-user session, pass target to direct the \
         question to a specific participant by name or ID, or \"everyone\" when any participant \
         may answer."
    )
}

pub(super) fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "questions": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_QUESTIONS,
                "items": {
                    "type": "object",
                    "properties": {
                        "question": {"type": "string", "description": "The full question."},
                        "header": {"type": "string", "description": "A word or two that names the question in a tab."},
                        "options": {
                            "type": "array",
                            "maxItems": MAX_OPTIONS,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "label": {"type": "string", "description": "A few words, unique within the question."},
                                    "description": {"type": "string", "description": "What picking this option means or implies."}
                                },
                                "required": ["label"],
                                "additionalProperties": false
                            }
                        },
                        "multi_select": {"type": "boolean", "default": false, "description": "Let the user pick several options."}
                    },
                    "required": ["question"],
                    "additionalProperties": false
                }
            },
            "blocking": {"type": "boolean", "default": false},
            "target": {
                "type": "string",
                "description": "In a multi-user session, the participant name or ID to address, or \"everyone\"."
            }
        },
        "required": ["questions"],
        "additionalProperties": false
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskInput {
    questions: Vec<QuestionInput>,
    #[serde(default)]
    blocking: bool,
    #[serde(default)]
    target: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionInput {
    question: String,
    #[serde(default)]
    header: Option<String>,
    #[serde(default)]
    options: Vec<OptionInput>,
    #[serde(default)]
    multi_select: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionInput {
    label: String,
    #[serde(default)]
    description: Option<String>,
}

/// A trimmed string, or nothing when it is blank.
fn present(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

impl From<QuestionInput> for AskQuestion {
    fn from(input: QuestionInput) -> Self {
        Self {
            question: input.question.trim().to_owned(),
            header: present(input.header),
            options: input
                .options
                .into_iter()
                .map(|option| AskOption {
                    label: option.label.trim().to_owned(),
                    description: present(option.description),
                })
                .collect(),
            multi_select: input.multi_select,
        }
    }
}

/// The questions an `ask` input puts to the user, whether it waits, and its
/// optional multi-user target.
fn parse_input(input: &Value) -> Result<(Vec<AskQuestion>, bool, Option<String>)> {
    let input = AskInput::deserialize(input).context("invalid ask input")?;
    let questions = input
        .questions
        .into_iter()
        .map(AskQuestion::from)
        .collect::<Vec<_>>();
    validate_questions(&questions).map_err(|error| anyhow!("invalid ask input: {error}"))?;
    Ok((questions, input.blocking, present(input.target)))
}

pub(super) async fn run(
    input: &Value,
    interaction: Option<&InteractionClient>,
    host_task: bool,
) -> Result<ToolResult> {
    let (questions, blocking, requested_target) = parse_input(input)?;
    let interaction = interaction.ok_or_else(|| {
        anyhow!("ask tool requires an interaction frontend, but none is connected")
    })?;
    let target = interaction
        .multi_user()
        .map(|ctx| ctx.resolve_ask_target(requested_target.as_deref()))
        .transpose()?
        .flatten();
    // A delegated task retires its worker when the run settles. Keeping the
    // question in the run ensures it can still be answered after reconnect.
    if !blocking && !host_task {
        let id = interaction.defer_questions(questions, target.clone())?;
        let payload = match target {
            Some(target) => json!({
                "status": "pending",
                "questionId": id,
                "target": target,
            }),
            None => json!({"status": "pending", "questionId": id}),
        };
        return Ok(ToolResult::text(payload.to_string(), false));
    }
    let multi_user_active = interaction
        .multi_user()
        .is_some_and(|ctx| ctx.is_privacy_enforced());
    let (response, responder_author) = interaction
        .request_authored(InteractionKind::ask_targeted(questions.clone(), target))
        .await
        .context("user question failed; no answer was assumed")?;
    let answers = response
        .answers_to(&questions)
        .map_err(|error| anyhow!(error))?;
    let attributed = multi_user_active.then_some(responder_author).flatten();
    Ok(answered(&questions, &answers, attributed.as_ref()))
}

/// The result of a blocking call: the answers for the model, structured
/// answers for the transcript card, and both together for a CodeMode script.
fn answered(
    questions: &[AskQuestion],
    answers: &[AskAnswer],
    responder: Option<&vanora_protocol::MessageAuthor>,
) -> ToolResult {
    let header = match responder {
        Some(author) => format!("{} ({}) answered:", author.name, author.role),
        None => "The user answered:".to_owned(),
    };
    let mut result = ToolResult::text(
        format!("{header}\n{}", answer_lines(questions, answers)),
        false,
    );
    result.details = Some(match responder {
        Some(author) => json!({"answers": answers, "responder": author}),
        None => json!({"answers": answers}),
    });
    result.codemode_value = Some(json!({
        "answers": questions
            .iter()
            .zip(answers)
            .map(|(question, answer)| json!({
                "question": question.question,
                "selected": answer.selected,
                "text": answer.typed(),
            }))
            .collect::<Vec<_>>()
    }));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::interaction::{InteractionEvent, InteractionResponse};

    fn form() -> Value {
        json!({
            "questions": [
                {
                    "question": "Which database?",
                    "header": " Database ",
                    "options": [
                        {"label": "Postgres", "description": "Recommended"},
                        {"label": "SQLite", "description": "  "}
                    ]
                },
                {
                    "question": "Which features?",
                    "options": [{"label": "Auth"}, {"label": "Audit log"}, {"label": "Webhooks"}],
                    "multi_select": true
                },
                {"question": "Anything else?"}
            ],
            "blocking": true
        })
    }

    #[test]
    fn input_is_trimmed_and_checked() {
        let (questions, blocking, target) = parse_input(&form()).unwrap();
        assert!(blocking);
        assert!(target.is_none());
        assert_eq!(questions.len(), 3);
        assert_eq!(questions[0].header.as_deref(), Some("Database"));
        assert_eq!(questions[0].options[1].description, None);
        assert!(questions[1].multi_select);

        let mut targeted = form();
        targeted["target"] = json!("  Alice  ");
        let (_, _, target) = parse_input(&targeted).unwrap();
        assert_eq!(target.as_deref(), Some("Alice"));

        for invalid in [
            json!({"question": "Old shape?"}),
            json!({"questions": []}),
            json!({"questions": [{"question": "Q?", "choices": ["a"]}]}),
            json!({"questions": [{"question": "Q?", "options": [{"label": "A"}, {"label": "a"}]}]}),
            json!({"questions": [{"question": "Q?", "multi_select": true}]}),
            json!({"questions": vec![json!({"question": "Q?"}); MAX_QUESTIONS + 1]}),
        ] {
            assert!(parse_input(&invalid).is_err(), "{invalid}");
        }
        assert!(
            parse_input(&json!({"questions": vec![json!({"question": "Q?"}); MAX_QUESTIONS]}))
                .is_ok()
        );
    }

    #[test]
    fn answer_lines_read_each_question_and_its_answer() {
        let (questions, _, _) = parse_input(&form()).unwrap();
        let answers = [
            AskAnswer::option("Postgres"),
            AskAnswer {
                selected: vec!["Auth".to_owned(), "Webhooks".to_owned()],
                text: Some("and a CSV export".to_owned()),
            },
            AskAnswer::text("first line\nsecond line"),
        ];
        assert_eq!(
            answer_lines(&questions, &answers),
            "- Which database? → Postgres\n\
             - Which features? → Auth, Webhooks; in their own words: and a CSV export\n\
             - Anything else? → first line\n  second line"
        );
    }

    #[tokio::test]
    async fn a_blocking_call_returns_the_answers() {
        let (client, mut receiver) = InteractionClient::channel();
        let frontend = tokio::spawn(async move {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected a question");
            };
            let questions = request.kind().questions().unwrap().into_owned();
            assert_eq!(questions.len(), 3);
            assert!(!request.is_deferred());
            request
                .respond(InteractionResponse::Answers(vec![
                    AskAnswer::option("SQLite"),
                    AskAnswer::option("Audit log"),
                    AskAnswer::default(),
                ]))
                .unwrap();
        });
        let result = run(&form(), Some(&client), false).await.unwrap();
        frontend.await.unwrap();
        assert!(!result.is_error);
        assert_eq!(
            result.content,
            "The user answered:\n\
             - Which database? → SQLite\n\
             - Which features? → Audit log\n\
             - Anything else? → (no answer)"
        );
        assert_eq!(
            result.details,
            Some(json!({"answers": [{"selected": ["SQLite"]}, {"selected": ["Audit log"]}, {}]}))
        );
        assert_eq!(
            result.codemode_value.unwrap()["answers"][0],
            json!({"question": "Which database?", "selected": ["SQLite"], "text": null})
        );
    }

    #[tokio::test]
    async fn a_deferred_call_returns_at_once_and_queues_the_answers() {
        let queue = crate::runtime::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let (client, mut receiver) = InteractionClient::channel();
        let client = client.attach_queue(queue.clone());
        let mut input = form();
        input["blocking"] = json!(false);
        let result = run(&input, Some(&client), false).await.unwrap();
        let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
            panic!("expected a question");
        };
        assert_eq!(
            result.content,
            json!({"status": "pending", "questionId": request.id()}).to_string()
        );
        assert!(request.is_deferred());
        let id = request.id();
        request
            .respond(InteractionResponse::Answers(vec![
                AskAnswer::text("Whatever ops prefers"),
                AskAnswer {
                    selected: vec!["Auth".to_owned()],
                    text: None,
                },
                AskAnswer::default(),
            ]))
            .unwrap();
        assert_eq!(
            queue.next_background_input().await,
            crate::runtime::BackgroundInput::Answer(format!(
                "The user answered your earlier question (questionId {id}):\n\
                 - Which database? → Whatever ops prefers\n\
                 - Which features? → Auth\n\
                 - Anything else? → (no answer)"
            ))
        );
    }

    #[tokio::test]
    async fn a_blocking_call_rejects_answers_that_do_not_fit() {
        let (client, mut receiver) = InteractionClient::channel();
        let frontend = tokio::spawn(async move {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected a question");
            };
            assert!(
                request
                    .validate_response(&InteractionResponse::Answers(vec![AskAnswer::option(
                        "MySQL"
                    )]))
                    .is_err()
            );
            request
                .respond(InteractionResponse::Answer("1\n2, 3\nno".to_owned()))
                .unwrap();
        });
        let result = run(&form(), Some(&client), false).await.unwrap();
        frontend.await.unwrap();
        assert!(
            result
                .content
                .ends_with("- Which features? → Audit log, Webhooks\n- Anything else? → no"),
            "{}",
            result.content
        );
    }
}
