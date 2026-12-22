//! Side questions (`/btw`) asked over a session connection.
//!
//! A side question is a private aside: the answer streams only to the
//! connection that asked, never to the conversation's other clients, and it
//! never joins the conversation the model sees. The answered question is kept
//! with the session so it counts toward the session's spend and appears in
//! `/btw`'s history for every client of the conversation.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures_util::future::BoxFuture;
use serde_json::json;
use tokio::sync::mpsc;

use crate::protocol::{
    EVENT_SIDE_QUESTION_DELTA, EVENT_SIDE_QUESTION_END, EVENT_SIDE_QUESTION_START, RpcOutputRecord,
    RpcResponse, SideQuestionControlRequest,
};
use crate::runtime::CancellationToken;
use crate::runtime::pi_events::pi_usage;
use crate::service::SessionHandle;

/// Where one connection's answers go.
pub(crate) trait SideQuestionOutput: Clone + Send + Sync + 'static {
    /// Queue `record` for the connection that asked. Resolves to false once
    /// that connection is closed.
    fn send(&self, record: RpcOutputRecord) -> BoxFuture<'_, bool>;
}

/// The side questions one connection has open.
#[derive(Default)]
pub(crate) struct ConnectionSideQuestions {
    /// Open questions by ID, with the generation that started them so a
    /// finished question never removes a newer one asked under its ID.
    active: Arc<Mutex<HashMap<String, (u64, CancellationToken)>>>,
    generation: u64,
}

impl Drop for ConnectionSideQuestions {
    fn drop(&mut self) {
        // A closed connection has no one to stream to.
        for (_, (_, token)) in lock(&self.active).drain() {
            token.cancel();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ConnectionSideQuestions {
    /// Answer one side-question record. Returns false once the connection's
    /// output is closed.
    pub(crate) async fn handle(
        &mut self,
        request: SideQuestionControlRequest,
        session: &SessionHandle,
        outbound: &impl SideQuestionOutput,
    ) -> bool {
        let id = request.id().map(str::to_owned);
        let command = request.command_name();
        let response = match request {
            SideQuestionControlRequest::Ask {
                question,
                question_id,
                ..
            } => match self.ask(question, question_id, session, outbound).await {
                Ok(question_id) => {
                    RpcResponse::success(id, command, Some(json!({ "questionId": question_id })))
                }
                Err(error) => RpcResponse::failure(id, command, format!("{error:#}")),
            },
            SideQuestionControlRequest::Cancel { question_id, .. } => {
                let mut active = lock(&self.active);
                let cancelled = match question_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|question_id| !question_id.is_empty())
                {
                    Some(question_id) => active.remove(question_id).map(|(_, token)| {
                        token.cancel();
                    }),
                    None => (!active.is_empty()).then(|| {
                        for (_, (_, token)) in active.drain() {
                            token.cancel();
                        }
                    }),
                }
                .is_some();
                RpcResponse::success(id, command, Some(json!({ "cancelled": cancelled })))
            }
            SideQuestionControlRequest::GetHistory { .. } => {
                match session.side_question_history().await {
                    Ok(records) => {
                        let items = records
                            .into_iter()
                            .map(|record| {
                                let mut item = json!({
                                    "question": record.question,
                                    "answer": record.answer,
                                    "recordedAtMs": record.recorded_at_ms,
                                });
                                if let Some(usage) = &record.usage {
                                    item["usage"] = pi_usage(usage);
                                }
                                item
                            })
                            .collect::<Vec<_>>();
                        RpcResponse::success(id, command, Some(json!({ "items": items })))
                    }
                    Err(error) => RpcResponse::failure(id, command, format!("{error:#}")),
                }
            }
        };
        outbound.send(RpcOutputRecord::Response(response)).await
    }

    /// Start answering `question` and return its ID. The answer streams to
    /// this connection after the reply.
    async fn ask(
        &mut self,
        question: String,
        question_id: Option<String>,
        session: &SessionHandle,
        outbound: &impl SideQuestionOutput,
    ) -> anyhow::Result<String> {
        let question = question.trim().to_owned();
        anyhow::ensure!(!question.is_empty(), "a side question needs a question");
        let source = session.side_question_source().await?;
        self.generation = self.generation.wrapping_add(1).max(1);
        let generation = self.generation;
        let question_id = question_id
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("sq-{generation}"));
        let token = CancellationToken::new();
        if let Some((_, previous)) =
            lock(&self.active).insert(question_id.clone(), (generation, token.clone()))
        {
            previous.cancel();
        }
        // The answer goes through one ordered queue: the start, every piece of
        // text as the model writes it, and the end, which the client relies on
        // to know the text is complete.
        let (records, mut queued) = mpsc::unbounded_channel::<RpcOutputRecord>();
        let forward = outbound.clone();
        tokio::spawn(async move {
            while let Some(record) = queued.recv().await {
                if !forward.send(record).await {
                    break;
                }
            }
        });
        let _ = records.send(RpcOutputRecord::Event(json!({
            "type": EVENT_SIDE_QUESTION_START,
            "questionId": question_id,
            "question": question,
        })));
        let active = Arc::clone(&self.active);
        let session = session.clone();
        let task_question_id = question_id.clone();
        tokio::spawn(async move {
            let delta_records = records.clone();
            let delta_question_id = task_question_id.clone();
            let mut on_text = |delta: &str| {
                if !delta.is_empty() {
                    let _ = delta_records.send(RpcOutputRecord::Event(json!({
                        "type": EVENT_SIDE_QUESTION_DELTA,
                        "questionId": delta_question_id,
                        "delta": delta,
                    })));
                }
            };
            let result = source.ask(&question, &token, &mut on_text).await;
            {
                let mut active = lock(&active);
                if active
                    .get(&task_question_id)
                    .is_some_and(|(started, _)| *started == generation)
                {
                    active.remove(&task_question_id);
                }
            }
            let end = match result {
                Ok(Some(answer)) => {
                    let mut end = json!({
                        "type": EVENT_SIDE_QUESTION_END,
                        "questionId": task_question_id,
                        "question": answer.question,
                        "answer": answer.text,
                        "cancelled": false,
                        "provider": answer.provider,
                        "model": answer.model,
                    });
                    if let Some(usage) = &answer.usage {
                        end["usage"] = pi_usage(usage);
                    }
                    session.record_side_question(answer);
                    end
                }
                Ok(None) => json!({
                    "type": EVENT_SIDE_QUESTION_END,
                    "questionId": task_question_id,
                    "cancelled": true,
                }),
                Err(error) => json!({
                    "type": EVENT_SIDE_QUESTION_END,
                    "questionId": task_question_id,
                    "cancelled": token.is_cancelled(),
                    "error": format!("{error:#}"),
                }),
            };
            let _ = records.send(RpcOutputRecord::Event(end));
        });
        Ok(question_id)
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnectionSideQuestions, lock};

    #[test]
    fn dropping_connection_cancels_active_side_questions() {
        let questions = ConnectionSideQuestions::default();
        let token = crate::runtime::CancellationToken::new();
        lock(&questions.active).insert("question-1".to_owned(), (1, token.clone()));
        assert!(!token.is_cancelled());
        drop(questions);
        assert!(token.is_cancelled());
    }
}
