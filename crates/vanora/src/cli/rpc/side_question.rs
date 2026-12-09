//! Side question requests, streaming answers, and session persistence.

use std::{collections::HashMap, sync::Arc};

use crate::protocol::{
    EVENT_SIDE_QUESTION_DELTA, EVENT_SIDE_QUESTION_END, EVENT_SIDE_QUESTION_START, RpcOutputRecord,
    RpcResponse, SideQuestionControlRequest,
};
use crate::runtime::{
    AgentSession, CancellationToken, SessionReadHandle, SideAnswer, SideQuestionRecord,
    SideQuestionSource,
};
use anyhow::Result;
use serde_json::json;
use tokio::sync::mpsc;

use crate::cli::json_events::pi_usage;

use super::stdio::{InputRecord, Output, write_failure, write_record, write_response};

#[derive(Default)]
pub(super) struct SideQuestionManager {
    active: HashMap<String, (u64, CancellationToken)>,
    counter: u64,
    pending_to_persist: Vec<SideAnswer>,
    unrecorded: Vec<SideQuestionRecord>,
}

impl SideQuestionManager {
    pub(super) fn handle(
        &mut self,
        request: SideQuestionControlRequest,
        source: Result<SideQuestionSource>,
        session_reader: Option<&SessionReadHandle>,
        input_sender: &mpsc::UnboundedSender<InputRecord>,
        output: &Output,
    ) -> Result<()> {
        match request {
            SideQuestionControlRequest::Ask {
                id,
                question,
                question_id,
            } => {
                let trimmed = question.trim().to_owned();
                if trimmed.is_empty() {
                    return write_failure(
                        output,
                        id,
                        crate::protocol::COMMAND_ASK_SIDE_QUESTION,
                        "a side question needs a question",
                    );
                }
                let source = match source {
                    Ok(source) => source,
                    Err(error) => {
                        return write_failure(
                            output,
                            id,
                            crate::protocol::COMMAND_ASK_SIDE_QUESTION,
                            format!("{error:#}"),
                        );
                    }
                };
                self.counter = self.counter.wrapping_add(1).max(1);
                let generation = self.counter;
                let qid = question_id
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| value.trim().to_owned())
                    .unwrap_or_else(|| format!("sq-{generation}"));
                let token = CancellationToken::new();
                if let Some((_, previous)) =
                    self.active.insert(qid.clone(), (generation, token.clone()))
                {
                    previous.cancel();
                }
                write_response(
                    output,
                    RpcResponse::success(
                        id,
                        crate::protocol::COMMAND_ASK_SIDE_QUESTION,
                        Some(json!({ "questionId": qid })),
                    ),
                )?;
                write_record(
                    output,
                    &RpcOutputRecord::Event(json!({
                        "type": EVENT_SIDE_QUESTION_START,
                        "questionId": qid,
                        "question": trimmed,
                    })),
                )?;
                let output_clone = Arc::clone(output);
                let sender = input_sender.clone();
                let qid_task = qid.clone();
                tokio::spawn(async move {
                    let delta_output = Arc::clone(&output_clone);
                    let delta_qid = qid_task.clone();
                    let mut on_text = |delta: &str| {
                        if !delta.is_empty() {
                            let _ = write_record(
                                &delta_output,
                                &RpcOutputRecord::Event(json!({
                                    "type": EVENT_SIDE_QUESTION_DELTA,
                                    "questionId": delta_qid,
                                    "delta": delta,
                                })),
                            );
                        }
                    };
                    let result = source
                        .ask(&trimmed, &token, &mut on_text)
                        .await
                        .map_err(|error| format!("{error:#}"));
                    let _ = sender.send(InputRecord::SideQuestionFinished {
                        question_id: qid_task,
                        generation,
                        cancelled_flag: token.is_cancelled(),
                        result,
                    });
                });
                Ok(())
            }
            SideQuestionControlRequest::Cancel { id, question_id } => {
                let cancelled = if let Some(qid) = question_id.filter(|v| !v.trim().is_empty()) {
                    if let Some((_, token)) = self.active.remove(qid.trim()) {
                        token.cancel();
                        true
                    } else {
                        false
                    }
                } else {
                    self.cancel_all()
                };
                write_response(
                    output,
                    RpcResponse::success(
                        id,
                        crate::protocol::COMMAND_CANCEL_SIDE_QUESTION,
                        Some(json!({ "cancelled": cancelled })),
                    ),
                )
            }
            SideQuestionControlRequest::GetHistory { id } => {
                let mut records = match session_reader.map(SessionReadHandle::side_question_history)
                {
                    Some(Ok(items)) => items,
                    Some(Err(error)) => {
                        return write_failure(
                            output,
                            id,
                            crate::protocol::COMMAND_GET_SIDE_QUESTIONS,
                            format!("{error:#}"),
                        );
                    }
                    None => Vec::new(),
                };
                records.extend(self.unrecorded.iter().cloned());
                let items = records
                    .into_iter()
                    .map(|item| {
                        let mut entry = json!({
                            "question": item.question,
                            "answer": item.answer,
                            "recordedAtMs": item.recorded_at_ms,
                        });
                        if let Some(usage) = item.usage.as_ref() {
                            entry["usage"] = pi_usage(usage);
                        }
                        entry
                    })
                    .collect::<Vec<_>>();
                write_response(
                    output,
                    RpcResponse::success(
                        id,
                        crate::protocol::COMMAND_GET_SIDE_QUESTIONS,
                        Some(json!({ "items": items })),
                    ),
                )
            }
        }
    }

    pub(super) fn finish(
        &mut self,
        question_id: String,
        generation: u64,
        cancelled_flag: bool,
        result: std::result::Result<Option<SideAnswer>, String>,
        output: &Output,
    ) -> Result<()> {
        if self
            .active
            .get(&question_id)
            .is_some_and(|(active_gen, _)| *active_gen == generation)
        {
            self.active.remove(&question_id);
        }
        match result {
            Ok(Some(answer)) => {
                let recorded_at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_millis() as u64)
                    .unwrap_or(0);
                let mut event = json!({
                    "type": EVENT_SIDE_QUESTION_END,
                    "questionId": question_id,
                    "answer": answer.text,
                    "cancelled": false,
                    "provider": answer.provider,
                    "model": answer.model,
                });
                if let Some(usage) = answer.usage.as_ref() {
                    event["usage"] = pi_usage(usage);
                }
                write_record(output, &RpcOutputRecord::Event(event))?;
                self.unrecorded.push(SideQuestionRecord {
                    question: answer.question.clone(),
                    answer: answer.text.clone(),
                    usage: answer.usage.clone(),
                    recorded_at_ms,
                });
                self.pending_to_persist.push(answer);
            }
            Ok(None) => {
                write_record(
                    output,
                    &RpcOutputRecord::Event(json!({
                        "type": EVENT_SIDE_QUESTION_END,
                        "questionId": question_id,
                        "cancelled": true,
                    })),
                )?;
            }
            Err(error) => {
                write_record(
                    output,
                    &RpcOutputRecord::Event(json!({
                        "type": EVENT_SIDE_QUESTION_END,
                        "questionId": question_id,
                        "cancelled": cancelled_flag,
                        "error": error,
                    })),
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn flush_to_agent(&mut self, agent: &mut AgentSession) {
        for answer in self.pending_to_persist.drain(..) {
            let _ = agent.record_side_question(&answer);
        }
        self.unrecorded.clear();
    }

    pub(super) fn cancel_all(&mut self) -> bool {
        if self.active.is_empty() {
            return false;
        }
        for (_, (_, token)) in self.active.drain() {
            token.cancel();
        }
        true
    }
}
