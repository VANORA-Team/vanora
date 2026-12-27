//! Side questions: `/btw` asks the session's model about the conversation without joining it.
//!
//! A side question reads the conversation as it stands, including a turn the agent is still in
//! the middle of, and asks one question about it. The answer comes from what the conversation
//! already holds. The request offers the session's own system prompt and tools so it reuses the
//! conversation's cached prompt, but it may not call a tool, and neither the question nor the
//! answer is saved to the conversation; only its token usage is, so the session's spend stays
//! true. A [`SideQuestionSource`] is detached from the session, so a frontend can ask while a
//! turn runs.

use std::collections::HashSet;

use anyhow::{Result, bail};

use crate::runtime::model::{Message, ToolSpec};
use crate::runtime::provider::ProviderClient;
use crate::runtime::{CancellationToken, ProviderRequestOptions, ProviderUsage, SessionReadHandle};

/// The `reason` a side question's token usage is recorded under.
pub(crate) const SIDE_QUESTION_USAGE_REASON: &str = "side_question";

/// What the model is told along with the question. The tools stay in the request so its prompt
/// matches the conversation's cached prefix, so the model is told not to reach for them.
const SIDE_QUESTION_INSTRUCTIONS: &str = "<system-reminder>\nThe user is asking a side question \
about this conversation, possibly while you are still working on the task. Answer it directly \
and briefly from what the conversation already shows. You cannot call tools for this answer, and \
neither the question nor your answer is added to the conversation: afterwards the task continues \
exactly as before. If answering needs something the conversation does not show, say what you \
would have to check.\n</system-reminder>";

/// What a tool call that has no result yet reads as to the side question: the tool is still
/// running in the turn the question was asked beside.
const PENDING_TOOL_RESULT: &str =
    "This tool call is still running; its result is not available yet.";

/// Everything a side question needs from the session, captured so it can be asked without
/// borrowing the session: the model, the prompt and tools the conversation's requests carry, and
/// a reader for the conversation itself.
#[derive(Clone)]
pub struct SideQuestionSource {
    pub(crate) provider: ProviderClient,
    pub(crate) system_prompt: String,
    pub(crate) tools: Vec<ToolSpec>,
    pub(crate) request_options: ProviderRequestOptions,
    pub(crate) reader: SessionReadHandle,
}

/// The answer to a side question.
#[derive(Clone, Debug)]
pub struct SideAnswer {
    /// The question it answers, as asked.
    pub question: String,
    pub text: String,
    /// The request's token usage, when the provider reported it.
    pub usage: Option<ProviderUsage>,
    /// The provider and model that answered.
    pub provider: String,
    pub model: String,
}

/// A side question the session kept, so `/btw` can list and reopen it after a restart. It is
/// saved beside the conversation, never in it: no request sends it to the model.
#[derive(Clone, Debug)]
pub struct SideQuestionRecord {
    pub question: String,
    pub answer: String,
    pub usage: Option<ProviderUsage>,
    /// When the answer was recorded, in Unix milliseconds.
    pub recorded_at_ms: u64,
}

/// The side questions recorded on the session's active branch, oldest first. A record written
/// before side questions kept their text (usage only) is left out.
pub(crate) fn side_question_history(
    snapshot: &crate::runtime::storage::transcript::SessionSnapshot,
) -> Vec<SideQuestionRecord> {
    let Ok(branch) = snapshot.active_branch() else {
        return Vec::new();
    };
    side_question_records(branch)
}

/// Indexed equivalent of [`side_question_history`], reading only side-question
/// `model_usage` entries on the active branch.
pub(crate) fn side_question_history_indexed(
    store: &crate::runtime::storage::transcript::SessionStore,
    id: crate::runtime::storage::transcript::SessionId,
) -> Vec<SideQuestionRecord> {
    use crate::runtime::storage::transcript::index::{IndexedEntryDigest, read_entries_at_offsets};
    store
        .with_indexed_session(id, |index, file, path| {
            let branch = index.active_branch_indices()?;
            let matching: Vec<u32> = branch
                .into_iter()
                .filter(|&idx| {
                    matches!(
                        index.entries[idx as usize].digest,
                        IndexedEntryDigest::ModelUsage {
                            is_side_question: true
                        }
                    )
                })
                .collect();
            let entries = read_entries_at_offsets(file, path, index, &matching)?;
            Ok(side_question_records(entries.iter()))
        })
        .unwrap_or_default()
}

fn side_question_records<'a>(
    entries: impl IntoIterator<Item = &'a crate::runtime::storage::transcript::SessionEntry>,
) -> Vec<SideQuestionRecord> {
    entries
        .into_iter()
        .filter(|entry| entry.kind == crate::runtime::session_read::MODEL_USAGE_ENTRY_KIND)
        .filter(|entry| entry.data["reason"] == SIDE_QUESTION_USAGE_REASON)
        .filter_map(|entry| {
            Some(SideQuestionRecord {
                question: entry.data["question"].as_str()?.to_owned(),
                answer: entry.data["answer"].as_str()?.to_owned(),
                usage: serde_json::from_value(entry.data["usage"].clone()).ok(),
                recorded_at_ms: entry.created_at_ms,
            })
        })
        .collect()
}

impl SideQuestionSource {
    /// Asks `question` about the conversation. The answer's text streams through `on_text` as it
    /// arrives; `None` means `cancellation` stopped it first.
    pub async fn ask(
        &self,
        question: &str,
        cancellation: &CancellationToken,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<Option<SideAnswer>> {
        let question = question.trim();
        if question.is_empty() {
            bail!("a side question needs a question");
        }
        let (messages, excluded) = self.reader.conversation_messages()?;
        let context = crate::runtime::agent::request_context_messages(
            &messages,
            self.provider.history_identity(),
            &excluded,
        );
        let request = side_question_messages(context, question);
        let mut options = self.provider.side_request_options(&self.request_options);
        options.signal = Some(cancellation.clone());
        let mut forward = |text: &str| {
            on_text(text);
            Ok(())
        };
        let completion = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(None),
            completion = self.provider.complete(
                &request,
                &self.system_prompt,
                &self.tools,
                &options,
                &mut forward,
            ) => completion?,
        };
        if completion.stop_reason.as_deref() == Some("error") {
            bail!(
                "{}",
                completion
                    .error_message
                    .as_deref()
                    .unwrap_or("the provider request failed")
            );
        }
        let (provider, _, model) = self.provider.history_identity();
        Ok(Some(SideAnswer {
            question: question.to_owned(),
            text: completion.text,
            usage: completion.usage,
            provider: provider.to_owned(),
            model: model.to_owned(),
        }))
    }
}

/// The messages a side question sends: the conversation, with every tool call that has no result
/// yet closed by one saying the tool is still running, then the question.
///
/// A question asked while a tool runs finds the turn's last assistant message ending in calls
/// without results, which providers reject; the closing results also tell the model what it was
/// in the middle of.
fn side_question_messages(mut messages: Vec<Message>, question: &str) -> Vec<Message> {
    let answered = messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let pending = messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant { tool_calls, .. } => Some(tool_calls),
            _ => None,
        })
        .into_iter()
        .flatten()
        .filter(|call| !answered.contains(call.id.as_str()))
        .map(|call| call.id.clone())
        .collect::<Vec<_>>();
    messages.extend(pending.into_iter().map(|id| Message::ToolResult {
        id,
        content: PENDING_TOOL_RESULT.to_owned(),
        is_error: false,
        replay: None,
    }));
    messages.push(Message::User(format!(
        "{SIDE_QUESTION_INSTRUCTIONS}\n\n{question}"
    )));
    messages
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::runtime::model::ToolCall;

    fn assistant_with_calls(ids: &[&str]) -> Message {
        Message::Assistant {
            text: String::new(),
            tool_calls: ids
                .iter()
                .map(|id| ToolCall {
                    id: (*id).to_owned(),
                    name: "shell".to_owned(),
                    input: json!({"command": "cargo test"}),
                    arguments_error: None,
                })
                .collect(),
            usage: None,
            stop_reason: Some("toolUse".to_owned()),
            response_id: None,
            replay: None,
        }
    }

    fn tool_result(id: &str) -> Message {
        Message::ToolResult {
            id: id.to_owned(),
            content: "ok".to_owned(),
            is_error: false,
            replay: None,
        }
    }

    #[test]
    fn the_question_follows_the_conversation_with_its_instructions() {
        let messages = side_question_messages(
            vec![Message::User("fix the loader".to_owned())],
            "why the loader?",
        );
        assert_eq!(messages.len(), 2);
        let Message::User(text) = &messages[1] else {
            panic!("the question is a user message: {messages:?}");
        };
        assert!(text.starts_with("<system-reminder>"), "{text}");
        assert!(text.contains("You cannot call tools"), "{text}");
        assert!(text.ends_with("\n\nwhy the loader?"), "{text}");
    }

    #[test]
    fn calls_still_running_are_closed_before_the_question() {
        let messages = side_question_messages(
            vec![
                Message::User("run the tests".to_owned()),
                assistant_with_calls(&["call_1", "call_2"]),
                tool_result("call_1"),
            ],
            "what are you waiting on?",
        );
        assert!(
            matches!(
                &messages[3],
                Message::ToolResult { id, content, .. }
                    if id == "call_2" && content == PENDING_TOOL_RESULT
            ),
            "the running call reads as still running: {messages:?}"
        );
        assert!(matches!(&messages[4], Message::User(_)));
        assert_eq!(messages.len(), 5, "the finished call keeps its own result");

        let settled = side_question_messages(
            vec![assistant_with_calls(&["call_1"]), tool_result("call_1")],
            "done?",
        );
        assert_eq!(settled.len(), 3, "a settled turn gets only the question");
    }

    #[tokio::test]
    async fn a_side_question_reads_the_conversation_without_joining_it() {
        use std::sync::Arc;

        use crate::runtime::session_tree::branch_navigation_tests::{
            SummaryTransport, append_message, assistant, run_config, user,
        };
        use crate::runtime::{AgentSession, SessionStore};

        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let transport = Arc::new(SummaryTransport::new("It reads the config first."));
        let mut config = run_config(directory.path());
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::create(config, store).unwrap();
        append_message(&mut session, user("fix the loader", 1));
        append_message(&mut session, assistant("Looking at the loader."));

        let source = session.side_question_source().unwrap();
        let mut streamed = String::new();
        let answer = source
            .ask(
                "what does it read first?",
                &CancellationToken::new(),
                &mut |text| streamed.push_str(text),
            )
            .await
            .unwrap()
            .expect("the question was not cancelled");
        assert_eq!(answer.text, "It reads the config first.");
        assert_eq!(streamed, answer.text, "the answer streams as it arrives");
        assert_eq!(
            answer.usage.as_ref().map(|usage| usage.input_tokens),
            Some(100)
        );

        let request = {
            let requests = transport.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            serde_json::from_slice::<serde_json::Value>(requests[0].body.as_deref().unwrap())
                .unwrap()
        };
        assert_eq!(request["tool_choice"], "none", "{request}");
        assert!(
            request["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty()),
            "the conversation's tools stay for its cached prefix: {request}"
        );
        let input = request["input"].to_string();
        assert!(input.contains("fix the loader"), "{input}");
        assert!(input.contains("what does it read first?"), "{input}");

        // Neither the question nor the answer joins the conversation; its usage counts.
        assert_eq!(session.messages.len(), 2);
        let (saved, _) = source.reader.conversation_messages().unwrap();
        assert_eq!(saved.len(), 2, "{saved:?}");
        assert!(session.side_question_history().is_empty());
        let before = session.session_stats().tokens.input;
        session.record_side_question(&answer).unwrap();
        assert_eq!(session.session_stats().tokens.input, before + 100);
        assert_eq!(session.messages.len(), 2);
        let (saved, _) = source.reader.conversation_messages().unwrap();
        assert_eq!(saved.len(), 2, "the record stays out of the conversation");

        // The session keeps the question and its answer for `/btw`'s history.
        let history = session.side_question_history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].question, "what does it read first?");
        assert_eq!(history[0].answer, "It reads the config first.");
        assert_eq!(
            history[0].usage.as_ref().map(|usage| usage.output_tokens),
            Some(20)
        );

        // A cancelled question returns nothing.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            source
                .ask("never mind", &cancelled, &mut |_| {})
                .await
                .unwrap()
                .is_none()
        );
    }
}
